//! macOS HEVC and AV1 decoding through hardware-only VideoToolbox sessions.

use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};
use std::sync::Mutex;

use airhand_proto::session::Codec;
use anyhow::{Context as _, Result, anyhow, bail};
use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMVideoFormatDescriptionCreate,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms, kCMVideoCodecType_AV1,
    kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTIsHardwareDecodeSupported,
    kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};

use super::{DecodedFrame, av1};

type CallbackResult = Result<DecodedFrame, String>;

pub(super) struct VtDecoder {
    codec: Codec,
    parameters: [Option<Vec<u8>>; 3],
    av1_record: Option<Vec<u8>>,
    format: Option<CFRetained<CMFormatDescription>>,
    session: Option<CFRetained<VTDecompressionSession>>,
    output: Box<Mutex<Option<CallbackResult>>>,
}

impl VtDecoder {
    pub(super) fn available(codec: Codec) -> bool {
        let codec_type = match codec {
            Codec::H265 => kCMVideoCodecType_HEVC,
            Codec::AV1 => kCMVideoCodecType_AV1,
            _ => return false,
        };
        unsafe { VTIsHardwareDecodeSupported(codec_type) }
    }

    pub(super) fn open(codec: Codec) -> Result<Self> {
        if !matches!(codec, Codec::H265 | Codec::AV1) {
            bail!("VideoToolbox {codec:?} decoding is not implemented")
        }
        if !Self::available(codec) {
            bail!("VideoToolbox reports no hardware {codec:?} decoder")
        }
        Ok(Self {
            codec,
            parameters: [None, None, None],
            av1_record: None,
            format: None,
            session: None,
            output: Box::new(Mutex::new(None)),
        })
    }

    pub(super) fn decode(&mut self, payload: &[u8], _key: bool) -> Result<Option<DecodedFrame>> {
        let sample = match self.codec {
            Codec::H265 => self.prepare_hevc_sample(payload)?,
            Codec::AV1 => {
                if let Some(configuration) = av1::configuration(payload)?
                    && self.av1_record.as_deref() != Some(&configuration.record)
                {
                    self.rebuild_av1_session(&configuration)?;
                    self.av1_record = Some(configuration.record);
                }
                self.session.is_some().then_some(payload.to_vec())
            }
            _ => unreachable!("VtDecoder only opens HEVC or AV1"),
        };
        let Some(sample) = sample else {
            return Ok(None);
        };
        self.submit_sample(&sample)
    }

    fn prepare_hevc_sample(&mut self, payload: &[u8]) -> Result<Option<Vec<u8>>> {
        let nals = annex_b_nals(payload);
        let mut changed = false;
        for nal in &nals {
            let Some(&header) = nal.first() else {
                continue;
            };
            let kind = (header >> 1) & 0x3f;
            let slot = match kind {
                32 => Some(0),
                33 => Some(1),
                34 => Some(2),
                _ => None,
            };
            if let Some(slot) = slot
                && self.parameters[slot].as_deref() != Some(*nal)
            {
                self.parameters[slot] = Some((*nal).to_vec());
                changed = true;
            }
        }

        if self.session.is_none() || changed {
            if self.parameters.iter().any(Option::is_none) {
                return Ok(None);
            }
            self.rebuild_hevc_session()?;
        }

        let mut sample_data = Vec::with_capacity(payload.len());
        for nal in nals {
            let kind = nal.first().map_or(0, |byte| (byte >> 1) & 0x3f);
            if matches!(kind, 32..=34) {
                continue;
            }
            let len = u32::try_from(nal.len()).context("HEVC NAL unit is too large")?;
            sample_data.extend_from_slice(&len.to_be_bytes());
            sample_data.extend_from_slice(nal);
        }
        if sample_data.is_empty() {
            return Ok(None);
        }
        Ok(Some(sample_data))
    }

    fn submit_sample(&mut self, sample_data: &[u8]) -> Result<Option<DecodedFrame>> {
        let block = block_buffer(sample_data)?;
        let format = self
            .format
            .as_deref()
            .ok_or_else(|| anyhow!("VideoToolbox format description is missing"))?;
        let sample = sample_buffer(&block, format, sample_data.len())?;
        *self
            .output
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;

        let session = self
            .session
            .as_deref()
            .ok_or_else(|| anyhow!("VideoToolbox session is missing"))?;
        let status = unsafe {
            session.decode_frame(&sample, VTDecodeFrameFlags::empty(), null_mut(), null_mut())
        };
        if status != 0 {
            bail!("VTDecompressionSessionDecodeFrame failed with OSStatus {status}")
        }
        self.output
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
            .transpose()
            .map_err(anyhow::Error::msg)
    }

    fn rebuild_hevc_session(&mut self) -> Result<()> {
        let sets: Vec<&[u8]> = self
            .parameters
            .iter()
            .map(|set| set.as_deref().expect("parameter sets checked above"))
            .collect();
        let mut pointers: Vec<NonNull<u8>> = sets
            .iter()
            .map(|set| NonNull::new(set.as_ptr().cast_mut()).expect("non-empty parameter set"))
            .collect();
        let mut sizes: Vec<usize> = sets.iter().map(|set| set.len()).collect();
        let mut format_ptr: *const CMFormatDescription = null();
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                pointers.len(),
                NonNull::new(pointers.as_mut_ptr()).expect("three parameter sets"),
                NonNull::new(sizes.as_mut_ptr()).expect("three parameter sizes"),
                4,
                None,
                NonNull::from(&mut format_ptr),
            )
        };
        if status != 0 {
            bail!("creating the HEVC format description failed with OSStatus {status}")
        }
        let format = unsafe {
            CFRetained::from_raw(
                NonNull::new(format_ptr.cast_mut())
                    .ok_or_else(|| anyhow!("VideoToolbox returned no format description"))?,
            )
        };
        self.install_session(format)
    }

    fn rebuild_av1_session(&mut self, configuration: &av1::Av1Configuration) -> Result<()> {
        let atom_name = CFString::from_str("av1C");
        let atom_data = unsafe {
            CFData::new(
                None,
                configuration.record.as_ptr(),
                configuration.record.len() as isize,
            )
        }
        .ok_or_else(|| anyhow!("creating the AV1 configuration data failed"))?;
        let atoms = opaque_dictionary(CFDictionary::<CFString, CFType>::from_slices(
            &[&atom_name],
            &[&atom_data],
        ));
        let extensions = opaque_dictionary(CFDictionary::<CFString, CFType>::from_slices(
            &[unsafe { kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms }],
            &[&atoms],
        ));
        let width = i32::try_from(configuration.width).context("AV1 width is too large")?;
        let height = i32::try_from(configuration.height).context("AV1 height is too large")?;
        let mut format_ptr: *const CMFormatDescription = null();
        let status = unsafe {
            CMVideoFormatDescriptionCreate(
                None,
                kCMVideoCodecType_AV1,
                width,
                height,
                Some(&extensions),
                NonNull::from(&mut format_ptr),
            )
        };
        if status != 0 {
            bail!("creating the AV1 format description failed with OSStatus {status}")
        }
        let format = unsafe {
            CFRetained::from_raw(
                NonNull::new(format_ptr.cast_mut())
                    .ok_or_else(|| anyhow!("VideoToolbox returned no AV1 format description"))?,
            )
        };
        self.install_session(format)
    }

    fn install_session(&mut self, format: CFRetained<CMFormatDescription>) -> Result<()> {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
        let yes: &CFType = CFBoolean::new(true);
        let spec = opaque_dictionary(CFDictionary::<CFString, CFType>::from_slices(
            &[unsafe { kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder }],
            &[yes],
        ));
        let bgra = CFNumber::new_i32(kCVPixelFormatType_32BGRA as i32);
        let attributes = opaque_dictionary(CFDictionary::<CFString, CFType>::from_slices(
            &[unsafe { kCVPixelBufferPixelFormatTypeKey }],
            &[&bgra],
        ));
        let callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(on_output),
            decompressionOutputRefCon: (&raw const *self.output).cast_mut().cast(),
        };
        let mut session_ptr: *mut VTDecompressionSession = null_mut();
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                Some(&spec),
                Some(&attributes),
                &callback,
                NonNull::from(&mut session_ptr),
            )
        };
        if status != 0 {
            bail!(
                "creating a hardware {:?} decoder failed with OSStatus {status}",
                self.codec
            )
        }
        let session = unsafe {
            CFRetained::from_raw(
                NonNull::new(session_ptr)
                    .ok_or_else(|| anyhow!("VideoToolbox returned no decoder session"))?,
            )
        };
        self.format = Some(format);
        self.session = Some(session);
        Ok(())
    }
}

impl Drop for VtDecoder {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
    }
}

unsafe extern "C-unwind" fn on_output(
    reference: *mut c_void,
    _source: *mut c_void,
    status: i32,
    _flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _timestamp: objc2_core_media::CMTime,
    _duration: objc2_core_media::CMTime,
) {
    if reference.is_null() {
        return;
    }
    let result = if status != 0 {
        Err(format!("VideoToolbox output failed with OSStatus {status}"))
    } else if image.is_null() {
        Err("VideoToolbox returned no image buffer".into())
    } else {
        copy_bgra(unsafe { &*image.cast::<CVPixelBuffer>() })
    };
    let output = unsafe { &*reference.cast::<Mutex<Option<CallbackResult>>>() };
    *output.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(result);
}

fn copy_bgra(buffer: &CVPixelBuffer) -> CallbackResult {
    let flags = CVPixelBufferLockFlags::ReadOnly;
    let status = unsafe { CVPixelBufferLockBaseAddress(buffer, flags) };
    if status != 0 {
        return Err(format!(
            "locking VideoToolbox output failed with CVReturn {status}"
        ));
    }
    let result = (|| {
        let width = CVPixelBufferGetWidth(buffer);
        let height = CVPixelBufferGetHeight(buffer);
        let stride = CVPixelBufferGetBytesPerRow(buffer);
        let source = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
        if width == 0 || height == 0 || source.is_null() || stride < width * 4 {
            return Err("invalid VideoToolbox BGRA output layout".into());
        }
        let pixels = width
            .checked_mul(height)
            .and_then(|count| count.checked_mul(4))
            .ok_or_else(|| "VideoToolbox output size overflow".to_owned())?;
        let mut rgba = vec![0; pixels];
        for y in 0..height {
            let row = unsafe { std::slice::from_raw_parts(source.add(y * stride), width * 4) };
            let target = &mut rgba[y * width * 4..(y + 1) * width * 4];
            for (src, dst) in row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(target.as_chunks_mut::<4>().0)
            {
                dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
            }
        }
        Ok(DecodedFrame {
            width: width as u32,
            height: height as u32,
            rgba,
        })
    })();
    unsafe { CVPixelBufferUnlockBaseAddress(buffer, flags) };
    result
}

fn block_buffer(bytes: &[u8]) -> Result<CFRetained<CMBlockBuffer>> {
    let mut pointer: *mut CMBlockBuffer = null_mut();
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            null_mut(),
            bytes.len(),
            None,
            null(),
            0,
            bytes.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut pointer),
        )
    };
    if status != 0 {
        bail!("CMBlockBufferCreateWithMemoryBlock failed with OSStatus {status}")
    }
    let block = unsafe {
        CFRetained::from_raw(
            NonNull::new(pointer).ok_or_else(|| anyhow!("CoreMedia returned no block buffer"))?,
        )
    };
    let status = unsafe {
        CMBlockBuffer::replace_data_bytes(
            NonNull::new(bytes.as_ptr().cast_mut().cast())
                .ok_or_else(|| anyhow!("empty HEVC sample"))?,
            &block,
            0,
            bytes.len(),
        )
    };
    if status != 0 {
        bail!("CMBlockBufferReplaceDataBytes failed with OSStatus {status}")
    }
    Ok(block)
}

fn sample_buffer(
    block: &CMBlockBuffer,
    format: &CMFormatDescription,
    size: usize,
) -> Result<CFRetained<CMSampleBuffer>> {
    let mut pointer: *mut CMSampleBuffer = null_mut();
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(block),
            Some(format),
            1,
            0,
            null(),
            1,
            &size,
            NonNull::from(&mut pointer),
        )
    };
    if status != 0 {
        bail!("CMSampleBufferCreateReady failed with OSStatus {status}")
    }
    Ok(unsafe {
        CFRetained::from_raw(
            NonNull::new(pointer).ok_or_else(|| anyhow!("CoreMedia returned no sample buffer"))?,
        )
    })
}

fn opaque_dictionary(
    dictionary: CFRetained<CFDictionary<CFString, CFType>>,
) -> CFRetained<CFDictionary> {
    unsafe { CFRetained::cast_unchecked(dictionary) }
}

fn annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        let code = if data[index..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[index..].starts_with(&[0, 0, 1]) {
            3
        } else {
            index += 1;
            continue;
        };
        starts.push((index, index + code));
        index += code;
    }
    starts
        .iter()
        .enumerate()
        .filter_map(|(position, &(_, body))| {
            let end = starts
                .get(position + 1)
                .map_or(data.len(), |&(start, _)| start);
            (body < end).then_some(&data[body..end])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::annex_b_nals;

    #[test]
    fn splits_three_and_four_byte_annex_b_start_codes() {
        let nals = annex_b_nals(&[0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 2]);
        assert_eq!(nals, [&[0x40, 1][..], &[0x42, 2][..]]);
        assert!(annex_b_nals(&[1, 2, 3]).is_empty());
    }
}
