//! Colour conversion from the screen's BGRx pixels to planar YUV.
//!
//! H.264 that browsers decode in hardware is YUV, and the screen comes as RGB, so every changed frame goes
//! through here. The matrix and range (BT.709, full) are the ones the encoders announce in the stream.
//!
//! Every encoder takes 4:2:0, which keeps one colour sample of four. Full colour detail is packed into a 4:2:0
//! picture of twice the height, and the page unpacks it (index.html): the top half is the ordinary picture, its
//! colour taken at even positions; the bottom half's brightness plane holds the colour at the other positions
//! of a row pair's first row and of its second row's even ones, in four tiles (U then V from top to bottom,
//! odd columns of even rows left, even columns of odd rows right), and its colour planes hold the colour at
//! odd columns of odd rows. Nothing is averaged, so the page gets every sample back as encoded.

use std::borrow::Cow;
use std::sync::Arc;

use pic_scale::{ImageSize, ImageStore, ImageStoreMut, Resampling, ResamplingFunction, Scaler};
use yuv::{BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix};

/// Rows converted per strip when stacking 4:4:4 colour so the temporary U/V buffers fit in L2 cache.
const STACK_STRIP_ROWS: usize = 64;

/// Converts BGRx/RGBx pixels directly into full-resolution planar YUV 4:4:4 (BT.709, full range).
pub fn bgrx_to_yuv444(
    pixels: &[u8],
    stride: usize,
    (width, height): (usize, usize),
    planes: [&mut [u8]; 3],
    red_first: bool,
) {
    let [y, u, v] = planes;
    let convert = if red_first { yuv::rgba_to_yuv444 } else { yuv::bgra_to_yuv444 };
    let mut image = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y),
        y_stride: width as u32,
        u_plane: BufferStoreMut::Borrowed(u),
        u_stride: width as u32,
        v_plane: BufferStoreMut::Borrowed(v),
        v_stride: width as u32,
        width: width as u32,
        height: height as u32,
    };
    convert(&mut image, pixels, stride as u32, YuvRange::Full, YuvStandardMatrix::Bt709, YuvConversionMode::Balanced)
        .expect("the planes were allocated for this picture size");
}

/// Fills the encoder's planes from `pixels` of `width` x `height` (rows of `stride` bytes, four bytes per pixel in
/// B, G, R, x order, or in R, G, B, x where `red_first`). With `stacked`, a buffer to work in, the encoder's
/// planes are of twice the height and get the picture with full colour detail packed in (see above).
pub fn bgrx_to_yuv(
    pixels: &[u8],
    stride: usize,
    (width, height): (usize, usize),
    planes: [&mut [u8]; 3],
    stacked: Option<&mut Vec<u8>>,
    red_first: bool,
) {
    let [y, u, v] = planes;
    let Some(colour) = stacked else {
        let convert = if red_first { yuv::rgba_to_yuv420 } else { yuv::bgra_to_yuv420 };
        let mut image = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y),
            y_stride: width as u32,
            u_plane: BufferStoreMut::Borrowed(u),
            u_stride: (width / 2) as u32,
            v_plane: BufferStoreMut::Borrowed(v),
            v_stride: (width / 2) as u32,
            width: width as u32,
            height: height as u32,
        };
        convert(
            &mut image,
            pixels,
            stride as u32,
            YuvRange::Full,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .expect("the planes were allocated for this picture size");
        return;
    };
    let convert = if red_first { yuv::rgba_to_yuv444 } else { yuv::bgra_to_yuv444 };
    let (half_width, half_height) = (width / 2, height / 2);
    let (y_top, y_bottom) = y.split_at_mut(height * width);
    let (y_u, y_v) = y_bottom.split_at_mut(half_height * width);
    let (u_top, u_bot) = u.split_at_mut(half_height * half_width);
    let (v_top, v_bot) = v.split_at_mut(half_height * half_width);
    let strip_cap = height.min(STACK_STRIP_ROWS);
    colour.resize(2 * width * strip_cap, 0);
    for row0 in (0..height).step_by(STACK_STRIP_ROWS) {
        let rows = (height - row0).min(STACK_STRIP_ROWS);
        let strip_len = width * rows;
        let (strip_u, strip_v) = colour[..2 * strip_len].split_at_mut(strip_len);
        let mut image = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut y_top[row0 * width..][..strip_len]),
            y_stride: width as u32,
            u_plane: BufferStoreMut::Borrowed(strip_u),
            u_stride: width as u32,
            v_plane: BufferStoreMut::Borrowed(strip_v),
            v_stride: width as u32,
            width: width as u32,
            height: rows as u32,
        };
        convert(
            &mut image,
            &pixels[row0 * stride..],
            stride as u32,
            YuvRange::Full,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .expect("the planes were allocated for this picture size");
        let pair0 = row0 / 2;
        for (src, y_plane, dst_top, dst_bot) in [
            (
                strip_u as &[u8],
                &mut y_u[pair0 * width..],
                &mut u_top[pair0 * half_width..],
                &mut u_bot[pair0 * half_width..],
            ),
            (
                strip_v as &[u8],
                &mut y_v[pair0 * width..],
                &mut v_top[pair0 * half_width..],
                &mut v_bot[pair0 * half_width..],
            ),
        ] {
            for row in 0..rows / 2 {
                let (even_row, odd_row) = (&src[2 * row * width..][..width], &src[(2 * row + 1) * width..][..width]);
                let (y_left, y_right) = y_plane[row * width..][..width].split_at_mut(half_width);
                deinterleave(even_row, &mut dst_top[row * half_width..][..half_width], y_left);
                deinterleave(odd_row, y_right, &mut dst_bot[row * half_width..][..half_width]);
            }
        }
    }
}

fn deinterleave_scalar(src: &[u8], evens: &mut [u8], odds: &mut [u8]) {
    for (&[even, odd], (dst_even, dst_odd)) in src.as_chunks::<2>().0.iter().zip(evens.iter_mut().zip(odds)) {
        *dst_even = even;
        *dst_odd = odd;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn deinterleave_ssse3(src: &[u8], evens: &mut [u8], odds: &mut [u8]) {
    use std::arch::x86_64::{
        __m128i, _mm_loadu_si128, _mm_setr_epi8, _mm_shuffle_epi8, _mm_storeu_si128, _mm_unpackhi_epi64,
        _mm_unpacklo_epi64,
    };
    let n = evens.len().min(odds.len()).min(src.len() / 2);
    let chunks = n / 16;
    unsafe {
        let mask = _mm_setr_epi8(0, 2, 4, 6, 8, 10, 12, 14, 1, 3, 5, 7, 9, 11, 13, 15);
        for i in 0..chunks {
            let p = src.as_ptr().add(i * 32).cast::<__m128i>();
            let a = _mm_shuffle_epi8(_mm_loadu_si128(p), mask);
            let b = _mm_shuffle_epi8(_mm_loadu_si128(p.add(1)), mask);
            _mm_storeu_si128(evens.as_mut_ptr().add(i * 16).cast(), _mm_unpacklo_epi64(a, b));
            _mm_storeu_si128(odds.as_mut_ptr().add(i * 16).cast(), _mm_unpackhi_epi64(a, b));
        }
    }
    deinterleave_scalar(&src[chunks * 32..], &mut evens[chunks * 16..], &mut odds[chunks * 16..]);
}

#[cfg(target_arch = "aarch64")]
fn deinterleave_neon(src: &[u8], evens: &mut [u8], odds: &mut [u8]) {
    use std::arch::aarch64::{vld2q_u8, vst1q_u8};
    let n = evens.len().min(odds.len()).min(src.len() / 2);
    let chunks = n / 16;
    for i in 0..chunks {
        unsafe {
            let pair = vld2q_u8(src.as_ptr().add(i * 32));
            vst1q_u8(evens.as_mut_ptr().add(i * 16), pair.0);
            vst1q_u8(odds.as_mut_ptr().add(i * 16), pair.1);
        }
    }
    deinterleave_scalar(&src[chunks * 32..], &mut evens[chunks * 16..], &mut odds[chunks * 16..]);
}

fn deinterleave(src: &[u8], evens: &mut [u8], odds: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    {
        deinterleave_neon(src, evens, odds);
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("ssse3") {
        // SAFETY: `ssse3` feature checked at runtime above.
        unsafe { deinterleave_ssse3(src, evens, odds) };
        return;
    }
    #[allow(unreachable_code)]
    deinterleave_scalar(src, evens, odds);
}

/// A BGRx pixel's size: blue, green, red and a byte that is ignored.
const BYTES_PER_PIXEL: usize = 4;

/// Shrinks pictures of BGRx pixels from one size to a smaller one. The work is planned once for the two sizes;
/// pic-scale does it with the processor's vector instructions.
pub struct Shrinker {
    plan: Arc<Resampling<u8, BYTES_PER_PIXEL>>,
    scratch: Vec<u8>,
    from: (usize, usize),
    out: ImageStoreMut<'static, u8, BYTES_PER_PIXEL>,
}

impl Shrinker {
    pub fn new(from: (usize, usize), to: (usize, usize)) -> Result<Self, String> {
        let size = |(width, height)| ImageSize::new(width, height);
        // Area, after OpenCV's INTER_AREA, averages what each pixel covers and a little around it: edges soften
        // a little, and fine patterns such as text turn to grey rather than to stray dots. The fourth byte is
        // ignored, and so is not treated as alpha.
        let plan = Scaler::new(ResamplingFunction::Area)
            .plan_rgba_resampling(size(from), size(to), false)
            .map_err(|error| format!("cannot shrink the picture: {error}"))?;
        Ok(Self { scratch: plan.alloc_scratch(), plan, from, out: ImageStoreMut::alloc(to.0, to.1) })
    }

    pub fn matches(&self, from: (usize, usize), to: (usize, usize)) -> bool {
        self.from == from && (self.out.width, self.out.height) == to
    }

    /// Returns the resized picture and its stride, reusing the destination on every frame.
    pub fn shrink(&mut self, pixels: &[u8], stride: usize) -> (&[u8], usize) {
        let (width, height) = self.from;
        let source = ImageStore::<u8, BYTES_PER_PIXEL> {
            buffer: Cow::Borrowed(pixels),
            channels: BYTES_PER_PIXEL,
            width,
            height,
            stride,
            bit_depth: 8,
        };
        if let Err(error) = self.plan.resample_with_scratch(&source, &mut self.out, &mut self.scratch) {
            warn!("could not shrink the picture: {error}");
        }
        (self.out.as_bytes(), self.out.stride())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the matrix and range: these are the BT.709 full-range values the stream's colour description promises.
    #[test]
    fn known_colours() {
        // B, G, R, x for white, black, red and blue, each filling one 2x2 block.
        let colours = [[255, 255, 255, 0], [0, 0, 0, 0], [0, 0, 255, 0], [255, 0, 0, 0]];
        let expected = [(255, 128, 128), (0, 128, 128), (54, 99, 255), (18, 255, 116)];
        for (colour, expected) in colours.into_iter().zip(expected) {
            for (stacked, red_first) in [(false, false), (true, false), (false, true), (true, true)] {
                let [blue, green, red, unused] = colour;
                let pixels = if red_first { [red, green, blue, unused] } else { colour }.repeat(4);
                // A 2x2 picture: 2x4 brightness when stacked, one colour sample a plane in each half.
                let rows = if stacked { 4 } else { 2 };
                let (mut y, mut u, mut v) = (vec![0; 2 * rows], vec![0; rows / 2], vec![0; rows / 2]);
                let planes = [&mut y[..], &mut u[..], &mut v[..]];
                let mut colour_buffer = Vec::new();
                bgrx_to_yuv(&pixels, 8, (2, 2), planes, stacked.then_some(&mut colour_buffer), red_first);
                assert_eq!((y[0], u[0], v[0]), expected, "{colour:?} stacked={stacked} red_first={red_first}");
            }
            let [blue, green, red, unused] = colour;
            let pixels = colour.repeat(4);
            let (mut y, mut u, mut v) = (vec![0; 4], vec![0; 4], vec![0; 4]);
            bgrx_to_yuv444(&pixels, 8, (2, 2), [&mut y[..], &mut u[..], &mut v[..]], false);
            assert_eq!((y[0], u[0], v[0]), expected, "native 444 {colour:?}");
            let rgb = [red, green, blue, unused].repeat(4);
            bgrx_to_yuv444(&rgb, 8, (2, 2), [&mut y[..], &mut u[..], &mut v[..]], true);
            assert_eq!((y[0], u[0], v[0]), expected, "native 444 red_first {colour:?}");
        }
    }

    #[test]
    fn mapped_rows_ignore_padding_in_both_colour_modes() {
        let (width, height) = (70, 6);
        let packed = width * BYTES_PER_PIXEL;
        let convert = |stride, stacked: bool| {
            let mut pixels = vec![0xff; stride * height];
            for (y, row) in pixels.chunks_exact_mut(stride).enumerate() {
                for (x, byte) in row[..packed].iter_mut().enumerate() {
                    *byte = (x + y * 37) as u8;
                }
            }
            let n = width * height * if stacked { 2 } else { 1 };
            let mut planes = [vec![0; n], vec![0; n / 4], vec![0; n / 4]];
            let mut colour = Vec::new();
            let output = planes.each_mut().map(Vec::as_mut_slice);
            bgrx_to_yuv(&pixels, stride, (width, height), output, stacked.then_some(&mut colour), false);
            planes
        };
        for stacked in [false, true] {
            assert_eq!(convert(packed, stacked), convert(512, stacked));
        }
    }

    /// The page's unpacking (index.html), done here: each of the four positions of a 2x2 block gets its own
    /// colour back from the stacked picture.
    fn unstack(y: &[u8], u: &[u8], v: &[u8], (width, height): (usize, usize)) -> (Vec<u8>, Vec<u8>) {
        let (half_width, half_height) = (width / 2, height / 2);
        let (mut full_u, mut full_v) = (vec![0; width * height], vec![0; width * height]);
        for row in 0..height {
            for column in 0..width {
                let (x, at) = (column / 2, row / 2);
                let (from_u, from_v) = match (column % 2, row % 2) {
                    (0, 0) => (u[at * half_width + x], v[at * half_width + x]),
                    (1, 1) => (u[(half_height + at) * half_width + x], v[(half_height + at) * half_width + x]),
                    (1, 0) => (y[(height + at) * width + x], y[(height + half_height + at) * width + x]),
                    _ => (
                        y[(height + at) * width + half_width + x],
                        y[(height + half_height + at) * width + half_width + x],
                    ),
                };
                (full_u[row * width + column], full_v[row * width + column]) = (from_u, from_v);
            }
        }
        (full_u, full_v)
    }

    #[test]
    fn full_colour_detail_comes_back_exactly_from_the_stacked_picture() {
        let (width, height) = (6, 4);
        // Every pixel a colour of its own.
        let pixels: Vec<u8> =
            (0..width * height).flat_map(|i| [(i * 37) as u8, (i * 11) as u8, (i * 89) as u8, 0]).collect();
        let (mut y, mut u, mut v) =
            (vec![0; width * 2 * height], vec![0; width / 2 * height], vec![0; width / 2 * height]);
        let mut colour = Vec::new();
        let planes = [&mut y[..], &mut u[..], &mut v[..]];
        bgrx_to_yuv(&pixels, width * BYTES_PER_PIXEL, (width, height), planes, Some(&mut colour), false);
        let (expected_u, expected_v) = colour.split_at(width * height);
        let (full_u, full_v) = unstack(&y, &u, &v, (width, height));
        assert_eq!((&full_u[..], &full_v[..]), (expected_u, expected_v));
        assert!(expected_u.windows(2).any(|pair| pair[0] != pair[1]), "the colours differ from pixel to pixel");
    }

    #[test]
    fn multi_strip_stacked_colour_matches_direct_yuv444_across_simd_and_tail() {
        let (width, height) = (70, 130); // > 2 strips of STACK_STRIP_ROWS and non-multiple of 16 pairs
        let pixels: Vec<u8> =
            (0..width * height).flat_map(|i| [(i * 29) as u8, (i * 13) as u8, (i * 71) as u8, 255]).collect();
        let (mut expected_y, mut expected_u, mut expected_v) =
            (vec![0; width * height], vec![0; width * height], vec![0; width * height]);
        let mut expected_img = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut expected_y),
            y_stride: width as u32,
            u_plane: BufferStoreMut::Borrowed(&mut expected_u),
            u_stride: width as u32,
            v_plane: BufferStoreMut::Borrowed(&mut expected_v),
            v_stride: width as u32,
            width: width as u32,
            height: height as u32,
        };
        yuv::bgra_to_yuv444(
            &mut expected_img,
            &pixels,
            (width * BYTES_PER_PIXEL) as u32,
            YuvRange::Full,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .unwrap();

        let (mut y, mut u, mut v) =
            (vec![0; width * 2 * height], vec![0; width / 2 * height], vec![0; width / 2 * height]);
        let mut colour = Vec::new();
        bgrx_to_yuv(
            &pixels,
            width * BYTES_PER_PIXEL,
            (width, height),
            [&mut y[..], &mut u[..], &mut v[..]],
            Some(&mut colour),
            false,
        );
        assert_eq!(&y[..width * height], &expected_y[..]);
        let (got_u, got_v) = unstack(&y, &u, &v, (width, height));
        assert_eq!((got_u, got_v), (expected_u, expected_v));
    }

    #[test]
    fn shrinking_keeps_even_areas_and_averages_fine_detail() {
        // 64x8, stored with a spare pixel at the end of each row: one-pixel stripes on the left, grey on the
        // right.
        let (width, height, stride) = (64, 8, 65 * BYTES_PER_PIXEL);
        let pixel = |x: usize| match x {
            0..32 => [if x.is_multiple_of(2) { 0 } else { 255 }; BYTES_PER_PIXEL],
            32..64 => [100; BYTES_PER_PIXEL],
            _ => [7; BYTES_PER_PIXEL],
        };
        let pixels: Vec<u8> = (0..height).flat_map(|_| (0..65).flat_map(pixel)).collect();
        let mut shrinker = Shrinker::new((width, height), (32, 4)).unwrap();
        let (out, row_bytes) = shrinker.shrink(&pixels, stride);
        assert_eq!(row_bytes, 32 * BYTES_PER_PIXEL);
        assert_eq!(out.len(), 32 * 4 * BYTES_PER_PIXEL);
        let row: Vec<u8> = out[..32 * BYTES_PER_PIXEL].iter().step_by(BYTES_PER_PIXEL).copied().collect();
        assert!(row[4..12].iter().all(|&value| value.abs_diff(128) <= 1), "stripes turn grey: {row:?}");
        assert!(row[20..].iter().all(|&value| value == 100), "an even area stays as it is: {row:?}");
    }
}
