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

/// Fills the encoder's planes from `pixels` of `width` x `height` (rows of `stride` bytes, four bytes per pixel in
/// B, G, R, x order, or in R, G, B, x where `red_first`). With `stacked`, a buffer to work in, the encoder's
/// planes are of twice the height and get the picture with full colour detail packed in (see above).
pub fn bgrx_to_yuv(
    pixels: &[u8],
    stride: usize,
    (width, height): (usize, usize),
    planes: [&mut [u8]; 3],
    mut stacked: Option<&mut Vec<u8>>,
    red_first: bool,
) {
    let [y, u, v] = planes;
    // Stacked, the brightness goes straight to the top half; the colour, at full size, first to `colour`.
    let (convert, u_plane, v_plane, chroma_stride) = match stacked.as_deref_mut() {
        Some(colour) => {
            colour.resize(2 * width * height, 0);
            let (full_u, full_v) = colour.split_at_mut(width * height);
            let convert = if red_first { yuv::rgba_to_yuv444 } else { yuv::bgra_to_yuv444 };
            (convert, full_u, full_v, width)
        }
        None => {
            let convert = if red_first { yuv::rgba_to_yuv420 } else { yuv::bgra_to_yuv420 };
            (convert, &mut *u, &mut *v, width / 2)
        }
    };
    let mut image = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y),
        y_stride: width as u32,
        u_plane: BufferStoreMut::Borrowed(u_plane),
        u_stride: chroma_stride as u32,
        v_plane: BufferStoreMut::Borrowed(v_plane),
        v_stride: chroma_stride as u32,
        width: width as u32,
        height: height as u32,
    };
    convert(&mut image, pixels, stride as u32, YuvRange::Full, YuvStandardMatrix::Bt709, YuvConversionMode::Balanced)
        .expect("the planes were allocated for this picture size");
    if let Some(colour) = stacked {
        stack(colour, (width, height), [y, u, v]);
    }
}

/// Packs full-size colour planes (`colour` holds U, then V, `width` x `height` each) into a 4:2:0 picture of
/// twice the height whose top half's brightness is in place already.
fn stack(colour: &[u8], (width, height): (usize, usize), [y, u, v]: [&mut [u8]; 3]) {
    let (full_u, full_v) = colour.split_at(width * height);
    let (half_width, half_height) = (width / 2, height / 2);
    let (_, y_bottom) = y.split_at_mut(height * width);
    let (y_u, y_v) = y_bottom.split_at_mut(half_height * width);
    let (u_top, u_bot) = u.split_at_mut(half_height * half_width);
    let (v_top, v_bot) = v.split_at_mut(half_height * half_width);

    for row in 0..half_height {
        let (u_even, u_odd) = (&full_u[2 * row * width..][..width], &full_u[(2 * row + 1) * width..][..width]);
        let (v_even, v_odd) = (&full_v[2 * row * width..][..width], &full_v[(2 * row + 1) * width..][..width]);
        let u_dst_top = &mut u_top[row * half_width..][..half_width];
        let u_dst_bot = &mut u_bot[row * half_width..][..half_width];
        let v_dst_top = &mut v_top[row * half_width..][..half_width];
        let v_dst_bot = &mut v_bot[row * half_width..][..half_width];
        let (yu_left, yu_right) = y_u[row * width..][..width].split_at_mut(half_width);
        let (yv_left, yv_right) = y_v[row * width..][..width].split_at_mut(half_width);

        for (((ue, uo), (ve, vo)), ((((ut, ub), (vt, vb)), (yul, yur)), (yvl, yvr))) in u_even
            .as_chunks::<2>()
            .0
            .iter()
            .zip(u_odd.as_chunks::<2>().0)
            .zip(v_even.as_chunks::<2>().0.iter().zip(v_odd.as_chunks::<2>().0))
            .zip(
                u_dst_top
                    .iter_mut()
                    .zip(u_dst_bot.iter_mut())
                    .zip(v_dst_top.iter_mut().zip(v_dst_bot.iter_mut()))
                    .zip(yu_left.iter_mut().zip(yu_right.iter_mut()))
                    .zip(yv_left.iter_mut().zip(yv_right.iter_mut())),
            )
        {
            *ut = ue[0];
            *vt = ve[0];
            *ub = uo[1];
            *vb = vo[1];
            *yul = ue[1];
            *yur = uo[0];
            *yvl = ve[1];
            *yvr = vo[0];
        }
    }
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
