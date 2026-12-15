//! Format 5's slot block (spec "Header and slot block"): the ways into an
//! encrypted video, each a typed slot wrapping the same random file key.
//!
//! The block follows the header frames, ahead of the sealed body, and is not
//! encrypted: `ATVS`, the slot count, 3 zero bytes, then each slot as type,
//! group (0 in v5), body length (u16, little-endian) and body.

use crate::error::AtvError;
use crate::format::header::{Header, MAX_SLOTS};

const MAGIC: &[u8; 4] = b"ATVS";
/// Bytes before the first slot.
pub(crate) const BLOCK_HEADER_LEN: usize = 8;
/// Bytes before each slot's body.
pub(crate) const SLOT_HEADER_LEN: usize = 4;

/// A person: the v4 recipient stanza, unchanged.
pub(crate) const TYPE_PERSON: u8 = 1;
/// A password and/or key file.
pub(crate) const TYPE_PASSWORD: u8 = 2;
/// Reserved for a time lock (spec "Room for later").
pub(crate) const TYPE_TIME_LOCK: u8 = 3;
/// Reserved for a share of a 2-of-3 split.
pub(crate) const TYPE_SHARE: u8 = 4;

/// One slot of the block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    pub kind: u8,
    pub body: Vec<u8>,
}

/// The body length each known slot type must have.
fn body_len(kind: u8) -> Option<usize> {
    match kind {
        TYPE_PERSON => Some(crate::identity::STANZA_LEN),
        TYPE_PASSWORD => Some(crate::crypto::PASSWORD_SLOT_LEN),
        _ => None,
    }
}

/// Size of a block holding `slots` slots of `kind`.
pub(crate) fn block_len(kind: u8, slots: usize) -> usize {
    BLOCK_HEADER_LEN + slots * (SLOT_HEADER_LEN + body_len(kind).unwrap_or_default())
}

/// Lay out a slot block. Every slot must have its type's exact length.
pub(crate) fn build(slots: &[Slot]) -> Result<Vec<u8>, AtvError> {
    let count = u8::try_from(slots.len())
        .ok()
        .filter(|&count| count <= MAX_SLOTS)
        .ok_or_else(|| AtvError::invalid("a video can have at most 64 ways in"))?;
    let mut block = Vec::with_capacity(
        BLOCK_HEADER_LEN
            + slots
                .iter()
                .map(|slot| SLOT_HEADER_LEN + slot.body.len())
                .sum::<usize>(),
    );
    block.extend_from_slice(MAGIC);
    block.push(count);
    block.extend_from_slice(&[0; 3]);
    for slot in slots {
        if body_len(slot.kind) != Some(slot.body.len()) {
            return Err(AtvError::invalid("a slot has the wrong size for its type"));
        }
        block.push(slot.kind);
        block.push(0);
        block.extend_from_slice(&(slot.body.len() as u16).to_le_bytes());
        block.extend_from_slice(&slot.body);
    }
    Ok(block)
}

/// How many bytes the slot block of a video with this header takes, read
/// from its first bytes: the types decide the lengths, so the 8-byte block
/// header and then each slot header are enough to know where the body
/// starts. `Ok(Err(n))` asks for at least `n` bytes before it can tell.
pub(crate) fn needed(header: &Header, start: &[u8]) -> Result<Result<usize, usize>, AtvError> {
    if header.slots == 0 {
        return Ok(Ok(0));
    }
    let mut at = BLOCK_HEADER_LEN;
    for _ in 0..header.slots {
        let Some(slot_header) = start.get(at..at + SLOT_HEADER_LEN) else {
            return Ok(Err(at + SLOT_HEADER_LEN));
        };
        let len = usize::from(u16::from_le_bytes([slot_header[2], slot_header[3]]));
        at += SLOT_HEADER_LEN + len;
    }
    Ok(Ok(at))
}

/// Parse the slot block of a version 5 header, strictly (spec "Strict
/// parsing"): wrong magic, a count other than the header's, a group or
/// reserved byte that is not zero, a body length wrong for its type, a mix
/// of types the writer never makes, or bytes left over all mean this is not
/// an ATV video. A reserved type means a newer ATV made it.
pub(crate) fn parse(header: &Header, block: &[u8]) -> Result<Vec<Slot>, AtvError> {
    if header.slots == 0 {
        return if block.is_empty() {
            Ok(Vec::new())
        } else {
            Err(AtvError::NotAtvVideo)
        };
    }
    let (start, mut rest) = block
        .split_at_checked(BLOCK_HEADER_LEN)
        .ok_or(AtvError::NotAtvVideo)?;
    if &start[..4] != MAGIC || start[4] != header.slots || start[5..8] != [0, 0, 0] {
        return Err(AtvError::NotAtvVideo);
    }
    let mut slots = Vec::with_capacity(usize::from(header.slots));
    for _ in 0..header.slots {
        let (slot_header, after) = rest
            .split_at_checked(SLOT_HEADER_LEN)
            .ok_or(AtvError::NotAtvVideo)?;
        let kind = slot_header[0];
        if kind == TYPE_TIME_LOCK || kind == TYPE_SHARE {
            return Err(AtvError::UnsupportedVersion {
                version: header.version,
            });
        }
        let len = usize::from(u16::from_le_bytes([slot_header[2], slot_header[3]]));
        if slot_header[1] != 0 || body_len(kind) != Some(len) {
            return Err(AtvError::NotAtvVideo);
        }
        let (body, after) = after.split_at_checked(len).ok_or(AtvError::NotAtvVideo)?;
        slots.push(Slot {
            kind,
            body: body.to_vec(),
        });
        rest = after;
    }
    if !rest.is_empty() {
        return Err(AtvError::NotAtvVideo);
    }
    // The writer makes either one password slot, matching the header's
    // password and key-file flags, or person slots only.
    let secret = header.password_used || header.key_file_used;
    let fits = if secret {
        slots.len() == 1 && slots[0].kind == TYPE_PASSWORD
    } else {
        slots.iter().all(|slot| slot.kind == TYPE_PERSON)
    };
    if !fits {
        return Err(AtvError::NotAtvVideo);
    }
    Ok(slots)
}

/// The person slots' bodies back to back, as the v4 code reads stanzas.
pub(crate) fn person_stanzas(slots: &[Slot]) -> Vec<u8> {
    slots
        .iter()
        .filter(|slot| slot.kind == TYPE_PERSON)
        .flat_map(|slot| slot.body.iter().copied())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::header::VERSION_5;
    use crate::types::Mode;

    fn people_header(count: u8) -> Header {
        let mut header = Header::v5(Mode::Lossless);
        header.encrypted = true;
        header.slots = count;
        header.recipients = count;
        header
    }

    fn person(fill: u8) -> Slot {
        Slot {
            kind: TYPE_PERSON,
            body: vec![fill; crate::identity::STANZA_LEN],
        }
    }

    #[test]
    fn two_people_take_the_documented_3312_bytes() {
        let block = build(&[person(1), person(2)]).unwrap();
        assert_eq!(block.len(), 3_312);
        assert_eq!(block_len(TYPE_PERSON, 2), 3_312);
        assert_eq!(&block[..8], b"ATVS\x02\0\0\0");
        assert_eq!(&block[8..12], &[1, 0, 0x70, 0x06]);
        let header = people_header(2);
        assert_eq!(needed(&header, &block[..10]).unwrap(), Err(12));
        assert_eq!(needed(&header, &block[..12]).unwrap(), Err(1_664));
        assert_eq!(needed(&header, &block).unwrap(), Ok(3_312));
        assert_eq!(parse(&header, &block).unwrap(), vec![person(1), person(2)]);
        assert_eq!(person_stanzas(&parse(&header, &block).unwrap()).len(), 3_296);
    }

    #[test]
    fn a_password_slot_is_56_bytes_with_its_header() {
        let slot = Slot {
            kind: TYPE_PASSWORD,
            body: vec![7; 48],
        };
        let block = build(std::slice::from_ref(&slot)).unwrap();
        assert_eq!(block.len(), 8 + 4 + 48);
        let mut header = Header::v5(Mode::Lossless);
        header.encrypted = true;
        header.password_used = true;
        header.slots = 1;
        assert_eq!(parse(&header, &block).unwrap(), vec![slot]);
        // A person slot where the header says password is refused.
        let wrong = build(&[person(1)]).unwrap();
        assert!(matches!(parse(&header, &wrong), Err(AtvError::NotAtvVideo)));
    }

    #[test]
    fn strict_parsing_refuses_every_malformed_block() {
        let header = people_header(1);
        let good = build(&[person(1)]).unwrap();
        let mut cases: Vec<Vec<u8>> = Vec::new();
        let mut magic = good.clone();
        magic[0] = b'X';
        cases.push(magic);
        let mut count = good.clone();
        count[4] = 2;
        cases.push(count);
        let mut reserved = good.clone();
        reserved[6] = 1;
        cases.push(reserved);
        let mut group = good.clone();
        group[9] = 1;
        cases.push(group);
        let mut unknown = good.clone();
        unknown[8] = 9;
        cases.push(unknown);
        let mut length = good.clone();
        length[10] = 0x6f;
        cases.push(length);
        cases.push(good[..good.len() - 1].to_vec());
        let mut extra = good.clone();
        extra.push(0);
        cases.push(extra);
        for (at, case) in cases.iter().enumerate() {
            assert!(
                matches!(parse(&header, case), Err(AtvError::NotAtvVideo)),
                "case {at}"
            );
        }
        for reserved_type in [TYPE_TIME_LOCK, TYPE_SHARE] {
            let mut newer = good.clone();
            newer[8] = reserved_type;
            assert!(matches!(
                parse(&header, &newer),
                Err(AtvError::UnsupportedVersion { version: VERSION_5 })
            ));
        }
        assert!(build(&vec![person(0); 65]).is_err());
    }
}
