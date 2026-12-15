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
