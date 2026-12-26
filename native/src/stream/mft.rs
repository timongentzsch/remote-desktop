//! Hardware H.264 / HEVC encoding on Windows via Media Foundation Transforms (MFT).
//! Covers Intel QuickSync, AMD AMF/VCN, Qualcomm Adreno, and NVIDIA when CUDA NVENC is unavailable.
//! Uses `MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)`
//! with `CODECAPI_AVLowLatencyMode`, CBR/low-latency rate control, and explicit IDR keyframe requests.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Once;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11Texture2D, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorEnumerator1,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQuality, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVLowLatencyMode, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
    IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_SUBTYPE, MF_VERSION,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_LITE, MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_LowDelayVBR,
};
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use super::encode::{Codec, GpuPicture, Ops, Raw, Request, Setup};

static NAME: &[u8] = b"mft\0";

/// The screen's colours, and those the client expects of every encoder: BT.709 in full range. Left to itself the
/// GPU makes others.
const SCREEN_COLOURS: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
const VIDEO_COLOURS: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709;

/// Turns a BGRA texture into an NV12 one of the encoder's size on the GPU, in the colours convert.rs makes.
struct D3dPipeline {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_tex: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    in_size: (u32, u32),
}

#[repr(C)]
struct MftRaw {
    base: Raw,
    transform: IMFTransform,
    width: usize,
    height: usize,
    fps: u32,
    codec: Codec,
    first_frame: bool,
    pts_100ns: i64,
    headers: Vec<Vec<u8>>,
    nv12: Vec<u8>,
    unit: Vec<u8>,
    out_buf: Option<IMFMediaBuffer>,
    out_sample: Option<IMFSample>,
    out_provides_samples: bool,
    out_size: u32,
    quality: i32,
    kbps: i32,
    buffer_kbits: i32,
    d3d: Option<(IMFDXGIDeviceManager, D3dPipeline)>,
    d3d_disabled: bool,
    pending_gpu_buf: Option<IMFMediaBuffer>,
}

static MFT_OPS: Ops = Ops {
    name: NAME.as_ptr().cast::<c_char>(),
    headers: mft_headers,
    encode: mft_encode,
    set_rate: mft_set_rate,
    close: mft_close,
    gpu_buffer: None,
    take_gpu_picture: None,
    import_gpu_picture: Some(mft_import_gpu_picture),
};

fn pack_u64(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn ensure_mf() {
    static INIT: Once = Once::new();
    INIT.call_once(|| unsafe {
        let _ = CoIncrementMTAUsage();
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    });
}

fn set_codec_api_u32(transform: &IMFTransform, api: &GUID, val: u32) {
    use windows::Win32::Media::MediaFoundation::ICodecAPI;
    if let Ok(codec_api) = transform.cast::<ICodecAPI>() {
        let v = VARIANT::from(val);
        let _ = unsafe { codec_api.SetValue(api, &v) };
    }
}

fn set_codec_api_bool(transform: &IMFTransform, api: &GUID, val: bool) {
    use windows::Win32::Media::MediaFoundation::ICodecAPI;
    if let Ok(codec_api) = transform.cast::<ICodecAPI>() {
        let v = VARIANT::from(val);
        let _ = unsafe { codec_api.SetValue(api, &v) };
    }
}

/// Reads an unsigned LEB128 integer from an AV1 OBU stream.
fn read_leb128(data: &[u8], mut pos: usize) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for shift in (0..56).step_by(7) {
        let byte = *data.get(pos)?;
        pos += 1;
        value |= usize::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Some((value, pos));
        }
    }
    None
}

/// Parses raw AV1 OBU bytes, extracting the first Sequence Header OBU for av1C and dropping Temporal Delimiters.
fn av1_obus_parse(src: &[u8], out: &mut Vec<u8>, headers: &mut Vec<Vec<u8>>) -> bool {
    out.clear();
    let capture = headers.is_empty();
    let mut saw_key = false;
    let mut pos = 0usize;
    while pos < src.len() {
        let hdr = src[pos];
        let obu_type = (hdr >> 3) & 0x0F;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        let mut cursor = pos + 1 + usize::from(has_ext);
        if cursor > src.len() {
            break;
        }
        let end = if has_size {
            let Some((len, next)) = read_leb128(src, cursor) else { break };
            cursor = next;
            cursor.saturating_add(len).min(src.len())
        } else {
            src.len()
        };
        let obu = &src[pos..end];
        if obu_type == 1 {
            saw_key = true;
            if capture && headers.is_empty() {
                headers.push(obu.to_vec());
            }
        } else if (obu_type == 3 || obu_type == 6) && cursor < end {
            // Frame header / Frame OBU: show_existing_frame == 0 and frame_type == KEY_FRAME (0).
            let b = src[cursor];
            if (b & 0x80) == 0 && ((b >> 5) & 0x03) == 0 {
                saw_key = true;
            }
        }
        if obu_type != 2 {
            out.extend_from_slice(obu);
        }
        if end <= pos {
            break;
        }
        pos = end;
    }
    saw_key
}

/// Parses Annex-B byte stream into length-prefixed NALs, skipping SPS/PPS/VPS/AUD for streaming.
fn annex_b_to_length_prefixed(src: &[u8], codec: Codec, out: &mut Vec<u8>, headers: &mut Vec<Vec<u8>>) {
    out.clear();
    let n = src.len();
    let find_start = |from: usize| -> Option<(usize, usize)> {
        let mut p = from;
        while p + 3 < n {
            if src[p] == 0 && src[p + 1] == 0 {
                if src[p + 2] == 1 {
                    return Some((p, p + 3));
                }
                if src[p + 2] == 0 && p + 4 < n && src[p + 3] == 1 {
                    return Some((p, p + 4));
                }
            }
            p += 1;
        }
        None
    };
    let capture_headers = headers.is_empty();
    let mut pos = find_start(0);
    while let Some((_, start)) = pos {
        let next = find_start(start);
        let end = next.map_or(n, |(s, _)| s);
        let nal = &src[start..end];
        if !nal.is_empty() {
            let is_param = match codec {
                Codec::H264 => {
                    let t = nal[0] & 0x1F;
                    t == 7 || t == 8
                }
                Codec::Hevc => {
                    let t = (nal[0] >> 1) & 0x3F;
                    t == 32 || t == 33 || t == 34
                }
                Codec::Av1 => false,
            };
            let is_aud = match codec {
                Codec::H264 => (nal[0] & 0x1F) == 9,
                Codec::Hevc => ((nal[0] >> 1) & 0x3F) == 35,
                Codec::Av1 => false,
            };
            if is_param {
                if capture_headers {
                    headers.push(nal.to_vec());
                }
            } else if !is_aud {
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
            }
        }
        pos = next;
    }
}

fn activate_encoder(subtype: GUID) -> Option<IMFTransform> {
    let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    unsafe { MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&out_info), &mut activates, &mut count) }.ok()?;
    let mut found = None;
    if !activates.is_null() && count > 0 {
        for i in 0..count as usize {
            if let Some(act) = unsafe { (*activates.add(i)).take() }
                && found.is_none()
            {
                found = unsafe { act.ActivateObject::<IMFTransform>() }.ok();
            }
        }
        unsafe { CoTaskMemFree(Some(activates.cast::<c_void>())) };
    }
    found
}

fn configure_types(transform: &IMFTransform, setup: &Setup, subtype: GUID) -> Option<()> {
    let out_type: IMFMediaType = unsafe { MFCreateMediaType() }.ok()?;
    unsafe {
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok()?;
        out_type.SetUINT32(&MF_MT_AVG_BITRATE, (setup.kbps.max(200) as u32) * 1000).ok()?;
        out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ok()?;
        out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(setup.width as u32, setup.height as u32)).ok()?;
        out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(setup.fps.max(1) as u32, 1)).ok()?;
        transform.SetOutputType(0, &out_type, 0).ok()?;
    }

    let in_type: IMFMediaType = unsafe { MFCreateMediaType() }.ok()?;
    unsafe {
        in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
        in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok()?;
        in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ok()?;
        in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(setup.width as u32, setup.height as u32)).ok()?;
        in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(setup.fps.max(1) as u32, 1)).ok()?;
        transform.SetInputType(0, &in_type, 0).ok()?;
    }
    Some(())
}

fn fill_nv12(dst: &mut [u8], width: usize, height: usize, planes: &[*mut u8; 3]) {
    let luma = width * height;
    unsafe {
        ptr::copy_nonoverlapping(planes[0], dst.as_mut_ptr(), luma);
        let u = planes[1];
        let v = planes[2];
        let uv = &mut dst[luma..luma + luma / 2];
        for i in 0..luma / 4 {
            uv[i * 2] = *u.add(i);
            uv[i * 2 + 1] = *v.add(i);
        }
    }
}

fn ensure_d3d(state: &mut MftRaw, src_tex: &ID3D11Texture2D, in_w: u32, in_h: u32) -> Option<()> {
    if state.d3d_disabled {
        return None;
    }
    if let Some((_, pipe)) = &state.d3d
        && pipe.in_size == (in_w, in_h)
    {
        return Some(());
    }
    let device: ID3D11Device = unsafe { src_tex.GetDevice() }.ok()?;
    let Some(pipe) = D3dPipeline::new(&device, (in_w, in_h), (state.width as u32, state.height as u32), state.fps)
    else {
        state.d3d_disabled = true;
        return None;
    };

    let mut reset_token = 0u32;
    let mut manager: Option<IMFDXGIDeviceManager> = None;
    unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }.ok()?;
    let manager = manager?;
    unsafe { manager.ResetDevice(&device, reset_token) }.ok()?;
    let mgr_raw = manager.as_raw() as usize;
    if unsafe { state.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_raw) }.is_err() {
        state.d3d_disabled = true;
        return None;
    }
    state.d3d = Some((manager, pipe));
    Some(())
}

impl D3dPipeline {
    /// None if the GPU cannot make these colours: the CPU then converts.
    fn new(device: &ID3D11Device, in_size: (u32, u32), (out_w, out_h): (u32, u32), fps: u32) -> Option<Self> {
        let context = unsafe { device.GetImmediateContext() }.ok()?;
        let video_device: ID3D11VideoDevice = device.cast().ok()?;
        let video_context: ID3D11VideoContext1 = context.cast().ok()?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: fps.max(1), Denominator: 1 },
            InputWidth: in_size.0,
            InputHeight: in_size.1,
            OutputFrameRate: DXGI_RATIONAL { Numerator: fps.max(1), Denominator: 1 },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content) }.ok()?;
        let able = unsafe {
            enumerator.cast::<ID3D11VideoProcessorEnumerator1>().ok()?.CheckVideoProcessorFormatConversion(
                DXGI_FORMAT_B8G8R8A8_UNORM,
                SCREEN_COLOURS,
                DXGI_FORMAT_NV12,
                VIDEO_COLOURS,
            )
        };
        if !able.ok()?.as_bool() {
            return None;
        }
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.ok()?;
        unsafe {
            video_context.VideoProcessorSetStreamColorSpace1(&processor, 0, SCREEN_COLOURS);
            video_context.VideoProcessorSetOutputColorSpace1(&processor, VIDEO_COLOURS);
        }

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut nv12_tex: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut nv12_tex)) }.ok()?;
        let nv12_tex = nv12_tex?;
        let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe { video_device.CreateVideoProcessorOutputView(&nv12_tex, &enumerator, &ov_desc, Some(&mut out_view)) }
            .ok()?;
        let out_view = out_view?;
        Some(Self { video_device, video_context, enumerator, processor, nv12_tex, out_view, in_size })
    }

    /// Fills `nv12_tex` with the picture in `src_tex`.
    fn convert(&self, src_tex: &ID3D11Texture2D) -> windows::core::Result<()> {
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut in_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(src_tex, &self.enumerator, &iv_desc, Some(&mut in_view))
        }?;
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(in_view),
            ..Default::default()
        }];
        let blt = unsafe { self.video_context.VideoProcessorBlt(&self.processor, &self.out_view, 0, &streams) };
        let _ = unsafe { std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface) };
        blt
    }
}

/// Imports a D3D11 BGRA capture texture on the GPU, converts/scales it to NV12 via `ID3D11VideoProcessor`,
/// and stages the resulting GPU `IMFMediaBuffer` for zero-copy MFT encode.
unsafe extern "C" fn mft_import_gpu_picture(raw: *mut Raw, pic: *const GpuPicture) -> c_int {
    let state = unsafe { &mut *raw.cast::<MftRaw>() };
    if pic.is_null() {
        return -1;
    }
    let pic = unsafe { &*pic };
    if pic.handle.is_null() || pic.stacked != 0 || pic.width <= 0 || pic.height <= 0 || state.d3d_disabled {
        return -1;
    }
    // Borrow the caller's COM pointer without taking ownership.
    let Some(src_tex) = (unsafe { ID3D11Texture2D::from_raw_borrowed(&pic.handle) }) else {
        return -1;
    };
    if ensure_d3d(state, src_tex, pic.width as u32, pic.height as u32).is_none() {
        return -1;
    }
    let (_, pipe) = state.d3d.as_ref().unwrap();
    if pipe.convert(src_tex).is_err() {
        return -1;
    }
    let Ok(buf) = (unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &pipe.nv12_tex, 0, false) }) else {
        return -1;
    };
    state.pending_gpu_buf = Some(buf);
    0
}

fn encode_one(state: &mut MftRaw, idr: bool) -> Result<(usize, bool), ()> {
    if idr {
        set_codec_api_u32(&state.transform, &CODECAPI_AVEncVideoForceKeyFrame, 1);
    }
    let in_buf: IMFMediaBuffer = if let Some(gpu_buf) = state.pending_gpu_buf.take() {
        gpu_buf
    } else {
        let size = state.nv12.len() as u32;
        let buf: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(size) }.map_err(|_| ())?;
        unsafe {
            let mut p = ptr::null_mut();
            buf.Lock(&mut p, None, None).map_err(|_| ())?;
            ptr::copy_nonoverlapping(state.nv12.as_ptr(), p, size as usize);
            buf.Unlock().map_err(|_| ())?;
            buf.SetCurrentLength(size).map_err(|_| ())?;
        }
        buf
    };
    let sample: IMFSample = unsafe { MFCreateSample() }.map_err(|_| ())?;
    let dur = 10_000_000i64 / i64::from(state.fps.max(1));
    unsafe {
        sample.AddBuffer(&in_buf).map_err(|_| ())?;
        sample.SetSampleTime(state.pts_100ns).map_err(|_| ())?;
        sample.SetSampleDuration(dur).map_err(|_| ())?;
        state.pts_100ns += dur;
        state.transform.ProcessInput(0, &sample, 0).map_err(|_| ())?;
    }

    let mut out_data = MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: std::mem::ManuallyDrop::new(state.out_sample.clone()),
        dwStatus: 0,
        pEvents: std::mem::ManuallyDrop::new(None),
    };
    let mut status = 0u32;
    let hr = unsafe { state.transform.ProcessOutput(0, std::slice::from_mut(&mut out_data), &mut status) };
    if hr.is_err() {
        if hr == Err(MF_E_TRANSFORM_NEED_MORE_INPUT.into()) {
            return Ok((0, false));
        }
        return Err(());
    }
    let got_sample = unsafe { std::mem::ManuallyDrop::take(&mut out_data.pSample) };
    let _ = unsafe { std::mem::ManuallyDrop::take(&mut out_data.pEvents) };
    let Some(out_s) = got_sample else { return Ok((0, false)) };
    let out_b = unsafe { out_s.ConvertToContiguousBuffer() }.map_err(|_| ())?;
    let mut ptr_out = ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe { out_b.Lock(&mut ptr_out, None, Some(&mut cur_len)) }.map_err(|_| ())?;
    let slice = unsafe { std::slice::from_raw_parts(ptr_out, cur_len as usize) };
    let mut is_key = idr;
    if state.codec == Codec::Av1 {
        is_key |= av1_obus_parse(slice, &mut state.unit, &mut state.headers);
        let _ = unsafe { out_b.Unlock() };
    } else {
        annex_b_to_length_prefixed(slice, state.codec, &mut state.unit, &mut state.headers);
        let _ = unsafe { out_b.Unlock() };
        if !is_key {
            let mut at = 0;
            while at + 4 < state.unit.len() {
                let n = u32::from_be_bytes(state.unit[at..at + 4].try_into().unwrap()) as usize;
                let nal = state.unit[at + 4];
                let k = match state.codec {
                    Codec::H264 => (nal & 0x1F) == 5,
                    Codec::Hevc => {
                        let t = (nal >> 1) & 0x3F;
                        t == 19 || t == 20
                    }
                    Codec::Av1 => false,
                };
                if k {
                    is_key = true;
                    break;
                }
                at += 4 + n;
            }
        }
    }
    if state.out_provides_samples {
        state.out_sample = None;
    }
    Ok((state.unit.len(), is_key))
}

/// Opens a hardware Media Foundation encoder, or returns null when unavailable.
pub fn open(setup: &Setup) -> *mut Raw {
    ensure_mf();
    let (codec, subtype, transform) = if setup.av1 != 0
        && let Some(t) = activate_encoder(MFVideoFormat_AV1)
    {
        (Codec::Av1, MFVideoFormat_AV1, t)
    } else {
        let codec = if setup.hevc != 0 { Codec::Hevc } else { Codec::H264 };
        let subtype = if codec == Codec::Hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
        let Some(t) = activate_encoder(subtype) else { return ptr::null_mut() };
        (codec, subtype, t)
    };

    set_codec_api_bool(&transform, &CODECAPI_AVLowLatencyMode, true);
    set_codec_api_u32(
        &transform,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
    );
    set_codec_api_u32(&transform, &CODECAPI_AVEncCommonMeanBitRate, (setup.kbps.max(200) as u32) * 1000);
    set_codec_api_u32(
        &transform,
        &CODECAPI_AVEncCommonQuality,
        (100 - setup.quality.clamp(0, 51) * 2).clamp(1, 100) as u32,
    );

    if configure_types(&transform, setup, subtype).is_none() {
        return ptr::null_mut();
    }
    let out_info: MFT_OUTPUT_STREAM_INFO = unsafe { transform.GetOutputStreamInfo(0) }.unwrap_or_default();
    let out_provides_samples = (out_info.dwFlags & 0x100) != 0; // MFT_OUTPUT_STREAM_PROVIDES_SAMPLES
    let (out_sample, out_buf) = if !out_provides_samples {
        let sz = out_info.cbSize.max((setup.width * setup.height * 3 / 2) as u32);
        let (Ok(s), Ok(b)) = (unsafe { MFCreateSample() }, unsafe { MFCreateMemoryBuffer(sz) }) else {
            return ptr::null_mut();
        };
        if unsafe { s.AddBuffer(&b) }.is_err() {
            return ptr::null_mut();
        }
        (Some(s), Some(b))
    } else {
        (None, None)
    };
    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }

    let (width, height) = (setup.width as usize, setup.height as usize);
    let mut state = Box::new(MftRaw {
        base: Raw { ops: &MFT_OPS, fps: setup.fps, codec: codec as c_int, chroma444: 0, bit10: 0 },
        transform,
        width,
        height,
        fps: setup.fps.max(1) as u32,
        codec,
        first_frame: true,
        pts_100ns: 0,
        headers: Vec::new(),
        nv12: vec![128; width * height * 3 / 2],
        unit: Vec::new(),
        out_buf,
        out_sample,
        out_provides_samples,
        out_size: out_info.cbSize,
        quality: setup.quality,
        kbps: setup.kbps,
        buffer_kbits: (setup.kbps * setup.buffer / 1000).max(1),
        d3d: None,
        d3d_disabled: false,
        pending_gpu_buf: None,
    });

    // Try extracting parameter sets from the negotiated output type first.
    if let Ok(mt) = unsafe { state.transform.GetOutputCurrentType(0) } {
        let mut blob_len = 0u32;
        if unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.is_ok_and(|sz| {
            blob_len = sz;
            sz > 0
        }) {
            let mut blob = vec![0u8; blob_len as usize];
            if unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None) }.is_ok() {
                if codec == Codec::Av1 {
                    let mut ignored = Vec::new();
                    av1_obus_parse(&blob, &mut ignored, &mut state.headers);
                } else {
                    let mut ignored = Vec::new();
                    annex_b_to_length_prefixed(&blob, codec, &mut ignored, &mut state.headers);
                }
            }
        }
    }
    // Warm up one blank frame if headers were not provided by GetOutputCurrentType.
    if state.headers.is_empty() {
        let _ = encode_one(&mut state, true);
    }
    let expected = match codec {
        Codec::Av1 => 1,
        Codec::Hevc => 3,
        Codec::H264 => 2,
    };
    if state.headers.len() < expected {
        return ptr::null_mut();
    }
    state.headers.truncate(expected);
    let _ = state.out_buf.as_ref();
    let _ = state.out_size;
    let _ = state.quality;
    Box::into_raw(state).cast::<Raw>()
}

unsafe extern "C" fn mft_headers(raw: *mut Raw, sets: *mut *mut u8, sizes: *mut c_int) -> c_int {
    let state = unsafe { &mut *raw.cast::<MftRaw>() };
    let expected = match state.codec {
        Codec::Av1 => 1,
        Codec::Hevc => 3,
        Codec::H264 => 2,
    };
    if state.headers.len() < expected {
        return -1;
    }
    for (i, header) in state.headers.iter_mut().enumerate().take(expected) {
        unsafe {
            *sets.add(i) = header.as_mut_ptr();
            *sizes.add(i) = header.len() as c_int;
        }
    }
    expected as c_int
}

unsafe extern "C" fn mft_encode(
    raw: *mut Raw,
    request: *const Request,
    data: *mut *mut u8,
    keyframe: *mut c_int,
    flags: *mut c_int,
) -> c_int {
    let state = unsafe { &mut *raw.cast::<MftRaw>() };
    let req = unsafe { &*request };
    if !req.planes[0].is_null() {
        fill_nv12(&mut state.nv12, state.width, state.height, &req.planes);
    }
    let idr = state.first_frame || req.kind != 0;
    let Ok((len, is_key)) = encode_one(state, idr) else { return -1 };
    if len == 0 {
        return 0;
    }
    state.first_frame = false;
    unsafe {
        *data = state.unit.as_mut_ptr();
        *keyframe = c_int::from(is_key);
        let frame_budget = (i64::from(state.kbps.max(200)) * 1000 / i64::from(state.fps.max(1))) as usize;
        *flags = if len * 8 > frame_budget.saturating_mul(2) {
            1 | 4 // FRAME_COARSE | FRAME_POOR
        } else {
            0
        };
    }
    len as c_int
}

unsafe extern "C" fn mft_set_rate(raw: *mut Raw, kbps: c_int, buffer_kbits: c_int, quality: c_int) -> c_int {
    let state = unsafe { &mut *raw.cast::<MftRaw>() };
    state.quality = quality;
    state.kbps = kbps.max(200);
    state.buffer_kbits = buffer_kbits.max(1);
    let bps = (state.kbps as u32) * 1000;
    set_codec_api_u32(&state.transform, &CODECAPI_AVEncCommonMeanBitRate, bps);
    set_codec_api_u32(&state.transform, &CODECAPI_AVEncCommonMaxBitRate, bps.saturating_mul(3) / 2);
    set_codec_api_u32(
        &state.transform,
        &CODECAPI_AVEncCommonBufferSize,
        (state.buffer_kbits as u32).saturating_mul(1000) / 8,
    );
    set_codec_api_u32(
        &state.transform,
        &CODECAPI_AVEncCommonQuality,
        (100 - quality.clamp(0, 51) * 2).clamp(1, 100) as u32,
    );
    0
}

unsafe extern "C" fn mft_close(raw: *mut Raw) {
    let state = unsafe { Box::from_raw(raw.cast::<MftRaw>()) };
    unsafe {
        let _ = state.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_USAGE_STAGING, D3D11CreateDevice,
    };

    use super::*;

    /// The values are those of convert.rs's `known_colours`. Needs a GPU that converts video.
    #[test]
    fn the_gpu_makes_the_colours_the_cpu_makes() {
        const SIDE: usize = 64;
        let (mut device, mut context) = (None, None);
        let (none, flags) = (HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT);
        let opened = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                none,
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        let size = (SIDE as u32, SIDE as u32);
        let pipe = opened.ok().and_then(|()| D3dPipeline::new(device.as_ref()?, size, size, 60));
        let Some(pipe) = pipe else {
            println!("skipped: no GPU here converts video to these colours");
            return;
        };
        let (device, context) = (device.unwrap(), context.unwrap());
        for (bgra, expected) in [
            ([255, 255, 255, 255], [255, 128, 128]),
            ([0, 0, 0, 255], [0, 128, 128]),
            ([0, 0, 255, 255], [54, 99, 255]),
            ([255, 0, 0, 255], [18, 255, 116]),
        ] {
            let pixels: Vec<u8> = bgra.repeat(SIDE * SIDE);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { pipe.nv12_tex.GetDesc(&mut desc) };
            let screen = D3D11_TEXTURE2D_DESC { Format: DXGI_FORMAT_B8G8R8A8_UNORM, ..desc };
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: (SIDE * 4) as u32,
                SysMemSlicePitch: 0,
            };
            let (mut source, mut staging) = (None, None);
            unsafe { device.CreateTexture2D(&screen, Some(&data), Some(&mut source)) }.unwrap();
            pipe.convert(source.as_ref().unwrap()).unwrap();
            let read = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..desc
            };
            unsafe { device.CreateTexture2D(&read, None, Some(&mut staging)) }.unwrap();
            let staging: ID3D11Texture2D = staging.unwrap();
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let made = unsafe {
                context.CopyResource(&staging, &pipe.nv12_tex);
                context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
                let (bytes, pitch) = (mapped.pData.cast::<u8>(), mapped.RowPitch as usize);
                let middle = SIDE / 2;
                let colour = bytes.add(pitch * (SIDE + middle / 2) + middle);
                let made = [*bytes.add(pitch * middle + middle), *colour, *colour.add(1)];
                context.Unmap(&staging, 0);
                made
            };
            let near = made.iter().zip(expected).all(|(&made, expected)| i32::from(made).abs_diff(expected) <= 2);
            assert!(near, "{bgra:?} became {made:?}, not {expected:?}");
        }
        println!("checked four colours");
    }
}
