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

/// Boundaries in the full screenshot, before selecting native-resolution pixels.
#[derive(Clone, Copy)]
pub struct Region {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

fn dimensions(width: usize, height: usize) -> (usize, usize) {
    let longest = width.max(height);
    let side = |n: usize| (n * LONG_EDGE.min(longest)).div_ceil(longest);
    (side(width), side(height))
}

pub struct Request {
    started: Instant,
    after: Option<String>,
    pub region: Option<Region>,
    unchanged: OnceLock<Instant>,
    pub picture: OnceLock<Picture>,
}

impl Request {
    pub fn new(after: Option<String>) -> Self {
        Self { started: Instant::now(), after, region: None, unchanged: OnceLock::new(), picture: OnceLock::new() }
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
        let size = dimensions(width, height);
        if let Some(r) = self.region {
            if r.x + r.width > size.0 || r.y + r.height > size.1 {
                return Err(CHANGED.into());
            }
            let left = r.x * width / size.0;
            let top = r.y * height / size.1;
            let right = ((r.x + r.width) * width).div_ceil(size.0);
            let bottom = ((r.y + r.height) * height).div_ceil(size.1);
            // Pack the crop first so neither the scaler nor the JPEG encoder
            // needs to read across the selected rectangle's right edge.
            let mut crop = Vec::with_capacity((bottom - top) * (right - left) * 4);
            for row in top..bottom {
                crop.extend_from_slice(&pixels[row * stride + left * 4..row * stride + right * 4]);
            }
            return self.encode(&crop, (right - left) * 4, right - left, bottom - top, red_first);
        }
        self.encode(pixels, stride, width, height, red_first)
    }

    fn encode(&self, pixels: &[u8], stride: usize, width: usize, height: usize, red_first: bool) -> Result<(), String> {
        let size = dimensions(width, height);
        let mut shrinker;
        let bytes = if (width, height) != size {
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
    fn detail_uses_original_pixels_and_honours_row_padding() {
        let (width, height) = (2560, 1440);
        let stride = width * 4 + 8;
        let mut image = vec![0; stride * height];
        // Bottom-right 16 by 16 native pixels cover 8 by 8 in the full screenshot.
        for y in height - 16..height {
            image[y * stride + (width - 16) * 4..y * stride + width * 4].fill(255);
        }
        let mut crop = Request::new(None);
        crop.region = Some(Region { x: 1272, y: 712, width: 8, height: 8 });
        crop.save(&image, stride, width, height, false).unwrap();
        let reference = Request::new(None);
        reference.save(&[255; 16 * 16 * 4], 64, 16, 16, false).unwrap();
        assert_eq!(crop.picture.get().unwrap().token, reference.picture.get().unwrap().token);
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
