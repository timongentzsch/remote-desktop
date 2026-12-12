//! One desktop frame on demand. Stop capture before opening a video encoder.
use super::Shrinker;
use jpeg_encoder::{ColorType, Encoder};
use std::borrow::Cow;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const CHANGED: &str = "Selected screen changed. Stop MCP and enable it again.";
const LONG_EDGE: usize = 1280;
const QUALITY: u8 = 90;
const WAIT: Duration = Duration::from_secs(8);

pub struct Picture {
    pub size: (usize, usize),
    pub jpeg: Vec<u8>,
}

pub struct Request {
    started: Instant,
    pub picture: OnceLock<Picture>,
}

impl Request {
    pub fn new() -> Self {
        Self { started: Instant::now(), picture: OnceLock::new() }
    }

    pub fn expired(&self) -> bool {
        self.started.elapsed() >= WAIT
    }

    pub fn save(
        &self,
        pixels: &[u8],
        stride: usize,
        width: usize,
        height: usize,
        red_first: bool,
    ) -> Result<(), String> {
        if width == 0 || height == 0 || stride < width * 4 || pixels.len() < stride * (height - 1) + width * 4 {
            return Err("Invalid screen pixels.".into());
        }
        let longest = width.max(height);
        let side = |n: usize| (n * LONG_EDGE.min(longest)).div_ceil(longest);
        let size = (side(width), side(height));
        let mut shrinker;
        let bytes = if longest > LONG_EDGE {
            shrinker = Shrinker::new((width, height), size)?;
            Cow::Borrowed(shrinker.shrink(pixels, stride).0)
        } else if stride == width * 4 {
            Cow::Borrowed(pixels)
        } else {
            Cow::Owned(pixels.chunks(stride).take(height).flat_map(|row| &row[..width * 4]).copied().collect())
        };
        let mut jpeg = Vec::new();
        let colour = if red_first { ColorType::Rgba } else { ColorType::Bgra };
        Encoder::new(&mut jpeg, QUALITY)
            .encode(&bytes, size.0 as u16, size.1 as u16, colour)
            .map_err(|e| e.to_string())?;
        let _ = self.picture.set(Picture { size, jpeg });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_handles_padding_and_portrait_screens() {
        for (width, height, padding, expected) in [(64, 32, 4, (64, 32)), (900, 1440, 0, (800, 1280))] {
            let request = Request::new();
            let stride = width * 4 + padding;
            request.save(&vec![64; stride * height], stride, width, height, true).unwrap();
            let picture = request.picture.get().unwrap();
            assert_eq!(picture.size, expected);
            assert!(picture.jpeg.starts_with(&[0xff, 0xd8]));
            assert!(picture.jpeg.ends_with(&[0xff, 0xd9]));
        }
    }
}
