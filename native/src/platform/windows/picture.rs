//! Converting the clipboard's pictures, with the Windows Imaging Component: a device-independent bitmap (the
//! form most programs copy and paste) to PNG (the form the client takes), and back. The thread must have COM.

use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameEncode,
    IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, STREAM_SEEK_CUR};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::core::Result;

/// A bitmap's pixels: blue, green, red and alpha, a byte each, rows from the top.
struct Pixels {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

/// A device-independent bitmap, as CF_DIB holds it, as PNG.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let pixels = decode(&bmp_file(dib)?).ok()?;
    encode_png(&pixels).ok()
}

/// A PNG as a device-independent bitmap for CF_DIB: 32 bits a pixel, rows from the bottom as most programs expect.
pub fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    let Pixels { width, height, bgra } = decode(png).ok()?;
    let mut dib = Vec::with_capacity(40 + bgra.len());
    for field in [40u32, width, height] {
        dib.extend(field.to_le_bytes());
    }
    dib.extend(1u16.to_le_bytes()); // planes
    dib.extend(32u16.to_le_bytes()); // bits a pixel
    dib.extend([0u8; 24]); // uncompressed, and no sizes, resolutions or colour table
    for row in bgra.chunks_exact(width as usize * 4).rev() {
        dib.extend(row);
    }
    Some(dib)
}

/// A bitmap file around a device-independent bitmap, which the imaging component decodes whatever its depth.
fn bmp_file(dib: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let (header, bits, compression, used) = (word(0)?, *dib.get(14)? as u32, word(16)?, word(32)?);
    let palette = if used > 0 {
        used
    } else if bits <= 8 {
        1 << bits
    } else {
        0
    };
    // An older header followed by the red, green and blue masks of a 16- or 32-bit bitmap (BI_BITFIELDS).
    let masks = if compression == 3 && header == 40 { 12 } else { 0 };
    let offset = 14 + header + palette * 4 + masks;
    let size = 14 + dib.len() as u32;
    // "BM", the file's size, two reserved words of zero, and where the pixels begin.
    let mut file = b"BM".to_vec();
    for field in [size, 0, offset] {
        file.extend(field.to_le_bytes());
    }
    file.extend(dib);
    Some(file)
}

fn factory() -> Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

/// Any picture the imaging component reads (PNG, a bitmap file) as pixels.
fn decode(bytes: &[u8]) -> Result<Pixels> {
    let factory = factory()?;
    let stream = unsafe { factory.CreateStream() }?;
    unsafe { stream.InitializeFromMemory(bytes) }?;
    let decoder =
        unsafe { factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand) }?;
    let converter = unsafe { factory.CreateFormatConverter() }?;
    let frame = unsafe { decoder.GetFrame(0) }?;
    unsafe {
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }?;
    let (mut width, mut height) = (0, 0);
    unsafe { converter.GetSize(&mut width, &mut height) }?;
    let mut bgra = vec![0; width as usize * height as usize * 4];
    unsafe { converter.CopyPixels(std::ptr::null(), width * 4, &mut bgra) }?;
    Ok(Pixels { width, height, bgra })
}

fn encode_png(pixels: &Pixels) -> Result<Vec<u8>> {
    let factory = factory()?;
    let stream = unsafe { CreateStreamOnHGlobal(Default::default(), true) }?;
    let encoder = unsafe { factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()) }?;
    unsafe { encoder.Initialize(&stream, WICBitmapEncoderNoCache) }?;
    let mut frame: Option<IWICBitmapFrameEncode> = None;
    unsafe { encoder.CreateNewFrame(&mut frame, std::ptr::null_mut()) }?;
    let frame = frame.ok_or_else(windows::core::Error::empty)?;
    let mut format = GUID_WICPixelFormat32bppBGRA;
    unsafe {
        frame.Initialize(None)?;
        frame.SetSize(pixels.width, pixels.height)?;
        frame.SetPixelFormat(&mut format)?;
        frame.WritePixels(pixels.height, pixels.width * 4, &pixels.bgra)?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    // What the encoder wrote is in the stream's memory, which may be larger.
    let mut written = 0;
    unsafe { stream.Seek(0, STREAM_SEEK_CUR, Some(&mut written)) }?;
    let memory = unsafe { GetHGlobalFromStream(&stream) }?;
    let pointer = unsafe { GlobalLock(memory) }.cast::<u8>();
    if pointer.is_null() {
        return Err(windows::core::Error::from_thread());
    }
    let length = (written as usize).min(unsafe { GlobalSize(memory) });
    let png = unsafe { std::slice::from_raw_parts(pointer, length) }.to_vec();
    let _ = unsafe { GlobalUnlock(memory) };
    Ok(png)
}
