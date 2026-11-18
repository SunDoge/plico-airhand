//! Windows HEVC/AV1 decoding through hardware Media Foundation transforms.
//!
//! Airhand sends one Annex-B access unit per video packet. The Windows HEVC decoder accepts that
//! shape as `MFVideoFormat_HEVC`; AV1 uses `MFVideoFormat_AV1`. Hardware MFTs are asynchronous, so
//! input and output are driven by their NeedInput/HaveOutput events instead of polling blindly.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use airhand_proto::session::Codec;
use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, Interface};

use super::{DecodedFrame, nv12_to_rgba};

const OUTPUT_FALLBACK_BYTES: u32 = 16 * 1024 * 1024;
const SAMPLE_DURATION_100NS: i64 = 10_000_000 / 120;

fn subtype(codec: Codec) -> Result<GUID> {
    match codec {
        Codec::H265 => Ok(MFVideoFormat_HEVC),
        Codec::AV1 => Ok(MFVideoFormat_AV1),
        _ => bail!("Media Foundation was asked to decode {codec:?}"),
    }
}

fn mf_available() -> bool {
    use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| unsafe {
        LoadLibraryExW(
            windows::core::w!("mfplat.dll"),
            None,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
        .is_ok()
    })
}

fn ensure_init() -> Result<()> {
    static STARTED: OnceLock<bool> = OnceLock::new();
    if !mf_available() {
        bail!("Media Foundation (mfplat.dll) is missing");
    }
    unsafe {
        // COM initialization is per-thread. A pre-existing apartment with another model is fine:
        // the Media Foundation encoder uses the same tolerant policy.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    if *STARTED.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok() }) {
        Ok(())
    } else {
        bail!("MFStartup failed")
    }
}

fn hardware_decoders(codec: Codec) -> Vec<IMFActivate> {
    if ensure_init().is_err() {
        return Vec::new();
    }
    let Ok(subtype) = subtype(codec) else {
        return Vec::new();
    };
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut activations: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        if MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut activations,
            &mut count,
        )
        .is_err()
            || activations.is_null()
        {
            return Vec::new();
        }
        let list = std::slice::from_raw_parts_mut(activations, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(activations.cast()));
        list
    }
}

pub(super) struct MfDecoder {
    activation: IMFActivate,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    need_input: u32,
    have_output: u32,
    provides_samples: bool,
    output_bytes: u32,
    sample_time: i64,
}

impl MfDecoder {
    pub(super) fn available(codec: Codec) -> bool {
        // Enumeration alone can report a registered codec whose activation or media-type
        // negotiation fails. Only advertise formats that can open a real configured transform.
        Self::open(codec).is_ok()
    }

    pub(super) fn open(codec: Codec) -> Result<Self> {
        let mut last = anyhow!("no Windows hardware {codec:?} decoder is installed");
        for activation in hardware_decoders(codec) {
            match unsafe { Self::open_activation(activation.clone(), codec) } {
                Ok(decoder) => return Ok(decoder),
                Err(error) => {
                    unsafe {
                        let _ = activation.ShutdownObject();
                    }
                    last = error;
                }
            }
        }
        Err(last)
    }

    unsafe fn open_activation(activation: IMFActivate, codec: Codec) -> Result<Self> {
        unsafe {
            let transform: IMFTransform = activation
                .ActivateObject()
                .context("activating the Media Foundation decoder")?;
            let attrs = transform.GetAttributes().context("decoder attributes")?;
            let asynchronous = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
            if asynchronous {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .context("unlocking the asynchronous decoder")?;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

            // Decoder media types are configured input first, output second. HEVC packets are one
            // complete Annex-B picture and carry their VPS/SPS/PPS in-band at each keyframe.
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype(codec)?)?;
            if codec == Codec::H265 {
                let _ =
                    input.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32);
            }
            transform
                .SetInputType(0, &input, 0)
                .context("setting the compressed decoder input type")?;
            select_nv12_output(&transform)?;

            let info = transform.GetOutputStreamInfo(0)?;
            let provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            let output_bytes = output_buffer_size(&transform, info.cbSize);

            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let events = if asynchronous {
                Some(transform.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };
            Ok(Self {
                activation,
                transform,
                events,
                need_input: 0,
                have_output: 0,
                provides_samples,
                output_bytes,
                sample_time: 0,
            })
        }
    }

    pub(super) fn decode(&mut self, payload: &[u8], key: bool) -> Result<Option<DecodedFrame>> {
        if payload.is_empty() {
            return Ok(None);
        }
        let sample = self.input_sample(payload, key)?;
        if self.events.is_none() {
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .context("feeding the Media Foundation decoder")?;
            return self.pull_synchronous();
        }

        let deadline = Instant::now() + Duration::from_millis(1_500);
        let mut latest = self.drain_announced_output()?;
        while self.need_input == 0 {
            self.pump(deadline)?;
            latest = self.drain_announced_output()?.or(latest);
        }
        self.need_input -= 1;
        unsafe { self.transform.ProcessInput(0, &sample, 0) }
            .context("feeding the asynchronous Media Foundation decoder")?;

        // Wait for one response to this input. A decoder may request another packet before it can
        // produce a frame (parameter-set/reordering state); a later packet will drain that output.
        loop {
            self.pump(deadline)?;
            if self.have_output != 0 {
                latest = self.drain_announced_output()?.or(latest);
                if latest.is_some() {
                    return Ok(latest);
                }
            }
            if self.need_input != 0 {
                return Ok(latest);
            }
        }
    }

    fn input_sample(&mut self, payload: &[u8], key: bool) -> Result<IMFSample> {
        unsafe {
            let size = u32::try_from(payload.len()).context("compressed frame is too large")?;
            let buffer = MFCreateMemoryBuffer(size)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            std::ptr::copy_nonoverlapping(payload.as_ptr(), target, payload.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(size)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.sample_time)?;
            sample.SetSampleDuration(SAMPLE_DURATION_100NS)?;
            self.sample_time = self.sample_time.saturating_add(SAMPLE_DURATION_100NS);
            if key {
                let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
                let _ = sample.SetUINT32(&MFSampleExtension_Discontinuity, 1);
            }
            Ok(sample)
        }
    }

    fn pump(&mut self, deadline: Instant) -> Result<()> {
        let events = self.events.as_ref().expect("asynchronous decoder");
        loop {
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let kind = unsafe { event.GetType()? } as i32;
                    if kind == METransformNeedInput.0 {
                        self.need_input = self.need_input.saturating_add(1);
                    } else if kind == METransformHaveOutput.0 {
                        self.have_output = self.have_output.saturating_add(1);
                    } else if let Ok(status) = unsafe { event.GetStatus() }
                        && status.is_err()
                    {
                        bail!("the Media Foundation decoder reported {status:?}");
                    }
                    return Ok(());
                }
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() >= deadline {
                        bail!("the Media Foundation decoder did not respond in time");
                    }
                    std::thread::sleep(Duration::from_micros(250));
                }
                Err(error) => return Err(anyhow!("reading a decoder event: {error}")),
            }
        }
    }

    fn drain_announced_output(&mut self) -> Result<Option<DecodedFrame>> {
        let mut latest = None;
        while self.have_output != 0 {
            self.have_output -= 1;
            latest = self.pull()?.or(latest);
        }
        Ok(latest)
    }

    fn pull_synchronous(&mut self) -> Result<Option<DecodedFrame>> {
        let mut latest = None;
        while let Some(frame) = self.pull()? {
            latest = Some(frame);
        }
        Ok(latest)
    }

    fn pull(&mut self) -> Result<Option<DecodedFrame>> {
        for _ in 0..3 {
            let sample = if self.provides_samples {
                None
            } else {
                unsafe {
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&MFCreateMemoryBuffer(self.output_bytes)?)?;
                    Some(sample)
                }
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut output[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut output[0].pEvents) });
            match result {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    select_nv12_output(&self.transform)?;
                    let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
                    self.provides_samples = info.dwFlags
                        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                            as u32
                        != 0;
                    self.output_bytes = output_buffer_size(&self.transform, info.cbSize);
                    if self.events.is_some() {
                        return Ok(None);
                    }
                    continue;
                }
                Err(error) => bail!("Media Foundation ProcessOutput failed: {error}"),
            }
            let Some(sample) = sample else {
                return Ok(None);
            };
            return self.read_sample(&sample).map(Some);
        }
        bail!("the Media Foundation decoder keeps changing its output format")
    }

    fn read_sample(&self, sample: &IMFSample) -> Result<DecodedFrame> {
        unsafe {
            let media_type = self.transform.GetOutputCurrentType(0)?;
            let subtype = media_type.GetGUID(&MF_MT_SUBTYPE)?;
            if subtype != MFVideoFormat_NV12 {
                bail!("the Media Foundation decoder returned a non-NV12 frame")
            }
            let (width, height) = unpack_size(media_type.GetUINT64(&MF_MT_FRAME_SIZE)?)?;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let bytes = copy_buffer(&buffer)?;
            nv12_to_rgba(&bytes, width, height)
        }
    }
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activation.ShutdownObject();
        }
    }
}

fn select_nv12_output(transform: &IMFTransform) -> Result<()> {
    for index in 0..128 {
        let media_type = match unsafe { transform.GetOutputAvailableType(0, index) } {
            Ok(media_type) => media_type,
            Err(error) if error.code() == MF_E_NO_MORE_TYPES => break,
            Err(error) => return Err(error).context("enumerating decoder output types"),
        };
        if unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
            unsafe { transform.SetOutputType(0, &media_type, 0) }
                .context("selecting the decoder's NV12 output")?;
            return Ok(());
        }
    }
    bail!("the Windows hardware decoder exposes no NV12 output")
}

fn output_buffer_size(transform: &IMFTransform, reported: u32) -> u32 {
    let dimensions = unsafe { transform.GetOutputCurrentType(0) }
        .ok()
        .and_then(|media_type| unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok())
        .and_then(|packed| unpack_size(packed).ok())
        .map(|(width, height)| width.saturating_mul(height).saturating_mul(3) / 2)
        .unwrap_or_default();
    let required = reported.max(dimensions);
    if required == 0 {
        OUTPUT_FALLBACK_BYTES
    } else {
        required
    }
}

fn unpack_size(packed: u64) -> Result<(u32, u32)> {
    let width = (packed >> 32) as u32;
    let height = packed as u32;
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        bail!("the Media Foundation decoder returned an invalid {width}x{height} frame")
    }
    Ok((width, height))
}

unsafe fn copy_buffer(buffer: &IMFMediaBuffer) -> Result<Vec<u8>> {
    unsafe {
        if let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>() {
            let mut bytes = vec![0; buffer_2d.GetContiguousLength()? as usize];
            buffer_2d.ContiguousCopyTo(&mut bytes)?;
            return Ok(bytes);
        }
        let mut data = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}
