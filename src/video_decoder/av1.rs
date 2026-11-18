//! AV1 low-overhead bitstream configuration used by VideoToolbox.

use anyhow::{Context as _, Result};
use oxideav_bitstream::av1::{
    Av1SequenceHeader, OBU_SEQUENCE_HEADER, parse_sequence_header, read_obu,
};

pub(super) struct Av1Configuration {
    pub record: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

pub(super) fn configuration(packet: &[u8]) -> Result<Option<Av1Configuration>> {
    let mut offset = 0;
    while offset < packet.len() {
        let (header, payload_start, payload_end, next) = read_obu(packet, offset)
            .map_err(anyhow::Error::msg)
            .context("parsing AV1 OBU framing")?;
        if header.obu_type == OBU_SEQUENCE_HEADER {
            let sequence = parse_sequence_header(&packet[payload_start..payload_end])
                .map_err(anyhow::Error::msg)
                .context("parsing AV1 sequence header")?;
            return Ok(Some(Av1Configuration {
                record: build_record(&sequence, &packet[offset..next]),
                width: sequence.max_frame_width(),
                height: sequence.max_frame_height(),
            }));
        }
        offset = next;
    }
    Ok(None)
}

fn build_record(sequence: &Av1SequenceHeader, sequence_obu: &[u8]) -> Vec<u8> {
    let color = &sequence.color_config;
    let mut record = Vec::with_capacity(4 + sequence_obu.len());
    // marker=1, version=1.
    record.push(0x81);
    record.push(((sequence.seq_profile & 0x07) << 5) | (sequence.seq_level_idx_0 & 0x1f));
    let high_bitdepth = u8::from(color.bit_depth > 8);
    let twelve_bit = u8::from(color.bit_depth == 12);
    record.push(
        (u8::from(sequence.seq_tier_0) << 7)
            | (high_bitdepth << 6)
            | (twelve_bit << 5)
            | (u8::from(color.monochrome) << 4)
            | (u8::from(color.subsampling_x) << 3)
            | (u8::from(color.subsampling_y) << 2)
            | (color.chroma_sample_position & 0x03),
    );
    record.push(
        sequence
            .initial_display_delay_minus_1
            .map_or(0, |delay| 0x10 | (delay & 0x0f)),
    );
    // The AOM binding requires the Sequence Header OBU to be first in configOBUs.
    record.extend_from_slice(sequence_obu);
    record
}

#[cfg(test)]
mod tests {
    use oxideav_bitstream::av1::{
        Av1ColorConfig, Av1SequenceHeader, OBU_SEQUENCE_HEADER, ObuHeader, write_obu,
        write_sequence_header,
    };

    use super::configuration;

    #[test]
    fn creates_av1c_from_a_sequence_header_obu() {
        let sequence = Av1SequenceHeader {
            seq_profile: 1,
            still_picture: true,
            reduced_still_picture_header: true,
            seq_level_idx_0: 5,
            frame_width_bits: 10,
            frame_height_bits: 10,
            max_frame_width_minus_1: 511,
            max_frame_height_minus_1: 287,
            seq_force_screen_content_tools: 2,
            seq_force_integer_mv: 2,
            enable_cdef: true,
            color_config: Av1ColorConfig {
                bit_depth: 8,
                subsampling_x: false,
                subsampling_y: false,
                separate_uv_delta_q: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let payload = write_sequence_header(&sequence).unwrap();
        let mut packet = vec![0x12, 0]; // Temporal delimiter OBU.
        let start = packet.len();
        write_obu(
            &mut packet,
            ObuHeader {
                obu_type: OBU_SEQUENCE_HEADER,
                extension_flag: false,
                has_size_field: true,
                temporal_id: 0,
                spatial_id: 0,
            },
            &payload,
        )
        .unwrap();

        let config = configuration(&packet).unwrap().unwrap();
        assert_eq!((config.width, config.height), (512, 288));
        assert_eq!(config.record[0], 0x81);
        assert_eq!(config.record[1], (1 << 5) | 5);
        assert_eq!(&config.record[4..], &packet[start..]);
    }

    #[test]
    fn rejects_malformed_obu_framing_and_accepts_packets_without_a_sequence_header() {
        assert!(configuration(&[0x12, 0]).unwrap().is_none());
        assert!(configuration(&[0x0a, 99, 1]).is_err());
    }
}
