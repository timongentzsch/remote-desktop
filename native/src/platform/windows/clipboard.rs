//! The clipboard in both directions. Windows counts every change of its clipboard, which is looked at a few times
//! a second; what the client copied is put there through a window of the host's own, which nobody sees, as only a
//! window may own what it puts on the clipboard. Images go as PNG where a program offers that, and as a bitmap,
//! which every program pastes (picture.rs). Files go as Explorer copies them: a list of their paths.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

use super::picture;
use crate::capture::Shared;
use crate::platform::clip::{IMAGE_LIMIT, TEXT_LIMIT};
use crate::platform::inbox::LOOK;
pub use crate::platform::inbox::{Clip, Copied, Inbox};

/// CF_UNICODETEXT: text as UTF-16, ending with a zero; CF_DIB: a device-independent bitmap; CF_HDROP: files, as
/// a DROPFILES header and their paths.
const TEXT: u32 = 13;
const BITMAP: u32 = 8;
const FILES: u32 = 15;
/// The size of DROPFILES: where the paths begin, a point, and whether they are UTF-16.
const DROPFILES: usize = 20;

/// Shares the clipboard until `shared.stop` is set.
pub fn run(inbox: &Inbox, shared: &Shared, mut copied: Copied) -> Result<(), String> {
    // Converting pictures takes COM.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(|error| format!("no COM: {error}"))?;
    let png = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    // Says that files on the clipboard were copied, not cut, so that pasting them leaves them where they are.
    let effect = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .map_err(|error| format!("the clipboard cannot be shared: {error}"))?;
    let mut seen = unsafe { GetClipboardSequenceNumber() };
    while !shared.stop.load(Ordering::Relaxed) {
        if let Some(clip) = inbox.take() {
            put(window, [png, effect], &clip);
            seen = unsafe { GetClipboardSequenceNumber() }; // not told back to the client it came from
        }
        let now = unsafe { GetClipboardSequenceNumber() };
        if now != seen {
            seen = now;
            if let Some(clip) = read(window, png) {
                copied(clip);
            }
        }
        std::thread::sleep(LOOK);
    }
    let _ = unsafe { DestroyWindow(window) };
    Ok(())
}

/// The clipboard's files, else its text, else its image, if it is not too large.
fn read(window: HWND, png: u32) -> Option<Clip> {
    let has = |format| unsafe { IsClipboardFormatAvailable(format) }.is_ok();
    let format = [FILES, TEXT, png, BITMAP].into_iter().find(|&format| has(format))?;
    unsafe { OpenClipboard(Some(window)) }.ok()?;
    let bytes = held(format);
    let _ = unsafe { CloseClipboard() };
    let bytes = bytes?;
    match format {
        TEXT => {
            let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
            let end = units.iter().position(|&unit| unit == 0)?;
            Some(String::from_utf16_lossy(&units[..end])).filter(|text| text.len() <= TEXT_LIMIT).map(Clip::Text)
        }
        BITMAP => picture::dib_to_png(&bytes).filter(|png| png.len() <= IMAGE_LIMIT).map(Clip::Image),
        FILES => dropped_files(&bytes).map(Clip::Files),
        _ => Some(Clip::Image(bytes)),
    }
}

/// A copy of what the open clipboard holds in `format`, unless it is larger than an image may be.
fn held(format: u32) -> Option<Vec<u8>> {
    let memory = HGLOBAL(unsafe { GetClipboardData(format) }.ok()?.0);
    let size = unsafe { GlobalSize(memory) };
    let pointer = unsafe { GlobalLock(memory) }.cast::<u8>();
    if pointer.is_null() || size > IMAGE_LIMIT {
        let _ = unsafe { GlobalUnlock(memory) };
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(pointer, size) }.to_vec();
    let _ = unsafe { GlobalUnlock(memory) };
    Some(bytes)
}

/// Puts `clip` on the clipboard, owned by `window`: text, an image as PNG and as a bitmap, or files as copied.
fn put(window: HWND, [png, effect]: [u32; 2], clip: &Clip) {
    let wide = |text: &str| text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
    let contents: Vec<(u32, Vec<u8>)> = match clip {
        Clip::Text(text) => vec![(TEXT, wide(text))],
        Clip::Image(image) => {
            let Some(dib) = picture::png_to_dib(image) else { return };
            vec![(png, image.clone()), (BITMAP, dib)]
        }
        Clip::Files(paths) => {
            let mut list = [DROPFILES as u32, 0, 0, 0, 1].into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>();
            for path in paths {
                list.extend(wide(&path.to_string_lossy()));
            }
            list.extend([0, 0]);
            vec![(FILES, list), (effect, 1u32.to_le_bytes().to_vec())]
        }
    };
    if unsafe { OpenClipboard(Some(window)) }.is_err() {
        return;
    }
    let _ = unsafe { EmptyClipboard() };
    for (format, bytes) in contents {
        set(format, &bytes);
    }
    let _ = unsafe { CloseClipboard() };
}

/// The paths of files as CF_HDROP holds them: after its header, each in UTF-16 ending with a zero, and a zero
/// after the last. Those in the system's own code page, which no current program writes, are passed over.
fn dropped_files(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    let word = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let (start, wide) = (word(0)? as usize, word(16)? != 0);
    let units: Vec<u16> = bytes.get(start..)?.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
    let paths: Vec<PathBuf> = units
        .split(|&unit| unit == 0)
        .take_while(|path| !path.is_empty())
        .map(|path| PathBuf::from(String::from_utf16_lossy(path)))
        .collect();
    (wide && !paths.is_empty()).then_some(paths)
}

/// Puts `bytes` on the open clipboard as `format`.
fn set(format: u32, bytes: &[u8]) {
    let Ok(memory) = (unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }) else { return };
    let pointer = unsafe { GlobalLock(memory) }.cast::<u8>();
    if pointer.is_null() {
        let _ = unsafe { GlobalFree(Some(memory)) };
        return;
    }
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len()) };
    let _ = unsafe { GlobalUnlock(memory) };
    // Once on the clipboard, the memory is the system's.
    if unsafe { SetClipboardData(format, Some(HANDLE(memory.0))) }.is_err() {
        let _ = unsafe { GlobalFree(Some(memory)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_read_as_explorer_puts_them() {
        let mut list = [20u32, 0, 0, 0, 1].into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>();
        for path in ["C:\\Users\\a\\Größe.txt", "D:\\b"] {
            list.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        }
        list.extend([0, 0]);
        let expected = vec![PathBuf::from("C:\\Users\\a\\Größe.txt"), PathBuf::from("D:\\b")];
        assert_eq!(dropped_files(&list), Some(expected));
        assert_eq!(dropped_files(&[0; 8]), None);
    }
}
