//! The live video format (spec 5.4d): the pieces that need neither ffmpeg
//! nor the file system, so the native build and the WebAssembly build share
//! them.
//!
//! A live video is a format 5 Robust video whose frames carry, after the two
//! header frames, a lead-in (groups of kind 2) and then one run of groups per
//! 2-second segment of AV1 video: its data groups and one parity group.
//! Every group's block ends with a CRC-32 of the rest, so a repair that went
//! wrong counts as a lost group and the parity group can rebuild it.

use sha2::{Digest, Sha256};

use crate::crypto::{self, Key};
use crate::error::AtvError;
use crate::format::header::{HEADER_LEN, Header};

/// Length of one segment of the inner video.
pub(crate) const SEGMENT_MS: u32 = 2_000;
/// The CRC-32 at the end of every live group's block.
pub(crate) const GROUP_CHECK_LEN: usize = 4;
/// Segment payload header: "ATVg", segment, flags, proof length, 2 reserved,
/// sealed length.
pub(crate) const SEGMENT_HEADER_LEN: usize = 16;
const SEGMENT_MAGIC: [u8; 4] = *b"ATVg";
const SEGMENT_LAST: u8 = 1;
/// The AEAD tag on every sealed segment and on the sealed lead-in.
pub(crate) const TAG_LEN: usize = 16;
const LEAD_IN_MAGIC: [u8; 4] = *b"ATVL";
const LEAD_IN_VERSION: u8 = 1;
/// The nonce's segment field for the lead-in: no segment ever has it.
const LEAD_IN_SEGMENT: u32 = u32::MAX;
const LEAD_IN_LAST: u8 = 2;
/// Upper bounds, so a damaged or hostile lead-in cannot ask for huge buffers.
const MAX_SETUP_LEN: usize = 1 << 20;
const MAX_INFO_LEN: usize = 4_096;
const MAX_SEGMENTS: u32 = 1 << 20;

/// What the lead-in says about the inner video. Sealed and signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveInfo {
    /// 0 Safe, 1 Standard, 2 High.
    pub tier: u8,
    /// Frames a second of the ATV (upload) video.
    pub fps: u8,
    /// Data groups in each segment; one parity group follows them.
    pub data_groups: u8,
    /// Groups the lead-in takes.
    pub lead_in_groups: u16,
    pub segment_ms: u32,
    pub segment_count: u32,
    pub duration_ms: u64,
    /// Size of the inner video.
    pub width: u16,
    pub height: u16,
    /// Codec strings for the player, such as `av01.0.05M.08` and `opus`
    /// (empty when the inner video has no sound).
    pub video_codec: String,
    pub audio_codec: String,
}

impl LiveInfo {
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&[1, self.tier, self.fps, self.data_groups]);
        out.extend_from_slice(&self.lead_in_groups.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&self.segment_ms.to_le_bytes());
        out.extend_from_slice(&self.segment_count.to_le_bytes());
        out.extend_from_slice(&self.duration_ms.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        for text in [&self.video_codec, &self.audio_codec] {
            out.push(text.len() as u8);
            out.extend_from_slice(text.as_bytes());
        }
        out
    }

    /// Strict: anything an encoder never writes is `Corrupt`.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<LiveInfo, AtvError> {
        let mut r = Reader::new(bytes);
        if r.u8()? != 1 {
            return Err(AtvError::Corrupt);
        }
        let tier = r.u8()?;
        let fps = r.u8()?;
        let data_groups = r.u8()?;
        let lead_in_groups = r.u16()?;
        if r.u16()? != 0 {
            return Err(AtvError::Corrupt);
        }
        let info = LiveInfo {
            tier,
            fps,
            data_groups,
            lead_in_groups,
            segment_ms: r.u32()?,
            segment_count: r.u32()?,
            duration_ms: r.u64()?,
            width: r.u16()?,
            height: r.u16()?,
            video_codec: r.text()?,
            audio_codec: r.text()?,
        };
        if !r.done()
            || tier > 2
            || !matches!(fps, 30 | 60)
            || data_groups == 0
            || lead_in_groups == 0
            || info.segment_ms != SEGMENT_MS
            || info.segment_count == 0
            || info.segment_count > MAX_SEGMENTS
            || info.video_codec.is_empty()
        {
            return Err(AtvError::Corrupt);
        }
        Ok(info)
    }

    /// Frames of the ATV video per segment: data groups and the parity group.
    pub(crate) fn groups_per_segment(&self) -> u32 {
        u32::from(self.data_groups) + 1
    }
}

/// The opened lead-in.
#[derive(Debug, Clone)]
pub(crate) struct LeadIn {
    pub info: LiveInfo,
    /// The inner video's `ftyp` and `moov` boxes.
    pub setup: Vec<u8>,
    pub root: [u8; 32],
    pub signature: Vec<u8>,
}

/// The readable start of a lead-in: the header and the slot block, which a
/// key holder needs to find their way in; the rest is sealed.
pub(crate) struct LeadInOuter<'a> {
    pub raw: [u8; HEADER_LEN],
    pub slot_block: &'a [u8],
    pub sealed: &'a [u8],
}

/// Build the lead-in block: "ATVL", version, 3 zero bytes, the header, the
/// slot block (u32 length first), then the sealed part (u32 length first):
/// live info, setup data and signature (each with a u32 length) and the
/// Merkle root, sealed with the segment key.
pub(crate) fn build_lead_in(
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    lead_in: &LeadIn,
    header: &Header,
    key: &Key,
) -> Result<Vec<u8>, AtvError> {
    let info = lead_in.info.to_bytes();
    let mut plain = Vec::new();
    for part in [&info, &lead_in.setup] {
        plain.extend_from_slice(&(part.len() as u32).to_le_bytes());
        plain.extend_from_slice(part);
    }
    plain.extend_from_slice(&lead_in.root);
    plain.extend_from_slice(&(lead_in.signature.len() as u32).to_le_bytes());
    plain.extend_from_slice(&lead_in.signature);
    let sealed = seal(
        key,
        header,
        raw,
        slot_block,
        LEAD_IN_SEGMENT,
        LEAD_IN_LAST,
        &plain,
    )?;
    let mut out = Vec::with_capacity(16 + HEADER_LEN + slot_block.len() + sealed.len());
    out.extend_from_slice(&LEAD_IN_MAGIC);
    out.extend_from_slice(&[LEAD_IN_VERSION, 0, 0, 0]);
    out.extend_from_slice(raw);
    out.extend_from_slice(&(slot_block.len() as u32).to_le_bytes());
    out.extend_from_slice(slot_block);
    out.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Split a lead-in block (with any padding after it) into its readable part
/// and the sealed rest.
pub(crate) fn parse_lead_in(block: &[u8]) -> Result<LeadInOuter<'_>, AtvError> {
    let mut r = Reader::new(block);
    if r.take(4)? != LEAD_IN_MAGIC || r.take(4)? != [LEAD_IN_VERSION, 0, 0, 0] {
        return Err(AtvError::Corrupt);
    }
    let mut raw = [0u8; HEADER_LEN];
    raw.copy_from_slice(r.take(HEADER_LEN)?);
    let slots_len = r.u32()? as usize;
    let slot_block = r.take(slots_len)?;
    let sealed_len = r.u32()? as usize;
    let sealed = r.take(sealed_len)?;
    if r.rest().iter().any(|&b| b != 0) {
        return Err(AtvError::Corrupt);
    }
    Ok(LeadInOuter {
        raw,
        slot_block,
        sealed,
    })
}

/// Open the sealed part of a lead-in. `Corrupt` when it does not open (the
/// key is right: the slot already opened, so the content was changed).
pub(crate) fn open_lead_in(
    outer: &LeadInOuter<'_>,
    header: &Header,
    key: &Key,
) -> Result<LeadIn, AtvError> {
    let plain = open(
        key,
        header,
        &outer.raw,
        outer.slot_block,
        LEAD_IN_SEGMENT,
        LEAD_IN_LAST,
        outer.sealed,
    )
    .ok_or(AtvError::Corrupt)?;
    let mut r = Reader::new(&plain);
    let info_len = r.u32()? as usize;
    if info_len > MAX_INFO_LEN {
        return Err(AtvError::Corrupt);
    }
    let info = LiveInfo::from_bytes(r.take(info_len)?)?;
    let setup_len = r.u32()? as usize;
    if setup_len > MAX_SETUP_LEN {
        return Err(AtvError::Corrupt);
    }
    let setup = r.take(setup_len)?.to_vec();
    let mut root = [0u8; 32];
    root.copy_from_slice(r.take(32)?);
    let signature_len = r.u32()? as usize;
    let signature = r.take(signature_len)?.to_vec();
    if !r.done() {
        return Err(AtvError::Corrupt);
    }
    Ok(LeadIn {
        info,
        setup,
        root,
        signature,
    })
}

/// SHA-256 of the live info and the setup data, which the signature covers.
pub(crate) fn info_digest(info: &LiveInfo, setup: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(info.to_bytes());
    hasher.update(setup);
    hasher.finalize().into()
}

// ---------- sealing ----------

/// The 24-byte nonce: the header's 19-byte prefix, the segment number
/// (4 bytes, big-endian), then 1 on the last segment, 2 for the lead-in, 0
/// otherwise. The same layout as format 5's stream chunks, one per segment.
pub(crate) fn nonce(header: &Header, segment: u32, last: u8) -> [u8; 24] {
    let mut nonce = [0u8; 24];
    nonce[..19].copy_from_slice(&header.nonce_prefix);
    nonce[19..23].copy_from_slice(&segment.to_be_bytes());
    nonce[23] = last;
    nonce
}

/// Seal `plain` for one segment (or the lead-in). The associated data is
/// format 5's: header bytes 0-123 and the SHA-256 of the slot block, so a
/// segment cannot be moved to a video locked for other people.
pub(crate) fn seal(
    key: &Key,
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    segment: u32,
    last: u8,
    plain: &[u8],
) -> Result<Vec<u8>, AtvError> {
    use chacha20poly1305::aead::inout::InOutBuf;
    use chacha20poly1305::{AeadInOut, KeyInit as _, XChaCha20Poly1305, XNonce};
    let associated = crypto::associated_data(header, raw, Some(slot_block));
    let mut out = plain.to_vec();
    let tag = XChaCha20Poly1305::new_from_slice(key.as_slice())
        .map_err(|_| AtvError::Io(std::io::Error::other("bad key length")))?
        .encrypt_inout_detached(
            &XNonce::from(nonce(header, segment, last)),
            &associated,
            InOutBuf::from(out.as_mut_slice()),
        )
        .map_err(|_| AtvError::Io(std::io::Error::other("encryption failed")))?;
    out.extend_from_slice(tag.as_slice());
    Ok(out)
}

/// Open what [`seal`] made; `None` when it does not open.
pub(crate) fn open(
    key: &Key,
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    segment: u32,
    last: u8,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    use chacha20poly1305::aead::inout::InOutBuf;
    use chacha20poly1305::{AeadInOut, KeyInit as _, XChaCha20Poly1305, XNonce};
    let split = sealed.len().checked_sub(TAG_LEN)?;
    let (body, tag) = sealed.split_at(split);
    let tag: [u8; TAG_LEN] = tag.try_into().ok()?;
    let associated = crypto::associated_data(header, raw, Some(slot_block));
    let mut out = body.to_vec();
    XChaCha20Poly1305::new_from_slice(key.as_slice())
        .ok()?
        .decrypt_inout_detached(
            &XNonce::from(nonce(header, segment, last)),
            &associated,
            InOutBuf::from(out.as_mut_slice()),
            &tag.into(),
        )
        .ok()?;
    Some(out)
}

// ---------- Merkle tree (RFC 9162 shape) ----------

/// Leaf: SHA-256(0x00 ‖ segment number, 4 bytes big-endian ‖ sealed segment,
/// tag included).
pub(crate) fn leaf(segment: u32, sealed: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update([0u8]);
    hasher.update(segment.to_be_bytes());
    hasher.update(sealed);
    hasher.finalize().into()
}

fn node(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update([1u8]);
    hasher.update(left);
    hasher.update(right);
    hasher.finalize().into()
}

/// The largest power of two below `n` (n >= 2): where RFC 9162 splits a tree.
fn split(n: usize) -> usize {
    let mut k = 1;
    while k * 2 < n {
        k *= 2;
    }
    k
}

/// The root over `leaves` (at least one).
pub(crate) fn root(leaves: &[[u8; 32]]) -> [u8; 32] {
    match leaves {
        [] => Sha256::digest([]).into(),
        [only] => *only,
        _ => {
            let k = split(leaves.len());
            node(&root(&leaves[..k]), &root(&leaves[k..]))
        }
    }
}

/// The hashes that prove leaf `index` belongs to the tree, nearest first.
pub(crate) fn proof(leaves: &[[u8; 32]], index: usize) -> Vec<[u8; 32]> {
    if leaves.len() <= 1 {
        return Vec::new();
    }
    let k = split(leaves.len());
    if index < k {
        let mut path = proof(&leaves[..k], index);
        path.push(root(&leaves[k..]));
        path
    } else {
        let mut path = proof(&leaves[k..], index - k);
        path.push(root(&leaves[..k]));
        path
    }
}

/// Check a proof (RFC 9162 section 2.1.3.2).
pub(crate) fn verify_proof(
    leaf: &[u8; 32],
    index: u32,
    count: u32,
    proof: &[[u8; 32]],
    expected_root: &[u8; 32],
) -> bool {
    if index >= count {
        return false;
    }
    let mut f = index;
    let mut s = count - 1;
    let mut r = *leaf;
    for p in proof {
        if s == 0 {
            return false;
        }
        if f & 1 == 1 || f == s {
            r = node(p, &r);
            while f & 1 == 0 && f != 0 {
                f >>= 1;
                s >>= 1;
            }
        } else {
            r = node(&r, p);
        }
        f >>= 1;
        s >>= 1;
    }
    s == 0 && crypto::same_bytes(&r, expected_root)
}

/// The most proof hashes a tree of `count` leaves needs.
pub(crate) fn max_proof_len(count: u32) -> usize {
    let mut levels = 0;
    while (1u64 << levels) < u64::from(count) {
        levels += 1;
    }
    levels
}

// ---------- segment payload ----------

/// A segment as it travels in its data groups: the 16-byte header, the
/// Merkle proof, then the sealed fragment. Zero bytes follow to the end of
/// the data groups.
pub(crate) fn build_payload(
    segment: u32,
    last: bool,
    proof: &[[u8; 32]],
    sealed: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(SEGMENT_HEADER_LEN + proof.len() * 32 + sealed.len());
    out.extend_from_slice(&SEGMENT_MAGIC);
    out.extend_from_slice(&segment.to_le_bytes());
    out.push(if last { SEGMENT_LAST } else { 0 });
    out.push(proof.len() as u8);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
    for hash in proof {
        out.extend_from_slice(hash);
    }
    out.extend_from_slice(sealed);
    out
}

/// A segment's payload, read back.
pub(crate) struct Payload<'a> {
    pub segment: u32,
    pub last: bool,
    pub proof: Vec<[u8; 32]>,
    pub sealed: &'a [u8],
}

pub(crate) fn parse_payload(bytes: &[u8]) -> Result<Payload<'_>, AtvError> {
    let mut r = Reader::new(bytes);
    if r.take(4)? != SEGMENT_MAGIC {
        return Err(AtvError::Corrupt);
    }
    let segment = r.u32()?;
    let flags = r.u8()?;
    let proof_len = r.u8()? as usize;
    if r.u16()? != 0 || flags & !SEGMENT_LAST != 0 {
        return Err(AtvError::Corrupt);
    }
    let sealed_len = r.u32()? as usize;
    let mut proof = Vec::with_capacity(proof_len);
    for _ in 0..proof_len {
        let mut hash = [0u8; 32];
        hash.copy_from_slice(r.take(32)?);
        proof.push(hash);
    }
    let sealed = r.take(sealed_len)?;
    if sealed_len < TAG_LEN || r.rest().iter().any(|&b| b != 0) {
        return Err(AtvError::Corrupt);
    }
    Ok(Payload {
        segment,
        last: flags & SEGMENT_LAST != 0,
        proof,
        sealed,
    })
}

// ---------- group blocks ----------

/// Put a CRC-32 of `block`'s other bytes in its last 4 bytes.
pub(crate) fn seal_group(block: &mut [u8]) {
    let split = block.len().saturating_sub(GROUP_CHECK_LEN);
    let crc = crc32fast::hash(&block[..split]);
    block[split..].copy_from_slice(&crc.to_le_bytes());
}

/// Whether a repaired group's CRC-32 matches.
pub(crate) fn group_ok(block: &[u8]) -> bool {
    let Some(split) = block.len().checked_sub(GROUP_CHECK_LEN) else {
        return false;
    };
    block[split..] == crc32fast::hash(&block[..split]).to_le_bytes()
}

/// The parity group: byte by byte, the XOR of the data groups' blocks.
/// This is Reed-Solomon over GF(256) with one parity symbol (root 1), which
/// rebuilds any one lost group.
pub(crate) fn xor_into(parity: &mut [u8], block: &[u8]) {
    for (p, b) in parity.iter_mut().zip(block) {
        *p ^= b;
    }
}

// ---------- reading helper ----------

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], AtvError> {
        let end = self.at.checked_add(len).ok_or(AtvError::Corrupt)?;
        let slice = self.bytes.get(self.at..end).ok_or(AtvError::Corrupt)?;
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, AtvError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, AtvError> {
        Ok(u16::from_le_bytes([self.u8()?, self.u8()?]))
    }

    fn u32(&mut self) -> Result<u32, AtvError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, AtvError> {
        Ok(u64::from(self.u32()?) | (u64::from(self.u32()?) << 32))
    }

    fn text(&mut self) -> Result<String, AtvError> {
        let len = usize::from(self.u8()?);
        let bytes = self.take(len)?;
        let text = std::str::from_utf8(bytes).map_err(|_| AtvError::Corrupt)?;
        if !text.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
            return Err(AtvError::Corrupt);
        }
        Ok(text.to_string())
    }

    fn rest(&self) -> &'a [u8] {
        self.bytes.get(self.at..).unwrap_or_default()
    }

    fn done(&self) -> bool {
        self.at == self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;

    fn hashes(n: usize) -> Vec<[u8; 32]> {
        (0..n).map(|i| leaf(i as u32, &[i as u8; 7])).collect()
    }

    #[test]
    fn every_proof_checks_and_a_wrong_one_does_not() {
        for n in 1..=33usize {
            let leaves = hashes(n);
            let top = root(&leaves);
            for i in 0..n {
                let path = proof(&leaves, i);
                assert!(path.len() <= max_proof_len(n as u32), "{n} {i}");
                assert!(
                    verify_proof(&leaves[i], i as u32, n as u32, &path, &top),
                    "{n} {i}"
                );
                // Another position, another leaf or a changed root fails.
                if n > 1 {
                    let other = (i + 1) % n;
                    assert!(!verify_proof(
                        &leaves[i],
                        other as u32,
                        n as u32,
                        &path,
                        &top
                    ));
                    assert!(!verify_proof(
                        &leaves[other],
                        i as u32,
                        n as u32,
                        &path,
                        &top
                    ));
                }
                let mut bad = top;
                bad[0] ^= 1;
                assert!(!verify_proof(&leaves[i], i as u32, n as u32, &path, &bad));
            }
        }
    }

    fn header() -> Header {
        let mut header = Header::v5(crate::types::Mode::Robust {
            cell: crate::types::Cell::C4,
            parity: 64,
        });
        header.encrypted = true;
        header.signed = true;
        header.live = true;
        header.slots = 1;
        header.recipients = 1;
        header.salt = [4; 16];
        header.nonce_prefix = [5; 19];
        header
    }

    fn info() -> LiveInfo {
        LiveInfo {
            tier: 1,
            fps: 30,
            data_groups: 3,
            lead_in_groups: 1,
            segment_ms: SEGMENT_MS,
            segment_count: 5,
            duration_ms: 9_500,
            width: 1280,
            height: 720,
            video_codec: "av01.0.05M.08".to_string(),
            audio_codec: "opus".to_string(),
        }
    }

    #[test]
    fn the_lead_in_round_trips_and_a_changed_slot_block_does_not_open() {
        let header = header();
        let raw = header.to_bytes();
        let key: Key = Zeroizing::new([9u8; 32]);
        let lead = LeadIn {
            info: info(),
            setup: vec![1, 2, 3, 4],
            root: [7; 32],
            signature: vec![8; 100],
        };
        let slots = vec![6u8; 40];
        let mut block = build_lead_in(&raw, &slots, &lead, &header, &key).unwrap();
        block.extend_from_slice(&[0; 50]);
        let outer = parse_lead_in(&block).unwrap();
        assert_eq!(outer.raw, raw);
        let opened = open_lead_in(&outer, &header, &key).unwrap();
        assert_eq!(opened.info, lead.info);
        assert_eq!(opened.setup, lead.setup);
        assert_eq!(opened.root, lead.root);
        assert_eq!(opened.signature, lead.signature);
        // The slot block is bound to the sealed part.
        let start = 8 + HEADER_LEN + 4;
        block[start] ^= 1;
        let outer = parse_lead_in(&block).unwrap();
        assert!(open_lead_in(&outer, &header, &key).is_err());
    }

    #[test]
    fn live_info_is_strict() {
        let bytes = info().to_bytes();
        assert_eq!(LiveInfo::from_bytes(&bytes).unwrap(), info());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(LiveInfo::from_bytes(&extra).is_err());
        let mut bad_fps = bytes.clone();
        bad_fps[2] = 25;
        assert!(LiveInfo::from_bytes(&bad_fps).is_err());
    }

    #[test]
    fn segments_seal_with_their_own_number_only() {
        let header = header();
        let raw = header.to_bytes();
        let key: Key = Zeroizing::new([3u8; 32]);
        let sealed = seal(&key, &header, &raw, b"slots", 4, 0, b"fragment").unwrap();
        assert_eq!(
            open(&key, &header, &raw, b"slots", 4, 0, &sealed).unwrap(),
            b"fragment"
        );
        assert!(open(&key, &header, &raw, b"slots", 5, 0, &sealed).is_none());
        assert!(open(&key, &header, &raw, b"slots", 4, 1, &sealed).is_none());
        assert!(open(&key, &header, &raw, b"other", 4, 0, &sealed).is_none());
    }

    #[test]
    fn payloads_round_trip_and_padding_must_be_zero() {
        let proof = vec![[1u8; 32], [2u8; 32]];
        let mut bytes = build_payload(7, true, &proof, &[5u8; 40]);
        bytes.extend_from_slice(&[0; 30]);
        let p = parse_payload(&bytes).unwrap();
        assert_eq!(
            (p.segment, p.last, p.proof.clone(), p.sealed.len()),
            (7, true, proof, 40)
        );
        let end = bytes.len() - 1;
        bytes[end] = 1;
        assert!(parse_payload(&bytes).is_err());
    }

    #[test]
    fn group_checks_catch_a_flipped_bit_and_parity_rebuilds_a_group() {
        let mut a = vec![3u8; 64];
        let mut b = vec![200u8; 64];
        seal_group(&mut a);
        seal_group(&mut b);
        assert!(group_ok(&a) && group_ok(&b));
        let mut parity = vec![0u8; 64];
        xor_into(&mut parity, &a);
        xor_into(&mut parity, &b);
        let mut rebuilt = parity.clone();
        xor_into(&mut rebuilt, &a);
        assert_eq!(rebuilt, b);
        b[10] ^= 4;
        assert!(!group_ok(&b));
    }
}
