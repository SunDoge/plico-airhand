//! Byte-exact coverage operations for masks and atlas uploads.

pub(crate) fn intersect(
    child: &[u8],
    parent: &[u8],
    [child_stride, parent_stride]: [usize; 2],
    [width, height]: [usize; 2],
) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..height {
        let child_start = y * child_stride;
        let parent_start = y * parent_stride;
        let child = &child[child_start..][..width];
        let parent = &parent[parent_start..][..width];

        // Most rows inside rounded clips are completely opaque, as in
        // MyGO's solid spans. Copy the other mask's coverage in those rows.
        if width >= 128 && opaque_row(parent) {
            pixels.extend_from_slice(child);
        } else if width >= 128 && opaque_row(child) {
            pixels.extend_from_slice(parent);
        } else {
            pixels.extend(child.iter().zip(parent).map(|(&child, &parent)| {
                ((u16::from(child) * u16::from(parent) + 127) / 255) as u8
            }));
        }
    }
    pixels
}

#[inline]
fn opaque_row(row: &[u8]) -> bool {
    if row.first() != Some(&255) || row.last() != Some(&255) {
        return false;
    }
    const OPAQUE: [u8; 32] = [255; 32];
    let (blocks, tail) = row.as_chunks::<32>();
    blocks.iter().all(|block| *block == OPAQUE) && tail.iter().all(|&alpha| alpha == 255)
}

pub(crate) fn copy_tile(source: &[u8], size: [u32; 2], destination: &mut [u8], stride: usize) {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if size[0] >= 16 {
        let level = fearless_simd::Level::new();
        fearless_simd::dispatch!(level, simd => copy_rows::<4>(source, size, destination, stride, |source, dest| {
            copy_alpha_simd(simd, source, dest);
        }));
        return;
    }
    copy_rows::<4>(source, size, destination, stride, copy_alpha);
}

pub(crate) fn copy_coverage_tile(
    source: &[u8],
    size: [u32; 2],
    destination: &mut [u8],
    stride: usize,
) {
    copy_rows::<1>(source, size, destination, stride, |src, dst| {
        dst.copy_from_slice(src)
    });
}

pub(crate) fn extract_alpha(source: &[u8]) -> Vec<u8> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if source.len() >= 64 * 4 {
        let mut destination = vec![0; source.len() / 4];
        fearless_simd::dispatch!(fearless_simd::Level::new(), simd => {
            copy_alpha_simd(simd, source, &mut destination);
        });
        return destination;
    }
    source
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| pixel[3])
        .collect()
}

pub(crate) fn expand_white(source: &[u8]) -> Vec<u8> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if source.len() >= 128 {
        let mut destination = vec![0; source.len() * 4];
        fearless_simd::dispatch!(fearless_simd::Level::new(), simd => {
            expand_white_simd(simd, source, &mut destination);
        });
        return destination;
    }
    source.iter().flat_map(|&coverage| [coverage; 4]).collect()
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn expand_white_simd<S: fearless_simd::Simd>(simd: S, source: &[u8], destination: &mut [u8]) {
    use fearless_simd::{prelude::*, u8x16};

    let (input, input_tail) = source.as_chunks::<16>();
    let (output, output_tail) = destination.as_chunks_mut::<64>();
    for (coverage, rgba) in input.iter().zip(output) {
        u8x16::store_four_interleaved([u8x16::from_slice(simd, coverage); 4], rgba);
    }
    for (&coverage, pixel) in input_tail.iter().zip(output_tail.as_chunks_mut::<4>().0) {
        *pixel = [coverage; 4];
    }
}

#[inline(always)]
fn copy_rows<const BPP: usize>(
    source: &[u8],
    [width, height]: [u32; 2],
    destination: &mut [u8],
    stride: usize,
    mut copy_alpha: impl FnMut(&[u8], &mut [u8]),
) {
    let width = width as usize;
    let height = height as usize;
    for row in 0..height + 2 {
        let input_offset = row.saturating_sub(1).min(height - 1) * width * BPP;
        let input = &source[input_offset..][..width * BPP];
        let output = &mut destination[row * stride..][..width + 2];
        copy_alpha(input, &mut output[1..][..width]);
        output[0] = output[1];
        output[width + 1] = output[width];
    }
}

#[inline]
fn copy_alpha(source: &[u8], destination: &mut [u8]) {
    for (out, rgba) in destination.iter_mut().zip(source.as_chunks::<4>().0) {
        *out = rgba[3];
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn copy_alpha_simd<S: fearless_simd::Simd>(simd: S, source: &[u8], destination: &mut [u8]) {
    use fearless_simd::{prelude::*, u8x16};

    let (input, input_tail) = source.as_chunks::<64>();
    let (output, output_tail) = destination.as_chunks_mut::<16>();
    for (rgba, alpha) in input.iter().zip(output) {
        u8x16::load_four_interleaved(simd, rgba)[3].store_slice(alpha);
    }
    copy_alpha(input_tail, output_tail);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersection_matches_all_pairs_of_coverage_values() {
        let child: Vec<_> = (0..=255).cycle().take(256 * 256).collect();
        let parent: Vec<_> = (0..=255).flat_map(|value| [value; 256]).collect();
        let actual = intersect(&child, &parent, [256; 2], [256; 2]);
        for (i, coverage) in actual.into_iter().enumerate() {
            assert_eq!(
                coverage,
                ((u32::from(child[i]) * u32::from(parent[i]) + 127) / 255) as u8
            );
        }
        for width in [1, 31, 32, 33, 127, 128, 129, 257] {
            let actual = intersect(&child[7..], &parent[3..], [271, 263], [width, 17]);
            for (i, coverage) in actual.into_iter().enumerate() {
                let (y, x) = (i / width, i % width);
                let child = u16::from(child[7 + y * 271 + x]);
                let parent = u16::from(parent[3 + y * 263 + x]);
                assert_eq!(coverage, ((child * parent + 127) / 255) as u8);
            }
        }
    }

    #[test]
    fn white_expansion_and_alpha_extraction_match_byte_references_with_tails() {
        for count in [
            0, 1, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129, 1406, 6400, 27213,
        ] {
            let source: Vec<_> = (0..count)
                .flat_map(|i| [255, 11, 99, (i * 173) as u8])
                .collect();
            let alpha: Vec<_> = source
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[3])
                .collect();
            let white: Vec<_> = alpha.iter().flat_map(|&coverage| [coverage; 4]).collect();
            assert_eq!(extract_alpha(&source), alpha, "{count} pixels");
            assert_eq!(expand_white(&alpha), white, "{count} pixels");
        }
    }

    #[test]
    fn coverage_tile_matches_scalar_rows_and_preserves_neighboring_texels() {
        for width in [1, 15, 16, 17, 37, 80, 125, 128] {
            let height = 3;
            let source: Vec<_> = (0..width * height)
                .flat_map(|i| [0, (i * 59) as u8, 255, (i * 173) as u8])
                .collect();
            let stride = width as usize + 9;
            let mut actual = vec![127; stride * (height as usize + 2)];
            let mut expected = actual.clone();
            let mut native = actual.clone();
            copy_tile(&source, [width, height], &mut actual[3..], stride);
            copy_coverage_tile(
                &extract_alpha(&source),
                [width, height],
                &mut native[3..],
                stride,
            );
            copy_rows::<4>(
                &source,
                [width, height],
                &mut expected[3..],
                stride,
                copy_alpha,
            );
            assert_eq!(actual, expected, "width {width}");
            assert_eq!(native, expected, "native coverage width {width}");
            assert_eq!(actual[3], source[3]);
            assert_eq!(
                actual[3 + stride * (height as usize + 1) + width as usize + 1],
                *source.last().unwrap()
            );
        }
    }
}
