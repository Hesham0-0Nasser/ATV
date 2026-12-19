//! Format 5's slot block (spec "Header and slot block"): the ways into an
//! encrypted video, each a typed slot wrapping the same random file key.
//!
//! The block follows the header frames, ahead of the sealed body, and is not
//! encrypted: `ATVS`, the slot count, 3 zero bytes, then each slot as type,
//! group, body length (u16, little-endian) and body. The group is 0 except
//! for a combined time capsule's time lock slot, which is group 1 (spec 5.4d).

use crate::error::AtvError;
use crate::format::header::{Header, MAX_SLOTS, RULE_ALL_GROUPS, RULE_ANY_SLOT, RULE_TIME_ONLY};

const MAGIC: &[u8; 4] = b"ATVS";
/// Bytes before the first slot.
pub(crate) const BLOCK_HEADER_LEN: usize = 8;
/// Bytes before each slot's body.
pub(crate) const SLOT_HEADER_LEN: usize = 4;

/// A person: the v4 recipient stanza, unchanged.
pub(crate) const TYPE_PERSON: u8 = 1;
/// A password and/or key file.
pub(crate) const TYPE_PASSWORD: u8 = 2;
/// A time lock (spec 5.4d): a drand round and a tlock ciphertext.
pub(crate) const TYPE_TIME_LOCK: u8 = 3;
/// Reserved for a share of a 2-of-3 split.
pub(crate) const TYPE_SHARE: u8 = 4;

/// One slot of the block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    pub kind: u8,
    pub group: u8,
    pub body: Vec<u8>,
}

impl Slot {
    /// A slot in group 0, the usual group.
    pub(crate) fn new(kind: u8, body: Vec<u8>) -> Self {
        Slot {
            kind,
            group: 0,
            body,
        }
    }
}

/// Bytes of a time lock slot's body: chain hash (32), round (8) and a tlock
/// ciphertext (128). Kept here, not in `timelock`, because the WebAssembly
/// build reads slot blocks but leaves out time capsules.
pub(crate) const TIME_LOCK_LEN: usize = 32 + 8 + 96 + 16 + 16;

/// The body length each known slot type must have.
fn body_len(kind: u8) -> Option<usize> {
    match kind {
        TYPE_PERSON => Some(crate::identity::STANZA_LEN),
        TYPE_PASSWORD => Some(crate::crypto::PASSWORD_SLOT_LEN),
        TYPE_TIME_LOCK => Some(TIME_LOCK_LEN),
        _ => None,
    }
}

/// Size of a block holding `slots` slots of `kind`.
#[cfg(test)]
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
        block.push(slot.group);
        block.extend_from_slice(&(slot.body.len() as u16).to_le_bytes());
        block.extend_from_slice(&slot.body);
    }
    Ok(block)
}

/// Parse the slot block of a version 5 header, strictly (spec "Strict
/// parsing"): wrong magic, a count other than the header's, a group or
/// reserved byte that is not zero, a body length wrong for its type, a mix
/// of types the writer never makes, or bytes left over all mean this is not
/// an ATV video. A reserved type, or a time lock in a video whose unlock
/// rule isn't a time capsule's, means a newer ATV made it.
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
        let group = slot_header[1];
        if kind == TYPE_SHARE || (kind == TYPE_TIME_LOCK && header.unlock_rule == RULE_ANY_SLOT) {
            return Err(AtvError::UnsupportedVersion {
                version: header.version,
            });
        }
        let len = usize::from(u16::from_le_bytes([slot_header[2], slot_header[3]]));
        if group > 1 || body_len(kind) != Some(len) {
            return Err(AtvError::NotAtvVideo);
        }
        let (body, after) = after.split_at_checked(len).ok_or(AtvError::NotAtvVideo)?;
        slots.push(Slot {
            kind,
            group,
            body: body.to_vec(),
        });
        rest = after;
    }
    if !rest.is_empty() {
        return Err(AtvError::NotAtvVideo);
    }
    // The writer makes either one password slot, matching the header's
    // password and key-file flags, or person slots only, all in group 0. A
    // combined time capsule adds one time lock slot, last, in group 1; an
    // "anyone after the date" one has only the time lock slot, in group 0.
    let secret = header.password_used || header.key_file_used;
    let ways_in = match header.unlock_rule {
        RULE_ANY_SLOT => &slots[..],
        RULE_ALL_GROUPS => match slots.split_last() {
            Some((last, rest)) if last.kind == TYPE_TIME_LOCK && last.group == 1 => rest,
            _ => return Err(AtvError::NotAtvVideo),
        },
        RULE_TIME_ONLY => {
            return if slots.len() == 1 && slots[0].kind == TYPE_TIME_LOCK && slots[0].group == 0 {
                Ok(slots)
            } else {
                Err(AtvError::NotAtvVideo)
            };
        }
        _ => return Err(AtvError::NotAtvVideo),
    };
    let fits = ways_in.iter().all(|slot| slot.group == 0)
        && if secret {
            ways_in.len() == 1 && ways_in[0].kind == TYPE_PASSWORD
        } else {
            !ways_in.is_empty() && ways_in.iter().all(|slot| slot.kind == TYPE_PERSON)
        };
    if !fits {
        return Err(AtvError::NotAtvVideo);
    }
    Ok(slots)
}

/// The time lock slot of a time capsule: always the last slot.
pub(crate) fn time_lock(header: &Header, slots: &[Slot]) -> Option<Slot> {
    if !header.time_locked() {
        return None;
    }
    slots
        .last()
        .filter(|slot| slot.kind == TYPE_TIME_LOCK)
        .cloned()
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
        Slot::new(TYPE_PERSON, vec![fill; crate::identity::STANZA_LEN])
    }

    #[test]
    fn two_people_take_the_documented_3312_bytes() {
        let block = build(&[person(1), person(2)]).unwrap();
        assert_eq!(block.len(), 3_312);
        assert_eq!(block_len(TYPE_PERSON, 2), 3_312);
        assert_eq!(&block[..8], b"ATVS\x02\0\0\0");
        assert_eq!(&block[8..12], &[1, 0, 0x70, 0x06]);
        let header = people_header(2);
        assert_eq!(parse(&header, &block).unwrap(), vec![person(1), person(2)]);
        assert_eq!(
            person_stanzas(&parse(&header, &block).unwrap()).len(),
            3_296
        );
    }

    #[test]
    fn a_password_slot_is_56_bytes_with_its_header() {
        let slot = Slot::new(TYPE_PASSWORD, vec![7; 48]);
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

    fn time(group: u8) -> Slot {
        let mut slot = Slot::new(TYPE_TIME_LOCK, vec![3; crate::timelock::SLOT_LEN]);
        slot.group = group;
        slot
    }

    #[test]
    fn time_capsule_slots_follow_the_unlock_rule() {
        // Rule 1: the people or password in group 0, the time lock last in group 1.
        let mut combined = people_header(3);
        combined.unlock_rule = RULE_ALL_GROUPS;
        combined.recipients = 2;
        let good = build(&[person(1), person(2), time(1)]).unwrap();
        let parsed = parse(&combined, &good).unwrap();
        assert_eq!(time_lock(&combined, &parsed), Some(time(1)));
        for bad in [
            build(&[person(1), time(1), person(2)]).unwrap(),
            build(&[person(1), person(2), time(0)]).unwrap(),
            build(&[person(1), person(2), person(3)]).unwrap(),
        ] {
            assert!(matches!(parse(&combined, &bad), Err(AtvError::NotAtvVideo)));
        }

        // Rule 2: one time lock in group 0 and nothing else.
        let mut anyone = Header::v5(Mode::Lossless);
        anyone.encrypted = true;
        anyone.slots = 1;
        anyone.unlock_rule = RULE_TIME_ONLY;
        let good = build(&[time(0)]).unwrap();
        assert_eq!(parse(&anyone, &good).unwrap(), vec![time(0)]);
        let bad = build(&[time(1)]).unwrap();
        assert!(matches!(parse(&anyone, &bad), Err(AtvError::NotAtvVideo)));

        // Rule 0 doesn't know time locks: that is a newer video.
        let mut plain = people_header(1);
        plain.recipients = 1;
        let block = build(&[time(0)]).unwrap();
        assert!(matches!(
            parse(&plain, &block),
            Err(AtvError::UnsupportedVersion { .. })
        ));
        assert_eq!(time_lock(&plain, &[]), None);
    }
}
