//! Airhand true color uses 8-bit AV1 High with full-resolution chroma.
use super::DecodedFrame;
use anyhow::{Result, ensure};
use libaom_sys as aom;
use std::ptr;
use yuvutils_rs::{YuvPlanarImage, YuvRange, YuvStandardMatrix, yuv444_to_rgba};

// 16x16 AV1 High keyframe with alternating low/high Cb columns.
// A 4:2:0 intermediate would blur these one-pixel stripes into gray.
pub(super) const PROBE: &[u8] = &[
    0x12, 0x00, 0x0a, 0x0c, 0x20, 0x00, 0x00, 0x01, 0x9f, 0xf9, 0xb5, 0xf2, 0x40, 0x80, 0x80, 0x44,
    0x32, 0x1a, 0x14, 0x00, 0x20, 0x00, 0x00, 0x86, 0xcc, 0x34, 0xa9, 0x4f, 0xdb, 0xd1, 0xc1, 0x66,
    0xc7, 0xc1, 0xa7, 0xa1, 0xed, 0x9d, 0xdc, 0x31, 0xe9, 0x3f, 0xfe, 0x10,
];

pub(super) struct Decoder(aom::aom_codec_ctx_t);

fn check(status: aom::aom_codec_err_t) -> Result<()> {
    ensure!(
        status == aom::AOM_CODEC_OK,
        "AV1 High libaom error {status}"
    );
    Ok(())
}

impl Decoder {
    pub fn available() -> bool {
        Self::open()
            .and_then(|mut decoder| decoder.decode(PROBE))
            .is_ok_and(|frame| {
                frame.is_some_and(|f| {
                    (f.width, f.height) == (16, 16) && f.rgba[2] < 8 && f.rgba[6] > 247
                })
            })
    }

    pub fn open() -> Result<Self> {
        let cfg = aom::aom_codec_dec_cfg_t {
            w: 0,
            h: 0,
            allow_lowbitdepth: 1,
            threads: std::thread::available_parallelism().map_or(1, |n| n.get().min(8) as u32),
        };
        // libaom copies cfg. Only wrap a successfully initialized context in Drop.
        unsafe {
            let mut ctx = std::mem::zeroed();
            check(aom::aom_codec_dec_init_ver(
                &mut ctx,
                aom::aom_codec_av1_dx(),
                &cfg,
                0,
                aom::AOM_DECODER_ABI_VERSION as i32,
            ))?;
            let mut decoder = Self(ctx);
            check(aom::aom_codec_control(
                &mut decoder.0,
                aom::AOMD_SET_FRAME_SIZE_LIMIT as i32,
                8192u32 * 4320,
            ))?;
            Ok(decoder)
        }
    }

    pub fn decode(&mut self, packet: &[u8]) -> Result<Option<DecodedFrame>> {
        ensure!(!packet.is_empty(), "empty AV1 High packet");
        // Airhand emits one display frame per packet. The image belongs to the
        // decoder until its next decode call, so convert before returning.
        let mut iter = ptr::null();
        let img = unsafe {
            check(aom::aom_codec_decode(
                &mut self.0,
                packet.as_ptr(),
                packet.len(),
                ptr::null_mut(),
            ))?;
            aom::aom_codec_get_frame(&mut self.0, &mut iter).as_ref()
        };
        let Some(img) = img else { return Ok(None) };
        ensure!(
            img.fmt == aom::AOM_IMG_FMT_I444 && img.bit_depth == 8,
            "expected 8-bit I444"
        );
        let (width, height) = (img.d_w, img.d_h);
        ensure!(
            width > 0 && height > 0 && width <= img.w && height <= img.h,
            "invalid AV1 dimensions"
        );
        for (data, stride) in img.planes.iter().zip(img.stride) {
            ensure!(
                !data.is_null() && stride >= width as i32,
                "invalid I444 plane"
            );
        }
        let mut rgba = vec![0; width as usize * height as usize * 4];
        let range = if img.range == aom::AOM_CR_FULL_RANGE {
            YuvRange::Full
        } else {
            YuvRange::Limited
        };
        // yuvutils iterates exact strides. Pass only visible rows so it
        // never needs to read padding after the last pixel of a plane.
        for (y, row) in rgba.chunks_exact_mut(width as usize * 4).enumerate() {
            let plane = |i: usize| unsafe {
                // Each I444 plane spans d_h rows of at least d_w bytes.
                let start = img.planes[i].add(y * img.stride[i] as usize);
                std::slice::from_raw_parts(start, width as usize)
            };
            let image = YuvPlanarImage {
                width,
                height: 1,
                y_plane: plane(0),
                y_stride: width,
                u_plane: plane(1),
                u_stride: width,
                v_plane: plane(2),
                v_stride: width,
            };
            yuv444_to_rgba(&image, row, width * 4, range, YuvStandardMatrix::Bt709)?;
        }
        Ok(Some(DecodedFrame {
            width,
            height,
            rgba,
        }))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            aom::aom_codec_destroy(&mut self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_high_without_subsampling_or_frame_delay() {
        assert!(Decoder::available());
        let mut decoder =
            crate::video_decoder::VideoDecoder::open(airhand_proto::session::Codec::AV1High)
                .unwrap();
        let frame = decoder.decode(PROBE, true).unwrap().unwrap();
        for pair in frame.rgba.chunks_exact(8) {
            assert!(pair[2] < 8 && pair[6] > 247, "{pair:?}");
            assert_eq!((pair[3], pair[7]), (255, 255));
        }
        assert!(decoder.decode(&[0xff; 4], false).is_err());
        assert!(decoder.decode(PROBE, true).unwrap().is_some());
    }
}
