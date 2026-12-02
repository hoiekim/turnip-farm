//! TKP1 pose-blob codec and canonical 10 Hz resampling (POSE_FORMAT.md).
//! Decoding lives in `tkp1_codec.rs`, which the web client shares, and is
//! re-exported here. Ported from `src/ingest/tkp1.ts`.
//!
//! The Bun original streams (`canonicalizeStaged` over a `ReadableStream`)
//! because a staged upload is never held whole; `canonicalize_staged`
//! streams the same way internally — gunzipping one frame at a time and
//! emitting canonical plain bytes into 64 KiB deflate blocks — so the
//! only whole blobs in memory are the staged bytes the caller holds and
//! the canonical gzip this returns. The resampled frame count is bounded
//! from the declared header before any frame is read: a
//! highly-compressible staged blob that would resample past the cap is
//! rejected instead of expanding in memory.

pub use crate::ingest::tkp1_codec::*;

use crate::r2::MAX_CANONICAL_BLOB_BYTES;
use flate2::read::MultiGzDecoder;
use flate2::{Compress, Compression, FlushCompress};
use std::io::Read;

// The canonical blob is deflated in blocks of this size, each on its own, so
// its bytes depend on the blob alone: every read of an upload yields the same
// bytes, whatever the staged stream's chunking or timing.
pub const GZIP_BLOCK_BYTES: usize = 64 * 1024;

/// The most canonical frames a blob can hold: the canonical plain bytes
/// (24-byte header + 204 bytes per frame) for this many frames fit in
/// `MAX_CANONICAL_BLOB_BYTES`. Resampling a 1 Hz source to 10 Hz yields
/// ~10x its frame count, so this — not the staged size — is what bounds
/// the resampled allocation: a staged blob gunzipping to just under the
/// cap at 1 Hz would otherwise need several times the cap in frames.
pub const MAX_CANONICAL_FRAMES: usize =
    (MAX_CANONICAL_BLOB_BYTES as usize - TKP1_HEADER_BYTES) / TKP1_FRAME_BYTES;

/// How many canonical frames `frame_count` source frames at `rate_hz`
/// resample to, without allocating any frame. Rejects rates outside
/// 1..=30 Hz, like `CanonicalResampler::new`.
pub fn resampled_frame_count(rate_hz: f32, frame_count: usize) -> Result<usize, Tkp1Error> {
    Ok(CanonicalResampler::new(rate_hz, frame_count)?.out_count)
}

// RFC 1952 member header: deflate, no flags, mtime 0, OS unknown.
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];

/// CRC-32 (IEEE, the gzip checksum). Implemented here rather than pulling
/// in `crc32fast`: the table is generated once at compile time.
const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = crc32_table();

/// Streaming CRC-32 (IEEE, the gzip checksum): `update` folds each
/// chunk in as it is emitted, `finalize` yields the checksum. The
/// one-shot `crc32_ieee` below is a thin wrapper over this.
pub struct Crc32 {
    state: u32,
}

impl Crc32 {
    pub fn new() -> Self {
        Crc32 { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.state = CRC32_TABLE[((self.state ^ b as u32) & 0xFF) as usize] ^ (self.state >> 8);
        }
    }

    pub fn finalize(self) -> u32 {
        !self.state
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(data);
    crc.finalize()
}

/// Resamples to the canonical 10 Hz grid (POSE_FORMAT.md §6) one source
/// frame at a time, holding only the previous frame. The output header
/// carries sample_rate_hz = 10 and preserves the as-sent rate in
/// source_sample_rate_hz. Gaps break interpolation: a canonical frame
/// touching a gap frame on either side is itself a gap.
pub struct CanonicalResampler {
    rate_hz: f32,
    /// How many canonical frames the whole source yields.
    pub out_count: usize,
    emitted: usize,
    pushed: usize,
    previous: Option<Vec<u8>>,
}

impl CanonicalResampler {
    pub fn new(rate_hz: f32, frame_count: usize) -> Result<Self, Tkp1Error> {
        if !(MIN_SOURCE_HZ..=MAX_SOURCE_HZ).contains(&rate_hz) {
            return Err(Tkp1Error::new(format!(
                "source_sample_rate_hz {rate_hz} outside {MIN_SOURCE_HZ}..{MAX_SOURCE_HZ}"
            )));
        }
        // Exactly 10 Hz: the grid coincides with the source frames, so this is
        // a byte-identical passthrough (no float rounding through interpolation).
        let out_count = if rate_hz == CANONICAL_HZ {
            frame_count
        } else {
            (((frame_count as f64 - 1.0) / rate_hz as f64) * CANONICAL_HZ as f64).floor() as usize
                + 1
        };
        Ok(Self {
            rate_hz,
            out_count,
            emitted: 0,
            pushed: 0,
            previous: None,
        })
    }

    /// The canonical frames that `frame`, the next source frame in order,
    /// completes.
    pub fn push(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        let j = self.pushed;
        self.pushed += 1;
        let mut out = Vec::new();
        while self.emitted < self.out_count {
            let p = self.position(self.emitted);
            if p > j as f64 {
                break;
            }
            // Every earlier position was emitted with an earlier frame, so
            // j - 1 < p <= j: p lands on this frame or between it and the last.
            let frac = p - p.floor();
            if frac == 0.0 {
                out.push(frame.to_vec());
            } else if is_gap_frame(self.previous.as_ref().unwrap()) || is_gap_frame(frame) {
                out.push(vec![0u8; TKP1_FRAME_BYTES]);
            } else {
                out.push(interpolate_frame(
                    self.previous.as_ref().unwrap(),
                    frame,
                    frac,
                ));
            }
            self.emitted += 1;
        }
        self.previous = Some(frame.to_vec());
        out
    }

    /// Throws unless every canonical frame was emitted.
    pub fn finish(&self) -> Result<(), Tkp1Error> {
        if self.emitted != self.out_count {
            return Err(Tkp1Error::new(format!(
                "resampled {} of {} canonical frames",
                self.emitted, self.out_count
            )));
        }
        Ok(())
    }

    // p = t * r with t = k/10; computed as (k*r)/10 so integer rates hit
    // exact integers, then snapped to kill float dust near integers.
    fn position(&self, k: usize) -> f64 {
        if self.rate_hz == CANONICAL_HZ {
            return k as f64;
        }
        let p = (k as f64 * self.rate_hz as f64) / CANONICAL_HZ as f64;
        let nearest = p.round();
        if (p - nearest).abs() <= 1e-9 * (1.0f64).max(p.abs()) {
            nearest
        } else {
            p
        }
    }
}

pub fn resample_to_canonical_10hz(decoded: &DecodedTkp1) -> Result<DecodedTkp1, Tkp1Error> {
    let mut resampler =
        CanonicalResampler::new(decoded.source_sample_rate_hz, decoded.frame_count)?;
    // Bound the output before allocating it: the resampled frames, the
    // encoded blob and the canonical gzip are each bounded by the frame
    // count, so this caps the whole resample at roughly the canonical cap
    // instead of ~10x it at 1 Hz.
    if resampler.out_count > MAX_CANONICAL_FRAMES {
        return Err(Tkp1Error::new(format!(
            "resampled frame count {} exceeds {MAX_CANONICAL_FRAMES}",
            resampler.out_count
        )));
    }
    let mut frames = Vec::with_capacity(resampler.out_count);
    for frame in &decoded.frames {
        frames.extend(resampler.push(frame));
    }
    resampler.finish()?;
    Ok(DecodedTkp1 {
        frame_count: resampler.out_count,
        source_sample_rate_hz: decoded.source_sample_rate_hz,
        frames,
    })
}

const CANONICAL_NAN_BITS: u32 = 0x7fc00000;

fn interpolate_frame(a: &[u8], b: &[u8], frac: f64) -> Vec<u8> {
    let mut out = vec![0u8; TKP1_FRAME_BYTES];
    for c in 0..TKP1_KEYPOINT_COUNT as usize * 3 {
        let va = f32::from_le_bytes(a[c * 4..c * 4 + 4].try_into().unwrap());
        let vb = f32::from_le_bytes(b[c * 4..c * 4 + 4].try_into().unwrap());
        let v = (1.0 - frac) * va as f64 + frac * vb as f64;
        // setFloat32 may write any NaN encoding, and two reads of one upload got
        // different ones; one fixed NaN keeps the canonical bytes reproducible.
        let bits = if v.is_nan() {
            CANONICAL_NAN_BITS
        } else {
            (v as f32).to_bits()
        };
        out[c * 4..c * 4 + 4].copy_from_slice(&bits.to_le_bytes());
    }
    out
}

/// The canonical gzip framing (PINNED, conformance/README.md): one gzip
/// member, mtime 0, the payload deflated in 64 KiB blocks, each block
/// compressed by a FRESH deflate stream and sync-flushed (`Z_SYNC_FLUSH`),
/// then a final empty finished block, CRC-32 and size trailer.
///
/// The fresh-compressor-per-block choice is load-bearing for byte
/// identity: Bun's `deflateRawSync` creates a new zlib context per call.
/// Verified byte-for-byte against the Bun canonicalizer (see
/// `canonical_gzip_matches_the_bun_output_*`): this only matches with the
/// `zlib-ng` flate2 backend at the default level 6 — miniz_oxide and
/// stock zlib produce different bytes. The conformance suite itself only
/// requires the framing properties + decoded-content equality, so a
/// future zlib-ng version drift would fail the byte-exact unit tests here
/// first, not the suite.
pub fn canonical_gzip(tkp1_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(tkp1_bytes.len() / 2 + 64);
    out.extend_from_slice(&GZIP_HEADER);
    let mut off = 0;
    while off < tkp1_bytes.len() {
        let n = (tkp1_bytes.len() - off).min(GZIP_BLOCK_BYTES);
        let block = &tkp1_bytes[off..off + n];
        out.extend_from_slice(&deflate_sync_flush(block));
        off += n;
    }
    out.extend_from_slice(&deflate_finish_empty());
    out.extend_from_slice(&crc32_ieee(tkp1_bytes).to_le_bytes());
    out.extend_from_slice(&(tkp1_bytes.len() as u32).to_le_bytes());
    out
}

/// One fresh raw-deflate stream over `block`, sync-flushed
/// (`Z_SYNC_FLUSH`): the output ends at a byte boundary with the
/// `00 00 FF FF` marker, so the next block's bytes continue the same
/// deflate stream.
fn deflate_sync_flush(block: &[u8]) -> Vec<u8> {
    deflate_with(block, FlushCompress::Sync)
}

/// A fresh raw-deflate stream over no input, finished (`Z_FINISH`): the
/// final empty block that ends the deflate stream.
fn deflate_finish_empty() -> Vec<u8> {
    deflate_with(&[], FlushCompress::Finish)
}

fn deflate_with(input: &[u8], flush: FlushCompress) -> Vec<u8> {
    let mut comp = Compress::new(Compression::default(), false);
    let mut buf = Vec::with_capacity(input.len() * 2 + 1024);
    let _ = comp.compress_vec(input, &mut buf, flush);
    let produced = comp.total_out() as usize;
    buf.truncate(produced);
    buf
}

/// Gunzip `gzipped` under a hard output cap (a zip bomb fails at the cap,
/// not after expanding). Non-gzip input fails as
/// `Tkp1Error("staged object is not valid gzip")`.
pub fn gunzip_capped(gzipped: &[u8], max_bytes: u64) -> Result<Vec<u8>, Tkp1Error> {
    let mut decoder = MultiGzDecoder::new(gzipped);
    let mut out = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                if out.len() as u64 > max_bytes {
                    return Err(Tkp1Error::new(format!(
                        "staged decompressed size exceeds {max_bytes} bytes"
                    )));
                }
            }
            Err(_) => {
                return Err(Tkp1Error::new("staged object is not valid gzip"));
            }
        }
    }
    Ok(out)
}

/// What `read_exact_tracked` found: the buffer filled, or the gunzipped
/// stream ended first. On an early end the caller knows exactly how many
/// plain bytes arrived (`total_plain`), so it can report the same
/// size errors `decode_tkp1` would.
enum ReadExact {
    Complete,
    Eof,
}

/// Fill `buf` from the gunzipped stream, counting plain bytes into
/// `total_plain` and failing once they pass `max_bytes` — the same
/// "staged decompressed size exceeds {max_bytes} bytes" cap
/// `gunzip_capped` enforces. Any decoder error is the same "not valid
/// gzip" failure.
fn read_exact_tracked(
    decoder: &mut MultiGzDecoder<&[u8]>,
    mut buf: &mut [u8],
    total_plain: &mut u64,
    max_bytes: u64,
) -> Result<ReadExact, Tkp1Error> {
    while !buf.is_empty() {
        match decoder.read(buf) {
            Ok(0) => return Ok(ReadExact::Eof),
            Ok(n) => {
                *total_plain += n as u64;
                if *total_plain > max_bytes {
                    return Err(Tkp1Error::new(format!(
                        "staged decompressed size exceeds {max_bytes} bytes"
                    )));
                }
                let tmp = buf;
                buf = &mut tmp[n..];
            }
            Err(_) => {
                return Err(Tkp1Error::new("staged object is not valid gzip"));
            }
        }
    }
    Ok(ReadExact::Complete)
}

/// Drain the rest of the gunzipped stream without keeping it, counting
/// plain bytes into `total_plain` and failing once they pass
/// `max_bytes` — the same "staged decompressed size exceeds
/// {max_bytes} bytes" cap `gunzip_capped` enforces. Used when a
/// resampled-bound failure is already known: an over-cap expansion must
/// still report the gunzip failure, not the resampled one, so the error
/// message stays stable for over-cap input — and a corrupt stream must
/// report invalid gzip. Only once the stream ends cleanly within the cap
/// does the caller return its own error.
fn drain_to_eof(
    decoder: &mut MultiGzDecoder<&[u8]>,
    total_plain: &mut u64,
    max_bytes: u64,
) -> Result<(), Tkp1Error> {
    let mut chunk = [0u8; 65536];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                *total_plain += n as u64;
                if *total_plain > max_bytes {
                    return Err(Tkp1Error::new(format!(
                        "staged decompressed size exceeds {max_bytes} bytes"
                    )));
                }
            }
            Err(_) => {
                return Err(Tkp1Error::new("staged object is not valid gzip"));
            }
        }
    }
}

/// Fold `bytes` into the canonical plain stream: update the running CRC
/// and plain-byte count, append to the 64 KiB accumulator, and compress
/// each full block with a fresh deflate stream + `Z_SYNC_FLUSH` — the
/// same block boundaries `canonical_gzip` produces over the whole plain
/// bytes, so the output is byte-identical. A frame straddling a block
/// boundary is split at the byte level by the accumulator.
fn emit_plain(
    acc: &mut Vec<u8>,
    out: &mut Vec<u8>,
    crc: &mut Crc32,
    plain_len: &mut u64,
    bytes: &[u8],
) {
    crc.update(bytes);
    *plain_len += bytes.len() as u64;
    acc.extend_from_slice(bytes);
    while acc.len() >= GZIP_BLOCK_BYTES {
        let block: Vec<u8> = acc.drain(..GZIP_BLOCK_BYTES).collect();
        out.extend_from_slice(&deflate_sync_flush(&block));
    }
}

/// The canonical `.tkp1.gz` for a staged upload: gunzip under a hard
/// output cap, decode fail-closed, resample to 10 Hz, encode, gzip
/// (mtime = 0). Streaming equivalent of `canonicalizeStaged` in
/// `tkp1.ts`: the gunzipped stream is read one frame at a time, each
/// source frame is resampled as it arrives, and the canonical plain
/// bytes are compressed block by block as they are emitted — no
/// intermediate (gunzipped plain bytes, decoded frames, encoded plain
/// bytes) is ever held whole. The returned bytes are byte-identical to
/// the batch form (`canonicalize_decoded` over the decoded blob).
pub fn canonicalize_staged(staged_gzipped: &[u8], max_bytes: u64) -> Result<Vec<u8>, Tkp1Error> {
    let mut decoder = MultiGzDecoder::new(staged_gzipped);
    let mut total_plain: u64 = 0;

    // The 24-byte header, validated before any frame is read — so the
    // resampled bound below runs before the frames are allocated, and a
    // short input fails with the same message `decode_tkp1` gives it.
    // The gunzip cap is enforced while the header itself arrives, so a
    // zip bomb still fails as an over-cap expansion, not a bad header.
    let mut header = [0u8; TKP1_HEADER_BYTES];
    match read_exact_tracked(&mut decoder, &mut header, &mut total_plain, max_bytes)? {
        ReadExact::Complete => {}
        ReadExact::Eof => {
            return Err(Tkp1Error::new(format!(
                "too short for a header ({total_plain} bytes)"
            )));
        }
    }
    let (frame_count, rate_hz) = decode_tkp1_header(&header)?;
    let out_count = resampled_frame_count(rate_hz, frame_count)?;
    let canonical_plain_bytes =
        TKP1_HEADER_BYTES as u64 + TKP1_FRAME_BYTES as u64 * out_count as u64;
    if canonical_plain_bytes > max_bytes {
        // Drain first: the gunzip cap outranks the resampled bound (see
        // `drain_to_eof`), so an over-cap expansion reports that, and
        // this error only surfaces for a stream that fits the cap.
        drain_to_eof(&mut decoder, &mut total_plain, max_bytes)?;
        return Err(Tkp1Error::new(format!(
            "resampled blob size {canonical_plain_bytes} exceeds {max_bytes} bytes"
        )));
    }
    if out_count > MAX_CANONICAL_FRAMES {
        drain_to_eof(&mut decoder, &mut total_plain, max_bytes)?;
        return Err(Tkp1Error::new(format!(
            "resampled frame count {out_count} exceeds {MAX_CANONICAL_FRAMES}"
        )));
    }

    let mut resampler = CanonicalResampler::new(rate_hz, frame_count)?;
    // The canonical gzip is the return value, so it is held whole; size
    // it from the staged bytes plus slack that scales with the canonical
    // plain bytes. A fresh compressor per 64 KiB block loses a few dozen
    // bytes of Huffman efficiency per block against the staged
    // single-stream gzip, so the canonical bytes run slightly larger than
    // the staged ones (32 KiB larger at 200,000 frames) — without the
    // slack the output Vec reallocs once near the end, transiently
    // holding both the old and the doubled capacity.
    let mut out = Vec::with_capacity(
        staged_gzipped.len() + canonical_plain_bytes as usize / 512 + GZIP_BLOCK_BYTES,
    );
    out.extend_from_slice(&GZIP_HEADER);
    let mut crc = Crc32::new();
    let mut plain_len: u64 = 0;
    let mut acc: Vec<u8> = Vec::with_capacity(GZIP_BLOCK_BYTES);
    emit_plain(
        &mut acc,
        &mut out,
        &mut crc,
        &mut plain_len,
        &encode_tkp1_header(out_count, rate_hz),
    );

    let mut frame_buf = [0u8; TKP1_FRAME_BYTES];
    for _ in 0..frame_count {
        match read_exact_tracked(&mut decoder, &mut frame_buf, &mut total_plain, max_bytes)? {
            ReadExact::Complete => {}
            ReadExact::Eof => {
                // A truncated frame: the total plain bytes are known, so
                // report the same exact-size failure `decode_tkp1` gives.
                let expected =
                    TKP1_HEADER_BYTES as u64 + TKP1_FRAME_BYTES as u64 * frame_count as u64;
                return Err(Tkp1Error::new(format!(
                    "size {total_plain} != 24 + 204*{frame_count} ({expected})"
                )));
            }
        }
        for frame in resampler.push(&frame_buf) {
            emit_plain(&mut acc, &mut out, &mut crc, &mut plain_len, &frame);
        }
    }
    resampler.finish()?;

    // Trailing data fails closed, like `decode_tkp1`'s exact-size check:
    // one more byte is enough to reject, but drain the rest (bounded by
    // the gunzip cap) so the reported size is the true plain size.
    let mut one = [0u8; 1];
    match decoder.read(&mut one) {
        Ok(0) => {}
        Ok(_) => {
            total_plain += 1;
            if total_plain > max_bytes {
                return Err(Tkp1Error::new(format!(
                    "staged decompressed size exceeds {max_bytes} bytes"
                )));
            }
            let mut chunk = [0u8; 65536];
            loop {
                match decoder.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        total_plain += n as u64;
                        if total_plain > max_bytes {
                            return Err(Tkp1Error::new(format!(
                                "staged decompressed size exceeds {max_bytes} bytes"
                            )));
                        }
                    }
                    Err(_) => {
                        return Err(Tkp1Error::new("staged object is not valid gzip"));
                    }
                }
            }
            let expected = TKP1_HEADER_BYTES as u64 + TKP1_FRAME_BYTES as u64 * frame_count as u64;
            return Err(Tkp1Error::new(format!(
                "size {total_plain} != 24 + 204*{frame_count} ({expected})"
            )));
        }
        Err(_) => {
            return Err(Tkp1Error::new("staged object is not valid gzip"));
        }
    }

    // The final partial block (none when the plain bytes end exactly on a
    // block boundary), then the empty finished block and the CRC + size
    // trailer — the pinned framing `canonical_gzip` produces.
    if !acc.is_empty() {
        let block = acc.clone();
        out.extend_from_slice(&deflate_sync_flush(&block));
    }
    out.extend_from_slice(&deflate_finish_empty());
    out.extend_from_slice(&crc.finalize().to_le_bytes());
    out.extend_from_slice(&(plain_len as u32).to_le_bytes());
    Ok(out)
}

/// Resample + encode + canonical-gzip for an already-decoded blob.
pub fn canonicalize_decoded(decoded: &DecodedTkp1) -> Result<Vec<u8>, Tkp1Error> {
    Ok(canonical_gzip(&encode_tkp1(&resample_to_canonical_10hz(
        decoded,
    )?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tkp1_codec::{make_blob, section_11_1};
    use flate2::read::GzDecoder;

    fn channel(frame: &[u8], kp: usize, ch: usize) -> f32 {
        f32::from_le_bytes(
            frame[kp * 12 + ch * 4..kp * 12 + ch * 4 + 4]
                .try_into()
                .unwrap(),
        )
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
        out
    }

    fn gzip_plain(bytes: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(bytes).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn section_11_3_five_frames_at_24hz_yields_2_canonical_frames() {
        // The spec's worked values: S[2].nose.x = 0.50, S[3].nose.x = 0.55.
        let xs = [0.4f32, 0.45, 0.5, 0.55, 0.6];
        let blob = make_blob(5, 24.0, |i, k| {
            if k == 0 {
                (xs[i], 0.2, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 2);
        // Canonical frame 0 at t=0 → exactly source frame 0.
        assert!((channel(&out.frames[0], 0, 0) - 0.4).abs() < 1e-6);
        // Canonical frame 1 at t=0.1 → p=2.4 → 0.6*S[2] + 0.4*S[3] = 0.52.
        assert!((channel(&out.frames[1], 0, 0) - 0.52).abs() < 1e-5);
    }

    #[test]
    fn section_11_3_gap_variant_s3_a_gap_makes_canonical_frame_1_a_gap() {
        let blob = make_blob(5, 24.0, |i, k| {
            if i == 3 || k != 0 {
                (0.0, 0.0, 0.0)
            } else {
                (0.5 + i as f32 * 0.05, 0.2, 0.9)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 2);
        assert!(is_gap_frame(&out.frames[1]));
        // Not 0.6 * S[2]: no pose is synthesized across missing data.
        assert_eq!(channel(&out.frames[1], 0, 0), 0.0);
    }

    #[test]
    fn gap_on_the_left_side_also_breaks_interpolation() {
        let blob = make_blob(5, 24.0, |i, k| {
            if i == 2 || k != 0 {
                (0.0, 0.0, 0.0)
            } else {
                (0.5 + i as f32 * 0.05, 0.2, 0.9)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert!(is_gap_frame(&out.frames[1]));
    }

    #[test]
    fn hz_30_to_10_downsample_frame_count() {
        let blob = make_blob(31, 30.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 11);
        // Grid points land exactly on source frames (p = 3k).
        assert_eq!(channel(&out.frames[0], 0, 0), 0.0);
        assert_eq!(channel(&out.frames[10], 0, 0), 30.0);
    }

    #[test]
    fn hz_25_to_10_fractional_interpolation() {
        let blob = make_blob(6, 25.0, |i, k| {
            if k == 0 {
                (i as f32 * 0.1, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 3); // floor(5/25*10)+1
                                        // k=1: t=0.1 → p=2.5 → 0.5*S[2] + 0.5*S[3] = 0.25.
        assert!((channel(&out.frames[1], 0, 0) - 0.25).abs() < 1e-5);
        // k=2: t=0.2 → p=5 → exactly S[5].
        assert!((channel(&out.frames[2], 0, 0) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn below_10_hz_upsampled() {
        let blob = make_blob(3, 5.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 5); // floor(2/5*10)+1
        assert_eq!(channel(&out.frames[0], 0, 0), 0.0);
        assert_eq!(channel(&out.frames[4], 0, 0), 2.0);
        assert!((channel(&out.frames[1], 0, 0) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn exactly_10_hz_is_a_byte_identical_passthrough() {
        let blob = make_blob(4, 10.0, |i, k| (i as f32 * 0.1 + k as f32 * 0.01, 0.5, 0.9));
        let out = encode_tkp1(&resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap());
        assert_eq!(out, blob);
    }

    #[test]
    fn single_frame_yields_a_single_canonical_frame() {
        let blob = make_blob(1, 30.0, |_, k| {
            if k == 0 {
                (0.7, 0.3, 0.95)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 1);
        assert!((channel(&out.frames[0], 0, 0) - 0.7).abs() < 1e-6);
    }

    #[test]
    fn rejects_source_rates_outside_1_to_30_hz() {
        for r in [0.5f32, 31.0] {
            let blob = make_blob(4, r, |i, k| {
                if k == 0 {
                    (i as f32 * 0.1, 0.5, 0.9)
                } else {
                    (0.0, 0.0, 0.0)
                }
            });
            assert!(
                resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).is_err(),
                "rate {r} was accepted"
            );
        }
    }

    #[test]
    fn output_header_carries_canonical_rate_and_preserves_the_as_sent_rate() {
        let blob = make_blob(6, 25.0, |i, k| {
            if k == 0 {
                (i as f32 * 0.1, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = encode_tkp1(&resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap());
        assert_eq!(f32::from_le_bytes(out[12..16].try_into().unwrap()), 10.0);
        assert_eq!(f32::from_le_bytes(out[16..20].try_into().unwrap()), 25.0);
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 3);
    }

    #[test]
    fn an_interpolated_nan_is_written_as_one_fixed_nan() {
        let blob = make_blob(5, 24.0, |i, k| {
            if k == 0 {
                (if i == 2 { f32::NAN } else { 0.5 }, 0.2, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let mut blob = blob;
        // A NaN with a nonstandard payload in frame 2's nose x.
        blob[24 + 2 * 204..24 + 2 * 204 + 4].copy_from_slice(&0x7fa00001u32.to_le_bytes());
        let out = gunzip(
            &canonicalize_staged(&gzip_plain(&blob), crate::r2::MAX_CANONICAL_BLOB_BYTES).unwrap(),
        );
        // Canonical frame 1 sits at p = 2.4, between source frames 2 and 3.
        assert_eq!(
            u32::from_le_bytes(out[24 + 204..24 + 204 + 4].try_into().unwrap()),
            0x7fc00000
        );
    }

    // Canonical-gzip fixtures, produced once by the Bun canonicalizer
    // (src/ingest/tkp1.ts `canonicalizeStaged`) over fixed inputs:
    // - small: POSE_FORMAT.md §11.1, 3 frames @10 Hz (636 plain bytes).
    // - big10: 1000 frames @10 Hz, sin/cos motion (204024 plain bytes —
    //   4 deflate blocks, so the blocked framing is exercised).
    // - big30: 1000 frames @30 Hz, same motion (resampled to 334 frames).
    // The staged inputs are plain `gzipSync` of the same plain bytes.
    #[test]
    fn canonical_gzip_matches_the_bun_output_small() {
        let plain = include_bytes!("../../tests/fixtures/plain-small.bin");
        let want = include_bytes!("../../tests/fixtures/canon-small.bin");
        assert_eq!(canonical_gzip(plain).as_slice(), want.as_slice());
    }

    #[test]
    fn canonical_gzip_matches_the_bun_output_big_10hz() {
        let plain = include_bytes!("../../tests/fixtures/plain-big10.bin");
        let want = include_bytes!("../../tests/fixtures/canon-big10.bin");
        assert_eq!(canonical_gzip(plain).as_slice(), want.as_slice());
    }

    #[test]
    fn canonical_gzip_matches_the_bun_output_big_30hz_resampled() {
        let plain = include_bytes!("../../tests/fixtures/plain-big30.bin");
        let want = include_bytes!("../../tests/fixtures/canon-big30.bin");
        assert_eq!(canonical_gzip(plain).as_slice(), want.as_slice());
    }

    #[test]
    fn canonical_gzip_framing_properties() {
        // A single gzip member, mtime 0, that standard decoders read with
        // its CRC and size checked — the properties the conformance suite
        // pins (ingest.test.ts), independent of byte identity.
        let blob = make_blob(1000, 10.0, |i, k| {
            (
                ((i as f64 / 7.0 + k as f64).sin() * 0.5) as f32,
                ((i as f64 / 5.0 + k as f64).cos() * 0.5) as f32,
                if i % 13 == 0 { 0.0 } else { 0.9 },
            )
        });
        let out = canonical_gzip(&blob);
        assert_eq!(&out[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
        assert_eq!(gunzip(&out), blob);
        // Corrupt a CRC byte: standard decoders must reject it.
        let mut corrupt = out.clone();
        let n = corrupt.len();
        corrupt[n - 5] ^= 1;
        assert!(GzDecoder::new(&corrupt[..])
            .read_to_end(&mut Vec::new())
            .is_err());
    }

    #[test]
    fn canonicalize_staged_matches_the_bun_output_for_each_fixture() {
        let cases: [(&[u8], &[u8]); 3] = [
            (
                include_bytes!("../../tests/fixtures/staged-small.gz"),
                include_bytes!("../../tests/fixtures/canon-small.bin"),
            ),
            (
                include_bytes!("../../tests/fixtures/staged-big10.gz"),
                include_bytes!("../../tests/fixtures/canon-big10.bin"),
            ),
            (
                include_bytes!("../../tests/fixtures/staged-big30.gz"),
                include_bytes!("../../tests/fixtures/canon-big30.bin"),
            ),
        ];
        for (staged, want) in cases {
            let got = canonicalize_staged(staged, crate::r2::MAX_CANONICAL_BLOB_BYTES).unwrap();
            assert_eq!(got.as_slice(), want, "staged fixture mismatch");
            // Decoded content is identical even where the staged bytes differ.
            assert_eq!(gunzip(&got), gunzip(want));
        }
    }

    #[test]
    fn canonicalize_staged_streaming_matches_the_batch_path_on_a_large_blob() {
        // 10,000 frames: the canonical plain bytes cross many 64 KiB
        // deflate blocks, and frames straddle block boundaries (204 does
        // not divide 65536), at both a passthrough rate and a resampling
        // rate. The streaming canonicalize must equal the batch path —
        // decode, resample, encode, canonical-gzip whole — byte for byte.
        for rate_hz in [10.0f32, 30.0] {
            let blob = make_blob(10_000, rate_hz, |i, k| {
                (
                    ((i as f64 / 7.0 + k as f64).sin() * 0.5) as f32,
                    ((i as f64 / 5.0 + k as f64).cos() * 0.5) as f32,
                    if i % 13 == 0 { 0.0 } else { 0.9 },
                )
            });
            let staged = gzip_plain(&blob);
            let streamed =
                canonicalize_staged(&staged, crate::r2::MAX_CANONICAL_BLOB_BYTES).unwrap();
            let batched = canonicalize_decoded(&decode_tkp1(&blob).unwrap()).unwrap();
            assert_eq!(
                streamed, batched,
                "rate {rate_hz} diverged from the batch path"
            );
            assert_eq!(gunzip(&streamed), gunzip(&batched));
        }
    }

    #[test]
    fn canonicalize_staged_rejects_non_gzip() {
        let err =
            canonicalize_staged(b"not gzip", crate::r2::MAX_CANONICAL_BLOB_BYTES).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid TKP1 blob: staged object is not valid gzip"
        );
    }

    #[test]
    fn canonicalize_staged_rejects_output_over_max_bytes_without_expanding_it() {
        // 1,000 zero bytes gzip to ~30 bytes: a zip bomb in miniature. With a
        // 10-byte cap the transform must fail once the expansion passes the cap.
        let bomb = gzip_plain(&vec![0u8; 1000]);
        let err = canonicalize_staged(&bomb, 10).unwrap_err();
        assert!(err.to_string().contains("exceeds 10 bytes"), "{err}");
    }

    #[test]
    fn canonicalize_staged_accepts_a_blob_that_decompresses_to_exactly_max_bytes() {
        let blob = section_11_1();
        let out = canonicalize_staged(&gzip_plain(&blob), blob.len() as u64).unwrap();
        assert_eq!(gunzip(&out), blob);
    }

    #[test]
    fn canonicalize_staged_rejects_a_1hz_blob_that_would_resample_past_the_cap() {
        // 20 frames at 1 Hz: 4,104 plain bytes, but 191 canonical frames
        // (38,988 plain bytes). With a 5,000-byte cap the gunzip passes
        // and the decode would fit, so only the pre-allocation resampled
        // bound can reject it — and it must do so without allocating the
        // 191 resampled frames.
        let blob = make_blob(20, 1.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let err = canonicalize_staged(&gzip_plain(&blob), 5_000).unwrap_err();
        assert!(err.to_string().contains("exceeds 5000 bytes"), "{err}");
    }

    #[test]
    fn canonicalize_staged_gunzip_cap_outranks_the_resampled_bound() {
        // 20 frames at 1 Hz: 4,104 plain bytes, but 191 canonical frames
        // (38,988 plain bytes). With a 100-byte cap both bounds trip —
        // the gunzip cap outranks the resampled bound, so the expansion
        // error wins over the resampled one.
        let blob = make_blob(20, 1.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let err = canonicalize_staged(&gzip_plain(&blob), 100).unwrap_err();
        assert!(err.to_string().contains("exceeds 100 bytes"), "{err}");
        assert!(
            err.to_string().contains("staged decompressed size"),
            "{err}"
        );
    }

    #[test]
    fn canonicalize_staged_accepts_a_1hz_blob_at_the_resampled_bound() {
        // 2 frames at 1 Hz resample to 11 canonical frames: 2,268 plain
        // bytes. Exactly at the cap it passes; one byte under, it fails.
        let blob = make_blob(2, 1.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = canonicalize_staged(&gzip_plain(&blob), 2_268).unwrap();
        assert_eq!(gunzip(&out).len(), 2_268);
        let err = canonicalize_staged(&gzip_plain(&blob), 2_267).unwrap_err();
        assert!(err.to_string().contains("exceeds 2267 bytes"), "{err}");
    }

    #[test]
    fn resample_rejects_a_frame_count_past_the_canonical_cap() {
        // The check runs before any frame is touched: the decoded blob
        // carries no frames at all here, only a frame count past the cap
        // at 1 Hz.
        let decoded = DecodedTkp1 {
            frame_count: MAX_CANONICAL_FRAMES + 1,
            source_sample_rate_hz: 1.0,
            frames: Vec::new(),
        };
        let err = resample_to_canonical_10hz(&decoded).unwrap_err();
        assert!(
            err.to_string().contains("resampled frame count"),
            "{err}"
        );
    }

    #[test]
    fn canonicalize_staged_fail_closed_on_mutations() {
        for (name, blob) in [
            ("bad magic", {
                let mut b = section_11_1();
                b[0] = 0x58;
                b
            }),
            ("truncated", {
                let mut b = section_11_1();
                b.truncate(b.len() - 10);
                b
            }),
            ("trailing byte", {
                let mut b = section_11_1();
                b.push(0);
                b
            }),
            ("empty", Vec::new()),
        ] {
            assert!(
                canonicalize_staged(&gzip_plain(&blob), crate::r2::MAX_CANONICAL_BLOB_BYTES)
                    .is_err(),
                "mutation {name} was accepted"
            );
        }
    }

    #[test]
    fn crc32_matches_the_known_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF43926);
        assert_eq!(crc32_ieee(b""), 0);
    }

    #[test]
    fn crc32_streaming_matches_the_one_shot_value() {
        let data = b"123456789";
        let mut crc = Crc32::new();
        for chunk in data.chunks(3) {
            crc.update(chunk);
        }
        assert_eq!(crc.finalize(), crc32_ieee(data));
        let mut empty = Crc32::new();
        empty.update(b"");
        assert_eq!(empty.finalize(), 0);
    }
}
