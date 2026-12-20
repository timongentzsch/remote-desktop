//! Hardware H.264 / HEVC encoding on Windows via Media Foundation Transforms (MFT).
//! Covers Intel QuickSync, AMD AMF/VCN, Qualcomm Adreno, and NVIDIA when CUDA NVENC is unavailable.
//! Uses `MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)`
//! with `CODECAPI_AVLowLatencyMode`, CBR/low-latency rate control, and explicit IDR keyframe requests.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Once;

use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample,
    IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_SUBTYPE, MF_VERSION, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE, MFStartup, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO, MFT_REGISTER_TYPE_INFO,
    MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    eAVEncCommonRateControlMode_LowDelayVBR,
};
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use super::encode::{Codec, GpuPicture, Ops, Raw, Request, Setup};

static NAME: &[u8] = b"mft\0";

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
}

static MFT_OPS: Ops = Ops {
    name: NAME.as_ptr().cast::<c_char>(),
    headers: mft_headers,
    encode: mft_encode,
    set_rate: mft_set_rate,
    close: mft_close,
    gpu_buffer: None,
    take_gpu_picture: None,
    import_gpu_picture: None,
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
            };
            let is_aud = match codec {
                Codec::H264 => (nal[0] & 0x1F) == 9,
                Codec::Hevc => ((nal[0] >> 1) & 0x3F) == 35,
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

fn encode_one(state: &mut MftRaw, idr: bool) -> Result<(usize, bool), ()> {
    if idr {
        set_codec_api_u32(&state.transform, &CODECAPI_AVEncVideoForceKeyFrame, 1);
    }
    let size = state.nv12.len() as u32;
    let in_buf: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(size) }.map_err(|_| ())?;
    unsafe {
        let mut p = ptr::null_mut();
        in_buf.Lock(&mut p, None, None).map_err(|_| ())?;
        ptr::copy_nonoverlapping(state.nv12.as_ptr(), p, size as usize);
        in_buf.Unlock().map_err(|_| ())?;
        in_buf.SetCurrentLength(size).map_err(|_| ())?;
    }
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
    annex_b_to_length_prefixed(slice, state.codec, &mut state.unit, &mut state.headers);
    let _ = unsafe { out_b.Unlock() };
    let mut is_key = idr;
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
            };
            if k {
                is_key = true;
                break;
            }
            at += 4 + n;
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
    let codec = if setup.hevc != 0 { Codec::Hevc } else { Codec::H264 };
    let subtype = if codec == Codec::Hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
    let Some(transform) = activate_encoder(subtype) else { return ptr::null_mut() };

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
        base: Raw { ops: &MFT_OPS, fps: setup.fps, codec: codec as c_int },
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
                let mut ignored = Vec::new();
                annex_b_to_length_prefixed(&blob, codec, &mut ignored, &mut state.headers);
            }
        }
    }
    // Warm up one blank frame if headers were not provided by GetOutputCurrentType.
    if state.headers.is_empty() {
        let _ = encode_one(&mut state, true);
    }
    let expected = if codec == Codec::Hevc { 3 } else { 2 };
    if state.headers.len() < expected {
        return ptr::null_mut();
    }
    state.headers.truncate(expected);
    let _ = state.out_buf.as_ref();
    let _ = state.out_size;
    let _ = state.quality;
    let _ = std::mem::size_of::<GpuPicture>();
    Box::into_raw(state).cast::<Raw>()
}

unsafe extern "C" fn mft_headers(raw: *mut Raw, sets: *mut *mut u8, sizes: *mut c_int) -> c_int {
    let state = unsafe { &mut *raw.cast::<MftRaw>() };
    let expected = if state.codec == Codec::Hevc { 3 } else { 2 };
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
        *flags = 0;
    }
    len as c_int
}

unsafe extern "C" fn mft_set_rate(raw: *mut Raw, kbps: c_int, _buffer_kbits: c_int, quality: c_int) -> c_int {
    let state = unsafe { &mut *raw.cast::<MftRaw>() };
    state.quality = quality;
    set_codec_api_u32(&state.transform, &CODECAPI_AVEncCommonMeanBitRate, (kbps.max(200) as u32) * 1000);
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
