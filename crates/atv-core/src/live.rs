//! Building blocks for live decode (build plan step 2): the pieces a browser
//! extension needs to read an ATV video as it plays, built so they compile
//! without the "native" feature, for WebAssembly.
//!
//! For now: repairing one group of 15 format 3 Robust frames from the cell
//! confidences a GPU reader produced, reading a frame's tag, the Argon2id
//! step of a password, and checking a signature block. The live format
//! itself (segments, Merkle root, live tags) comes in step 3.

use zeroize::Zeroizing;

use crate::crypto::{ArgonSettings, SecretString, argon2id};
use crate::error::AtvError;
use crate::format::Layout;
use crate::format::header::HEADER_LEN;
use crate::identity::{self, Identity, Signer};
use crate::robust::{GROUP_FRAMES, LdpcGroupCodec};
use crate::types::{Cell, Resolution};

/// Frames in one repair group.
pub const FRAMES_PER_GROUP: usize = GROUP_FRAMES;

/// The quality tiers of a live video (spec 5.4e; owner's decision 16 Dec
/// 2026: Standard by default). Every tier is 1080p with strong repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tier {
    /// 8 x 8 blocks at 30 frames a second: about 0.6 Mbit/s, a 480p inner video.
    Safe,
    /// 4 x 4 blocks at 30 frames a second: about 2.4 Mbit/s, a 720p inner video.
    #[default]
    Standard,
    /// 4 x 4 blocks at 60 frames a second: about 5.7 Mbit/s, a 1080p inner video.
    High,
}

impl Tier {
    pub fn cell(self) -> Cell {
        match self {
            Tier::Safe => Cell::C8,
            Tier::Standard | Tier::High => Cell::C4,
        }
    }

    /// Frames a second of the ATV (upload) video.
    pub fn fps(self) -> u32 {
        match self {
            Tier::Safe | Tier::Standard => 30,
            Tier::High => 60,
        }
    }

    /// Data groups per 2-second segment (a parity group follows them).
    pub fn data_groups(self) -> u8 {
        match self {
            Tier::Safe | Tier::Standard => 3,
            Tier::High => 7,
        }
    }

    /// Height of the inner video; it is never made larger than the source.
    pub fn inner_height(self) -> u32 {
        match self {
            Tier::Safe => 480,
            Tier::Standard => 720,
            Tier::High => 1080,
        }
    }

    /// Opus bit rate (kbit/s) and channels.
    pub fn audio(self) -> (u32, u32) {
        match self {
            Tier::Safe => (32, 1),
            Tier::Standard | Tier::High => (48, 2),
        }
    }

    pub(crate) fn code(self) -> u8 {
        match self {
            Tier::Safe => 0,
            Tier::Standard => 1,
            Tier::High => 2,
        }
    }
}

/// What to make a live video from.
#[derive(Debug, Clone)]
pub struct LiveOptions {
    /// Any video ffmpeg can read.
    pub input: std::path::PathBuf,
    /// The ATV video to write (`.mp4`).
    pub output: std::path::PathBuf,
    pub tier: Tier,
    /// Lock with a password and/or key file ...
    pub protection: Option<crate::Protection>,
    /// ... or for these people (one of the two, never neither).
    pub recipients: Vec<crate::PublicIdentity>,
    /// Every live video is signed.
    pub sign_with: Identity,
    pub tools: crate::FfmpegTools,
}

/// What [`encode_live`] made.
#[derive(Debug, Clone)]
pub struct LiveReport {
    pub output: std::path::PathBuf,
    pub segments: u32,
    /// Frames of the ATV video, header frames included.
    pub frames: u64,
    pub file_bytes: u64,
    /// Size and length of the inner video.
    pub inner_width: u32,
    pub inner_height: u32,
    pub seconds: f64,
    /// The largest segment against the room each segment has, in bytes.
    pub largest_segment: u64,
    pub segment_room: u64,
    /// How many times the inner video was encoded to fit (1 when it fit at once).
    pub encodes: u32,
}

/// Make a live video (spec 5.4e): the input re-encoded as AV1 and Opus in
/// 2-second segments, each sealed and covered by the signed Merkle root,
/// drawn as Robust frames. Needs an ffmpeg with SVT-AV1 and Opus.
#[cfg(feature = "native")]
pub fn encode_live(
    opts: &LiveOptions,
    mut on_event: impl FnMut(crate::Event),
    cancel: &crate::CancelToken,
) -> Result<LiveReport, AtvError> {
    crate::live_encode::encode(opts, &mut on_event, cancel)
}

/// Repairs groups of format 3 Robust frames (LDPC, spec 5.4b).
pub struct GroupReader {
    layout: Layout,
    codec: LdpcGroupCodec,
}

impl GroupReader {
    /// A reader for one grid and repair strength (`parity` 64 = strong,
    /// 32 = standard, as in the video's header).
    pub fn new(resolution: Resolution, cell: Cell, parity: u8) -> Result<GroupReader, AtvError> {
        if parity != 32 && parity != 64 {
            return Err(AtvError::InvalidInput {
                message: format!("repair strength {parity} is not 32 or 64"),
            });
        }
        let layout = Layout {
            width: resolution.width() as usize,
            height: resolution.height() as usize,
            cell: cell.pixels() as usize,
        };
        Ok(GroupReader {
            layout,
            codec: LdpcGroupCodec::new(layout, parity),
        })
    }

    /// Cells in one frame: the length of each frame's confidences.
    pub fn cells(&self) -> usize {
        self.layout.capacity() * 8
    }

    /// Bytes one repaired group gives back.
    pub fn block_len(&self) -> usize {
        self.codec.block_len()
    }

    /// The frame's index among the data frames, read from its tag (with the
    /// tag's own Reed-Solomon repair), or `None` when the tag is unreadable.
    /// `soft` holds one confidence per cell, row by row, as two's-complement
    /// bytes: above 0 leans white (1), at or below 0 leans black (0).
    pub fn read_tag(&self, soft: &[u8]) -> Option<u32> {
        if soft.len() != self.cells() {
            return None;
        }
        let mut bits = vec![0u8; self.layout.capacity()];
        for (byte, cells) in bits.iter_mut().zip(soft.chunks_exact(8)) {
            for (k, &value) in cells.iter().enumerate() {
                if (value as i8) > 0 {
                    *byte |= 0x80 >> k;
                }
            }
        }
        self.codec.read_tag(&bits).map(|tag| tag.index)
    }

    /// Repair one group. `frames` has the 15 frames' confidences in order
    /// (each [`GroupReader::cells`] two's-complement bytes; `None` for a lost
    /// frame). Writes [`GroupReader::block_len`] bytes to `block` and returns
    /// how many bytes were repaired, or `None` when the group is past repair.
    pub fn recover(&self, frames: &[Option<&[u8]>], block: &mut [u8]) -> Option<u64> {
        let cells = self.cells();
        if frames.len() != GROUP_FRAMES
            || block.len() != self.block_len()
            || frames.iter().flatten().any(|soft| soft.len() != cells)
        {
            return None;
        }
        self.codec.recover(frames, block)
    }
}

/// A live frame's tag (spec 5.4e).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveFrameTag {
    /// The frame's position among the data frames.
    pub index: u32,
    /// The frame is in the video's last group.
    pub last_group: bool,
    /// The segment its group belongs to (`u32::MAX` for the lead-in).
    pub segment: u32,
    /// [`KIND_DATA`], [`KIND_PARITY`] or [`KIND_LEAD_IN`].
    pub kind: u8,
    /// The group's number in its run; a run's parity group comes last.
    pub group: u8,
}

/// Live group kinds, as in [`LiveFrameTag::kind`].
pub const KIND_DATA: u8 = crate::robust::LIVE_DATA;
pub const KIND_PARITY: u8 = crate::robust::LIVE_PARITY;
pub const KIND_LEAD_IN: u8 = crate::robust::LIVE_LEAD_IN;
/// The segment number in the lead-in's tags.
pub const LEAD_IN_SEGMENT: u32 = crate::live_stream::LEAD_IN_SEGMENT;

impl GroupReader {
    /// A live frame's tag, or `None` when the tag is unreadable or not live.
    pub fn read_live_tag(&self, soft: &[u8]) -> Option<LiveFrameTag> {
        if soft.len() != self.cells() {
            return None;
        }
        let bits = pack(soft, self.layout.capacity());
        let tag = self.codec.read_tag(&bits)?;
        let live = tag.live?;
        Some(LiveFrameTag {
            index: tag.index,
            last_group: tag.last_group,
            segment: live.segment,
            kind: live.kind,
            group: live.group,
        })
    }

    /// Bytes a live group carries: its block less the CRC-32.
    pub fn payload_len(&self) -> usize {
        self.block_len() - crate::live_format::GROUP_CHECK_LEN
    }

    /// Repair a live group and check its CRC-32. Returns its payload
    /// ([`GroupReader::payload_len`] bytes), or `None` when it is lost.
    pub fn recover_payload(&self, frames: &[Option<&[u8]>]) -> Option<Vec<u8>> {
        let mut block = vec![0u8; self.block_len()];
        self.recover(frames, &mut block)?;
        if !crate::live_format::group_ok(&block) {
            return None;
        }
        block.truncate(self.payload_len());
        Some(block)
    }
}

fn pack(soft: &[u8], capacity: usize) -> Vec<u8> {
    let mut bits = vec![0u8; capacity];
    for (byte, cells) in bits.iter_mut().zip(soft.chunks_exact(8)) {
        for (k, &value) in cells.iter().enumerate() {
            if (value as i8) > 0 {
                *byte |= 0x80 >> k;
            }
        }
    }
    bits
}

/// Rebuild a run's lost group: XOR of the parity payload and the other
/// data payloads (spec 5.4e). All slices are payload-sized.
pub fn rebuild_group(parity: &[u8], others: &[&[u8]]) -> Vec<u8> {
    let mut out = parity.to_vec();
    for other in others {
        crate::live_format::xor_into(&mut out, other);
    }
    out
}

/// An opened live video: what the lead-in says, the key to its segments,
/// and who signed it (the signature was checked). Made from the lead-in's
/// data groups put back together.
pub struct LiveSession {
    header: crate::format::header::Header,
    raw: [u8; crate::format::header::HEADER_LEN],
    slot_block: Vec<u8>,
    file_key: crate::crypto::Key,
    key: crate::crypto::Key,
    lead: crate::live_format::LeadIn,
    signer: Signer,
}

impl LiveSession {
    /// Open with a password and/or key file, or an identity.
    pub fn open(
        lead_in: &[u8],
        protection: Option<&crate::Protection>,
        identity: Option<&Identity>,
    ) -> Result<LiveSession, AtvError> {
        LiveSession::open_with(lead_in, |header, raw, slots| {
            crate::live_stream::unlock_file_key(header, raw, slots, protection, identity)
        })
    }

    /// Open with the video's file key, as the ATV desktop app hands it to the
    /// browser extension (or as kept from an earlier opening). It is checked
    /// against the header's commitment; a wrong key is `WrongKey`.
    pub fn open_with_file_key(
        lead_in: &[u8],
        file_key: &[u8; 32],
    ) -> Result<LiveSession, AtvError> {
        LiveSession::open_with(lead_in, |header, _, _| {
            let key: crate::crypto::Key = Zeroizing::new(*file_key);
            crate::crypto::check_commitment(&key, header).map_err(|_| AtvError::WrongKey)?;
            Ok(key)
        })
    }

    fn open_with(
        lead_in: &[u8],
        unlock: impl FnOnce(
            &crate::format::header::Header,
            &[u8; crate::format::header::HEADER_LEN],
            &[u8],
        ) -> Result<crate::crypto::Key, AtvError>,
    ) -> Result<LiveSession, AtvError> {
        use sha2::Digest as _;
        let outer = crate::live_format::parse_lead_in(lead_in)?;
        let header = crate::format::header::Header::from_bytes(&outer.raw)?;
        if !header.live {
            return Err(AtvError::NotAtvVideo);
        }
        let file_key = unlock(&header, &outer.raw, outer.slot_block)?;
        let key = crate::crypto::live_segment_key(&file_key, &header)?;
        let lead = crate::live_format::open_lead_in(&outer, &header, &key)?;
        let slots: [u8; 32] = sha2::Sha256::digest(outer.slot_block).into();
        let info = crate::live_format::info_digest(&lead.info, &lead.setup);
        let signer = identity::verify_over(
            &lead.signature,
            &outer.raw,
            identity::Signed::Live {
                slots: &slots,
                info: &info,
                root: &lead.root,
            },
        )?;
        Ok(LiveSession {
            raw: outer.raw,
            slot_block: outer.slot_block.to_vec(),
            header,
            file_key,
            key,
            lead,
            signer,
        })
    }

    /// Open with a password only (the browser's way in without the desktop app).
    pub fn open_with_password(lead_in: &[u8], password: &str) -> Result<LiveSession, AtvError> {
        let protection = crate::Protection {
            password: Some(crate::SecretString::new(password.to_string())),
            key_file: None,
        };
        LiveSession::open(lead_in, Some(&protection), None)
    }

    pub fn segment_count(&self) -> u32 {
        self.lead.info.segment_count
    }
    pub fn data_groups(&self) -> u8 {
        self.lead.info.data_groups
    }
    pub fn lead_in_groups(&self) -> u16 {
        self.lead.info.lead_in_groups
    }
    /// Frames a second of the ATV video.
    pub fn fps(&self) -> u8 {
        self.lead.info.fps
    }
    pub fn duration_ms(&self) -> u64 {
        self.lead.info.duration_ms
    }
    pub fn width(&self) -> u16 {
        self.lead.info.width
    }
    pub fn height(&self) -> u16 {
        self.lead.info.height
    }
    pub fn video_codec(&self) -> &str {
        &self.lead.info.video_codec
    }
    pub fn audio_codec(&self) -> &str {
        &self.lead.info.audio_codec
    }
    /// The inner video's setup data (`ftyp` and `moov`), for the player first.
    pub fn setup(&self) -> &[u8] {
        &self.lead.setup
    }
    pub fn signer(&self) -> &Signer {
        &self.signer
    }

    /// The video's file key: what the ATV app hands the extension, and what
    /// the extension may keep for this video. Treat it like a password.
    pub fn file_key(&self) -> [u8; 32] {
        *self.file_key
    }

    /// Whether the video is locked for people (rather than a password or
    /// key file), read from a lead-in's readable part without any key.
    pub fn locked_for_people(lead_in: &[u8]) -> Result<bool, AtvError> {
        let outer = crate::live_format::parse_lead_in(lead_in)?;
        let header = crate::format::header::Header::from_bytes(&outer.raw)?;
        Ok(header.recipients > 0)
    }

    /// Check segment `s` (its data groups' payloads end to end) against the
    /// signed Merkle root and open it. `Corrupt` when it fails: it must not
    /// be played.
    pub fn open_segment(&self, s: u32, payload: &[u8]) -> Result<Vec<u8>, AtvError> {
        let count = self.segment_count();
        let parsed = crate::live_format::parse_payload(payload)?;
        let last = s + 1 == count;
        if parsed.segment != s || parsed.last != last {
            return Err(AtvError::Corrupt);
        }
        let leaf = crate::live_format::leaf(s, parsed.sealed);
        if !crate::live_format::verify_proof(&leaf, s, count, &parsed.proof, &self.lead.root) {
            return Err(AtvError::Corrupt);
        }
        crate::live_format::open(
            &self.key,
            &self.header,
            &self.raw,
            &self.slot_block,
            s,
            u8::from(last),
            parsed.sealed,
        )
        .ok_or(AtvError::Corrupt)
    }
}

/// The Argon2id step of a password, with ATV's settings (64 MiB, 3 passes,
/// 4 lanes, spec 6.1), over the NFC-normalised password.
pub fn argon2id_key(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, AtvError> {
    let password = SecretString::new(password.to_string());
    argon2id(&password, salt, ArgonSettings::DEFAULT).map_err(|()| AtvError::WrongKey)
}

/// Check a format 4 signature block over a header and a SHA-256 (spec 6.5).
pub fn verify_signature(
    block: &[u8],
    header: &[u8; HEADER_LEN],
    sha256: &[u8; 32],
) -> Result<Signer, AtvError> {
    identity::verify(block, header, sha256)
}

/// A format 4 signature block made from a raw identity secret. Signing is
/// deterministic, so this needs no randomness. For tests and measurements;
/// real signing goes through an identity file.
pub fn sign_with_secret(
    secret: [u8; 32],
    name: &str,
    header: &[u8; HEADER_LEN],
    sha256: &[u8; 32],
) -> Result<Vec<u8>, AtvError> {
    let identity = Identity::from_secret(name.to_string(), Zeroizing::new(secret));
    identity::sign(&identity, header, sha256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::noise;

    /// Draw a group as a GPU reader would see it: each bit as a confidence
    /// of +-100, then damage it.
    fn soft_group(reader: &GroupReader, block: &[u8], first_index: u32) -> Vec<Vec<u8>> {
        let mut frames = vec![vec![0u8; reader.layout.capacity()]; GROUP_FRAMES];
        reader.codec.protect(block, first_index, false, &mut frames);
        frames
            .iter()
            .map(|bits| {
                (0..reader.cells())
                    .map(|cell| {
                        let one = bits[cell / 8] & (0x80 >> (cell % 8)) != 0;
                        (if one { 100i8 } else { -100i8 }) as u8
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_damaged_group_with_a_lost_frame_is_repaired() {
        let reader = GroupReader::new(Resolution::P1080, Cell::C4, 64).unwrap();
        let block = noise(reader.block_len(), 7);
        let mut frames = soft_group(&reader, &block, 30);
        // Like YouTube's 720p H.264 copy at its worst (0.14% wrong): flip
        // about one cell in 1,000 the wrong way, make one in 50 unsure, and
        // lose one whole frame.
        let damage = noise(reader.cells() * GROUP_FRAMES, 8);
        for (f, frame) in frames.iter_mut().enumerate() {
            for (cell, value) in frame.iter_mut().enumerate() {
                let roll = damage[f * reader.cells() + cell];
                if roll < 1 && cell % 4 == 0 {
                    *value = (-(*value as i8)) as u8;
                } else if roll < 6 {
                    *value = if (*value as i8) > 0 { 3 } else { (-3i8) as u8 };
                }
            }
        }
        assert_eq!(reader.read_tag(&frames[4]), Some(34));
        let mut views: Vec<Option<&[u8]>> = frames.iter().map(|f| Some(f.as_slice())).collect();
        views[9] = None;
        let mut out = vec![0u8; reader.block_len()];
        let repaired = reader.recover(&views, &mut out).unwrap();
        assert!(repaired > 0);
        assert_eq!(out, block);
    }

    #[test]
    fn wrong_sizes_and_settings_are_refused() {
        assert!(GroupReader::new(Resolution::P1080, Cell::C4, 48).is_err());
        let reader = GroupReader::new(Resolution::P2160, Cell::C8, 32).unwrap();
        let short = vec![0u8; 10];
        let mut out = vec![0u8; reader.block_len()];
        assert!(
            reader
                .recover(&[Some(short.as_slice())], &mut out)
                .is_none()
        );
        assert_eq!(reader.read_tag(&short), None);
    }

    #[test]
    fn a_test_signature_verifies_and_a_changed_one_does_not() {
        let header = [7u8; HEADER_LEN];
        let sha = [9u8; 32];
        let mut block = sign_with_secret([1u8; 32], "Test", &header, &sha).unwrap();
        assert_eq!(
            verify_signature(&block, &header, &sha).unwrap().name,
            "Test"
        );
        assert!(verify_signature(&block, &header, &[8u8; 32]).is_err());
        let last = block.len() - 1;
        block[last] ^= 1;
        assert!(verify_signature(&block, &header, &sha).is_err());
    }
}
