//! Return one desktop frame: the first, or one of a screen that changed or took in input and is still again.
use super::Shrinker;
use jpeg_encoder::{ColorType, Encoder};
use std::hash::{DefaultHasher, Hasher};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const CHANGED: &str = "Selected screen changed. Stop MCP and enable it again.";
pub const LONG_EDGE: usize = 1280;
pub const TOKEN_LENGTH: usize = 16;
/// How long to wait for a change.
const CHANGE_WAIT: Duration = Duration::from_secs(3);
/// An application gets this long to react to input. Then the screen has to stay the same for a moment, so that
/// no menu is seen half open; a video never does, so there is an end to that.
const REACTION: Duration = Duration::from_millis(300);
const STILL: Duration = Duration::from_millis(150);
const MOST_SETTLING: Duration = Duration::from_secs(2);
/// A part of the screen that still changes after this long is a spinner, a clock or a video rather than a window
/// that opens, and is not waited for. Parts are squares of `PART` pixels.
const RESTLESS: Duration = Duration::from_millis(600);
const PART: usize = 64;
/// Fewer parts than this that change at once are a caret, a spinner or a clock, and are not waited for either.
const FEW: usize = 5;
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

/// Which frame is wanted.
pub enum When {
    First,
    /// One that differs from the frame with this token.
    Changed(String),
    /// What the input just sent led to.
    Settled,
}

pub struct Request {
    started: Instant,
    when: When,
    pub region: Option<Region>,
    latest: Mutex<Option<Latest>>,
}

/// The wanted part of the latest frame, rows without gaps.
struct Latest {
    pixels: Vec<u8>,
    size: (usize, usize),
    red_first: bool,
    token: String,
    first: Instant,
    /// The last change of a part that is not restless,
    since: Instant,
    /// and since when each part keeps changing, with its latest change.
    parts: Vec<Option<(Instant, Instant)>>,
}

impl Latest {
    /// Notes which parts `rows` changes, and whether any of them is not restless.
    fn note<'a>(&mut self, rows: impl Iterator<Item = &'a [u8]>, now: Instant) -> bool {
        let across = self.size.0.div_ceil(PART);
        let mut news = std::collections::BTreeSet::new();
        for (y, (row, old)) in rows.zip(self.pixels.chunks_exact(self.size.0 * 4)).enumerate() {
            for (x, (new, old)) in row.chunks(PART * 4).zip(old.chunks(PART * 4)).enumerate() {
                if new != old {
                    let index = y / PART * across + x;
                    let part = &mut self.parts[index];
                    // One that rested in between and changes again is news.
                    let began =
                        part.filter(|(_, last)| now.duration_since(*last) < REACTION).map_or(now, |(began, _)| began);
                    *part = Some((began, now));
                    if now.duration_since(began) < RESTLESS {
                        news.insert(index);
                    }
                }
            }
        }
        news.len() >= FEW.min(self.parts.len())
    }
}

impl Request {
    pub fn new(when: When) -> Self {
        Self { started: Instant::now(), when, region: None, latest: Mutex::default() }
    }

    /// How long to wait for another frame.
    pub fn remaining(&self) -> Duration {
        let end = match (&*self.latest.lock().unwrap(), &self.when) {
            (None, _) => self.started + WAIT,
            (Some(latest), When::First) => latest.first,
            (Some(latest), When::Changed(token)) => {
                let end = latest.first + CHANGE_WAIT;
                if latest.token == *token { end } else { end.min(latest.since + STILL) }
            }
            (Some(latest), When::Settled) => {
                (latest.since + STILL).max(self.started + REACTION).min(self.started + MOST_SETTLING)
            }
        };
        end.saturating_duration_since(Instant::now())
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
        let (mut left, mut top, mut right, mut bottom) = (0, 0, width, height);
        if let Some(r) = self.region {
            let size = dimensions(width, height);
            if r.x + r.width > size.0 || r.y + r.height > size.1 {
                return Err(CHANGED.into());
            }
            left = r.x * width / size.0;
            top = r.y * height / size.1;
            right = ((r.x + r.width) * width).div_ceil(size.0);
            bottom = ((r.y + r.height) * height).div_ceil(size.1);
        }
        let rows = (top..bottom).map(|y| &pixels[y * stride + left * 4..y * stride + right * 4]);
        let mut hash = DefaultHasher::new();
        hash.write_usize(right - left);
        rows.clone().for_each(|row| hash.write(row));
        let token = format!("{:016x}", hash.finish());
        let mut latest = self.latest.lock().unwrap();
        if latest.as_ref().is_some_and(|latest| latest.token == token) {
            return Ok(());
        }
        let now = Instant::now();
        let size = (right - left, bottom - top);
        let (mut first, mut since) = (now, now);
        let mut parts = vec![None; size.0.div_ceil(PART) * size.1.div_ceil(PART)];
        if let Some(mut before) = latest.take() {
            first = before.first;
            if before.size == size {
                if !before.note(rows.clone(), now) {
                    since = before.since;
                }
                parts = before.parts;
            }
        }
        *latest =
            Some(Latest { pixels: rows.collect::<Vec<_>>().concat(), size, red_first, token, first, since, parts });
        Ok(())
    }

    /// What the frame is known by, without the work of making a picture of it.
    pub fn token(&self) -> Option<String> {
        self.latest.lock().unwrap().as_ref().map(|latest| latest.token.clone())
    }

    /// The frame, once there is none to wait for.
    pub fn picture(&self) -> Result<Picture, String> {
        let latest = self.latest.lock().unwrap();
        let Some(Latest { pixels, size: full, red_first, token, .. }) = &*latest else {
            return Err("No frame received.".into());
        };
        let size = dimensions(full.0, full.1);
        let mut shrinker;
        let bytes = if *full == size {
            pixels
        } else {
            shrinker = Shrinker::new(*full, size)?;
            shrinker.shrink(pixels, full.0 * 4).0
        };
        let mut jpeg = Vec::new();
        let colour = if *red_first { ColorType::Rgba } else { ColorType::Bgra };
        Encoder::new(&mut jpeg, QUALITY)
            .encode(bytes, size.0 as u16, size.1 as u16, colour)
            .map_err(|e| e.to_string())?;
        Ok(Picture { size, jpeg, token: token.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_a_change_and_until_the_screen_is_still() {
        let save = |shot: &Request, shade: u8| shot.save(&[shade; 64], 16, 4, 4, false).unwrap();
        let first = Request::new(When::First);
        assert!(first.remaining() > CHANGE_WAIT, "no frame yet");
        save(&first, 0);
        assert!(first.remaining().is_zero());
        let token = first.picture().unwrap().token;
        assert_eq!(token.len(), TOKEN_LENGTH);

        let next = Request::new(When::Changed(token.clone()));
        save(&next, 0);
        assert!(next.remaining() > STILL, "the same frame is no change");
        save(&next, 255);
        assert!(!next.remaining().is_zero() && next.remaining() <= STILL);
        assert_ne!(next.picture().unwrap().token, token);

        // Input: an application that has not reacted yet gets the time to, and each change starts a new wait.
        let mut acted = Request::new(When::Settled);
        save(&acted, 0);
        assert!(acted.remaining() > STILL);
        acted.started -= REACTION;
        std::thread::sleep(STILL);
        assert!(acted.remaining().is_zero());
        save(&acted, 9);
        assert!(!acted.remaining().is_zero());
        acted.started -= MOST_SETTLING;
        assert!(acted.remaining().is_zero(), "a video never settles");
    }

    #[test]
    fn a_spinner_does_not_keep_the_screen_from_settling() {
        let (width, height) = (PART * 2, PART * FEW);
        let save = |shot: &Request, left: u8, right: u8| {
            let row = [[left; PART * 4], [right; PART * 4]].concat();
            shot.save(&row.repeat(height), width * 4, width, height, false).unwrap();
        };
        let mut shot = Request::new(When::Settled);
        save(&shot, 0, 0);
        save(&shot, 1, 0);
        shot.started -= REACTION;
        assert!(!shot.remaining().is_zero(), "a new change is waited for");
        {
            let mut latest = shot.latest.lock().unwrap();
            let latest = latest.as_mut().unwrap();
            latest.parts.iter_mut().step_by(2).flatten().for_each(|(began, _)| *began -= RESTLESS);
            latest.since -= STILL;
        }
        save(&shot, 2, 0);
        assert!(shot.remaining().is_zero(), "the left part is restless");
        save(&shot, 3, 1);
        assert!(!shot.remaining().is_zero(), "the right part is news");
        {
            let mut latest = shot.latest.lock().unwrap();
            let latest = latest.as_mut().unwrap();
            latest.parts.iter_mut().step_by(2).flatten().for_each(|(_, last)| *last -= REACTION);
            latest.since -= STILL;
        }
        save(&shot, 4, 1);
        assert!(!shot.remaining().is_zero(), "the left part rested before it changed again");
    }

    #[test]
    fn a_blinking_caret_is_not_waited_for() {
        let (width, height) = (PART * FEW, PART);
        let mut pixels = vec![0; width * height * 4];
        let mut shot = Request::new(When::Settled);
        shot.save(&pixels, width * 4, width, height, false).unwrap();
        shot.started -= REACTION;
        shot.latest.lock().unwrap().as_mut().unwrap().since -= STILL;
        pixels[..8].fill(255);
        shot.save(&pixels, width * 4, width, height, false).unwrap();
        assert!(shot.remaining().is_zero());
        assert_eq!(shot.latest.lock().unwrap().as_ref().unwrap().pixels[0], 255, "but it is in the picture");
        pixels.fill(255);
        shot.save(&pixels, width * 4, width, height, false).unwrap();
        assert!(!shot.remaining().is_zero(), "a window that opens is");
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
        let mut crop = Request::new(When::First);
        crop.region = Some(Region { x: 1272, y: 712, width: 8, height: 8 });
        crop.save(&image, stride, width, height, false).unwrap();
        let reference = Request::new(When::First);
        reference.save(&[255; 16 * 16 * 4], 64, 16, 16, false).unwrap();
        assert_eq!(crop.picture().unwrap().token, reference.picture().unwrap().token);
    }

    #[test]
    fn one_shot_handles_padding_and_portrait_screens() {
        for (width, height, padding, expected) in [(64, 32, 4, (64, 32)), (900, 1440, 0, (800, 1280))] {
            let request = Request::new(When::First);
            let stride = width * 4 + padding;
            request.save(&vec![64; stride * height], stride, width, height, true).unwrap();
            let picture = request.picture().unwrap();
            assert_eq!(picture.size, expected);
            assert!(picture.jpeg.starts_with(&[0xff, 0xd8]));
            assert!(picture.jpeg.ends_with(&[0xff, 0xd9]));
        }
    }
}
