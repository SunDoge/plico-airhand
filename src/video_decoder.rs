//! All desktop controllers use GStreamer. OpenH264 and libaom are last-resort
//! software decoders for H.264 and true color respectively.
mod gst;
mod high;

use airhand_proto::session::Codec;
use anyhow::{Context as _, Result, bail};
use openh264::formats::YUVSource;
use std::sync::OnceLock;

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct VideoDecoder {
    inner: Decoder,
    needs_keyframe: bool,
}

enum Decoder {
    High(high::Decoder),
    H264(openh264::decoder::Decoder),
    Gstreamer(gst::Decoder),
}

impl VideoDecoder {
    pub fn open(codec: Codec) -> Result<Self> {
        match gst::Decoder::open(codec) {
            Ok(decoder) => Ok(Self {
                inner: Decoder::Gstreamer(decoder),
                needs_keyframe: false,
            }),
            Err(error) => {
                if std::env::var_os("PLICO_VIDEO_DEBUG").is_some() {
                    eprintln!("GStreamer {codec:?}: {error:#}");
                }
                Self::open_fallback(codec).context(error)
            }
        }
    }

    fn open_fallback(codec: Codec) -> Result<Self> {
        let inner = match codec {
            Codec::H264 => {
                if std::env::var_os("PLICO_VIDEO_DEBUG").is_some() {
                    eprintln!("airhand video decoder: OpenH264 hardware=false");
                }
                Decoder::H264(openh264::decoder::Decoder::new().context("opening OpenH264")?)
            }
            Codec::H265 | Codec::AV1 => bail!("no usable GStreamer decoder for {codec:?}"),
            Codec::AV1High => Decoder::High(high::Decoder::open()?),
            Codec::Unknown(value) => bail!("unknown video codec {value}"),
        };
        Ok(Self {
            inner,
            needs_keyframe: false,
        })
    }

    pub fn decode(&mut self, payload: &[u8], key: bool) -> Result<Option<DecodedFrame>> {
        if self.needs_keyframe {
            if !key {
                return Ok(None);
            }
            self.needs_keyframe = false;
        }
        while let Decoder::Gstreamer(decoder) = &mut self.inner {
            let error = match decoder.decode(payload, key) {
                Ok(frame) => return Ok(frame),
                Err(error) => error,
            };
            let codec = decoder.codec;
            if std::env::var_os("PLICO_VIDEO_DEBUG").is_some() {
                eprintln!("GStreamer {codec:?} failed, switching decoder: {error:#}");
            }
            let gst_software = decoder
                .is_hardware()
                .then(|| gst::Decoder::open_software(codec))
                .and_then(Result::ok);
            self.inner = if let Some(software) = gst_software {
                Decoder::Gstreamer(software)
            } else {
                Self::open_fallback(codec)?.inner
            };
            if !key {
                self.needs_keyframe = true;
                return Err(error).context("waiting for a keyframe after changing decoders");
            }
        }
        match &mut self.inner {
            Decoder::High(decoder) => decoder.decode(payload),
            Decoder::H264(decoder) => {
                let frame = match decoder.decode(payload) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return Ok(None),
                    Err(error) => {
                        // dsNoParamSets is a flag. Dependent slices cannot repair a
                        // missing SPS/PPS. Wait for the requested in-band headers.
                        if error.native_code() & 16 != 0 {
                            self.needs_keyframe = true;
                            return Err(error)
                                .context("OpenH264 missing SPS/PPS, waiting for a keyframe");
                        }
                        return Err(error).context("OpenH264 decode");
                    }
                };
                let (width, height) = frame.dimensions();
                let mut rgba = vec![0; frame.rgba8_len()];
                frame.write_rgba8(&mut rgba);
                Ok(Some(DecodedFrame {
                    width: width as u32,
                    height: height as u32,
                    rgba,
                }))
            }
            Decoder::Gstreamer(_) => unreachable!("GStreamer is handled before fallback"),
        }
    }
}

/// 当前构建真正能解的格式，按 Airhand 的压缩率优先级排列。
pub fn supported_codecs() -> Vec<Codec> {
    static SUPPORTED: OnceLock<Vec<Codec>> = OnceLock::new();
    SUPPORTED
        .get_or_init(|| {
            let mut codecs = Vec::with_capacity(4);
            for codec in [Codec::AV1, Codec::H265] {
                if VideoDecoder::open(codec).is_ok() {
                    codecs.push(codec);
                }
            }
            codecs.push(Codec::H264);
            // True color is opt-in and must never become the default.
            if high::Decoder::available() {
                codecs.push(Codec::AV1High);
            }
            codecs
        })
        .clone()
}

pub fn best_codec(local: &[Codec], host: &[Codec]) -> Codec {
    local
        .iter()
        .copied()
        .find(|codec| *codec != Codec::AV1High && host.contains(codec))
        .unwrap_or(Codec::H264)
}

fn copy_plane(data: &[u8], stride: usize, width: u32, height: u32) -> Result<Vec<u8>> {
    let row = (width as usize)
        .checked_mul(4)
        .context("RGBA row size overflow")?;
    let height = height as usize;
    if row == 0 || height == 0 || stride < row {
        bail!("invalid RGBA plane layout");
    }
    let readable = (height - 1)
        .checked_mul(stride)
        .and_then(|offset| offset.checked_add(row))
        .and_then(|length| data.get(..length))
        .context("decoder returned a short RGBA plane")?;
    let mut pixels = Vec::with_capacity(row * height);
    for source in readable.chunks(stride) {
        pixels.extend_from_slice(&source[..row]);
    }
    Ok(pixels)
}

/// Exercise the installed plugins without a desktop, network or a working GPU.
pub fn check_plugins() -> Result<()> {
    let mut encoder = openh264::encoder::Encoder::new()?;
    let input = openh264::formats::YUVBuffer::new(64, 64);
    let packet = encoder.encode(&input)?.to_vec();
    for (codec, data, size) in [
        (Codec::H264, packet.as_slice(), 64),
        (Codec::AV1High, high::PROBE, 16),
    ] {
        let mut decoder = gst::Decoder::open_software(codec)?;
        let frame = decoder.decode(data, true)?.context("missing test frame")?;
        anyhow::ensure!(
            (frame.width, frame.height) == (size, size),
            "invalid {codec:?} frame"
        );
        if codec == Codec::AV1High {
            anyhow::ensure!(
                frame.rgba.chunks_exact(8).all(|p| p[2] < 8 && p[6] > 247),
                "lost 4:4:4 chroma"
            );
        }
    }
    gst::Decoder::open_software(Codec::H265)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openh264_recovers_after_missing_parameter_sets() {
        let mut encoder = openh264::encoder::Encoder::new().unwrap();
        let input = openh264::formats::YUVBuffer::new(64, 64);
        let key = encoder.encode(&input).unwrap().to_vec();
        let delta = encoder.encode(&input).unwrap().to_vec();
        assert!(!delta.is_empty());
        let mut decoder = VideoDecoder::open_fallback(Codec::H264).unwrap();
        let error = decoder
            .decode(&delta, false)
            .err()
            .expect("missing initial keyframe");
        assert_eq!(
            error
                .downcast_ref::<openh264::Error>()
                .unwrap()
                .native_code()
                & 16,
            16
        );
        assert!(decoder.decode(&delta, false).unwrap().is_none());
        assert!(decoder.decode(&key, true).unwrap().is_some());
        assert!(decoder.decode(&delta, false).unwrap().is_some());
    }

    #[test]
    #[ignore = "requires the desktop GStreamer plugins"]
    fn gstreamer_software_single_frame() {
        check_plugins().unwrap();
    }

    #[test]
    fn chooses_the_best_mutually_supported_codec() {
        let supported = supported_codecs();
        assert_eq!(best_codec(&supported, &[Codec::H264]), Codec::H264);
        if supported.contains(&Codec::AV1) {
            assert_eq!(
                best_codec(&supported, &[Codec::H264, Codec::H265, Codec::AV1]),
                Codec::AV1
            );
        } else if supported.contains(&Codec::H265) {
            assert_eq!(
                best_codec(&supported, &[Codec::H264, Codec::H265]),
                Codec::H265
            );
        }
    }

    #[test]
    fn copies_rgba_with_unpadded_final_row() {
        let source = [1, 2, 3, 4, 99, 99, 99, 99, 5, 6, 7, 8];
        assert_eq!(
            copy_plane(&source, 8, 1, 2).unwrap(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert!(copy_plane(&source[..source.len() - 1], 8, 1, 2).is_err());
    }

    /// The system ffmpeg CLI builds one access unit per codec. GStreamer
    /// must return a frame before a second packet arrives.
    #[test]
    #[ignore]
    fn gstreamer_decodes_one_access_unit_without_waiting_for_the_next() {
        for (codec, encoder, muxer, extra) in [
            (
                Codec::H264,
                "libx264",
                "h264",
                vec!["-tune", "zerolatency", "-g", "1"],
            ),
            (
                Codec::H265,
                "libx265",
                "hevc",
                vec!["-x265-params", "log-level=error:keyint=1:bframes=0"],
            ),
            (
                Codec::AV1,
                "libaom-av1",
                "obu",
                vec!["-cpu-used", "8", "-g", "1"],
            ),
        ] {
            let mut command = std::process::Command::new("ffmpeg");
            command.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x48:rate=5",
                "-frames:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                encoder,
            ]);
            command.args(extra).args(["-f", muxer, "pipe:1"]);
            let output = command.output().expect("run ffmpeg fixture encoder");
            assert!(
                output.status.success(),
                "{codec:?} fixture: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut decoder = VideoDecoder::open(codec).unwrap();
            let frame = decoder
                .decode(&output.stdout, true)
                .unwrap()
                .unwrap_or_else(|| panic!("{codec:?} produced no decoded frame"));
            assert!(matches!(decoder.inner, Decoder::Gstreamer(_)));
            assert_eq!((frame.width, frame.height), (64, 48));
            assert_eq!(frame.rgba.len(), 64 * 48 * 4);
            assert!(
                frame
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| pixel[..3] != [0; 3])
            );
        }
    }
}
