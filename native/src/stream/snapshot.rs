//! Return the first requested desktop frame, optionally waiting for a change.
use super::Shrinker;
use jpeg_encoder::{ColorType, Encoder};
use std::borrow::Cow;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const CHANGED: &str = "Selected screen changed. Stop MCP and enable it again.";
pub const LONG_EDGE: usize = 1280;
const TOKEN_BYTES: usize = 8;
pub const TOKEN_LENGTH: usize = TOKEN_BYTES * 2;
const CHANGE_WAIT: Duration = Duration::from_secs(1);
const QUALITY: u8 = 90;
const WAIT: Duration = Duration::from_secs(8);

pub struct Picture {
    pub size: (usize, usize),
    pub jpeg: Vec<u8>,
    pub token: String,
}

pub struct Request {
    started: Instant,
    after: Option<String>,
    unchanged: OnceLock<Instant>,
    pub picture: OnceLock<Picture>,
}

impl Request {
    pub fn new(after: Option<String>) -> Self {
        Self { started: Instant::now(), after, unchanged: OnceLock::new(), picture: OnceLock::new() }
    }

    pub fn expired(&self) -> bool {
        self.started.elapsed() >= WAIT || self.unchanged.get().is_some_and(|at| at.elapsed() >= CHANGE_WAIT)
    }

    pub fn unchanged(&self) -> bool {
        self.unchanged.get().is_some() && self.picture.get().is_none()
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
        let hash = ring::digest::digest(&ring::digest::SHA256, &jpeg);
        let token = crate::hex(&hash.as_ref()[..TOKEN_BYTES]);
        if self.after.as_ref() == Some(&token) {
            self.unchanged.get_or_init(Instant::now);
        } else {
            let _ = self.picture.set(Picture { size, jpeg, token });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_skips_duplicates_until_pixels_change() {
        let first = Request::new(None);
        let same = |shot: &Request| shot.save(&[0; 64], 16, 4, 4, false).unwrap();
        same(&first);
        let token = first.picture.get().unwrap().token.clone();
        let next = Request::new(Some(token.clone()));
        assert!(!next.unchanged());
        same(&next);
        assert!(next.unchanged());
        next.save(&[255; 64], 16, 4, 4, false).unwrap();
        assert!(!next.unchanged());
        assert_ne!(next.picture.get().unwrap().token, token);
    }

    #[test]
    fn one_shot_handles_padding_and_portrait_screens() {
        for (width, height, padding, expected) in [(64, 32, 4, (64, 32)), (900, 1440, 0, (800, 1280))] {
            let request = Request::new(None);
            let stride = width * 4 + padding;
            request.save(&vec![64; stride * height], stride, width, height, true).unwrap();
            let picture = request.picture.get().unwrap();
            assert_eq!(picture.size, expected);
            assert!(picture.jpeg.starts_with(&[0xff, 0xd8]));
            assert!(picture.jpeg.ends_with(&[0xff, 0xd9]));
        }
    }
}
