//! H.264 and HEVC encoding through the C encoders' table of operations in encoder.h: on the GPU where it has an
//! encoder, with x264 otherwise.

use std::ffi::{CStr, c_char, c_int};
use std::process::Command;
use std::ptr;
use std::slice;
use std::sync::OnceLock;

use super::record;

/// `struct encoder` in encoder.h, which each encoder's own struct begins with.
#[repr(C)]
pub(super) struct Raw {
    pub(super) ops: *const Ops,
    pub(super) fps: c_int,
    pub(super) codec: c_int,
    pub(super) chroma444: c_int,
    pub(super) bit10: c_int,
}

/// `struct encoder_ops` in encoder.h.
#[repr(C)]
pub(super) struct Ops {
    pub(super) name: *const c_char,
    pub(super) headers: unsafe extern "C" fn(*mut Raw, *mut *mut u8, *mut c_int) -> c_int,
    pub(super) encode: unsafe extern "C" fn(*mut Raw, *const Request, *mut *mut u8, *mut c_int, *mut c_int) -> c_int,
    pub(super) set_rate: unsafe extern "C" fn(*mut Raw, c_int, c_int, c_int) -> c_int,
    pub(super) close: unsafe extern "C" fn(*mut Raw),
    pub(super) gpu_buffer: Option<unsafe extern "C" fn(*mut Raw, c_int, c_int, *mut GpuBuffer) -> c_int>,
    pub(super) take_gpu_picture: Option<unsafe extern "C" fn(*mut Raw) -> c_int>,
    pub(super) import_gpu_picture: Option<unsafe extern "C" fn(*mut Raw, *const GpuPicture) -> c_int>,
}

unsafe impl Sync for Ops {}

#[repr(C)]
pub struct GpuPicture {
    pub handle: *mut std::ffi::c_void,
    pub width: c_int,
    pub height: c_int,
    pub stacked: c_int,
}

unsafe extern "C" {
    fn software_open(setup: *const Setup) -> *mut Raw;
    #[cfg(not(target_os = "macos"))]
    fn nvenc_open(setup: *const Setup) -> *mut Raw;
    #[cfg(all(test, not(target_os = "macos")))]
    fn nvenc_stage_cuda_argb_for_test(raw: *mut Raw, argb: *const u8, stride: c_int) -> c_int;
    #[cfg(target_os = "linux")]
    fn vaapi_open(setup: *const Setup, codec: Codec) -> *mut Raw;
    #[cfg(target_os = "macos")]
    fn videotoolbox_open(setup: *const Setup) -> *mut Raw;
}

/// The quality targets, on H.264's scale of quantisers (lower is better): for a picture that moves, and for one
/// that stands still and is refined (see stream/mod.rs). A still picture is looked at closely and costs nothing
/// once it is sharp, so it is made sharper than moving ones, which would cost that much on every frame.
const MOVING_QUALITY: c_int = 20;
pub const STILL_QUALITY: u32 = 12;
pub const VAAPI: &str = "vaapi";

// Leave room for bursts on x264 and VA-API H.264 to avoid unnecessary resolution cuts.
const X264_VAAPI_QUALITY: c_int = 22;

/// For how many milliseconds of the bitrate cap one frame may take what it allows, at most. A frame that takes
/// more of the link's time than the client has patience for holds up those behind it, so the stream allows a
/// moving picture's frames less than this (see stream/mod.rs).
pub const LONGEST_BUFFER: u32 = 200;

// Give motion enough space for sharp text. Never exceed the still-picture budget.
// Apply the same limit when opening and retuning, including after a GPU fallback.
fn buffer_ms(gpu: bool, requested: u32) -> u32 {
    let headroom = if gpu { requested / 2 } else { requested };
    (requested + headroom).min(LONGEST_BUFFER)
}

/// What an encoder is opened with, as `struct encoder_setup` in encoder.h.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Setup {
    pub width: c_int,
    pub height: c_int,
    pub fps: c_int,
    pub kbps: c_int,
    pub quality: c_int,
    /// For x264: 0 is the least work for a frame, `EFFORTS - 1` the most.
    pub effort: c_int,
    /// The client decodes HEVC, which the GPU's encoder then uses where it has it.
    pub hevc: c_int,
    /// For how many milliseconds of the bitrate cap one frame may take what it allows.
    pub buffer: c_int,
    /// Request native 4:4:4 encoding (e.g. HEVC RExt) when supported by the GPU encoder.
    pub chroma444: c_int,
    /// Request 10-bit HEVC encoding when supported by the GPU encoder and client.
    pub bit10: c_int,
    /// Request AV1 encoding when supported by the GPU encoder and client.
    pub av1: c_int,
}

impl Setup {
    pub fn new(width: usize, height: usize, fps: u32, kbps: u32, effort: u32) -> Self {
        Self {
            width: width as c_int,
            height: height as c_int,
            fps: fps as c_int,
            kbps: kbps as c_int,
            quality: MOVING_QUALITY,
            effort: effort as c_int,
            hevc: 0,
            buffer: LONGEST_BUFFER as c_int,
            chroma444: 0,
            bit10: 0,
            av1: 0,
        }
    }
}

/// What an encoder says of a frame, as encoder.h has it.
const FRAME_COARSE: c_int = 1;
const FRAME_HELD_BACK: c_int = 2;
const FRAME_POOR: c_int = 4;
const FRAME_RECOVERED: c_int = 8;

/// What the next frame is to be, by the number encoder.h gives it.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(i32)]
pub enum Want {
    /// Whatever the encoder makes next.
    Next = 0,
    /// One that needs no frame before it.
    Keyframe = 1,
    /// One that a client can decode which has the frame confirmed (see `Encoder::encode`) but perhaps none
    /// after it: one that refers to no later frame where the encoder can make it (`Encoded::recovered`), a
    /// keyframe otherwise.
    Recover = 2,
}

/// A frame to encode, as `struct encode_request` in encoder.h.
#[repr(C)]
pub(super) struct Request {
    pub(super) id: i64,
    pub(super) kind: c_int,
    pub(super) confirmed: i64,
    pub(super) planes: [*mut u8; 3],
}

/// What the stream is encoded as, as nal.h numbers it.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(i32)]
pub enum Codec {
    H264 = 0,
    Hevc = 1,
    Av1 = 2,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

/// The most parameter sets a codec has, as encoder.h says: HEVC's VPS, SPS and PPS.
const MOST_PARAMETER_SETS: usize = 3;

/// A buffer on the GPU the screen can be copied into, as `struct gpu_buffer` in encoder.h: a DMA-BUF, whose file
/// its receiver owns.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuBuffer {
    pub fd: c_int,
    pub format: u32,
    pub offset: u32,
    pub pitch: u32,
    pub modifier: u64,
}

pub struct Encoded<'a> {
    /// The access unit, as length-prefixed NAL units.
    pub unit: &'a [u8],
    pub keyframe: bool,
    /// The bitrate cap limited quality or the quantiser exceeded the readability threshold.
    pub coarse: bool,
    /// VA-API held the frame back so far that its size says nothing about picture quality.
    pub held_back: bool,
    /// The frame's quantiser is so coarse that a smaller picture would show more (all three say so).
    pub poor: bool,
    /// Asked to recover, the encoder made a frame that refers to none after the one confirmed.
    pub recovered: bool,
}

impl<'a> Encoded<'a> {
    fn new(unit: &'a [u8], keyframe: bool, flags: c_int) -> Self {
        Self {
            unit,
            keyframe,
            // NVENC reports only POOR. Both bitrate demand and colour selection need that signal.
            coarse: flags & (FRAME_COARSE | FRAME_POOR) != 0,
            held_back: flags & FRAME_HELD_BACK != 0,
            poor: flags & FRAME_POOR != 0,
            recovered: flags & FRAME_RECOVERED != 0,
        }
    }
}

/// How many levels of effort the software encoder has, as in encoder.h: 0 is the least work for a frame.
pub const EFFORTS: u32 = 4;

/// The command-line argument that makes this program report, by its exit status, whether the GPU can encode.
pub const PROBE: &str = "probe-gpu";

/// Whether this machine's GPU can encode. A child process finds out, once: trying loads the GPU's libraries,
/// and on a machine whose GPU has no encoder they would stay in the service's memory for nothing.
fn gpu_can_encode() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        std::env::current_exe()
            .and_then(|program| Command::new(program).arg(PROBE).status())
            .is_ok_and(|status| status.success())
    })
}

/// What the `PROBE` command answers: whether a small ordinary picture can be encoded on the GPU.
pub fn probe() -> bool {
    Encoder::open_on(true, Setup::new(256, 256, 30, 1000, 0)).is_some()
}

/// The GPU's encoder: VideoToolbox on macOS, VA-API/NVENC on Linux, NVENC on Windows. Null where none can be used.
fn gpu_open(setup: &mut Setup) -> *mut Raw {
    #[cfg(target_os = "macos")]
    {
        // It has neither, and what it opened instead would only be closed again.
        if setup.av1 != 0 || setup.chroma444 != 0 { ptr::null_mut() } else { unsafe { videotoolbox_open(setup) } }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut raw: *mut Raw = ptr::null_mut();
        // When AV1 is explicitly requested, prefer NVENC (Ada+) before falling back to VA-API HEVC.
        if setup.av1 != 0 {
            raw = unsafe { nvenc_open(setup) };
        }
        #[cfg(target_os = "linux")]
        if raw.is_null() && setup.hevc != 0 {
            raw = unsafe { vaapi_open(setup, Codec::Hevc) };
        }
        if raw.is_null() && setup.av1 == 0 {
            raw = unsafe { nvenc_open(setup) };
        }
        #[cfg(target_os = "windows")]
        if raw.is_null() {
            raw = super::mft::open(setup);
        }
        #[cfg(target_os = "linux")]
        if raw.is_null() {
            setup.quality = X264_VAAPI_QUALITY;
            raw = unsafe { vaapi_open(setup, Codec::H264) };
        }
        raw
    }
}

pub struct Encoder {
    raw: *mut Raw,
    // Lazily allocated for CPU capture. A GPU picture needs no staging buffers.
    picture: Option<[Vec<u8>; 3]>,
    uploaded: bool,
    ops: &'static Ops,
    pub width: usize,
    pub height: usize,
    /// Whether the GPU does the encoding, and which encoder it is: "x264", "nvenc" or "vaapi".
    pub gpu: bool,
    pub name: &'static str,
    pub codec: Codec,
    pub chroma444: bool,
    pub bit10: bool,
    pub moving_quality: u32,
}

impl Encoder {
    /// Opens the GPU's encoder where there is one that takes this picture, and x264 otherwise.
    pub fn open(setup: Setup) -> Option<Self> {
        Self::open_on_gpu(setup).or_else(|| Self::open_on(false, setup))
    }

    /// Opens the GPU's encoder, for what x264 is not asked for: AV1 and native 4:4:4.
    pub fn open_on_gpu(setup: Setup) -> Option<Self> {
        gpu_can_encode().then(|| Self::open_on(true, setup)).flatten()
    }

    fn open_on(gpu: bool, mut setup: Setup) -> Option<Self> {
        setup.buffer = buffer_ms(gpu, setup.buffer as u32) as c_int;
        let raw = if gpu {
            gpu_open(&mut setup)
        } else {
            setup.quality = X264_VAAPI_QUALITY;
            unsafe { software_open(&setup) }
        };
        // Built only on success: dropping an `Encoder` closes the pointer it holds.
        if raw.is_null() {
            return None;
        }
        // The encoder is open, and its table and name are static constants of the C side's.
        let (ops, codec, chroma444, bit10) = unsafe {
            (*raw).fps = setup.fps;
            (&*(*raw).ops, (*raw).codec, (*raw).chroma444 != 0, (*raw).bit10 != 0)
        };
        let name = unsafe { CStr::from_ptr(ops.name) }.to_str().unwrap_or("?");
        let codec = match codec {
            c if c == Codec::Hevc as c_int => Codec::Hevc,
            c if c == Codec::Av1 as c_int => Codec::Av1,
            _ => Codec::H264,
        };
        let (width, height) = (setup.width as usize, setup.height as usize);
        let moving_quality = setup.quality as u32;
        Some(Self {
            raw,
            picture: Some(Default::default()),
            uploaded: false,
            ops,
            width,
            height,
            gpu,
            name,
            codec,
            chroma444,
            bit10,
            moving_quality,
        })
    }

    /// Tightly packed Y, U and V, kept for refinements until the next capture.
    pub fn planes(&mut self) -> [&mut [u8]; 3] {
        self.uploaded = false;
        let luma = self.width * self.height;
        let chroma = if self.chroma444 { luma } else { luma / 4 };
        let picture = self.picture.get_or_insert_default();
        for (plane, size) in picture.iter_mut().zip([luma, chroma, chroma]) {
            plane.resize(size, 0);
        }
        picture.each_mut().map(Vec::as_mut_slice)
    }

    /// The decoder configuration record describing this stream (see record.rs).
    pub fn configuration(&mut self) -> Vec<u8> {
        let (mut sets, mut sizes) = ([ptr::null_mut(); MOST_PARAMETER_SETS], [0; MOST_PARAMETER_SETS]);
        let count = unsafe { (self.ops.headers)(self.raw, sets.as_mut_ptr(), sizes.as_mut_ptr()) };
        let expected: usize = match self.codec {
            Codec::Av1 => 1,
            Codec::Hevc => 3,
            Codec::H264 => 2,
        };
        assert!(
            count == expected as c_int && sets[..expected].iter().all(|set| !set.is_null()),
            "the encoder returned no parameter sets"
        );
        // The encoder keeps them while it is open.
        let set = |at: usize| unsafe { slice::from_raw_parts(sets[at], sizes[at] as usize) };
        match self.codec {
            Codec::H264 => record::avc(set(0), set(1)),
            Codec::Hevc => record::hevc(set(0), set(1), set(2), self.chroma444, self.bit10),
            Codec::Av1 => record::av1(set(0)),
        }
    }

    /// Tells the running encoder the bitrate cap and how many frames a second it will get from now on (a frame
    /// gets that much more of the cap the fewer there are), the quality to aim for, and for how many
    /// milliseconds of the cap one frame may take what it allows. False if the encoder refused and nothing
    /// changed.
    pub fn set_rate(&mut self, kbps: u32, fps: u32, quality: u32, buffer: u32) -> bool {
        // The encoders are told a frame rate only when opened, so fewer frames a second are told as a higher
        // bitrate at that rate. The most one frame may take is BUFFER_KBITS in encoder.h.
        let opened_fps = unsafe { (*self.raw).fps } as i64;
        let scaled_kbps = (kbps as i64 * opened_fps / fps as i64) as c_int;
        let buffer = buffer_ms(self.gpu, buffer);
        let buffer_kbits = (kbps as i64 * buffer as i64 / super::MILLIS_PER_SECOND as i64) as c_int;
        unsafe { (self.ops.set_rate)(self.raw, scaled_kbps, buffer_kbits, quality as c_int) == 0 }
    }

    /// The buffer on the GPU a screen of `width` x `height` can be copied into, where this encoder takes its
    /// pictures that way (VA-API does).
    #[cfg(target_os = "linux")]
    pub fn has_gpu_buffer(&self) -> bool {
        self.ops.gpu_buffer.is_some()
    }

    #[cfg(target_os = "linux")]
    pub fn gpu_buffer(&mut self, width: usize, height: usize) -> Option<GpuBuffer> {
        let mut buffer = GpuBuffer::default();
        let make = self.ops.gpu_buffer?;
        let made = unsafe { make(self.raw, width as c_int, height as c_int, &mut buffer) } == 0;
        made.then_some(buffer)
    }

    /// Takes the picture in that buffer as the next to encode, instead of the planes.
    #[cfg(target_os = "linux")]
    pub fn take_gpu_picture(&mut self) -> bool {
        let taken = self.ops.take_gpu_picture.is_some_and(|take| unsafe { take(self.raw) } == 0);
        if taken {
            self.picture = None;
            self.uploaded = false;
        }
        taken
    }

    pub fn can_import_gpu(&self) -> bool {
        self.ops.import_gpu_picture.is_some()
    }

    pub fn import_gpu_picture(
        &mut self,
        handle: *mut std::ffi::c_void,
        width: usize,
        height: usize,
        stacked: bool,
    ) -> bool {
        let pic = GpuPicture { handle, width: width as c_int, height: height as c_int, stacked: c_int::from(stacked) };
        let taken = self.ops.import_gpu_picture.is_some_and(|f| unsafe { f(self.raw, &pic) } == 0);
        if taken {
            self.picture = None;
            self.uploaded = false;
        }
        taken
    }

    /// Encodes the picture in `planes` as frame `id`, which counts up from frame to frame, and as `want` says.
    /// `confirmed` is the latest frame the client is known to have, which tells the encoder what to keep.
    pub fn encode(&mut self, id: u64, want: Want, confirmed: Option<u64>) -> Option<Encoded<'_>> {
        let confirmed = confirmed.map_or(-1, |frame| frame as i64);
        let planes = match &mut self.picture {
            None => [ptr::null_mut(); 3],
            Some(picture) if picture[0].is_empty() => return None,
            Some(_) if self.gpu && self.uploaded => [ptr::null_mut(); 3],
            Some(picture) => picture.each_mut().map(Vec::as_mut_ptr),
        };
        let request = Request { id: id as i64, kind: want as c_int, confirmed, planes };
        let (mut data, mut keyframe, mut flags) = (ptr::null_mut(), 0, 0);
        let size = unsafe { (self.ops.encode)(self.raw, &request, &mut data, &mut keyframe, &mut flags) };
        if size > 0 && self.gpu {
            self.uploaded = true;
        }
        // The access unit stays valid until the next call into the encoder, which needs `&mut self`.
        (size > 0).then(|| Encoded::new(unsafe { slice::from_raw_parts(data, size as usize) }, keyframe != 0, flags))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { (self.ops.close)(self.raw) }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::{REFINE_FPS, Still};
    use super::*;

    #[test]
    fn software_gets_more_room_for_motion_but_never_more_than_a_still() {
        let moving = LONGEST_BUFFER / 2;
        assert_eq!(buffer_ms(true, moving), moving + moving / 2);
        assert_eq!(buffer_ms(true, LONGEST_BUFFER), LONGEST_BUFFER);
        assert_eq!(buffer_ms(false, moving), LONGEST_BUFFER);
        assert_eq!(buffer_ms(false, LONGEST_BUFFER), LONGEST_BUFFER);
    }

    /// Held by a test while it uses the GPU's encoder, which only one can have at a time.
    static GPU: Mutex<()> = Mutex::new(());

    const NVENC: &str = "nvenc";
    fn setup() -> Setup {
        Setup::new(640, 480, 60, 2000, 0)
    }

    /// The encoders to test: x264 at each effort, and the GPU's if this machine has one.
    fn encoders(width: usize, height: usize, kbps: u32) -> Vec<Encoder> {
        let software = (0..EFFORTS)
            .map(|effort| Encoder::open_on(false, Setup::new(width, height, 60, kbps, effort)).expect("x264 opens"));
        let hardware = Encoder::open_on(true, Setup::new(width, height, 60, kbps, 0));
        println!(
            "{}",
            if hardware.is_some() { "testing x264 and the GPU" } else { "testing x264 only (no GPU encoder here)" }
        );
        software.chain(hardware).collect()
    }

    /// Fills the encoder's planes with a picture full of fine detail.
    fn draw_detail(encoder: &mut Encoder) {
        let width = encoder.width;
        for (index, plane) in encoder.planes().into_iter().enumerate() {
            let stride = if index == 0 { width } else { width / 2 };
            for (i, byte) in plane.iter_mut().enumerate() {
                let (x, y) = (i % stride, i / stride);
                *byte = ((x * 7) ^ (y * 13) ^ (index * 90)) as u8;
            }
        }
    }

    /// Every frame must come out of the encoder at once: capture only delivers a frame when the screen changes,
    /// so one held back would not be shown until the next change.
    #[test]
    fn each_frame_is_encoded_immediately() {
        let _alone = GPU.lock();
        // The GPU's encoder has a minimum picture size well above x264's.
        for (index, mut encoder) in encoders(256, 256, 1000).into_iter().enumerate() {
            assert!(encoder.encode(0, Want::Next, None).is_none(), "no picture yet");
            let configuration = encoder.configuration();
            assert_eq!(configuration[0], 1, "an avcC record");
            // CABAC requires Main even at x264's lowest effort. All other encoders use High.
            let profile = if index == 0 { 77 } else { 100 };
            assert_eq!(configuration[1], profile, "the stream's profile");
            for (frame, expect_keyframe) in [(0, true), (1, false)] {
                for plane in encoder.planes() {
                    plane.fill(100 + frame * 50);
                }
                let encoded = encoder.encode(frame as u64, Want::Next, None).expect("a frame in gives a frame out");
                let length = u32::from_be_bytes(encoded.unit[..4].try_into().unwrap()) as usize;
                assert!(length > 0 && 4 + length <= encoded.unit.len(), "NAL units carry their length in front");
                assert_eq!(encoded.keyframe, expect_keyframe);
            }
            assert!(encoder.set_rate(500, 60, encoder.moving_quality, 50), "the bitrate cap can change mid-stream");
            assert!(
                encoder.encode(2, Want::Next, None).is_some_and(|encoded| !encoded.keyframe),
                "and the stream simply continues"
            );
        }
    }

    /// NVIDIA's encoder encodes for one session at a time (nvenc.c says why): a second one is refused while the
    /// first is open and granted once it is closed.
    #[test]
    fn nvenc_encodes_for_one_session_at_a_time() {
        let _alone = GPU.lock();
        let open = || Encoder::open_on(true, setup()).filter(|encoder| encoder.name == NVENC);
        let Some(first) = open() else { return }; // this machine's GPU has no such encoder
        assert!(open().is_none(), "a second encoder while the first is open");
        drop(first);
        assert!(open().is_some(), "an encoder once the first is closed");
    }

    /// For a client that decodes HEVC, a GPU that encodes it does: an IDR, then frames that refer to the one before,
    /// and a record that lists the three parameter sets.
    #[test]
    fn the_gpu_encodes_hevc_for_a_client_that_decodes_it() {
        let _alone = GPU.lock();
        let setup = Setup { hevc: 1, ..setup() };
        let Some(mut encoder) = Encoder::open_on(true, setup) else { return };
        if encoder.codec != Codec::Hevc {
            return; // this machine's GPU does not encode HEVC
        }
        let record = encoder.configuration();
        assert_eq!((record[0], record[22]), (1, 3), "an hvcC record with three arrays");
        draw_detail(&mut encoder);
        // HEVC's NAL unit type is in the first byte after the length: IDR_W_RADL is 19, IDR_N_LP 20, TRAIL_R 1.
        for frame in 0..3 {
            let encoded = encoder.encode(frame, Want::Next, None).expect("a frame in gives a frame out");
            let kind = (encoded.unit[4] >> 1) & 0x3F;
            assert!(if frame == 0 { kind == 19 || kind == 20 } else { kind == 1 }, "frame {frame}: {kind}");
            assert_eq!(encoded.keyframe, frame == 0);
        }
    }

    /// Where VA-API encodes HEVC, a client that lost frames is given one that goes on from the latest it has,
    /// as small as any other, as long as the encoder kept that one; a keyframe otherwise.
    #[test]
    fn hevc_recovers_from_a_frame_the_client_has() {
        let _alone = GPU.lock();
        let setup = Setup { hevc: 1, ..setup() };
        let vaapi = |encoder: &Encoder| encoder.codec == Codec::Hevc && encoder.name == VAAPI;
        let Some(encoder) = Encoder::open_on(true, setup).filter(vaapi) else {
            return; // this machine's GPU does not encode HEVC through VA-API
        };
        recovers(encoder);
    }

    /// Each encoder must provide a usable restart after loss.
    #[test]
    fn the_last_frames_are_kept_to_recover_from() {
        let _alone = GPU.lock();
        let setup = setup();
        let x264 = Encoder::open_on(false, setup).expect("x264 opens");
        recovers(x264);
        for hevc in [0, 1] {
            let nvenc = |encoder: &Encoder| encoder.name == NVENC && (encoder.codec == Codec::Hevc) == (hevc == 1);
            if let Some(encoder) = Encoder::open_on(true, Setup { hevc, ..setup }).filter(nvenc) {
                recovers(encoder);
            }
        }
    }

    fn recovers(mut encoder: Encoder) {
        let name = format!("{} {}", encoder.name, encoder.codec.name());
        let vaapi = encoder.name == VAAPI;
        let restart = encoder.name == NVENC && encoder.codec == Codec::H264;
        draw_detail(&mut encoder);
        let mut encode = |id, want, confirmed| {
            encoder.planes()[0][id as usize * 100] ^= 0xFF; // a little changes from frame to frame
            let encoded = encoder.encode(id, want, confirmed).expect("a frame in gives a frame out");
            (encoded.unit.len(), encoded.keyframe, encoded.recovered, (encoded.unit[4] >> 1) & 0x3F)
        };
        let (first, ..) = encode(0, Want::Next, None);
        for id in 1..5 {
            encode(id, Want::Next, None);
        }
        let (size, keyframe, recovered, nal_type) = encode(5, Want::Recover, Some(2));
        if restart {
            assert_eq!((keyframe, recovered), (true, false), "{name}: restart without a frame number gap");
            assert!(!encode(6, Want::Next, Some(5)).1);
            return;
        }
        assert_eq!((keyframe, recovered), (false, true), "{name}: a frame that refers to frame 2");
        assert!(size * 4 < first, "{name}: and is far smaller than a keyframe: {size} against {first}");
        println!("{name}: a frame that goes on from frame 2 takes {size} bytes, a keyframe {first}");
        if vaapi {
            assert_eq!(nal_type, 1, "HEVC TRAIL_R");
            assert!(!encode(6, Want::Next, Some(2)).1, "the stream goes on from it");
            // Nothing before frame 2 was kept, as the client had that one.
            let (_, keyframe, recovered, nal_type) = encode(7, Want::Recover, Some(1));
            assert_eq!((keyframe, recovered, nal_type), (true, false, 19), "an IDR");
            return;
        }
        for id in 6..40 {
            encode(id, Want::Next, Some(id - 1));
        }
        let (_, keyframe, recovered, _) = encode(40, Want::Recover, Some(10));
        assert_eq!((keyframe, recovered), (true, false), "{name}: frame 10 is no longer kept");
        let (_, keyframe, recovered, _) = encode(41, Want::Recover, Some(41));
        assert_eq!((keyframe, recovered), (true, false), "{name}: cannot confirm an unsent frame");
    }

    #[test]
    fn nvenc_encodes_native_hevc_444_when_supported() {
        let _alone = GPU.lock();
        let setup = Setup { hevc: 1, chroma444: 1, ..setup() };
        let Some(mut encoder) = Encoder::open_on(true, setup).filter(|e| e.name == NVENC && e.chroma444) else {
            return; // GPU has no native NVENC HEVC 4:4:4
        };
        assert_eq!(encoder.codec, Codec::Hevc);
        let record = encoder.configuration();
        assert_eq!(record[16] & 0x03, 3, "hvcC reports native 4:4:4");
        let (w, h) = (encoder.width, encoder.height);
        for (idx, plane) in encoder.planes().into_iter().enumerate() {
            assert_eq!(plane.len(), w * h, "full-res plane {idx}");
            plane.fill(80 + (idx as u8) * 30);
        }
        for frame in 0..3 {
            let encoded = encoder.encode(frame, Want::Next, None).expect("4:4:4 frame out");
            assert_eq!(encoded.keyframe, frame == 0);
        }
    }

    #[test]
    fn nvenc_encodes_10bit_hevc_when_supported() {
        let _alone = GPU.lock();
        let setup = Setup { hevc: 1, bit10: 1, ..setup() };
        let Some(mut encoder) = Encoder::open_on(true, setup).filter(|e| e.name == NVENC && e.bit10) else {
            return; // GPU has no NVENC HEVC 10-bit
        };
        assert_eq!(encoder.codec, Codec::Hevc);
        let record = encoder.configuration();
        assert_eq!(&record[17..19], &[0xFA, 0xFA], "hvcC reports 10-bit luma and chroma");
        draw_detail(&mut encoder);
        for frame in 0..3 {
            let encoded = encoder.encode(frame, Want::Next, None).expect("10-bit HEVC frame out");
            assert_eq!(encoded.keyframe, frame == 0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vaapi_encodes_10bit_hevc_when_supported() {
        let _alone = GPU.lock();
        let setup = Setup { hevc: 1, bit10: 1, ..setup() };
        let Some(mut encoder) = Encoder::open_on(true, setup).filter(|e| e.name == VAAPI && e.bit10) else {
            return; // GPU has no VA-API HEVC Main10
        };
        assert_eq!(encoder.codec, Codec::Hevc);
        let record = encoder.configuration();
        assert_eq!(&record[17..19], &[0xFA, 0xFA], "hvcC reports 10-bit luma and chroma");
        draw_detail(&mut encoder);
        for frame in 0..3 {
            let encoded = encoder.encode(frame, Want::Next, None).expect("VA-API 10-bit HEVC frame out");
            assert_eq!(encoded.keyframe, frame == 0);
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn nvenc_encodes_av1_when_supported() {
        let _alone = GPU.lock();
        let setup = Setup { av1: 1, ..setup() };
        let Some(mut encoder) = Encoder::open_on(true, setup).filter(|e| e.name == NVENC && e.codec == Codec::Av1)
        else {
            return; // GPU has no NVENC AV1
        };
        let record = encoder.configuration();
        assert_eq!(record[0], 0x81, "av1C marker and version");
        draw_detail(&mut encoder);
        for frame in 0..3 {
            let encoded = encoder.encode(frame, Want::Next, None).expect("NVENC AV1 frame out");
            assert_eq!(encoded.keyframe, frame == 0);
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn nvenc_encodes_cuda_argb_zerocopy_when_supported() {
        let _alone = GPU.lock();
        let setup = Setup { hevc: 1, ..setup() };
        let Some(mut encoder) = Encoder::open_on(true, setup).filter(|e| e.name == NVENC) else {
            return; // GPU has no NVENC
        };
        let (w, h) = (encoder.width, encoder.height);
        let argb = vec![0xFF4080C0u32; w * h];
        let staged = unsafe { nvenc_stage_cuda_argb_for_test(encoder.raw, argb.as_ptr().cast(), (w * 4) as c_int) };
        assert_eq!(staged, 0, "CUDA ARGB surface registered and staged");
        encoder.picture = None;
        let encoded = encoder.encode(0, Want::Next, None).expect("CUDA ARGB zero-copy frame 0");
        assert!(encoded.keyframe);
        let next = encoder.encode(1, Want::Next, None).expect("CUDA ARGB zero-copy frame 1");
        assert!(!next.keyframe);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vt_encodes_10bit_hevc_when_supported() {
        let _alone = GPU.lock();
        let setup = Setup { hevc: 1, bit10: 1, ..setup() };
        let Some(mut encoder) = Encoder::open_on(true, setup).filter(|e| e.bit10) else {
            return; // Mac lacks hardware 10-bit HEVC
        };
        assert_eq!(encoder.codec, Codec::Hevc);
        let record = encoder.configuration();
        assert_eq!(&record[17..19], &[0xFA, 0xFA], "hvcC reports 10-bit luma and chroma");
        draw_detail(&mut encoder);
        for frame in 0..3 {
            let encoded = encoder.encode(frame, Want::Next, None).expect("VT 10-bit HEVC frame out");
            assert_eq!(encoded.keyframe, frame == 0);
        }
    }

    #[test]
    fn poor_frames_always_count_as_coarse() {
        let quality = |flags| {
            let frame = Encoded::new(&[], false, flags);
            (frame.coarse, frame.poor)
        };
        assert_eq!(quality(FRAME_POOR), (true, true), "NVENC");
        assert_eq!(quality(FRAME_COARSE), (true, false));
        assert_eq!(quality(FRAME_RECOVERED), (false, false));
    }

    /// A bitrate cap forces a detailed picture out coarse at first. Encoding it again at the pace of refinement
    /// must improve it and then come to rest, or a still screen would either stay blurry or be re-sent forever.
    #[test]
    fn x264_says_when_the_cap_costs_quality() {
        for effort in 0..EFFORTS {
            // Whether the last of this many encodings of one detailed picture came out coarse, and poor.
            let after = |frames, kbps| {
                let mut encoder = Encoder::open_on(false, Setup::new(640, 480, 60, kbps, effort)).expect("x264 opens");
                draw_detail(&mut encoder);
                let frame = |id| encoder.encode(id, Want::Next, None).map(|encoded| (encoded.coarse, encoded.poor));
                (0..frames).map(frame).last().unwrap().expect("a frame in gives a frame out")
            };
            assert_eq!(after(1, 200), (true, true), "under a low cap the picture begins poor (effort {effort})");
            assert!(after(3, 200).0, "and stays coarse (effort {effort})");
            // A first frame is held to a part of what the cap allows at once, so it may be coarse even here.
            assert_eq!(after(3, 50000), (false, false), "under a high one it soon is neither (effort {effort})");
        }
    }

    #[test]
    fn a_still_picture_is_refined_and_then_settles() {
        let _alone = GPU.lock();
        let (width, height, kbps) = (640, 480, 2000);
        for mut encoder in encoders(width, height, kbps) {
            let gpu = encoder.gpu;
            draw_detail(&mut encoder);
            let first = encoder.encode(0, Want::Next, None).expect("a frame in gives a frame out").unit.len();
            assert!(encoder.set_rate(kbps, REFINE_FPS, STILL_QUALITY, LONGEST_BUFFER));
            let (mut sizes, mut still) = (Vec::new(), Still::default());
            still.finished(first, Still::share(kbps), false);
            for id in 1.. {
                let encoded = encoder.encode(id, Want::Next, None).expect("a frame in gives a frame out");
                let (size, held_back) = (encoded.unit.len(), encoded.held_back);
                sizes.push(size);
                if still.finished(size, Still::share(kbps), held_back) {
                    break;
                }
                assert!(sizes.len() < 200, "the picture never settled (gpu={gpu}): {sizes:?}");
            }
            println!("gpu={gpu}: first frame {first} bytes, then {sizes:?}");
            assert!(sizes.iter().sum::<usize>() > first, "refining adds more detail than the first frame could carry");
            // No frame may take more than the fifth of a second of the cap that the encoders' buffer allows.
            let most = kbps as usize * LONGEST_BUFFER as usize / 8;
            assert!(sizes.iter().all(|&size| size <= most + most / 10), "refinement frames keep to the bitrate cap");
        }
    }

    #[test]
    fn a_pause_does_not_change_what_a_moving_frame_may_take() {
        for gpu in [false, true] {
            let Some(mut encoder) = Encoder::open_on(gpu, Setup::new(640, 360, 60, 4000, 0)) else { continue };
            let (mut id, mut seed) = (0, 1u32);
            let mut moving = |encoder: &mut Encoder| {
                let mut bytes = 0;
                for _ in 0..40 {
                    for sample in encoder.planes().into_iter().flatten() {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        *sample = 96 + (seed >> 26) as u8;
                    }
                    bytes += encoder.encode(id, Want::Next, None).map_or(0, |frame| frame.unit.len());
                    id += 1;
                }
                bytes
            };
            let quality = encoder.moving_quality;
            assert!(encoder.set_rate(4000, 60, quality, 50));
            moving(&mut encoder);
            let before = moving(&mut encoder);
            for _ in 0..2 {
                assert!(encoder.set_rate(4000, REFINE_FPS, quality, 50));
                assert!(encoder.set_rate(4000, 60, quality, 50));
            }
            let after = moving(&mut encoder);
            assert!(after * 2 > before, "{}: {before} bytes before a pause, {after} after it", encoder.name);
        }
    }
}
