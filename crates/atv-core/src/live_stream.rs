//! Writing and reading a live video's frames (spec 5.4e), given any frame
//! sink or source, so the tests run without ffmpeg.
//!
//! Group order after the two header frames: the lead-in's data groups
//! (kind 2) and its parity group (kind 1, segment `u32::MAX`), then for every
//! segment its data groups (kind 0) and its parity group (kind 1). A group's
//! block is its payload followed by a CRC-32; a parity group's payload is the
//! XOR of its run's data payloads, so any one lost group of a run is rebuilt.

use std::io::{self, Write};

use sha2::{Digest, Sha256};

use crate::crypto::{self, Key, Protection};
use crate::error::AtvError;
use crate::format::header::{self, HEADER_LEN, Header};
use crate::format::slots::{self, Slot};
use crate::format::{Layout, grid};
use crate::frames::{FrameSink, FrameSource, HEADER_FRAMES};
use crate::identity::{self, Identity, PublicIdentity, STANZA_LEN, Signed, Signer};
use crate::live_format::{self as fmt, GROUP_CHECK_LEN, LeadIn, LiveInfo};
use crate::progress::Ctx;
use crate::robust::{GROUP_FRAMES, LIVE_DATA, LIVE_LEAD_IN, LIVE_PARITY, LdpcGroupCodec, LiveTag};
use crate::types::{Cell, Mode, Resolution};

/// The segment field of the lead-in's groups.
pub(crate) const LEAD_IN_SEGMENT: u32 = u32::MAX;

/// A grid, its LDPC code and the payload one group carries.
pub(crate) struct LiveGrid {
    pub resolution: Resolution,
    pub layout: Layout,
    codec: LdpcGroupCodec,
    /// Payload bytes per group: the LDPC block less its CRC-32.
    pub payload_len: usize,
}

impl LiveGrid {
    pub(crate) fn new(resolution: Resolution, cell: Cell, parity: u8) -> LiveGrid {
        let layout = Layout::for_mode(resolution, &Mode::Robust { cell, parity });
        let codec = LdpcGroupCodec::new(layout, parity);
        let payload_len = codec.block_len() - GROUP_CHECK_LEN;
        LiveGrid {
            resolution,
            layout,
            codec,
            payload_len,
        }
    }

    fn block_len(&self) -> usize {
        self.payload_len + GROUP_CHECK_LEN
    }

    /// Groups needed for `len` bytes.
    pub(crate) fn groups_for(&self, len: usize) -> usize {
        len.div_ceil(self.payload_len).max(1)
    }
}

// ---------- locking ----------

/// What locks a live video: the segment key, the finished header, the slot block.
pub(crate) struct LiveLock {
    pub key: Key,
    pub header: Header,
    pub raw: [u8; HEADER_LEN],
    pub slot_block: Vec<u8>,
}

/// Make the random file key and wrap it for the password (and/or key file)
/// or for each person, as format 5 does. A live video is always locked and
/// signed (owner's decision, 16 Dec 2026).
pub(crate) fn lock_live(
    mode: Mode,
    protection: Option<&Protection>,
    recipients: &[PublicIdentity],
) -> Result<LiveLock, AtvError> {
    if protection.is_some() == !recipients.is_empty() {
        return Err(AtvError::invalid(
            "a live video is locked with a password or key file, or for people (one of the two)",
        ));
    }
    let mut header = Header::v5(mode);
    header.live = true;
    let file_key = crypto::lock_v5(protection, recipients.len(), &mut header)?;
    header.signed = true;
    let raw = header.to_bytes();
    let slots = match protection {
        // Group 0: a live video is never a time capsule (spec 5.4e).
        Some(protection) => vec![Slot::new(
            slots::TYPE_PASSWORD,
            crypto::seal_password_slot(protection, &file_key, &header, &raw)?,
        )],
        None => identity::seal_for(recipients, &file_key, &raw)?
            .chunks(STANZA_LEN)
            .map(|stanza| Slot::new(slots::TYPE_PERSON, stanza.to_vec()))
            .collect(),
    };
    Ok(LiveLock {
        key: crypto::live_segment_key(&file_key, &header)?,
        raw,
        slot_block: slots::build(&slots)?,
        header,
    })
}

/// Open a live video's slot with what was given and return the segment key,
/// after checking the file key against the header's commitment.
pub(crate) fn unlock_live(
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    protection: Option<&Protection>,
    identity: Option<&Identity>,
) -> Result<Key, AtvError> {
    let file_key = unlock_file_key(header, raw, slot_block, protection, identity)?;
    crypto::live_segment_key(&file_key, header)
}

/// Open a live video's slot and return its file key, checked against the
/// header's commitment.
pub(crate) fn unlock_file_key(
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    protection: Option<&Protection>,
    identity: Option<&Identity>,
) -> Result<Key, AtvError> {
    let parsed = slots::parse(header, slot_block)?;
    let file_key = if header.recipients > 0 {
        let identity = identity.ok_or(AtvError::IdentityRequired)?;
        identity::open_with(identity, &slots::person_stanzas(&parsed), raw)?
    } else {
        let slot = parsed.first().ok_or(AtvError::NotAtvVideo)?;
        crypto::open_password_slot(protection, &slot.body, header, raw)?
    };
    crypto::check_commitment(&file_key, header)?;
    Ok(file_key)
}

fn signed<'a>(slots: &'a [u8; 32], info: &'a [u8; 32], root: &'a [u8; 32]) -> Signed<'a> {
    Signed::Live { slots, info, root }
}

// ---------- writing ----------

/// Draws groups of frames into a sink.
struct GroupWriter<'a, 'c, S: FrameSink> {
    sink: &'a mut S,
    grid: &'a LiveGrid,
    ctx: &'a Ctx<'c>,
    frames: Vec<Vec<u8>>,
    mono: Vec<u8>,
    next_index: u32,
    groups_left: u64,
}

impl<S: FrameSink> GroupWriter<'_, '_, S> {
    fn group(&mut self, block: &[u8], tag: LiveTag) -> io::Result<()> {
        self.ctx.check_cancel()?;
        self.groups_left = self.groups_left.saturating_sub(1);
        self.grid.codec.protect_tagged(
            block,
            self.next_index,
            self.groups_left == 0,
            Some(tag),
            &mut self.frames,
        );
        for frame in &self.frames {
            grid::draw(frame, self.grid.layout, &mut self.mono);
            self.sink.write_frame(&self.mono)?;
            self.ctx
                .frame_done(|| grid::preview_from_mono(&self.mono, self.grid.layout));
        }
        self.next_index = self.next_index.wrapping_add(GROUP_FRAMES as u32);
        Ok(())
    }

    /// One run: `bytes` cut into `groups` data groups of `kind`, then the
    /// parity group (numbered `groups`).
    fn run(&mut self, bytes: &[u8], segment: u32, kind: u8, groups: usize) -> io::Result<()> {
        let payload_len = self.grid.payload_len;
        let mut parity = vec![0u8; self.grid.block_len()];
        let mut block = vec![0u8; self.grid.block_len()];
        for j in 0..groups {
            block.fill(0);
            let start = (j * payload_len).min(bytes.len());
            let end = ((j + 1) * payload_len).min(bytes.len());
            block[..end - start].copy_from_slice(&bytes[start..end]);
            fmt::xor_into(&mut parity[..payload_len], &block[..payload_len]);
            fmt::seal_group(&mut block);
            self.group(
                &block,
                LiveTag {
                    segment,
                    kind,
                    group: j as u8,
                },
            )?;
        }
        fmt::seal_group(&mut parity);
        self.group(
            &parity,
            LiveTag {
                segment,
                kind: LIVE_PARITY,
                group: groups as u8,
            },
        )
    }
}

/// Everything about the inner video that the encoder worked out.
pub(crate) struct LiveContent {
    pub info: LiveInfo,
    pub setup: Vec<u8>,
    /// Merkle leaves of the sealed segments, in order.
    pub leaves: Vec<[u8; 32]>,
}

/// Write a whole live video: header frames, lead-in, then every segment.
/// `sealed(s)` gives segment `s` sealed with [`fmt::seal`]. Returns the
/// number of frames written.
pub(crate) fn write_live<S: FrameSink>(
    sink: &mut S,
    grid: &LiveGrid,
    lock: &LiveLock,
    signer: &Identity,
    content: &mut LiveContent,
    sealed: &mut dyn FnMut(u32) -> io::Result<Vec<u8>>,
    ctx: &Ctx,
) -> Result<u64, AtvError> {
    let count =
        u32::try_from(content.leaves.len()).map_err(|_| AtvError::invalid("too many segments"))?;
    if count == 0 {
        return Err(AtvError::invalid("the video has no segments"));
    }
    content.info.segment_count = count;
    let root = fmt::root(&content.leaves);
    let slots_digest: [u8; 32] = Sha256::digest(&lock.slot_block).into();
    // The lead-in's length does not depend on the group count it states.
    let lead_in = |info: &LiveInfo| -> Result<Vec<u8>, AtvError> {
        let info_digest = fmt::info_digest(info, &content.setup);
        let signature = identity::sign_over(
            signer,
            &lock.raw,
            signed(&slots_digest, &info_digest, &root),
            None,
        )?;
        fmt::build_lead_in(
            &lock.raw,
            &lock.slot_block,
            &LeadIn {
                info: info.clone(),
                setup: content.setup.clone(),
                root,
                signature,
            },
            &lock.header,
            &lock.key,
        )
    };
    content.info.lead_in_groups = 1;
    let measured = lead_in(&content.info)?.len();
    content.info.lead_in_groups = u16::try_from(grid.groups_for(measured))
        .map_err(|_| AtvError::invalid("the lead-in is too large"))?;
    let lead = lead_in(&content.info)?;
    let lead_groups = usize::from(content.info.lead_in_groups);
    let data_groups = usize::from(content.info.data_groups);
    let total_groups = (lead_groups + 1) as u64 + u64::from(count) * (data_groups + 1) as u64;

    let raw_frame = header::draw_frame(&lock.raw, grid.resolution);
    for _ in 0..HEADER_FRAMES {
        sink.write_frame(&raw_frame)?;
    }
    let mut writer = GroupWriter {
        sink,
        grid,
        ctx,
        frames: vec![vec![0u8; grid.layout.capacity()]; GROUP_FRAMES],
        mono: vec![0u8; grid.layout.mono_len()],
        next_index: 0,
        groups_left: total_groups,
    };
    writer.run(&lead, LEAD_IN_SEGMENT, LIVE_LEAD_IN, lead_groups)?;
    let room = data_groups * grid.payload_len;
    for s in 0..count {
        let bytes = sealed(s)?;
        let last = s + 1 == count;
        let payload = fmt::build_payload(s, last, &fmt::proof(&content.leaves, s as usize), &bytes);
        if payload.len() > room {
            return Err(AtvError::invalid(format!(
                "segment {s} is {} bytes, more than the {room} its groups hold",
                payload.len()
            )));
        }
        writer.run(&payload, s, LIVE_DATA, data_groups)?;
    }
    Ok(HEADER_FRAMES + total_groups * GROUP_FRAMES as u64)
}

// ---------- reading ----------

/// One group as read back: its number among all groups, its live tag (from
/// any frame whose tag read), and its payload when it repaired and its CRC
/// matched.
struct ReadGroup {
    number: u32,
    tag: Option<LiveTag>,
    payload: Option<Vec<u8>>,
}

/// Reads frames from a source and hands back groups in order.
struct GroupReader<'a, 'c, S: FrameSource> {
    source: &'a mut S,
    grid: &'a LiveGrid,
    ctx: &'a Ctx<'c>,
    gray: Vec<u8>,
    bits: Vec<u8>,
    soft: Vec<i8>,
    frames: Vec<Vec<u8>>,
    present: [bool; GROUP_FRAMES],
    current: Option<u32>,
    tag: Option<LiveTag>,
    /// A frame of the next group, read before the current one was finished.
    pending: Option<(u32, Option<LiveTag>, Vec<u8>)>,
    last_index: Option<u32>,
    repaired: u64,
}

impl<S: FrameSource> GroupReader<'_, '_, S> {
    fn place(&mut self, index: u32, tag: Option<LiveTag>, soft: Vec<u8>) {
        let f = index as usize % GROUP_FRAMES;
        self.frames[f] = soft;
        self.present[f] = true;
        if self.tag.is_none() {
            self.tag = tag;
        }
    }

    fn finish(&mut self) -> Option<ReadGroup> {
        let number = self.current.take()?;
        let views: Vec<Option<&[u8]>> = self
            .frames
            .iter()
            .zip(self.present)
            .map(|(frame, present)| present.then_some(frame.as_slice()))
            .collect();
        let mut block = vec![0u8; self.grid.block_len()];
        let payload = match self.grid.codec.recover(&views, &mut block) {
            Some(repaired) if fmt::group_ok(&block) => {
                self.repaired += repaired;
                block.truncate(self.grid.payload_len);
                Some(block)
            }
            _ => None,
        };
        self.present = [false; GROUP_FRAMES];
        Some(ReadGroup {
            number,
            tag: self.tag.take(),
            payload,
        })
    }

    fn next(&mut self) -> Result<Option<ReadGroup>, AtvError> {
        if let Some((index, tag, soft)) = self.pending.take() {
            self.current = Some(index / GROUP_FRAMES as u32);
            self.place(index, tag, soft);
        }
        loop {
            self.ctx.check_cancel().map_err(|_| AtvError::Cancelled)?;
            if !self.source.read_frame(&mut self.gray)? {
                return Ok(self.finish());
            }
            grid::read_soft(&self.gray, self.grid.layout, &mut self.bits, &mut self.soft);
            self.ctx
                .frame_done(|| grid::preview_from_gray(&self.gray, self.grid.layout));
            let tag = self.grid.codec.read_tag(&self.bits);
            // A frame whose tag is unreadable is taken to follow the last one.
            let index = match (tag, self.last_index) {
                (Some(tag), _) => tag.index,
                (None, Some(last)) => last.wrapping_add(1),
                (None, None) => continue,
            };
            if self.last_index.is_some_and(|last| index <= last) {
                continue; // a repeated frame
            }
            self.last_index = Some(index);
            let soft: Vec<u8> = self.soft.iter().map(|&v| v as u8).collect();
            let live = tag.and_then(|tag| tag.live);
            let number = index / GROUP_FRAMES as u32;
            match self.current {
                Some(current) if current != number => {
                    self.pending = Some((index, live, soft));
                    return Ok(self.finish());
                }
                _ => {
                    self.current = Some(number);
                    self.place(index, live, soft);
                }
            }
        }
    }
}

/// Put a run back together: its data payloads in order, rebuilding at most
/// one lost group from the parity group. `None` when too much was lost.
fn rebuild(
    mut data: Vec<Option<Vec<u8>>>,
    parity: Option<Vec<u8>>,
    payload_len: usize,
) -> Option<Vec<u8>> {
    let missing: Vec<usize> = (0..data.len()).filter(|&j| data[j].is_none()).collect();
    match missing.as_slice() {
        [] => {}
        [lost] => {
            let mut rebuilt = parity?;
            for payload in data.iter().flatten() {
                fmt::xor_into(&mut rebuilt, payload);
            }
            data[*lost] = Some(rebuilt);
        }
        _ => return None,
    }
    let mut out = Vec::with_capacity(data.len() * payload_len);
    for payload in data.into_iter().flatten() {
        out.extend_from_slice(&payload);
    }
    Some(out)
}

/// A segment being collected: its number, its data payloads, its parity.
type SegmentGroups = (u32, Vec<Option<Vec<u8>>>, Option<Vec<u8>>);

/// What reading a live video gave.
#[derive(Debug, Clone)]
pub(crate) struct LiveRead {
    pub info: LiveInfo,
    pub signer: Signer,
    /// Segments that could not be read, checked or opened.
    pub lost: Vec<u32>,
    pub repaired: u64,
    pub bytes: u64,
}

/// Read a live video after its header frames: the lead-in, then every
/// segment, writing the inner video (setup data, then each segment's
/// fragment) to `out`. A segment that fails its Merkle proof or does not
/// open is never written; it is listed in `lost`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_live<S: FrameSource, W: Write>(
    source: &mut S,
    grid: &LiveGrid,
    header: &Header,
    raw: &[u8; HEADER_LEN],
    protection: Option<&Protection>,
    identity: Option<&Identity>,
    out: &mut W,
    ctx: &Ctx,
) -> Result<LiveRead, AtvError> {
    let mut reader = GroupReader {
        source,
        grid,
        ctx,
        gray: vec![0u8; grid.layout.gray_len()],
        bits: vec![0u8; grid.layout.capacity()],
        soft: vec![0i8; grid.layout.capacity() * 8],
        frames: vec![Vec::new(); GROUP_FRAMES],
        present: [false; GROUP_FRAMES],
        current: None,
        tag: None,
        pending: None,
        last_index: None,
        repaired: 0,
    };

    // The lead-in: groups until the lead-in's parity group (whose group
    // number says how many data groups came before it).
    let mut lead: Vec<Option<Vec<u8>>> = Vec::new();
    let mut lead_parity = None;
    let mut first_segment_group = None;
    let mut lead_groups = None;
    while let Some(group) = reader.next()? {
        let is_lead = |tag: &LiveTag| tag.segment == LEAD_IN_SEGMENT;
        match group.tag {
            Some(tag) if is_lead(&tag) && tag.kind == LIVE_PARITY => {
                lead_groups = Some(usize::from(tag.group));
                lead_parity = group.payload;
                break;
            }
            Some(tag) if is_lead(&tag) && tag.kind == LIVE_LEAD_IN => {
                let j = usize::from(tag.group);
                if lead.len() <= j {
                    lead.resize(j + 1, None);
                }
                lead[j] = group.payload;
            }
            Some(_) => {
                // Past the lead-in without seeing its parity group.
                first_segment_group = Some(group);
                break;
            }
            None => lead.push(group.payload),
        }
    }
    let lead_groups = lead_groups.unwrap_or(lead.len());
    lead.resize(lead_groups, None);
    let lead_bytes =
        rebuild(lead, lead_parity, grid.payload_len).ok_or(AtvError::Damaged { frame: 0 })?;
    let outer = fmt::parse_lead_in(&lead_bytes)?;
    if outer.raw != *raw {
        return Err(AtvError::Corrupt);
    }
    let key = unlock_live(header, raw, outer.slot_block, protection, identity)?;
    let opened = fmt::open_lead_in(&outer, header, &key)?;
    let slots_digest: [u8; 32] = Sha256::digest(outer.slot_block).into();
    let info_digest = fmt::info_digest(&opened.info, &opened.setup);
    let signer = identity::verify_over(
        &opened.signature,
        raw,
        signed(&slots_digest, &info_digest, &opened.root),
    )?;
    let info = opened.info.clone();
    if usize::from(info.lead_in_groups) != lead_groups {
        return Err(AtvError::Corrupt);
    }
    out.write_all(&opened.setup)?;
    let mut bytes = opened.setup.len() as u64;

    // The segments.
    let per_segment = info.groups_per_segment();
    let base = lead_groups as u32 + 1;
    let data_groups = usize::from(info.data_groups);
    let mut lost = Vec::new();
    let mut next_segment = 0u32;
    let mut current: Option<SegmentGroups> = None;
    let finish_segment = |s: u32,
                          data: Vec<Option<Vec<u8>>>,
                          parity: Option<Vec<u8>>,
                          lost: &mut Vec<u32>,
                          out: &mut W,
                          bytes: &mut u64|
     -> Result<(), AtvError> {
        let fragment = rebuild(data, parity, grid.payload_len).and_then(|payload| {
            let parsed = fmt::parse_payload(&payload).ok()?;
            let last = s + 1 == info.segment_count;
            if parsed.segment != s || parsed.last != last {
                return None;
            }
            let leaf = fmt::leaf(s, parsed.sealed);
            if !fmt::verify_proof(&leaf, s, info.segment_count, &parsed.proof, &opened.root) {
                return None;
            }
            fmt::open(
                &key,
                header,
                raw,
                outer.slot_block,
                s,
                u8::from(last),
                parsed.sealed,
            )
        });
        match fragment {
            Some(fragment) => {
                out.write_all(&fragment)?;
                *bytes += fragment.len() as u64;
            }
            None => lost.push(s),
        }
        Ok(())
    };
    let mut pending = first_segment_group;
    loop {
        let group = match pending.take() {
            Some(group) => Some(group),
            None => reader.next()?,
        };
        let Some(group) = group else { break };
        let Some(position) = group.number.checked_sub(base) else {
            continue;
        };
        let s = position / per_segment;
        let j = (position % per_segment) as usize;
        if s >= info.segment_count {
            continue;
        }
        if current.as_ref().is_some_and(|(cs, _, _)| *cs != s)
            && let Some((cs, data, parity)) = current.take()
        {
            finish_segment(cs, data, parity, &mut lost, out, &mut bytes)?;
            next_segment = cs + 1;
        }
        // Segments with no group at all.
        while next_segment < s && current.is_none() {
            lost.push(next_segment);
            next_segment += 1;
        }
        let entry = current.get_or_insert_with(|| (s, vec![None; data_groups], None));
        if j < data_groups {
            entry.1[j] = group.payload;
        } else {
            entry.2 = group.payload;
        }
    }
    if let Some((cs, data, parity)) = current.take() {
        finish_segment(cs, data, parity, &mut lost, out, &mut bytes)?;
        next_segment = cs + 1;
    }
    while next_segment < info.segment_count {
        lost.push(next_segment);
        next_segment += 1;
    }
    Ok(LiveRead {
        info,
        signer,
        lost,
        repaired: reader.repaired,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::Ctx;
    use crate::testutil::{mono_to_gray, noise};
    use crate::types::{CancelToken, Stage};
    use zeroize::Zeroizing;

    /// Frames kept in memory as grey pictures, with ways to damage them.
    struct Frames(Vec<Vec<u8>>);

    impl FrameSink for Frames {
        fn write_frame(&mut self, mono: &[u8]) -> io::Result<()> {
            self.0.push(mono_to_gray(mono));
            Ok(())
        }
    }

    struct Source(std::vec::IntoIter<Vec<u8>>);

    impl FrameSource for Source {
        fn read_frame(&mut self, gray: &mut [u8]) -> io::Result<bool> {
            match self.0.next() {
                Some(frame) => {
                    gray.copy_from_slice(&frame);
                    Ok(true)
                }
                None => Ok(false),
            }
        }
    }

    struct Made {
        frames: Vec<Vec<u8>>,
        lock: LiveLock,
        expected: Vec<u8>,
        reader: Identity,
        grid: LiveGrid,
    }

    fn ctx_parts() -> CancelToken {
        CancelToken::new()
    }

    /// A live video at 1080p 8 x 8 with `count` segments of made-up
    /// "fragments". `tamper` changes one byte of that segment after its
    /// Merkle leaf was taken, as an attacker who cannot re-sign would.
    fn make(count: u32, tamper: Option<u32>) -> Made {
        let grid = LiveGrid::new(Resolution::P1080, Cell::C8, 64);
        let reader = Identity::from_secret("Reader".to_string(), Zeroizing::new([2u8; 32]));
        let signer = Identity::from_secret("Maker".to_string(), Zeroizing::new([1u8; 32]));
        let lock = lock_live(
            Mode::Robust {
                cell: Cell::C8,
                parity: 64,
            },
            None,
            &[reader.public().unwrap()],
        )
        .unwrap();
        let setup = noise(900, 1);
        let fragments: Vec<Vec<u8>> = (0..count)
            .map(|s| noise(3_000 + 500 * s as usize, 10 + u64::from(s)))
            .collect();
        let sealed: Vec<Vec<u8>> = fragments
            .iter()
            .enumerate()
            .map(|(s, f)| {
                let last = u8::from(s as u32 + 1 == count);
                fmt::seal(
                    &lock.key,
                    &lock.header,
                    &lock.raw,
                    &lock.slot_block,
                    s as u32,
                    last,
                    f,
                )
                .unwrap()
            })
            .collect();
        let leaves = sealed
            .iter()
            .enumerate()
            .map(|(s, b)| fmt::leaf(s as u32, b))
            .collect();
        let mut content = LiveContent {
            info: LiveInfo {
                tier: 0,
                fps: 30,
                data_groups: 1,
                lead_in_groups: 0,
                segment_ms: fmt::SEGMENT_MS,
                segment_count: 0,
                duration_ms: u64::from(count) * 2_000,
                width: 854,
                height: 480,
                video_codec: "av01.0.04M.08".to_string(),
                audio_codec: "opus".to_string(),
            },
            setup: setup.clone(),
            leaves,
        };
        let mut sink = Frames(Vec::new());
        let cancel = ctx_parts();
        let mut events = |_| {};
        let ctx = Ctx::new(&mut events, &cancel, Stage::WritingFrames);
        let mut next = |s: u32| {
            let mut bytes = sealed[s as usize].clone();
            if tamper == Some(s) {
                bytes[20] ^= 1;
            }
            Ok(bytes)
        };
        write_live(
            &mut sink,
            &grid,
            &lock,
            &signer,
            &mut content,
            &mut next,
            &ctx,
        )
        .unwrap();
        let mut expected = setup;
        for f in &fragments {
            expected.extend_from_slice(f);
        }
        Made {
            frames: sink.0,
            lock,
            expected,
            reader,
            grid,
        }
    }

    fn read(
        made: &Made,
        frames: Vec<Vec<u8>>,
        identity: Option<&Identity>,
    ) -> Result<(LiveRead, Vec<u8>), AtvError> {
        let mut source = Source(frames.into_iter());
        let (header, raw) = crate::frames::read_header(
            &mut source,
            Resolution::P1080,
            &mut Vec::new(),
            &mut Vec::new(),
        )?;
        assert!(header.live);
        let cancel = ctx_parts();
        let mut events = |_| {};
        let ctx = Ctx::new(&mut events, &cancel, Stage::ReadingFrames);
        let mut out = Vec::new();
        let read = read_live(
            &mut source,
            &made.grid,
            &header,
            &raw,
            None,
            identity,
            &mut out,
            &ctx,
        )?;
        Ok((read, out))
    }

    /// Where segment `s`'s first group starts among the frames (1 data
    /// group and 1 parity group per segment in these tests).
    fn segment_frame(made: &Made, count: usize, s: usize) -> usize {
        let groups = (made.frames.len() - 2) / GROUP_FRAMES;
        2 + (groups - count * 2 + s * 2) * GROUP_FRAMES
    }

    #[test]
    fn a_live_video_round_trips_and_names_its_signer() {
        let made = make(4, None);
        let (read, out) = read(&made, made.frames.clone(), Some(&made.reader)).unwrap();
        assert!(read.lost.is_empty());
        assert_eq!(out, made.expected);
        assert_eq!(read.signer.name, "Maker");
        assert_eq!(read.info.segment_count, 4);
        assert!(made.lock.header.live && made.lock.header.signed);
    }

    #[test]
    fn a_lost_frame_and_a_lost_group_are_rebuilt() {
        let made = make(3, None);
        let mut frames = made.frames.clone();
        // Remove the second segment's whole data group, then one frame of
        // the first segment's data group (later frames first, so the
        // earlier positions stay right).
        let second = segment_frame(&made, 3, 1);
        frames.drain(second..second + GROUP_FRAMES);
        frames.remove(segment_frame(&made, 3, 0) + 4);
        let (read, out) = read(&made, frames, Some(&made.reader)).unwrap();
        assert!(read.lost.is_empty(), "{:?}", read.lost);
        assert_eq!(out, made.expected);
    }

    #[test]
    fn a_segment_changed_after_signing_is_never_played() {
        let made = make(3, Some(1));
        let (read, out) = read(&made, made.frames.clone(), Some(&made.reader)).unwrap();
        assert_eq!(read.lost, vec![1]);
        // Segments 0 and 2 still come through.
        assert!(out.len() < made.expected.len() && out.len() > 900);
    }

    #[test]
    fn a_segment_past_repair_is_listed_as_lost() {
        let made = make(3, None);
        let mut frames = made.frames.clone();
        let start = segment_frame(&made, 3, 2);
        for frame in &mut frames[start..start + 2 * GROUP_FRAMES] {
            for byte in frame.iter_mut().step_by(3) {
                *byte = 255 - *byte;
            }
        }
        let (read, _) = read(&made, frames, Some(&made.reader)).unwrap();
        assert_eq!(read.lost, vec![2]);
    }

    /// The browser's path, through the public API only: tags place frames
    /// in groups, groups are repaired, the lead-in opens a session, and
    /// each segment is checked and opened.
    #[test]
    fn the_public_session_api_reads_a_live_video_like_the_extension() {
        use crate::live::{self, GroupReader, LiveSession};
        use std::collections::BTreeMap;
        let made = make(3, None);
        let reader = GroupReader::new(Resolution::P1080, Cell::C8, 64).unwrap();
        let layout = made.grid.layout;
        // Read every frame's cells, as the GPU reader would.
        type Collected = (Vec<Option<Vec<u8>>>, Option<live::LiveFrameTag>);
        let mut groups: BTreeMap<u32, Collected> = BTreeMap::new();
        let mut bits = vec![0u8; layout.capacity()];
        let mut soft = vec![0i8; layout.capacity() * 8];
        for gray in &made.frames[2..] {
            grid::read_soft(gray, layout, &mut bits, &mut soft);
            let cells: Vec<u8> = soft.iter().map(|&v| v as u8).collect();
            let tag = reader.read_live_tag(&cells).unwrap();
            let entry = groups
                .entry(tag.index / GROUP_FRAMES as u32)
                .or_insert_with(|| (vec![None; GROUP_FRAMES], None));
            entry.0[tag.index as usize % GROUP_FRAMES] = Some(cells);
            entry.1 = Some(tag);
        }
        let mut lead = Vec::new();
        let mut segments: BTreeMap<u32, Vec<Vec<u8>>> = BTreeMap::new();
        for (frames, tag) in groups.values() {
            let tag = tag.unwrap();
            let views: Vec<Option<&[u8]>> = frames.iter().map(|f| f.as_deref()).collect();
            let payload = reader.recover_payload(&views).unwrap();
            match (tag.segment, tag.kind) {
                (live::LEAD_IN_SEGMENT, live::KIND_LEAD_IN) => lead.extend_from_slice(&payload),
                (s, live::KIND_DATA) => segments.entry(s).or_default().push(payload),
                _ => {}
            }
        }
        let session = LiveSession::open(&lead, None, Some(&made.reader)).unwrap();
        assert_eq!(session.signer().name, "Maker");
        assert_eq!(session.segment_count(), 3);
        let mut out = session.setup().to_vec();
        for (s, parts) in &segments {
            let payload: Vec<u8> = parts.concat();
            out.extend_from_slice(&session.open_segment(*s, &payload).unwrap());
            // A segment presented under another number is refused.
            assert!(session.open_segment(s + 1, &payload).is_err());
        }
        assert_eq!(out, made.expected);
        assert!(matches!(
            LiveSession::open_with_password(&lead, "not the way in"),
            Err(AtvError::IdentityRequired)
        ));
        // The file key reopens it (the desktop app's way in for the browser),
        // and a wrong one is refused.
        assert!(LiveSession::locked_for_people(&lead).unwrap());
        let key = session.file_key();
        let again = LiveSession::open_with_file_key(&lead, &key).unwrap();
        assert_eq!(again.signer().name, "Maker");
        let mut wrong = key;
        wrong[0] ^= 1;
        assert!(matches!(
            LiveSession::open_with_file_key(&lead, &wrong),
            Err(AtvError::WrongKey)
        ));
    }

    #[test]
    fn someone_else_cannot_open_it() {
        let made = make(1, None);
        let other = Identity::from_secret("Other".to_string(), Zeroizing::new([3u8; 32]));
        assert!(matches!(
            read(&made, made.frames.clone(), Some(&other)),
            Err(AtvError::NotARecipient)
        ));
        assert!(matches!(
            read(&made, made.frames.clone(), None),
            Err(AtvError::IdentityRequired)
        ));
    }

    #[test]
    fn an_unlocked_live_video_is_refused() {
        let mode = Mode::Robust {
            cell: Cell::C8,
            parity: 64,
        };
        assert!(lock_live(mode, None, &[]).is_err());
    }
}
