//! 控制端视频解码：Linux 优先使用 GStreamer，Windows 的 HEVC/AV1
//! 使用 Media Foundation 硬件 MFT，macOS 的 HEVC/AV1 使用 VideoToolbox；
//! H.264 保留 OpenH264 兜底。

#[cfg(any(target_os = "macos", test))]
mod av1;
#[cfg(target_os = "linux")]
mod gst;
#[cfg(target_os = "windows")]
mod mf;
#[cfg(target_os = "macos")]
mod vt;

use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::{ffi::CStr, ptr};

use airhand_proto::session::Codec;
#[cfg(target_os = "linux")]
use anyhow::anyhow;
use anyhow::{Context as _, Result, bail};
#[cfg(target_os = "linux")]
use ffmpeg_next as ffmpeg;
use openh264::formats::YUVSource;

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Convert the BT.709 limited-range NV12 produced by Windows' hardware decoders into the RGBA
/// layout consumed by the renderer. Kept platform-neutral so color conversion remains testable on
/// non-Windows builders.
#[cfg(any(target_os = "windows", test))]
fn nv12_to_rgba(bytes: &[u8], width: u32, height: u32) -> Result<DecodedFrame> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("invalid {width}x{height} NV12 frame")
    }
    let pixels = width as usize * height as usize;
    let expected = pixels
        .checked_add(pixels / 2)
        .ok_or_else(|| anyhow::anyhow!("NV12 frame size overflow"))?;
    if bytes.len() < expected {
        bail!("short NV12 frame ({} < {expected})", bytes.len());
    }
    let (luma, chroma) = bytes.split_at(pixels);
    let mut rgba = vec![0; pixels * 4];
    let width_usize = width as usize;
    for y in 0..height as usize {
        for x in 0..width_usize {
            let yy = i32::from(luma[y * width_usize + x])
                .saturating_sub(16)
                .max(0);
            let uv = y / 2 * width_usize + x / 2 * 2;
            let u = i32::from(chroma[uv]) - 128;
            let v = i32::from(chroma[uv + 1]) - 128;
            let r = (298 * yy + 459 * v + 128) >> 8;
            let g = (298 * yy - 55 * u - 136 * v + 128) >> 8;
            let b = (298 * yy + 541 * u + 128) >> 8;
            let target = (y * width_usize + x) * 4;
            rgba[target] = r.clamp(0, 255) as u8;
            rgba[target + 1] = g.clamp(0, 255) as u8;
            rgba[target + 2] = b.clamp(0, 255) as u8;
            rgba[target + 3] = 255;
        }
    }
    Ok(DecodedFrame {
        width,
        height,
        rgba,
    })
}

pub struct VideoDecoder {
    inner: Decoder,
    #[cfg(target_os = "linux")]
    needs_keyframe: bool,
}

enum Decoder {
    H264(openh264::decoder::Decoder),
    #[cfg(target_os = "linux")]
    Gstreamer(gst::Decoder),
    #[cfg(target_os = "linux")]
    Ffmpeg(FfmpegDecoder),
    #[cfg(target_os = "windows")]
    MediaFoundation(mf::MfDecoder),
    #[cfg(target_os = "macos")]
    VideoToolbox(vt::VtDecoder),
}

impl VideoDecoder {
    pub fn open(codec: Codec) -> Result<Self> {
        #[cfg(target_os = "linux")]
        if let Ok(decoder) = gst::Decoder::open(codec) {
            return Ok(Self {
                inner: Decoder::Gstreamer(decoder),
                needs_keyframe: false,
            });
        }
        Self::open_fallback(codec)
    }

    fn open_fallback(codec: Codec) -> Result<Self> {
        let inner = match codec {
            Codec::H264 => {
                #[cfg(target_os = "linux")]
                if let Ok(decoder) = FfmpegDecoder::open_hardware(codec) {
                    return Ok(Self {
                        inner: Decoder::Ffmpeg(decoder),
                        needs_keyframe: false,
                    });
                }
                Decoder::H264(openh264::decoder::Decoder::new().context("opening OpenH264")?)
            }
            Codec::H265 | Codec::AV1 => {
                #[cfg(target_os = "linux")]
                {
                    Decoder::Ffmpeg(FfmpegDecoder::open(codec)?)
                }
                #[cfg(target_os = "windows")]
                {
                    Decoder::MediaFoundation(mf::MfDecoder::open(codec)?)
                }
                #[cfg(target_os = "macos")]
                {
                    Decoder::VideoToolbox(vt::VtDecoder::open(codec)?)
                }
                #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
                bail!("{codec:?} decoding is not available on this platform")
            }
            Codec::Unknown(value) => bail!("unknown video codec {value}"),
        };
        Ok(Self {
            inner,
            #[cfg(target_os = "linux")]
            needs_keyframe: false,
        })
    }

    pub fn decode(&mut self, payload: &[u8], key: bool) -> Result<Option<DecodedFrame>> {
        #[cfg(target_os = "linux")]
        {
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
        }
        #[cfg(not(target_os = "linux"))]
        let _ = key;
        match &mut self.inner {
            Decoder::H264(decoder) => {
                let Some(frame) = decoder.decode(payload).context("OpenH264 decode")? else {
                    return Ok(None);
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
            #[cfg(target_os = "linux")]
            Decoder::Ffmpeg(decoder) => decoder.decode(payload, key),
            #[cfg(target_os = "linux")]
            Decoder::Gstreamer(_) => unreachable!("GStreamer is handled before fallback"),
            #[cfg(target_os = "windows")]
            Decoder::MediaFoundation(decoder) => decoder.decode(payload, key),
            #[cfg(target_os = "macos")]
            Decoder::VideoToolbox(decoder) => decoder.decode(payload, key),
        }
    }
}

/// 当前构建真正能解的格式，按 Airhand 的压缩率优先级排列。
pub fn supported_codecs() -> Vec<Codec> {
    #[cfg(target_os = "linux")]
    {
        static SUPPORTED: OnceLock<Vec<Codec>> = OnceLock::new();
        SUPPORTED
            .get_or_init(|| {
                let mut codecs = Vec::with_capacity(3);
                for codec in [Codec::AV1, Codec::H265] {
                    if VideoDecoder::open(codec).is_ok() {
                        codecs.push(codec);
                    }
                }
                codecs.push(Codec::H264);
                codecs
            })
            .clone()
    }
    #[cfg(not(target_os = "linux"))]
    {
        static SUPPORTED: OnceLock<Vec<Codec>> = OnceLock::new();
        SUPPORTED
            .get_or_init(|| {
                let mut codecs = Vec::with_capacity(3);
                #[cfg(target_os = "windows")]
                for codec in [Codec::AV1, Codec::H265] {
                    if mf::MfDecoder::available(codec) {
                        codecs.push(codec);
                    }
                }
                #[cfg(target_os = "macos")]
                for codec in [Codec::AV1, Codec::H265] {
                    if vt::VtDecoder::available(codec) {
                        codecs.push(codec);
                    }
                }
                codecs.push(Codec::H264);
                codecs
            })
            .clone()
    }
}

pub fn best_codec(local: &[Codec], host: &[Codec]) -> Codec {
    local
        .iter()
        .copied()
        .find(|codec| host.contains(codec))
        .unwrap_or(Codec::H264)
}

#[cfg(target_os = "linux")]
fn ffmpeg_ready() -> Result<()> {
    static INITIALIZED: OnceLock<Result<(), String>> = OnceLock::new();
    INITIALIZED
        .get_or_init(|| ffmpeg::init().map_err(|error| error.to_string()))
        .clone()
        .map_err(|error| anyhow!(error))
}

#[cfg(target_os = "linux")]
struct FfmpegDecoder {
    decoder: ffmpeg::decoder::Video,
    scaler: Option<Scaler>,
    // AVCodecContext.opaque points into this allocation from its get_format callback.
    // Keep it alive until after the decoder context is dropped.
    _hardware_format: Option<Box<ffmpeg::ffi::AVPixelFormat>>,
    _hardware_name: Option<&'static str>,
    hardware_active: bool,
}

#[cfg(target_os = "linux")]
struct Scaler {
    source: ffmpeg::format::Pixel,
    width: u32,
    height: u32,
    context: ffmpeg::software::scaling::Context,
}

#[cfg(target_os = "linux")]
impl FfmpegDecoder {
    fn open(codec: Codec) -> Result<Self> {
        Self::open_hardware(codec).or_else(|_| Self::open_software(codec))
    }

    fn open_hardware(codec: Codec) -> Result<Self> {
        ffmpeg_ready()?;
        let id = ffmpeg_codec_id(codec)?;
        // Prefer FFmpeg's native decoder here. Some distributions register a software-only
        // wrapper (notably libdav1d) first for an ID even though the native decoder exposes
        // AVHWDeviceContext configurations for the same codec.
        let decoder_codec = ffmpeg::decoder::find_by_name(ffmpeg_decoder_name(codec)?)
            .or_else(|| ffmpeg::decoder::find(id))
            .ok_or_else(|| anyhow!("the system FFmpeg has no {id:?} decoder"))?;
        let mut errors = Vec::new();
        for candidate in hardware_candidates(decoder_codec) {
            match Self::open_with_hardware(decoder_codec, candidate) {
                Ok(decoder) => return Ok(decoder),
                Err(error) => errors.push(format!("{}: {error:#}", candidate.name)),
            }
        }
        if errors.is_empty() {
            bail!("the FFmpeg {id:?} decoder exposes no supported hardware configuration")
        }
        bail!(
            "no FFmpeg {id:?} hardware device could be opened ({})",
            errors.join("; ")
        )
    }

    fn open_with_hardware(
        decoder_codec: ffmpeg::Codec,
        candidate: HardwareCandidate,
    ) -> Result<Self> {
        let mut device = ptr::null_mut();
        let result = unsafe {
            ffmpeg::ffi::av_hwdevice_ctx_create(
                &mut device,
                candidate.device_type,
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        };
        if result < 0 || device.is_null() {
            bail!(
                "creating the FFmpeg hardware device failed ({})",
                ffmpeg::Error::from(result)
            )
        }

        let mut context = configured_context(decoder_codec);
        let mut hardware_format = Box::new(candidate.pixel_format);
        unsafe {
            let context = context.as_mut_ptr();
            (*context).hw_device_ctx = ffmpeg::ffi::av_buffer_ref(device);
            ffmpeg::ffi::av_buffer_unref(&mut device);
            if (*context).hw_device_ctx.is_null() {
                bail!("retaining the FFmpeg hardware device failed")
            }
            (*context).opaque = (&mut *hardware_format as *mut ffmpeg::ffi::AVPixelFormat).cast();
            (*context).get_format = Some(select_hardware_format);
        }
        let decoder = context
            .decoder()
            .video()
            .with_context(|| format!("opening the FFmpeg {} hardware decoder", candidate.name))?;
        Ok(Self {
            decoder,
            scaler: None,
            _hardware_format: Some(hardware_format),
            _hardware_name: Some(candidate.name),
            hardware_active: false,
        })
    }

    fn open_software(codec: Codec) -> Result<Self> {
        ffmpeg_ready()?;
        let id = ffmpeg_codec_id(codec)?;
        let decoder_codec = ffmpeg::decoder::find(id)
            .ok_or_else(|| anyhow!("the system FFmpeg has no {id:?} decoder"))?;
        let context = configured_context(decoder_codec);
        let decoder = context
            .decoder()
            .video()
            .with_context(|| format!("opening the FFmpeg {id:?} software decoder"))?;
        Ok(Self {
            decoder,
            scaler: None,
            _hardware_format: None,
            _hardware_name: None,
            hardware_active: false,
        })
    }

    #[cfg(test)]
    fn hardware_active(&self) -> bool {
        self.hardware_active
    }

    #[cfg(test)]
    fn hardware_name(&self) -> Option<&'static str> {
        self._hardware_name
    }

    fn decode(&mut self, payload: &[u8], key: bool) -> Result<Option<DecodedFrame>> {
        let mut packet = ffmpeg::Packet::copy(payload);
        if key {
            packet.set_flags(ffmpeg::codec::packet::Flags::KEY);
        }
        let before = self.drain()?;
        match self.decoder.send_packet(&packet) {
            Ok(()) => {}
            Err(ffmpeg::Error::Other {
                errno: ffmpeg::error::EAGAIN,
            }) => {
                // A frame-threaded decoder may need its pending output consumed first.
                let pending = self.drain()?.or(before);
                self.decoder
                    .send_packet(&packet)
                    .context("feeding the FFmpeg video decoder")?;
                return Ok(self.drain()?.or(pending));
            }
            Err(error) => return Err(error).context("feeding the FFmpeg video decoder"),
        }
        Ok(self.drain()?.or(before))
    }

    fn drain(&mut self) -> Result<Option<DecodedFrame>> {
        let mut latest = None;
        loop {
            let mut decoded = ffmpeg::frame::Video::empty();
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => latest = Some(self.convert(&decoded)?),
                Err(
                    ffmpeg::Error::Other {
                        errno: ffmpeg::error::EAGAIN,
                    }
                    | ffmpeg::Error::Eof,
                ) => break,
                Err(error) => return Err(error).context("receiving an FFmpeg video frame"),
            }
        }
        Ok(latest)
    }

    fn convert(&mut self, decoded: &ffmpeg::frame::Video) -> Result<DecodedFrame> {
        let software;
        let decoded = if is_hardware_pixel_format(decoded.format()) {
            self.hardware_active = true;
            software = transfer_hardware_frame(decoded)?;
            &software
        } else {
            decoded
        };
        self.convert_software(decoded)
    }

    fn convert_software(&mut self, decoded: &ffmpeg::frame::Video) -> Result<DecodedFrame> {
        let (source, width, height) = (decoded.format(), decoded.width(), decoded.height());
        if width == 0 || height == 0 {
            bail!("FFmpeg decoded an empty video frame");
        }
        let recreate = self.scaler.as_ref().is_none_or(|scaler| {
            scaler.source != source || scaler.width != width || scaler.height != height
        });
        if recreate {
            self.scaler = Some(Scaler {
                source,
                width,
                height,
                context: ffmpeg::software::scaling::Context::get(
                    source,
                    width,
                    height,
                    ffmpeg::format::Pixel::RGBA,
                    width,
                    height,
                    ffmpeg::software::scaling::flag::Flags::BILINEAR,
                )
                .context("creating the FFmpeg RGBA converter")?,
            });
        }
        let mut rgba = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::RGBA, width, height);
        self.scaler
            .as_mut()
            .unwrap()
            .context
            .run(decoded, &mut rgba)
            .context("converting the decoded video to RGBA")?;
        let pixels = copy_plane(rgba.data(0), rgba.stride(0), width, height)?;
        Ok(DecodedFrame {
            width,
            height,
            rgba: pixels,
        })
    }
}

#[cfg(target_os = "linux")]
fn ffmpeg_codec_id(codec: Codec) -> Result<ffmpeg::codec::Id> {
    match codec {
        Codec::H264 => Ok(ffmpeg::codec::Id::H264),
        Codec::H265 => Ok(ffmpeg::codec::Id::HEVC),
        Codec::AV1 => Ok(ffmpeg::codec::Id::AV1),
        _ => bail!("FFmpeg was asked to open {codec:?}"),
    }
}

#[cfg(target_os = "linux")]
fn ffmpeg_decoder_name(codec: Codec) -> Result<&'static str> {
    match codec {
        Codec::H264 => Ok("h264"),
        Codec::H265 => Ok("hevc"),
        Codec::AV1 => Ok("av1"),
        _ => bail!("FFmpeg was asked to open {codec:?}"),
    }
}

#[cfg(target_os = "linux")]
fn configured_context(codec: ffmpeg::Codec) -> ffmpeg::codec::context::Context {
    let mut context = ffmpeg::codec::context::Context::new_with_codec(codec);
    context.set_flags(ffmpeg::codec::Flags::LOW_DELAY);
    context.set_threading(ffmpeg::codec::threading::Config {
        // Frame threading adds one or more frames of latency. Slice threading keeps the
        // remote desktop interactive while still allowing codecs that support it to parallelize.
        kind: ffmpeg::codec::threading::Type::Slice,
        count: 0,
    });
    context
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct HardwareCandidate {
    device_type: ffmpeg::ffi::AVHWDeviceType,
    pixel_format: ffmpeg::ffi::AVPixelFormat,
    name: &'static str,
}

#[cfg(target_os = "linux")]
fn hardware_candidates(codec: ffmpeg::Codec) -> Vec<HardwareCandidate> {
    use ffmpeg::ffi::AVHWDeviceType::*;
    const PREFERENCE: [ffmpeg::ffi::AVHWDeviceType; 5] = [
        AV_HWDEVICE_TYPE_VAAPI,
        AV_HWDEVICE_TYPE_CUDA,
        AV_HWDEVICE_TYPE_QSV,
        AV_HWDEVICE_TYPE_VDPAU,
        AV_HWDEVICE_TYPE_VULKAN,
    ];
    let mut candidates = Vec::new();
    for device_type in PREFERENCE {
        let mut index = 0;
        loop {
            let config = unsafe { ffmpeg::ffi::avcodec_get_hw_config(codec.as_ptr(), index) };
            if config.is_null() {
                break;
            }
            let config = unsafe { &*config };
            if config.methods & ffmpeg::ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
                && config.device_type == device_type
            {
                let name = hardware_device_name(device_type);
                candidates.push(HardwareCandidate {
                    device_type,
                    pixel_format: config.pix_fmt,
                    name,
                });
            }
            index += 1;
        }
    }
    candidates
}

#[cfg(target_os = "linux")]
fn hardware_device_name(device_type: ffmpeg::ffi::AVHWDeviceType) -> &'static str {
    let name = unsafe { ffmpeg::ffi::av_hwdevice_get_type_name(device_type) };
    if name.is_null() {
        return "hardware";
    }
    // FFmpeg returns a process-lifetime static device name.
    unsafe { CStr::from_ptr(name) }
        .to_str()
        .unwrap_or("hardware")
}

#[cfg(target_os = "linux")]
unsafe extern "C" fn select_hardware_format(
    context: *mut ffmpeg::ffi::AVCodecContext,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    unsafe {
        if context.is_null() || formats.is_null() || (*context).opaque.is_null() {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        let requested = *((*context).opaque as *const ffmpeg::ffi::AVPixelFormat);
        let mut current = formats;
        let mut software = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        while *current != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            let format = *current;
            if format == requested {
                return requested;
            }
            let description = ffmpeg::ffi::av_pix_fmt_desc_get(format);
            if !description.is_null()
                && (*description).flags & ffmpeg::ffi::AV_PIX_FMT_FLAG_HWACCEL as u64 == 0
                && software == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE
            {
                software = format;
            }
            current = current.add(1);
        }
        software
    }
}

#[cfg(target_os = "linux")]
fn is_hardware_pixel_format(format: ffmpeg::format::Pixel) -> bool {
    let format: ffmpeg::ffi::AVPixelFormat = format.into();
    let description = unsafe { ffmpeg::ffi::av_pix_fmt_desc_get(format) };
    !description.is_null()
        && unsafe { (*description).flags } & ffmpeg::ffi::AV_PIX_FMT_FLAG_HWACCEL as u64 != 0
}

#[cfg(target_os = "linux")]
fn transfer_hardware_frame(decoded: &ffmpeg::frame::Video) -> Result<ffmpeg::frame::Video> {
    let mut software = ffmpeg::frame::Video::empty();
    let result = unsafe {
        ffmpeg::ffi::av_hwframe_transfer_data(software.as_mut_ptr(), decoded.as_ptr(), 0)
    };
    if result < 0 {
        bail!(
            "transferring the FFmpeg hardware frame failed ({})",
            ffmpeg::Error::from(result)
        );
    }
    Ok(software)
}

#[cfg(target_os = "linux")]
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn converts_limited_range_nv12_to_rgba() {
        // 2x2 neutral black and white; one neutral chroma pair serves all four luma samples.
        let frame = nv12_to_rgba(&[16, 235, 16, 235, 128, 128], 2, 2).unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(&frame.rgba[0..4], &[0, 0, 0, 255]);
        assert_eq!(&frame.rgba[4..8], &[255, 255, 255, 255]);
        assert!(nv12_to_rgba(&[0; 5], 2, 2).is_err());
        assert!(nv12_to_rgba(&[0; 9], 3, 2).is_err());
    }

    /// Optional Windows hardware smoke test. Supply one complete keyframe/access unit produced by
    /// Airhand (or an equivalent Annex-B/OBU encoder) for each codec. The normal test suite does
    /// not require codec extensions or a particular GPU.
    #[test]
    #[ignore]
    #[cfg(target_os = "windows")]
    fn decodes_real_hevc_and_av1_frames_through_media_foundation() {
        if std::env::var_os("AIRHAND_WINDOWS_HW_DECODE_TEST").is_none() {
            return;
        }
        for (codec, variable) in [
            (Codec::H265, "AIRHAND_HEVC_FIXTURE"),
            (Codec::AV1, "AIRHAND_AV1_FIXTURE"),
        ] {
            let path = std::env::var_os(variable)
                .unwrap_or_else(|| panic!("{variable} must point to one encoded keyframe"));
            let packet = std::fs::read(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.to_string_lossy()));
            assert!(
                supported_codecs().contains(&codec),
                "Windows did not expose a configured hardware {codec:?} MFT"
            );
            let mut decoder = VideoDecoder::open(codec).unwrap();
            let mut frame = None;
            for _ in 0..4 {
                frame = decoder.decode(&packet, true).unwrap().or(frame);
            }
            let frame = frame.unwrap_or_else(|| panic!("{codec:?} produced no decoded frame"));
            assert!(frame.width > 0 && frame.height > 0);
            assert_eq!(
                frame.rgba.len(),
                frame.width as usize * frame.height as usize * 4
            );
        }
    }

    /// Optional macOS hardware smoke test. HEVC needs one complete Annex-B keyframe/access unit
    /// including VPS/SPS/PPS; AV1 needs one low-overhead temporal unit with a Sequence Header OBU.
    #[test]
    #[ignore]
    #[cfg(target_os = "macos")]
    fn decodes_real_hevc_and_av1_frames_through_video_toolbox() {
        if std::env::var_os("AIRHAND_MACOS_HW_DECODE_TEST").is_none() {
            return;
        }
        for (codec, variable) in [
            (Codec::H265, "AIRHAND_HEVC_FIXTURE"),
            (Codec::AV1, "AIRHAND_AV1_FIXTURE"),
        ] {
            let path = std::env::var_os(variable)
                .unwrap_or_else(|| panic!("{variable} must point to one encoded keyframe"));
            let packet = std::fs::read(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.to_string_lossy()));
            assert!(
                supported_codecs().contains(&codec),
                "macOS did not expose a hardware {codec:?} decoder"
            );
            let mut decoder = VideoDecoder::open(codec).unwrap();
            let mut frame = None;
            for _ in 0..4 {
                frame = decoder.decode(&packet, true).unwrap().or(frame);
            }
            let frame = frame.unwrap_or_else(|| panic!("{codec:?} produced no decoded frame"));
            assert!(frame.width > 0 && frame.height > 0);
            assert_eq!(
                frame.rgba.len(),
                frame.width as usize * frame.height as usize * 4
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "linux")]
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
            let mut decoder = gst::Decoder::open(codec).unwrap();
            let frame = decoder
                .decode(&output.stdout, true)
                .unwrap()
                .unwrap_or_else(|| panic!("{codec:?} produced no decoded frame"));
            assert_eq!((frame.width, frame.height), (64, 48));
            assert_eq!(frame.rgba.len(), 64 * 48 * 4);
            assert!(frame.rgba.chunks_exact(4).any(|pixel| pixel[..3] != [0; 3]));
        }
    }

    /// Optional hardware smoke test. It is ignored because CI runners commonly have no GPU;
    /// setting AIRHAND_HW_DECODE_TEST makes an explicit local run fail rather than silently skip.
    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn decodes_real_hevc_and_av1_frames_through_a_hardware_device() {
        if std::env::var_os("AIRHAND_HW_DECODE_TEST").is_none() {
            return;
        }
        for (codec, encoder, muxer, extra) in [
            (
                Codec::H265,
                "libx265",
                "hevc",
                vec!["-x265-params", "log-level=error:keyint=30:bframes=0"],
            ),
            (
                Codec::AV1,
                "libaom-av1",
                "obu",
                vec!["-cpu-used", "8", "-g", "30"],
            ),
        ] {
            let mut command = std::process::Command::new("ffmpeg");
            command.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=192x128:rate=5",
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

            let mut decoder = FfmpegDecoder::open_hardware(codec).unwrap_or_else(|error| {
                panic!("open an FFmpeg {codec:?} hardware decoder: {error:#}")
            });
            let device = decoder.hardware_name().expect("hardware device name");
            let mut frame = None;
            for _ in 0..3 {
                frame = decoder.decode(&output.stdout, true).unwrap().or(frame);
            }
            let frame =
                frame.unwrap_or_else(|| panic!("{codec:?} hardware decoder produced no frame"));
            assert_eq!((frame.width, frame.height), (192, 128));
            assert!(
                decoder.hardware_active(),
                "{device} returned only software {codec:?} frames"
            );
        }
    }
}
