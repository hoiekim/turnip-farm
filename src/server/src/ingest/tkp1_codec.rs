//! TKP1 decoding (ported from `src/ingest/tkp1-codec.ts`, POSE_FORMAT.md):
//! the header, frame layout and gap rule. No imports and no
//! runtime-specific APIs, so the farm's ingest worker (through `tkp1.rs`)
//! and the web client's pose player decode with the same code.

use std::fmt;

pub const TKP1_MAGIC: &[u8; 4] = b"TKP1";
pub const TKP1_VERSION: u16 = 1;
pub const TKP1_KEYPOINT_COUNT: u16 = 17;
pub const TKP1_HEADER_BYTES: usize = 24;
/// 17 keypoints × (x, y, confidence) f32 = 204 bytes per frame.
pub const TKP1_FRAME_BYTES: usize = TKP1_KEYPOINT_COUNT as usize * 3 * 4;
pub const CANONICAL_HZ: f32 = 10.0;
/// The client analysis range the farm accepts (BACKEND_DESIGN.md §7.3,
/// POST /api/sources validation).
pub const MIN_SOURCE_HZ: f32 = 1.0;
pub const MAX_SOURCE_HZ: f32 = 30.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tkp1Error(pub String);

impl Tkp1Error {
    pub fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

impl fmt::Display for Tkp1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid TKP1 blob: {}", self.0)
    }
}

impl std::error::Error for Tkp1Error {}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedTkp1 {
    pub frame_count: usize,
    /// As-sent analysis rate, provenance only (f32 header field).
    pub source_sample_rate_hz: f32,
    /// `frame_count` × 204 raw frame bytes, in source order. A gap frame
    /// is 204 zero bytes.
    pub frames: Vec<Vec<u8>>,
}

fn read_f32_le(bytes: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// A frame is missing iff all 17 confidence values are exactly 0.0f
/// (POSE_FORMAT.md §7 decoder rule).
pub fn is_gap_frame(frame: &[u8]) -> bool {
    debug_assert_eq!(frame.len(), TKP1_FRAME_BYTES);
    for k in 0..TKP1_KEYPOINT_COUNT as usize {
        if read_f32_le(frame, k * 12 + 8) != 0.0 {
            return false;
        }
    }
    true
}

/// The 24-byte header's frame count and as-sent rate, validated
/// fail-closed (POSE_FORMAT.md §9). `bytes` holds at least the header.
pub fn decode_tkp1_header(bytes: &[u8]) -> Result<(usize, f32), Tkp1Error> {
    debug_assert!(bytes.len() >= TKP1_HEADER_BYTES);
    if &bytes[0..4] != TKP1_MAGIC {
        return Err(Tkp1Error::new(format!(
            "bad magic {:?}",
            String::from_utf8_lossy(&bytes[0..4])
        )));
    }
    let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    if version != TKP1_VERSION {
        return Err(Tkp1Error::new(format!(
            "unsupported format_version {version}"
        )));
    }
    let keypoint_count = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
    if keypoint_count != TKP1_KEYPOINT_COUNT {
        return Err(Tkp1Error::new(format!(
            "unsupported keypoint_count {keypoint_count}"
        )));
    }
    let frame_count = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if frame_count < 1 {
        return Err(Tkp1Error::new(format!("frame_count {frame_count} < 1")));
    }
    let flags = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
    if flags != 0 {
        return Err(Tkp1Error::new(format!("unsupported flags {flags}")));
    }
    Ok((frame_count as usize, read_f32_le(bytes, 16)))
}

/// Decode fail-closed (POSE_FORMAT.md §9): any header or size violation
/// rejects the whole blob.
pub fn decode_tkp1(bytes: &[u8]) -> Result<DecodedTkp1, Tkp1Error> {
    if bytes.len() < TKP1_HEADER_BYTES {
        return Err(Tkp1Error::new(format!(
            "too short for a header ({} bytes)",
            bytes.len()
        )));
    }
    let (frame_count, source_sample_rate_hz) = decode_tkp1_header(bytes)?;
    let expected = TKP1_HEADER_BYTES as u64 + TKP1_FRAME_BYTES as u64 * frame_count as u64;
    if bytes.len() as u64 != expected {
        return Err(Tkp1Error::new(format!(
            "size {} != 24 + 204*{frame_count} ({expected})",
            bytes.len()
        )));
    }
    let mut frames = Vec::with_capacity(frame_count);
    for i in 0..frame_count {
        let start = TKP1_HEADER_BYTES + i * TKP1_FRAME_BYTES;
        frames.push(bytes[start..start + TKP1_FRAME_BYTES].to_vec());
    }
    Ok(DecodedTkp1 {
        frame_count,
        source_sample_rate_hz,
        frames,
    })
}

/// The 24-byte header for `frame_count` canonical frames: `sample_rate_hz`
/// is always the canonical 10 Hz; `source_sample_rate_hz` is provenance.
pub fn encode_tkp1_header(
    frame_count: usize,
    source_sample_rate_hz: f32,
) -> [u8; TKP1_HEADER_BYTES] {
    let mut out = [0u8; TKP1_HEADER_BYTES];
    out[0..4].copy_from_slice(TKP1_MAGIC);
    out[4..6].copy_from_slice(&TKP1_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&TKP1_KEYPOINT_COUNT.to_le_bytes());
    out[8..12].copy_from_slice(&(frame_count as u32).to_le_bytes());
    out[12..16].copy_from_slice(&CANONICAL_HZ.to_le_bytes());
    out[16..20].copy_from_slice(&source_sample_rate_hz.to_le_bytes());
    out[20..24].copy_from_slice(&0u32.to_le_bytes());
    out
}

pub fn encode_tkp1(decoded: &DecodedTkp1) -> Vec<u8> {
    let mut out = Vec::with_capacity(TKP1_HEADER_BYTES + TKP1_FRAME_BYTES * decoded.frame_count);
    out.extend_from_slice(&encode_tkp1_header(
        decoded.frame_count,
        decoded.source_sample_rate_hz,
    ));
    for frame in &decoded.frames {
        out.extend_from_slice(frame);
    }
    out
}

/// Test helpers (also used by `tkp1.rs` tests).
#[cfg(test)]
pub(crate) fn make_blob(
    n: usize,
    rate_hz: f32,
    fill: impl Fn(usize, usize) -> (f32, f32, f32),
) -> Vec<u8> {
    let mut frames = Vec::with_capacity(n);
    for i in 0..n {
        let mut frame = vec![0u8; TKP1_FRAME_BYTES];
        for k in 0..TKP1_KEYPOINT_COUNT as usize {
            let (x, y, c) = fill(i, k);
            frame[k * 12..k * 12 + 4].copy_from_slice(&x.to_le_bytes());
            frame[k * 12 + 4..k * 12 + 8].copy_from_slice(&y.to_le_bytes());
            frame[k * 12 + 8..k * 12 + 12].copy_from_slice(&c.to_le_bytes());
        }
        frames.push(frame);
    }
    encode_tkp1(&DecodedTkp1 {
        frame_count: n,
        source_sample_rate_hz: rate_hz,
        frames,
    })
}

#[cfg(test)]
pub(crate) fn channel(frame: &[u8], kp: usize, ch: usize) -> f32 {
    read_f32_le(frame, kp * 12 + ch * 4)
}

/// The POSE_FORMAT.md §11.1 worked example: 3 frames at 10 Hz, frame 1
/// a gap.
#[cfg(test)]
pub(crate) fn section_11_1() -> Vec<u8> {
    make_blob(3, 10.0, |i, k| {
        if i == 1 {
            (0.0, 0.0, 0.0)
        } else if k == 0 {
            if i == 0 {
                (0.5, 0.2, 0.95)
            } else {
                (0.51, 0.21, 0.94)
            }
        } else if k == 5 {
            if i == 0 {
                (0.45, 0.35, 0.9)
            } else {
                (0.46, 0.36, 0.89)
            }
        } else {
            (0.0, 0.0, 0.0)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_11_1_encoder_output_digest_matches_the_spec_vector() {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(section_11_1());
        assert_eq!(
            hex::encode(hasher.finalize()),
            "37ba29d3c206f3b9dd41219e29354c480791d000533efdfc8096ee6f0959cac9"
        );
    }

    #[test]
    fn section_11_2_decoder_reports_3_frames_with_frame_1_missing() {
        let d = decode_tkp1(&section_11_1()).unwrap();
        assert_eq!(d.frame_count, 3);
        assert_eq!(d.source_sample_rate_hz, 10.0);
        assert!(!is_gap_frame(&d.frames[0]));
        assert!(is_gap_frame(&d.frames[1]));
        assert!(!is_gap_frame(&d.frames[2]));
        assert!((channel(&d.frames[0], 0, 0) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn round_trip_preserves_bytes() {
        let blob = make_blob(7, 24.0, |i, k| {
            (
                i as f32 * 0.01 + k as f32 * 0.001,
                0.5 - i as f32 * 0.01,
                0.9,
            )
        });
        assert_eq!(encode_tkp1(&decode_tkp1(&blob).unwrap()), blob);
    }

    #[test]
    fn fail_closed_on_mutations() {
        let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
        let mut bad_magic = section_11_1();
        bad_magic[0] = 0x58;
        cases.push(("bad magic".to_string(), bad_magic));
        let mut version2 = section_11_1();
        version2[4] = 2;
        cases.push(("format_version 2".to_string(), version2));
        let mut kp16 = section_11_1();
        kp16[6] = 16;
        cases.push(("keypoint_count 16".to_string(), kp16));
        let mut flags1 = section_11_1();
        flags1[20] = 1;
        cases.push(("flags 1".to_string(), flags1));
        let mut zero_frames = section_11_1();
        zero_frames[8] = 0;
        cases.push(("frame_count 0".to_string(), zero_frames));
        let mut truncated = section_11_1();
        truncated.truncate(truncated.len() - 10);
        cases.push(("truncated".to_string(), truncated));
        let mut trailing = section_11_1();
        trailing.push(0);
        cases.push(("trailing byte".to_string(), trailing));
        cases.push(("empty".to_string(), Vec::new()));
        for (name, blob) in cases {
            assert!(decode_tkp1(&blob).is_err(), "mutation {name} was accepted");
        }
    }
}
