//! CPU pixel operations used by image uploads.

pub(crate) fn premultiply_rgba(pixels: &mut [u8], swap_red_blue: bool) {
    if swap_red_blue {
        premultiply::<true>(pixels);
    } else {
        premultiply::<false>(pixels);
    }
}

fn premultiply<const SWAP: bool>(pixels: &mut [u8]) {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if pixels.len() >= 64 * 4 {
        fearless_simd::dispatch!(fearless_simd::Level::new(), simd => {
            premultiply_simd::<SWAP, _>(simd, pixels);
        });
        return;
    }
    premultiply_scalar::<SWAP>(pixels);
}

#[inline]
fn premultiply_scalar<const SWAP: bool>(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        if SWAP {
            pixel.swap(0, 2);
        }
        let alpha = u16::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn premultiply_simd<const SWAP: bool, S: fearless_simd::Simd>(simd: S, pixels: &mut [u8]) {
    use fearless_simd::{prelude::*, u8x16, u16x8};

    let (blocks, tail) = pixels.as_chunks_mut::<64>();
    let bias = u16x8::splat(simd, 128);
    // For products in 0..=255² this shift sequence is exactly
    // `(product + 127) / 255`, with no overflow in a u16 lane.
    let rounded = |product: u16x8<S>| {
        let biased = product + bias;
        (biased + (biased >> 8)) >> 8
    };
    for block in blocks {
        let [first, green, third, alpha] = u8x16::load_four_interleaved(simd, block);
        let (alpha_low, alpha_high) = alpha.widen();
        let scale = |channel: u8x16<S>| {
            let (low, high) = channel.widen();
            rounded(low * alpha_low).narrow(rounded(high * alpha_high))
        };
        let (red, blue) = if SWAP { (third, first) } else { (first, third) };
        u8x16::store_four_interleaved([scale(red), scale(green), scale(blue), alpha], block);
    }
    premultiply_scalar::<SWAP>(tail);
}

pub(crate) fn reduce_rgba_2x(source: &[u8], [width, height]: [u32; 2]) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    let mut output = vec![0; width * height * 4];
    let source_stride = width * 8;
    let rows = source
        .chunks_exact(source_stride * 2)
        .zip(output.chunks_exact_mut(width * 4));

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if width >= 4 && width * height >= 64 {
        fearless_simd::dispatch!(fearless_simd::Level::new(), simd => {
            for (source_rows, destination) in rows {
                let (top, bottom) = source_rows.split_at(source_stride);
                reduce_row_simd(simd, top, bottom, destination);
            }
        });
        return output;
    }

    for (source_rows, destination) in rows {
        let (top, bottom) = source_rows.split_at(source_stride);
        reduce_row_scalar(top, bottom, destination);
    }
    output
}

#[inline]
fn reduce_row_scalar(top: &[u8], bottom: &[u8], destination: &mut [u8]) {
    for ((a, b), pixel) in top
        .as_chunks::<8>()
        .0
        .iter()
        .zip(bottom.as_chunks::<8>().0)
        .zip(destination.as_chunks_mut::<4>().0)
    {
        for channel in 0..4 {
            pixel[channel] = ((u16::from(a[channel])
                + u16::from(a[channel + 4])
                + u16::from(b[channel])
                + u16::from(b[channel + 4])
                + 2)
                / 4) as u8;
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn reduce_row_simd<S: fearless_simd::Simd>(
    simd: S,
    top: &[u8],
    bottom: &[u8],
    destination: &mut [u8],
) {
    use fearless_simd::{prelude::*, u8x16, u16x8, u32x4};

    let (top, top_tail) = top.as_chunks::<32>();
    let (bottom, bottom_tail) = bottom.as_chunks::<32>();
    let (destination, tail) = destination.as_chunks_mut::<16>();
    let bias = u16x8::splat(simd, 2);
    // Deinterleave whole RGBA pixels before widening individual channels.
    let split = |row: &[u8; 32]| {
        let first = u32x4::from_bytes(u8x16::from_slice(simd, &row[..16]));
        let second = u32x4::from_bytes(u8x16::from_slice(simd, &row[16..]));
        let (even, odd) = first.deinterleave(second);
        (even.to_bytes().widen(), odd.to_bytes().widen())
    };
    for ((top, bottom), destination) in top.iter().zip(bottom).zip(destination) {
        let ((top_left_low, top_left_high), (top_right_low, top_right_high)) = split(top);
        let ((bottom_left_low, bottom_left_high), (bottom_right_low, bottom_right_high)) =
            split(bottom);
        let low = (top_left_low + top_right_low + bottom_left_low + bottom_right_low + bias) >> 2;
        let high =
            (top_left_high + top_right_high + bottom_left_high + bottom_right_high + bias) >> 2;
        low.narrow(high).store_slice(destination);
    }
    reduce_row_scalar(top_tail, bottom_tail, tail);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_premultiplication_matches_scalar_for_all_channel_alpha_pairs() {
        let pixels: Vec<u8> = (0..=255u8)
            .flat_map(|alpha| (0..=255u8).flat_map(move |c| [c, alpha, 255 - c, alpha]))
            .collect();
        for count in [0, 15, 63, 64, 65, 65_535, 65_536] {
            let rgba = &pixels[..count * 4];
            let mut expected = rgba.to_vec();
            premultiply_scalar::<false>(&mut expected);
            let mut actual = rgba.to_vec();
            premultiply_rgba(&mut actual, false);
            assert_eq!(actual, expected, "RGBA with {count} pixels");

            let mut bgra = rgba.to_vec();
            for pixel in bgra.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            premultiply_rgba(&mut bgra, true);
            assert_eq!(bgra, expected, "BGRA with {count} pixels");
        }
    }
}
