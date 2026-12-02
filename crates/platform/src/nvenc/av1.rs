//! What is specific to AV1 in the NVENC backend (safe code, no FFI here): the level and tier for a picture size,
//! frame rate and bitrate, splitting the encoder's output into OBUs (temporal delimiters are left out
//! of MP4 samples), and the `av1C` record.
//!
//! The level is chosen here rather than left to the encoder, for the reason HEVC's is (see
//! `hevc::main_tier_level`): the record must say it before the first picture has come out, and an
//! encoder left to itself may pick a tier many hardware decoders refuse. The limits are the ones of
//! the AV1 specification's Annex A (`MaxPicSize`, `MaxHSize`, `MaxVSize`, `MaxDisplayRate`, and the
//! Main and High tier `MaxBitrate`).

use filmcraft_isobmff::Av1Config;

/// One row of Annex A: `seq_level_idx`, `MaxPicSize`, `MaxHSize`, `MaxVSize`, `MaxDisplayRate`,
/// Main tier and High tier bitrate in kbit/s (0: the level has no High tier).
const LEVELS: [(u8, u64, u64, u64, u64, u64, u64); 14] = [
    (0, 147_456, 2_048, 1_152, 4_423_680, 1_500, 0),
    (1, 278_784, 2_816, 1_584, 8_363_520, 3_000, 0),
    (4, 665_856, 4_352, 2_448, 19_975_680, 6_000, 0),
    (5, 1_065_024, 5_504, 3_096, 31_950_720, 10_000, 0),
    (8, 2_359_296, 6_144, 3_456, 70_778_880, 12_000, 30_000),
    (9, 2_359_296, 6_144, 3_456, 141_557_760, 20_000, 50_000),
    (12, 8_912_896, 8_192, 4_352, 267_386_880, 30_000, 100_000),
    (13, 8_912_896, 8_192, 4_352, 534_773_760, 40_000, 160_000),
    (14, 8_912_896, 8_192, 4_352, 1_069_547_520, 60_000, 240_000),
    (15, 8_912_896, 8_192, 4_352, 1_069_547_520, 60_000, 240_000),
    (16, 35_651_584, 16_384, 8_704, 1_069_547_520, 60_000, 240_000),
    (17, 35_651_584, 16_384, 8_704, 2_139_095_040, 100_000, 480_000),
    (18, 35_651_584, 16_384, 8_704, 4_278_190_080, 160_000, 800_000),
    (19, 35_651_584, 16_384, 8_704, 4_278_190_080, 160_000, 800_000),
];

/// The lowest level (`seq_level_idx`, 13 is 5.1) that takes `width × height` pictures at `fps` and a
/// peak bitrate of `max_kbps` in the Main tier, else the lowest that does in the High tier (`true`).
/// `None` when no level does.
pub fn level_for(width: u32, height: u32, fps: (u32, u32), max_kbps: u32) -> Option<(u8, bool)> {
    if fps.1 == 0 {
        return None;
    }
    let (w, h) = (u64::from(width), u64::from(height));
    let ps = w.checked_mul(h)?;
    let rate = ps.checked_mul(u64::from(fps.0))?.div_ceil(u64::from(fps.1));
    let fits = |row: &&(u8, u64, u64, u64, u64, u64, u64)| ps <= row.1 && w <= row.2 && h <= row.3 && rate <= row.4;
    let kbps = u64::from(max_kbps);
    LEVELS
        .iter()
        .filter(fits)
        .find(|r| kbps <= r.5)
        .map(|r| (r.0, false))
        .or_else(|| LEVELS.iter().filter(fits).find(|r| r.6 != 0 && kbps <= r.6).map(|r| (r.0, true)))
}

/// The OBU types this module tells apart.
const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;

/// An encoder packet as one MP4 sample (ISO/IEC 14496-12 with the AV1-ISOBMFF binding): the OBUs without the temporal delimiter (ISO BMFF carries
/// the time in the container), and whether it holds a sequence header (the encoder repeats it with
/// every key frame, so that is what a sync sample is). An error for OBUs that do not parse.
pub fn sample_from_packet(data: &[u8]) -> Result<(Vec<u8>, bool), String> {
    let mut out = Vec::with_capacity(data.len());
    let mut sequence_header = false;
    for (kind, obu) in split_obus(data)? {
        match kind {
            OBU_TEMPORAL_DELIMITER => {}
            OBU_SEQUENCE_HEADER => {
                sequence_header = true;
                out.extend_from_slice(obu);
            }
            _ => out.extend_from_slice(obu),
        }
    }
    Ok((out, sequence_header))
}

/// The OBUs of a low-overhead bitstream (each with its size field), as (type, bytes with header).
pub fn split_obus(data: &[u8]) -> Result<Vec<(u8, &[u8])>, String> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        let header = data[at];
        let kind = (header >> 3) & 0xf;
        let (extension, has_size) = (header & 0x4 != 0, header & 0x2 != 0);
        let mut p = at + 1 + usize::from(extension);
        let end = if has_size {
            let (size, used) = leb128(data.get(p..).unwrap_or_default()).ok_or("an AV1 OBU with a bad size field")?;
            p += used;
            p.checked_add(usize::try_from(size).map_err(|_| "an AV1 OBU longer than memory")?).ok_or("an AV1 OBU longer than memory")?
        } else {
            data.len()
        };
        if end > data.len() || p > end {
            return Err("an AV1 OBU runs past the end of its packet".into());
        }
        out.push((kind, &data[at..end]));
        at = end;
    }
    Ok(out)
}

/// An unsigned LEB128 value (at most 8 bytes, as AV1 allows) and the bytes it took.
fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (i, b) in data.iter().take(8).enumerate() {
        value |= u64::from(b & 0x7f) << (i * 7);
        if b & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// The `av1C` record of a Main profile 4:2:0 stream. `sequence_header` (the encoder's, when it can
/// say it before the first picture) goes in as configuration OBUs when it is one sequence header OBU.
pub fn av1_config(level: u8, high_tier: bool, ten_bit: bool, sequence_header: Option<&[u8]>) -> Av1Config {
    let config_obus = sequence_header
        .and_then(|d| split_obus(d).ok())
        .map(|obus| obus.into_iter().filter(|(k, _)| *k != OBU_TEMPORAL_DELIMITER).collect::<Vec<_>>())
        .filter(|obus| matches!(obus.as_slice(), [(OBU_SEQUENCE_HEADER, _)]))
        .map(|obus| obus[0].1.to_vec())
        .unwrap_or_default();
    Av1Config {
        seq_profile: 0,
        seq_level_idx_0: level,
        seq_tier_0: high_tier,
        high_bitdepth: ten_bit,
        twelve_bit: false,
        monochrome: false,
        chroma_subsampling_x: true,
        chroma_subsampling_y: true,
        chroma_sample_position: 0,
        initial_presentation_delay_minus_one: None,
        config_obus,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_follow_the_picture_rate_and_bitrate() {
        // 4K60 needs level 5.1 (13) for its display rate; 50 Mbps does not fit that level's Main tier
        // (40 Mbps), so the next level that does is 5.2 (14), and 75 Mbps needs 6.1 (17)
        assert_eq!(level_for(3840, 2160, (60, 1), 30_000), Some((13, false)));
        assert_eq!(level_for(3840, 2160, (60, 1), 50_000), Some((14, false)));
        assert_eq!(level_for(3840, 2160, (60, 1), 75_000), Some((17, false)));
        // 1080p30 at a streaming bitrate: level 4.0
        assert_eq!(level_for(1920, 1080, (30, 1), 8_000), Some((8, false)));
        // a bitrate above a level's Main tier limit moves up to the level whose limit takes it
        assert_eq!(level_for(1920, 1080, (30, 1), 25_000), Some((12, false)));
        assert_eq!(level_for(1920, 1080, (60, 1), 15_000), Some((9, false)));
        // only a bitrate above every Main tier limit takes the High tier
        assert_eq!(level_for(3840, 2160, (60, 1), 700_000), Some((18, true)));
        // nothing takes it
        assert_eq!(level_for(3840, 2160, (60, 1), 4_000_000), None);
        assert_eq!(level_for(40_000, 40_000, (60, 1), 1_000), None);
        assert_eq!(level_for(1920, 1080, (30, 0), 1_000), None);
    }

    #[test]
    fn a_packet_loses_its_temporal_delimiter_and_a_sequence_header_marks_a_key_frame() {
        // temporal delimiter (type 2, size 0), sequence header (type 1, 2 bytes), frame (type 6, 3 bytes)
        let key = [0x12, 0x00, 0x0a, 0x02, 0xaa, 0xbb, 0x32, 0x03, 1, 2, 3];
        assert_eq!(sample_from_packet(&key).unwrap(), (vec![0x0a, 0x02, 0xaa, 0xbb, 0x32, 0x03, 1, 2, 3], true));
        let inter = [0x12, 0x00, 0x32, 0x03, 4, 5, 6];
        assert_eq!(sample_from_packet(&inter).unwrap(), (vec![0x32, 0x03, 4, 5, 6], false));
        // a size field of several bytes (200) and an OBU extension byte
        let mut long = vec![0x32 | 0x4, 0x00, 0xc8, 0x01];
        long.extend(std::iter::repeat_n(7u8, 200));
        assert_eq!(sample_from_packet(&long).unwrap().0, long);
    }

    #[test]
    fn hostile_packets_are_errors_not_panics() {
        assert!(sample_from_packet(&[0x32, 0x09, 1]).is_err(), "runs past the end");
        assert!(sample_from_packet(&[0x32, 0x80]).is_err(), "unfinished size");
        assert!(sample_from_packet(&[0x32, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]).is_err(), "size field over 8 bytes or past the end");
        assert!(sample_from_packet(&[0x34]).is_err(), "an extension byte missing");
        assert!(sample_from_packet(&[]).unwrap().0.is_empty());
    }

    #[test]
    fn the_record_says_what_the_stream_is() {
        let c = av1_config(13, false, true, None);
        assert_eq!((c.seq_profile, c.seq_level_idx_0, c.seq_tier_0, c.high_bitdepth, c.twelve_bit), (0, 13, false, true, false));
        assert!(c.chroma_subsampling_x && c.chroma_subsampling_y && !c.monochrome && c.config_obus.is_empty());
        // a lone sequence header (after a temporal delimiter) is kept as the configuration OBUs
        let c = av1_config(8, false, false, Some(&[0x12, 0x00, 0x0a, 0x02, 0xaa, 0xbb]));
        assert_eq!(c.config_obus, [0x0a, 0x02, 0xaa, 0xbb]);
        assert!(!c.high_bitdepth);
        // anything else is left out rather than guessed at
        assert!(av1_config(8, false, false, Some(&[0x0a, 0x00, 0x32, 0x00])).config_obus.is_empty());
        assert!(av1_config(8, false, false, Some(&[0x0a])).config_obus.is_empty());
    }
}
