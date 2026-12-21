//! The screen's picture through Windows Graphics Capture: Windows hands over each new frame of the chosen display,
//! as blue, green, red and alpha, and none while the screen is still. The pointer is in the picture where the
//! client wants it there; otherwise its shape goes to the client (cursor.rs). A display that changes size is
//! captured anew.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

mod cursor;

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForMultipleObjects,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Interface, factory};

use super::outputs;
use crate::capture::next_frame;
use crate::screen::Screen;
use crate::stream::Stream;
use cursor::LocalCursor;

/// How often to look for a newly attached or preferred display.
const CHECK_DISPLAYS: Duration = Duration::from_millis(250);
/// How long Windows may take over the first picture before the capture counts as failed, and the longest the
/// loop waits for the next one before it looks at the stream and the displays again.
const FIRST_PICTURE: Duration = Duration::from_secs(2);
const LONGEST_WAIT: Duration = Duration::from_millis(50);
const CURSOR_WAIT: Duration = Duration::from_millis(16);

struct HighResWaiter {
    timer: HANDLE,
    event: HANDLE,
}

unsafe impl Send for HighResWaiter {}
unsafe impl Sync for HighResWaiter {}

impl HighResWaiter {
    fn new() -> Option<Self> {
        unsafe {
            let timer =
                CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).ok()?;
            let Ok(event) = CreateEventW(None, false, false, None) else {
                let _ = CloseHandle(timer);
                return None;
            };
            Some(Self { timer, event })
        }
    }

    fn wake(&self) {
        unsafe {
            let _ = SetEvent(self.event);
        }
    }

    fn wait(&self, dur: Duration) {
        if dur.is_zero() {
            return;
        }
        let due_100ns = -((dur.as_nanos() / 100).max(1) as i64);
        unsafe {
            if SetWaitableTimer(self.timer, &due_100ns, 0, None, None, false).is_ok() {
                let handles = [self.timer, self.event];
                let _ = WaitForMultipleObjects(&handles, false, u32::MAX);
            } else {
                thread::park_timeout(dur);
            }
        }
    }
}

impl Drop for HighResWaiter {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.timer);
        }
    }
}

// Windows stamps frames in 100 ns units on the performance counter clock.
pub(crate) fn move_time() -> u64 {
    const TICKS_PER_SECOND: i128 = 10_000_000;
    let (mut ticks, mut frequency) = (0, 0);
    let clock = unsafe { QueryPerformanceCounter(&mut ticks).and_then(|_| QueryPerformanceFrequency(&mut frequency)) };
    if clock.is_ok() && frequency > 0 {
        (i128::from(ticks) * TICKS_PER_SECOND / i128::from(frequency)) as u64
    } else {
        0 // Fall back to the latest move when there is no clock.
    }
}

/// Whether `screen` is still the display to capture. Looking tells every session's pointer where the displays
/// now are.
fn same_display(stream: &Stream, screen: &Screen) -> Result<bool, String> {
    let current = stream.shared.screens.refresh()?;
    Ok(stream.choose(&current)? == Some(screen))
}

/// Says what of the capture failed, and how.
fn failed(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |error| format!("the screen cannot be captured: {what}: {error}")
}

/// Captures the chosen display until another is chosen, its size changes, or the stream is no longer wanted.
pub fn run(stream: &mut Stream) -> Result<(), String> {
    let outputs = outputs().map_err(failed("no display"))?;
    let names: Vec<_> = outputs.iter().map(|(screen, ..)| screen.clone()).collect();
    let chosen = stream.choose(&names)?.ok_or("there is no display")?;
    let (screen, adapter, output) = outputs.into_iter().find(|(screen, ..)| screen == chosen).unwrap();

    let (mut device, mut context) = (None::<ID3D11Device>, None::<ID3D11DeviceContext>);
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(failed("no Direct3D device"))?;
    let (device, context) = (device.unwrap(), context.unwrap());
    // Protect the shared D3D11 context so hardware encoders can import textures from other threads.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    let monitor = unsafe { output.GetDesc() }.map_err(failed("the output"))?.Monitor;
    capture(stream, &screen, monitor, &device, &context)
        .map_err(|error| format!("the screen cannot be captured: {error}"))
}

struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn capture(
    stream: &mut Stream,
    screen: &Screen,
    monitor: HMONITOR,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
) -> Result<(), Box<dyn std::error::Error>> {
    // windows-core keeps the factories it got for good, and they live in the multithreaded apartment: it has
    // to outlast the threads that use COM, the sound's and the clipboard's, whose ending with their session
    // would otherwise end it and crash the next session's capture.
    static APARTMENT: Once = Once::new();
    APARTMENT.call_once(|| drop(unsafe { CoIncrementMTAUsage() }));
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor) }?;
    let size = item.Size()?;
    let dxgi: IDXGIDevice = device.cast()?;
    let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
    let pool =
        Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size)?;
    let session = pool.CreateCaptureSession(&item)?;
    let capture = Capture { pool, session };
    capture.session.SetIsCursorCaptureEnabled(stream.settings.cursor)?;
    // No frame around the display at the machine itself, where Windows lets a program say so (11).
    let _ = capture.session.SetIsBorderRequired(false);
    // WGC's 16ms minimum can skip every other refresh on a 64Hz display. Give the source
    // headroom; the loop below sets the output rate. Older Windows lacks this property.
    let _ = capture.session.SetMinUpdateInterval((stream.frame_interval() / 2).into());

    // Each notification replaces any unread frame. Encoding a slow frame never builds a capture backlog.
    let latest = Arc::new(Mutex::new(None));
    let waiter = HighResWaiter::new().map(Arc::new);
    let worker = thread::current();
    // Releasing the mailbox returns its last frame before the session and pool are closed.
    let pending = Arc::downgrade(&latest);
    let woken = worker.clone();
    let wake_frame = waiter.clone();
    let shared = stream.shared.clone();
    capture.pool.FrameArrived(&TypedEventHandler::new(
        move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
            let Some(pending) = pending.upgrade() else { return Ok(()) };
            let mut movement = shared.movement();
            let frame = pool.ok()?.TryGetNextFrame();
            // The compositor can be several moves behind the callback. Never echo a newer
            // touch position over an older picture of the dragged window.
            if movement != 0
                && let Ok(frame) = &frame
                && let Ok(time) = frame.SystemRelativeTime()
                && time.Duration > 0
            {
                movement = shared.rendered_move(time.Duration as u64);
            }
            if let Some((Ok(skipped), _)) = pending.lock().unwrap().replace((frame, movement)) {
                let _ = skipped.Close();
            }
            if let Some(w) = &wake_frame {
                w.wake();
            } else {
                woken.unpark();
            }
            Ok(())
        },
    ))?;
    let closed = Arc::new(AtomicBool::new(false));
    let ended = Arc::clone(&closed);
    let wake_close = waiter.clone();
    item.Closed(&TypedEventHandler::new(move |_, _| {
        ended.store(true, Ordering::Relaxed);
        if let Some(w) = &wake_close {
            w.wake();
        } else {
            worker.unpark();
        }
        Ok(())
    }))?;
    if let Some(w) = waiter.clone() {
        stream.shared.set_input_wake(Some(Arc::new(move || w.wake())));
    } else {
        let w = thread::current();
        stream.shared.set_input_wake(Some(Arc::new(move || w.unpark())));
    }
    struct ClearWake(Arc<crate::capture::Shared>);
    impl Drop for ClearWake {
        fn drop(&mut self) {
            self.0.set_input_wake(None);
        }
    }
    let _clear_wake = ClearWake(stream.shared.clone());
    capture.session.StartCapture()?;

    let started = Instant::now();
    let mut due = started;
    let mut check_displays = started + CHECK_DISPLAYS;
    let mut staging = None;
    let mut movement = 0;
    let mut cursor = LocalCursor::default();
    while stream.wanted() && !closed.load(Ordering::Relaxed) {
        if stream.sync_screen() {
            break;
        }
        let now = Instant::now();
        if now >= check_displays {
            if !same_display(stream, screen)? {
                break;
            }
            check_displays = now + CHECK_DISPLAYS;
        }
        let ready = if now >= due { latest.lock().unwrap().take() } else { None };
        let fresh = ready.is_some();
        if let Some((frame, tag)) = ready {
            let frame = frame?;
            if frame.ContentSize()? != size {
                frame.Close()?;
                break;
            }
            let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let texture: ID3D11Texture2D = unsafe { surface.GetInterface() }?;
            let mut imported = false;
            if stream.can_import_gpu() {
                imported = stream.gpu_import_picture(
                    texture.as_raw(),
                    size.Width.max(0) as usize,
                    size.Height.max(0) as usize,
                    tag,
                );
            }
            if !imported {
                if staging.is_none() {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { texture.GetDesc(&mut desc) };
                    desc.Usage = D3D11_USAGE_STAGING;
                    desc.BindFlags = 0;
                    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                    desc.MiscFlags = 0;
                    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }?;
                }
                unsafe { context.CopyResource(staging.as_ref().unwrap(), &texture) };
            }
            movement = tag;
            frame.Close()?;
            due = next_frame(due, now, stream.frame_interval());
            if imported {
                if !stream.settings.cursor {
                    cursor.update(stream, monitor);
                }
                let _ = stream.refine();
                let max_wait = if stream.settings.cursor { LONGEST_WAIT } else { CURSOR_WAIT };
                let mut wait = stream.patience().min(max_wait);
                if latest.lock().unwrap().is_some() {
                    wait = wait.min(due.saturating_duration_since(Instant::now()));
                }
                if let Some(w) = &waiter {
                    w.wait(wait);
                } else {
                    thread::park_timeout(wait);
                }
                continue;
            }
        }
        if let Some(texture) = &staging {
            if !stream.settings.cursor {
                cursor.update(stream, monitor);
            }
            // Keep the last texture and its input tag for a resize or colour change while idle.
            if fresh || stream.refine() {
                present(context, texture, stream, movement)?;
            }
        } else if started.elapsed() >= FIRST_PICTURE {
            return Err("no first frame from Windows Graphics Capture".into());
        }
        let max_wait = if stream.settings.cursor { LONGEST_WAIT } else { CURSOR_WAIT };
        let mut wait = stream.patience().min(max_wait);
        if latest.lock().unwrap().is_some() {
            wait = wait.min(due.saturating_duration_since(Instant::now()));
        }
        if let Some(w) = &waiter {
            w.wait(wait);
        } else {
            thread::park_timeout(wait);
        }
    }
    Ok(())
}

/// Borrow the mapped rows directly. The stream accepts the driver's padded row pitch.
fn present(
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    stream: &mut Stream,
    movement: u32,
) -> windows::core::Result<()> {
    struct Unmap<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
    impl Drop for Unmap<'_> {
        fn drop(&mut self) {
            unsafe { self.0.Unmap(self.1, 0) };
        }
    }
    let mut description = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut description) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }?;
    let _unmap = Unmap(context, texture);
    let (width, height) = (description.Width as usize, description.Height as usize);
    let pitch = mapped.RowPitch as usize;
    let rows = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * height) };
    stream.picture(rows, pitch, width, height, movement);
    Ok(())
}
