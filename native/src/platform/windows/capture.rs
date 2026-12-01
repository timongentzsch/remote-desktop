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
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Interface, factory};

use super::outputs;
use crate::screen::Screen;
use crate::stream::Stream;
use cursor::LocalCursor;

/// How often to look for a newly attached or preferred display.
const CHECK_DISPLAYS: Duration = Duration::from_millis(250);
/// How long Windows may take over the first picture before the capture counts as failed, and the longest the
/// loop waits for the next one before it looks at the stream and the displays again.
const FIRST_PICTURE: Duration = Duration::from_secs(2);
const LONGEST_WAIT: Duration = Duration::from_millis(50);

/// Stay on the frame clock. After a missed interval or idle desktop, begin a new interval at capture time so
/// there is no burst of overdue frames.
fn next_frame(due: Instant, started: Instant, interval: Duration) -> Instant {
    if started >= due + interval { started + interval } else { due + interval }
}

/// Whether `screen` is still the display to capture. Looking tells every session's pointer where the displays
/// now are.
fn same_display(stream: &Stream, screen: &Screen) -> Result<bool, String> {
    let current = stream.shared.screens.refresh()?;
    Ok(crate::screen::choose(&current, stream.settings.screen.as_deref()) == Some(screen))
}

/// Says what of the capture failed, and how.
fn failed(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |error| format!("the screen cannot be captured: {what}: {error}")
}

/// Captures the chosen display until another is chosen, its size changes, or the stream is no longer wanted.
pub fn run(stream: &mut Stream) -> Result<(), String> {
    let outputs = outputs().map_err(failed("no display"))?;
    let names: Vec<_> = outputs.iter().map(|(screen, ..)| screen.clone()).collect();
    let chosen = crate::screen::choose(&names, stream.settings.screen.as_deref()).ok_or("there is no display")?;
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
    let worker = thread::current();
    // Releasing the mailbox returns its last frame before the session and pool are closed.
    let pending = Arc::downgrade(&latest);
    let woken = worker.clone();
    capture.pool.FrameArrived(&TypedEventHandler::new(
        move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
            let Some(pending) = pending.upgrade() else { return Ok(()) };
            let frame = pool.ok()?.TryGetNextFrame();
            if let Some(Ok(skipped)) = pending.lock().unwrap().replace(frame) {
                let _ = skipped.Close();
            }
            woken.unpark();
            Ok(())
        },
    ))?;
    let closed = Arc::new(AtomicBool::new(false));
    let ended = Arc::clone(&closed);
    item.Closed(&TypedEventHandler::new(move |_, _| {
        ended.store(true, Ordering::Relaxed);
        worker.unpark();
        Ok(())
    }))?;
    capture.session.StartCapture()?;

    let started = Instant::now();
    let mut due = started;
    let mut check_displays = started + CHECK_DISPLAYS;
    let mut picture = Picture::default();
    let mut staging = None;
    let mut cursor = LocalCursor::default();
    while stream.wanted() && !closed.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= check_displays {
            if !same_display(stream, screen)? {
                break;
            }
            check_displays = now + CHECK_DISPLAYS;
        }
        let ready = if now >= due { latest.lock().unwrap().take() } else { None };
        if let Some(frame) = ready {
            let frame = frame?;
            if frame.ContentSize()? != size {
                break;
            }
            let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let texture: ID3D11Texture2D = unsafe { surface.GetInterface() }?;
            take(context, device, &texture, &mut staging, &mut picture)?;
            frame.Close()?;
            due = next_frame(due, now, stream.frame_interval());
            if !stream.settings.cursor {
                cursor.update(stream, monitor);
            }
            let (width, height) = picture.size;
            stream.picture(&picture.bytes, width * 4, width, height);
        } else if picture.bytes.is_empty() && started.elapsed() >= FIRST_PICTURE {
            return Err("no first frame from Windows Graphics Capture".into());
        } else if !picture.bytes.is_empty() && !stream.settings.cursor {
            cursor.update(stream, monitor);
        }
        if stream.refine() && !picture.bytes.is_empty() {
            let (width, height) = picture.size;
            stream.picture(&picture.bytes, width * 4, width, height);
        }
        let mut wait = stream.patience().min(LONGEST_WAIT);
        if latest.lock().unwrap().is_some() {
            wait = wait.min(due.saturating_duration_since(Instant::now()));
        }
        thread::park_timeout(wait);
    }
    Ok(())
}

#[derive(Default)]
struct Picture {
    bytes: Vec<u8>,
    size: (usize, usize),
}

/// Copies the frame's texture into `picture`, through a texture the processor can read.
fn take(
    context: &ID3D11DeviceContext,
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    staging: &mut Option<ID3D11Texture2D>,
    picture: &mut Picture,
) -> windows::core::Result<()> {
    let mut description = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut description) };
    if staging.is_none() {
        let readable = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..description
        };
        unsafe { device.CreateTexture2D(&readable, None, Some(staging)) }?;
    }
    let staging = staging.as_ref().unwrap();
    unsafe { context.CopyResource(staging, texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }?;
    let (width, height) = (description.Width as usize, description.Height as usize);
    let pitch = mapped.RowPitch as usize;
    let rows = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * height) };
    // The texture's rows may be padded.
    picture.size = (width, height);
    picture.bytes.resize(width * height * 4, 0);
    for (copy, row) in picture.bytes.chunks_exact_mut(width * 4).zip(rows.chunks_exact(pitch)) {
        copy.copy_from_slice(&row[..width * 4]);
    }
    unsafe { context.Unmap(staging, 0) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_deadlines_follow_the_requested_rate_and_restart_after_a_stall() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / 60;
        let second = next_frame(start, start, interval);
        assert_eq!(second, start + interval);
        let late = Duration::from_micros(800);
        assert_eq!(next_frame(second, second + late, interval), start + 2 * interval);
        let resumed = second + Duration::from_secs(1);
        assert_eq!(next_frame(second, resumed, interval), resumed + interval);
    }
}
