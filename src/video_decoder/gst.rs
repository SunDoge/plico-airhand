//! Packet-oriented GStreamer decode for desktop sessions.

use super::{DecodedFrame, copy_plane};
use airhand_proto::session::Codec;
use anyhow::{Context as _, Result, bail};
use gst::{ClockTime, prelude::*};
use gstreamer as gst;
use gstreamer_app as app;
use gstreamer_video::{VideoFrameExt, VideoFrameRef, VideoInfo};
use std::sync::OnceLock;

pub(super) struct Decoder {
    pub(super) codec: Codec,
    factory: &'static str,
    pipeline: gst::Pipeline,
    input: app::AppSrc,
    output: app::AppSink,
    bus: gst::Bus,
    timestamp: u64,
    seen_frame: bool,
}

impl Decoder {
    pub(super) fn open(codec: Codec) -> Result<Self> {
        Self::open_with(codec, false)
    }

    pub(super) fn open_software(codec: Codec) -> Result<Self> {
        Self::open_with(codec, true)
    }

    fn open_with(codec: Codec, software_only: bool) -> Result<Self> {
        static INITIALIZED: OnceLock<Result<(), String>> = OnceLock::new();
        if let Err(error) = INITIALIZED.get_or_init(|| gst::init().map_err(|e| e.to_string())) {
            bail!("initializing GStreamer: {error}");
        }
        let (media, stream_format, alignment, parser, software): (_, _, _, _, &[&str]) = match codec
        {
            Codec::H264 => (
                "video/x-h264",
                "byte-stream",
                "au",
                "h264parse",
                &["avdec_h264"],
            ),
            Codec::H265 => (
                "video/x-h265",
                "byte-stream",
                "au",
                "h265parse",
                &["avdec_h265"],
            ),
            Codec::AV1 | Codec::AV1High => (
                "video/x-av1",
                "obu-stream",
                "tu",
                "av1parse",
                &["dav1ddec", "av1dec"],
            ),
            Codec::Unknown(value) => bail!("unknown video codec {value}"),
        };
        // Only try hardware for 4:2:0. True color must retain every chroma sample.
        let hardware: &[&str] = match codec {
            #[cfg(target_os = "linux")]
            Codec::H264 => &["vah264dec", "nvh264dec"],
            #[cfg(target_os = "linux")]
            Codec::H265 => &["vah265dec", "nvh265dec"],
            #[cfg(target_os = "linux")]
            Codec::AV1 => &["vaav1dec", "nvav1dec"],
            #[cfg(target_os = "windows")]
            Codec::H264 => &["d3d11h264dec", "d3d12h264dec"],
            #[cfg(target_os = "windows")]
            Codec::H265 => &["d3d11h265dec", "d3d12h265dec"],
            #[cfg(target_os = "windows")]
            Codec::AV1 => &["d3d11av1dec", "d3d12av1dec"],
            #[cfg(target_os = "macos")]
            Codec::H264 | Codec::H265 | Codec::AV1 => &["vtdec_hw"],
            _ => &[],
        };
        let caps = gst::Caps::builder(media)
            .field("stream-format", stream_format)
            .field("alignment", alignment)
            .build();
        hardware
            .iter()
            .copied()
            .filter(|_| !software_only)
            .chain(software.iter().copied())
            .find_map(|factory| Self::with_factory(codec, &caps, parser, factory).ok())
            .with_context(|| format!("no usable GStreamer {codec:?} decoder pipeline"))
    }

    pub(super) fn is_hardware(&self) -> bool {
        !matches!(
            self.factory,
            "avdec_h264" | "avdec_h265" | "av1dec" | "dav1ddec"
        )
    }

    fn with_factory(
        codec: Codec,
        caps: &gst::Caps,
        parser: &'static str,
        factory: &'static str,
    ) -> Result<Self> {
        let pipeline = gst::Pipeline::new();
        let input = app::AppSrc::builder()
            .caps(caps)
            .format(gst::Format::Time)
            .is_live(true)
            .max_buffers(2)
            .build();
        let parser = gst::ElementFactory::make(parser).build()?;
        let decoder = gst::ElementFactory::make(factory).build()?;
        // Frame-threaded software decode can leave a single desktop update
        // waiting for packets that may never arrive.
        if decoder.has_property("max-threads", Some(i32::static_type())) {
            decoder.set_property("max-threads", 1_i32);
        }
        if decoder.has_property("max-frame-delay", Some(i32::static_type())) {
            decoder.set_property("max-frame-delay", 1_i32);
        }
        let convert = gst::ElementFactory::make("videoconvert").build()?;
        let output = app::AppSink::builder()
            .caps(
                &gst::Caps::builder("video/x-raw")
                    .field("format", "RGBA")
                    .build(),
            )
            .sync(false)
            .async_(false)
            .max_buffers(2)
            .build();
        let elements = [
            input.upcast_ref(),
            &parser,
            &decoder,
            &convert,
            output.upcast_ref(),
        ];
        pipeline.add_many(elements)?;
        gst::Element::link_many(&elements[..3])?;
        if codec == Codec::AV1High {
            decoder.link_filtered(
                &convert,
                &gst::Caps::builder("video/x-raw")
                    .field("format", "Y444")
                    .build(),
            )?;
        } else {
            decoder.link(&convert)?;
        }
        convert.link(&output)?;
        let bus = pipeline
            .bus()
            .context("getting the GStreamer decoder bus")?;
        if let Err(error) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(error).context("starting the GStreamer decoder");
        }
        Ok(Self {
            codec,
            factory,
            pipeline,
            input,
            output,
            bus,
            timestamp: 0,
            seen_frame: false,
        })
    }

    pub(super) fn decode(&mut self, payload: &[u8], key: bool) -> Result<Option<DecodedFrame>> {
        if payload.is_empty() || (!self.seen_frame && !key) {
            return Ok(None);
        }
        let mut buffer = gst::Buffer::from_slice(payload.to_vec());
        let packet = buffer.get_mut().expect("new GStreamer buffer is writable");
        let pts = ClockTime::from_mseconds(self.timestamp);
        self.timestamp += 1;
        packet.set_pts(pts);
        packet.set_dts(pts);
        if !key {
            packet.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        self.input
            .push_buffer(buffer)
            .context("sending a video access unit to GStreamer")?;

        // The sender uses low-latency encoders. Each complete access unit
        // must be able to produce a frame before a quiet desktop sends again.
        let timeout = if self.seen_frame { 100 } else { 350 };
        let sample = self
            .output
            .try_pull_sample(ClockTime::from_mseconds(timeout));
        while let Some(message) = self.bus.pop() {
            if let gst::MessageView::Error(error) = message.view() {
                bail!("{}: {}", self.factory, error.error());
            }
        }
        let Some(sample) = sample else {
            bail!(
                "{} did not decode the submitted access unit within {timeout} ms",
                self.factory
            );
        };
        let buffer = sample
            .buffer()
            .context("GStreamer video sample has no buffer")?;
        let caps = sample
            .caps()
            .context("GStreamer video sample has no format")?;
        let info = VideoInfo::from_caps(caps)?;
        let frame = VideoFrameRef::from_buffer_ref_readable(buffer, &info)?;
        let stride = usize::try_from(frame.plane_stride()[0]).context("negative RGBA stride")?;
        let rgba = copy_plane(frame.plane_data(0)?, stride, frame.width(), frame.height())?;
        if !self.seen_frame && std::env::var_os("PLICO_VIDEO_DEBUG").is_some() {
            eprintln!("GStreamer decoded {:?} with {}", self.codec, self.factory);
        }
        self.seen_frame = true;
        Ok(Some(DecodedFrame {
            width: frame.width(),
            height: frame.height(),
            rgba,
        }))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
