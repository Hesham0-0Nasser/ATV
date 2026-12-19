//! Format 5: listing a video's files and restoring only some of them
//! (spec 6.6), by reading just the parts of the video that hold them.
//!
//! The sealed stream is the slot block and then the sealed body, cut into
//! units of equal size (a frame, or in Robust mode a group of frames). A
//! byte's place in the stream gives its unit, and a unit's number gives its
//! place in the video, so ffmpeg can start near it. Each encrypted chunk's
//! nonce is its counter, so a chunk opens without the ones before it.
//!
//! Nothing read here is trusted before it is checked: the trailer must add
//! up, the file list must match its hash (and the signature, for a signed
//! video), the seek table must match the list, and each restored file must
//! match its own SHA-256 from the list.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::archive::Staging;
use crate::crypto::{CHUNK_LEN, Protection, Sealing, TAG_LEN};
use crate::decode::{self, CheckedTail};
use crate::error::AtvError;
use crate::ffmpeg::{self, Decoder, FfmpegTools};
use crate::format::header::{HEADER_LEN, Header};
use crate::format::index::{self, Entry, EntryKind, Trailer};
use crate::format::seekable::{self, Piece};
use crate::frames::{FrameReader, FrameSource, HEADER_FRAMES};
use crate::identity::{Identity, SIGNATURE_LEN};
use crate::progress::Ctx;
use crate::robust::GROUP_FRAMES;
use crate::types::{
    CancelToken, DecodeOptions, DecodeReport, Event, FileList, ListOptions, ListedEntry, Mode,
    Resolution, RestoredFile, Stage,
};

/// A sealed chunk: 64 KiB of data and its tag.
const SEALED_CHUNK: u64 = (CHUNK_LEN + TAG_LEN) as u64;
/// The seek table's footer: piece count, descriptor, magic.
const TABLE_FOOTER_LEN: u64 = 9;
/// The seek table's own frame header, before its entries.
const TABLE_HEADER_LEN: u64 = 8;
/// Pieces of tar between two wanted ones that are read through rather than
/// starting ffmpeg again further on.
const READ_THROUGH: usize = 4;

/// A video that can be read from about any frame.
pub(crate) trait SeekVideo {
    type Source: FrameSource;
    /// Frames from at or before video frame `frame` (0 is the first header frame).
    fn frames_from(&mut self, frame: u64) -> Result<Self::Source, AtvError>;
    /// How many frames the video has, roughly, when known.
    fn frame_count(&self) -> Option<u64>;
}

/// A video file read through ffmpeg.
pub(crate) struct FfmpegVideo<'t> {
    tools: &'t FfmpegTools,
    video: PathBuf,
    scale_to: Option<Resolution>,
    frame_rate: Option<f64>,
    frames: Option<u64>,
    pub resolution: Resolution,
}

impl<'t> FfmpegVideo<'t> {
    pub(crate) fn probe(tools: &'t FfmpegTools, video: &Path) -> Result<Self, AtvError> {
        let stream = ffmpeg::probe_stream(tools, video)?;
        let sizing = decode::sizing(tools, video, &stream)?;
        Ok(FfmpegVideo {
            tools,
            video: video.to_path_buf(),
            scale_to: sizing.scale_to,
            frame_rate: stream.frame_rate.filter(|rate| *rate > 0.0),
            frames: stream.frames,
            resolution: sizing.resolution,
        })
    }
}

impl SeekVideo for FfmpegVideo<'_> {
    type Source = Decoder;

    fn frames_from(&mut self, frame: u64) -> Result<Decoder, AtvError> {
        let start = match self.frame_rate {
            Some(rate) if frame > 0 => Some(frame as f64 / rate),
            _ => None,
        };
        Decoder::spawn_from(self.tools, &self.video, start, None, self.scale_to)
    }

    fn frame_count(&self) -> Option<u64> {
        self.frames
    }
}

/// List the files in a format 5 video without restoring anything. Only the
/// header and the end of the video are read. An encrypted video needs what
/// opens it, as for decoding. A video from before format 5 has no list.
pub fn list(
    opts: &ListOptions,
    on_event: &mut dyn FnMut(Event),
    cancel: &CancelToken,
) -> Result<FileList, AtvError> {
    let ctx = Ctx::new(on_event, cancel, Stage::ReadingFrames);
    let run = || {
        ctx.emit_now();
        let mut video = FfmpegVideo::probe(&opts.tools, &opts.video)?;
        let resolution = video.resolution;
        list_from(
            &mut video,
            resolution,
            opts.protection.as_ref(),
            opts.identity.as_ref(),
            opts.beacon.as_deref(),
            &ctx,
        )
    };
    run().map_err(|error| ctx.resolve(error))
}

/// Restore only what `opts.only` names (see [`DecodeOptions::only`]).
pub(crate) fn decode_only(opts: &DecodeOptions, ctx: &Ctx) -> Result<DecodeReport, AtvError> {
    ctx.emit_now();
    let mut video = FfmpegVideo::probe(&opts.tools, &opts.video)?;
    let resolution = video.resolution;
    restore_only(
        &mut video,
        resolution,
        &opts.output_dir,
        &opts.only,
        opts.protection.as_ref(),
        opts.identity.as_ref(),
        opts.beacon.as_deref(),
        ctx,
    )
}

pub(crate) fn list_from<V: SeekVideo>(
    video: &mut V,
    resolution: Resolution,
    protection: Option<&Protection>,
    identity: Option<&Identity>,
    beacon: Option<&[u8]>,
    ctx: &Ctx,
) -> Result<FileList, AtvError> {
    let opened = Opened::open(video, resolution, protection, identity, beacon, ctx)?;
    let body = opened.find_body(video, ctx)?;
    ctx.set_stage(Stage::CheckingIntegrity);
    let checked = opened.read_tail(video, &body, ctx)?;
    let entries = &checked.index.entries;
    let listed: Vec<ListedEntry> = entries
        .iter()
        .map(|entry| ListedEntry {
            path: entry.path.clone(),
            kind: entry.kind,
            size: entry.size,
            modified: entry.modified,
            duplicate_of: (entry.kind == EntryKind::Duplicate)
                .then(|| entries.get(entry.duplicate_of as usize))
                .flatten()
                .map(|original| original.path.clone()),
            sha256: entry.sha256,
        })
        .collect();
    let files = listed.iter().filter(|e| e.kind != EntryKind::Folder);
    Ok(FileList {
        files: files.clone().count() as u64,
        total_bytes: files.map(|e| e.size).sum(),
        entries: listed,
        signer: checked.signer,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn restore_only<V: SeekVideo>(
    video: &mut V,
    resolution: Resolution,
    output_dir: &Path,
    only: &[String],
    protection: Option<&Protection>,
    identity: Option<&Identity>,
    beacon: Option<&[u8]>,
    ctx: &Ctx,
) -> Result<DecodeReport, AtvError> {
    let opened = Opened::open(video, resolution, protection, identity, beacon, ctx)?;
    let body = opened.find_body(video, ctx)?;
    let checked = opened.read_tail(video, &body, ctx)?;
    let entries = &checked.index.entries;
    let chosen = choose(entries, only)?;

    let staging = Staging::create(output_dir)?;
    let mut targets = Vec::new();
    for &at in &chosen {
        let entry = &entries[at];
        let relative = relative_path(&entry.path);
        let path = staging.path().join(&relative);
        if entry.kind == EntryKind::Folder {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        targets.push(Target {
            at,
            start: entry.data_offset,
            end: entry
                .data_offset
                .checked_add(entry.size)
                .ok_or(AtvError::Corrupt)?,
            path,
            relative,
            file: None,
            hasher: Sha256::new(),
            written: 0,
            done: false,
        });
    }
    // Empty files need nothing from the video.
    for target in targets.iter_mut().filter(|t| t.start == t.end) {
        target.finish(&entries[target.at])?;
    }
    targets.retain(|t| t.start < t.end || t.done);
    targets.sort_by_key(|t| (t.start, t.at));

    let piece_size = u64::from(checked.index.piece_size);
    let mut wanted = vec![false; checked.pieces.len()];
    for target in targets.iter().filter(|t| !t.done) {
        let first = (target.start / piece_size) as usize;
        let last = ((target.end - 1) / piece_size) as usize;
        if last >= wanted.len() {
            return Err(AtvError::Corrupt);
        }
        wanted[first..=last].iter_mut().for_each(|w| *w = true);
    }
    let runs = runs(&wanted);
    let offsets = seekable::offsets(&checked.pieces);
    ctx.set_stage(Stage::ReadingFrames);
    ctx.reset_frames();
    let unit_frames = opened.unit_frames;
    ctx.set_frames_total(Some(
        runs.iter()
            .map(|&(first, last)| {
                let compressed: u64 = checked.pieces[first..=last]
                    .iter()
                    .map(|p| u64::from(p.compressed))
                    .sum();
                (compressed / opened.unit_payload + 2) * unit_frames
            })
            .sum(),
    ));

    let mut feed = Feed {
        targets: &mut targets,
        entries,
        next: 0,
    };
    for (first, last) in runs {
        opened.with_body(video, &body, offsets[first].0, ctx, |reader| {
            let mut decompressor =
                zstd::bulk::Decompressor::new().map_err(|_| AtvError::Corrupt)?;
            for at in first..=last {
                let piece = checked.pieces[at];
                let mut packed = vec![0u8; piece.compressed as usize];
                reader
                    .read_exact(&mut packed)
                    .map_err(|error| stream_error(ctx, error))?;
                if !wanted[at] {
                    continue;
                }
                let tar = unpack_piece(&mut decompressor, &packed, piece)?;
                feed.piece(offsets[at].1, &tar)?;
            }
            Ok(())
        })?;
    }
    if targets.iter().any(|t| !t.done) {
        return Err(AtvError::Corrupt);
    }

    let moved = staging.commit(output_dir)?;
    targets.sort_by_key(|t| t.at);
    let files: Vec<RestoredFile> = targets
        .iter()
        .map(|t| RestoredFile {
            path: decode::renamed(&t.relative, &moved),
            size: t.end - t.start,
        })
        .collect();
    ctx.emit_now();
    Ok(DecodeReport {
        output_dir: output_dir.to_path_buf(),
        items: moved
            .iter()
            .map(|(_, final_name)| output_dir.join(final_name))
            .collect(),
        total_bytes: files.iter().map(|f| f.size).sum(),
        files,
        sha256: checked.index.tar_sha256,
        repaired_bytes: ctx.repaired_bytes(),
        skipped_entries: 0,
        signer: checked.signer,
    })
}

/// Which entries `only` names, in list order. A folder brings everything
/// under it. A pattern that names nothing is an error, so a typo is not
/// taken for an empty restore.
fn choose(entries: &[Entry], only: &[String]) -> Result<Vec<usize>, AtvError> {
    let mut chosen = vec![false; entries.len()];
    for pattern in only {
        let pattern = pattern.replace('\\', "/");
        let pattern = pattern.trim_matches('/');
        if pattern.is_empty() {
            return Err(AtvError::invalid("An empty name matches nothing"));
        }
        let mut found = false;
        for (at, entry) in entries.iter().enumerate() {
            if matches(pattern, &entry.path) {
                chosen[at] = true;
                found = true;
            }
        }
        if !found {
            return Err(AtvError::invalid(format!(
                "Nothing in this video matches \"{pattern}\""
            )));
        }
    }
    // A chosen folder brings everything under it.
    let folders: std::collections::HashSet<&str> = entries
        .iter()
        .zip(&chosen)
        .filter(|(entry, chosen)| **chosen && entry.kind == EntryKind::Folder)
        .map(|(entry, _)| entry.path.as_str())
        .collect();
    if !folders.is_empty() {
        for (entry, chosen) in entries.iter().zip(chosen.iter_mut()) {
            let mut path = entry.path.as_str();
            while !*chosen && let Some((parent, _)) = path.rsplit_once('/') {
                *chosen = folders.contains(parent);
                path = parent;
            }
        }
    }
    Ok(chosen
        .iter()
        .enumerate()
        .filter_map(|(at, chosen)| chosen.then_some(at))
        .collect())
}

/// An exact path, a folder and everything under it, a bare name found
/// anywhere, or a pattern with `*` and `?` matched against the name or the
/// whole path. A folder found by its name brings everything under it too.
pub(crate) fn matches(pattern: &str, path: &str) -> bool {
    if path == pattern
        || path
            .strip_prefix(pattern)
            .is_some_and(|rest| rest.starts_with('/'))
    {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if !pattern.contains(['*', '?']) {
        // A bare name finds the file or folder of that name anywhere.
        return !pattern.contains('/') && name == pattern;
    }
    glob(pattern.as_bytes(), name.as_bytes()) || glob(pattern.as_bytes(), path.as_bytes())
}

/// `*` matches any run of characters (`/` too), `?` any one character.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p, t));
                p += 1;
            }
            Some(b'?') => {
                // One character, not one byte.
                t += utf8_len(text[t]);
                p += 1;
            }
            Some(&c) if c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((star_p, star_t)) => {
                    let next = star_t + utf8_len(text[star_t]);
                    star = Some((star_p, next));
                    p = star_p + 1;
                    t = next;
                }
                None => return false,
            },
        }
    }
    pattern[p.min(pattern.len())..].iter().all(|&c| c == b'*')
}

fn utf8_len(first: u8) -> usize {
    match first {
        0xF0..=0xFF => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

/// A list path as a path on this computer.
fn relative_path(path: &str) -> PathBuf {
    path.split('/').collect()
}

/// Runs of wanted pieces, as first and last index. Short gaps are read through.
fn runs(wanted: &[bool]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, _) in wanted.iter().enumerate().filter(|(_, w)| **w) {
        match runs.last_mut() {
            Some((_, last)) if at - *last <= READ_THROUGH + 1 => *last = at,
            _ => runs.push((at, at)),
        }
    }
    runs
}

fn unpack_piece(
    decompressor: &mut zstd::bulk::Decompressor<'static>,
    packed: &[u8],
    piece: Piece,
) -> Result<Vec<u8>, AtvError> {
    let tar = seekable::unpack(decompressor, packed, piece.unpacked as usize)?;
    if tar.len() != piece.unpacked as usize {
        return Err(AtvError::Corrupt);
    }
    Ok(tar)
}

/// A file being restored: the tar bytes `start..end` go into it.
struct Target {
    at: usize,
    start: u64,
    end: u64,
    path: PathBuf,
    relative: PathBuf,
    file: Option<File>,
    hasher: Sha256,
    written: u64,
    done: bool,
}

impl Target {
    fn write(&mut self, bytes: &[u8]) -> Result<(), AtvError> {
        if self.file.is_none() {
            self.file = Some(File::create_new(&self.path)?);
        }
        if let Some(file) = self.file.as_mut() {
            file.write_all(bytes)?;
        }
        self.hasher.update(bytes);
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// All bytes are in: check the file against its hash in the list.
    fn finish(&mut self, entry: &Entry) -> Result<(), AtvError> {
        let file = match self.file.take() {
            Some(file) => file,
            None => File::create_new(&self.path)?,
        };
        file.sync_all()?;
        let actual: [u8; 32] = std::mem::take(&mut self.hasher).finalize().into();
        if actual != entry.sha256 {
            return Err(AtvError::IntegrityFailed);
        }
        let modified = if entry.modified >= 0 {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(entry.modified as u64))
        } else {
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(entry.modified.unsigned_abs()))
        };
        // Like the full restore, the date is kept when the system allows it.
        if let Some(modified) = modified {
            let _ = file.set_modified(modified);
        }
        self.done = true;
        Ok(())
    }
}

/// Hands each unpacked piece's bytes to the files they belong to. Pieces
/// come in order, and the files' ranges follow each other in the tar
/// (a duplicate shares its original's), so one pass suffices.
struct Feed<'t> {
    targets: &'t mut [Target],
    entries: &'t [Entry],
    next: usize,
}

impl Feed<'_> {
    fn piece(&mut self, at: u64, tar: &[u8]) -> Result<(), AtvError> {
        let end = at + tar.len() as u64;
        while self
            .targets
            .get(self.next)
            .is_some_and(|t| t.done || t.end <= at)
        {
            self.next += 1;
        }
        for target in self.targets[self.next..].iter_mut() {
            if target.start >= end {
                break;
            }
            if target.done {
                continue;
            }
            let from = target.start.max(at);
            let to = target.end.min(end);
            if from != target.start + target.written {
                // A piece was skipped: the list and the seek table disagree.
                return Err(AtvError::Corrupt);
            }
            target.write(&tar[(from - at) as usize..(to - at) as usize])?;
            if target.start + target.written == target.end {
                target.finish(&self.entries[target.at])?;
            }
        }
        Ok(())
    }
}

/// Turn a read error into the engine error parked behind it; a stream that
/// ends early means the video was cut short.
fn stream_error(ctx: &Ctx, error: io::Error) -> AtvError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        ctx.resolve(AtvError::Truncated)
    } else {
        ctx.resolve(error.into())
    }
}

fn skip(reader: &mut (impl Read + ?Sized), count: u64, ctx: &Ctx) -> Result<(), AtvError> {
    let skipped = io::copy(&mut Read::take(&mut *reader, count), &mut io::sink())
        .map_err(|error| stream_error(ctx, error))?;
    if skipped != count {
        return Err(ctx.resolve(AtvError::Truncated));
    }
    Ok(())
}

/// Where the sealed body ends, once found.
struct Body {
    /// Sealed chunks, for an encrypted video.
    chunks: u64,
    /// The last chunk's sealed length.
    last_chunk: usize,
    /// The body's length, decrypted.
    len: u64,
}

/// A format 5 video whose header and slot block have been read and opened.
struct Opened {
    resolution: Resolution,
    header: Header,
    raw: [u8; HEADER_LEN],
    slot_block: Vec<u8>,
    sealing: Option<Sealing>,
    unit_payload: u64,
    unit_frames: u64,
}

impl Opened {
    fn open<V: SeekVideo>(
        video: &mut V,
        resolution: Resolution,
        protection: Option<&Protection>,
        identity: Option<&Identity>,
        beacon: Option<&[u8]>,
        ctx: &Ctx,
    ) -> Result<Self, AtvError> {
        let mut source = video.frames_from(0)?;
        let (mut frames, header, raw) = FrameReader::open(&mut source, resolution, ctx)?;
        if header.live {
            return Err(AtvError::invalid(
                "This is a live video: it has no list of files. Restore it whole to get its video back",
            ));
        }
        if !header.indexed() {
            return Err(AtvError::invalid(
                "This video was made before ATV kept a list of files, so it can only be restored whole",
            ));
        }
        let slot_block = decode::read_slot_block(&mut frames, &header, ctx)?;
        let unit_payload = frames.unit_payload() as u64;
        drop(frames);
        drop(source);
        let key = decode::unlock_v5(&header, &raw, &slot_block, protection, identity, beacon)?;
        let sealing = match (key, header.encrypted) {
            (Some(key), true) => Some(decode::sealing_v5(&key, &header, &raw, &slot_block)?),
            (None, false) => None,
            _ => {
                return Err(AtvError::KeyRequired {
                    password: header.password_used,
                    key_file: header.key_file_used,
                });
            }
        };
        let unit_frames = match header.mode {
            Mode::Robust { .. } => GROUP_FRAMES as u64,
            Mode::Lossless => 1,
        };
        Ok(Opened {
            resolution,
            header,
            raw,
            slot_block,
            sealing,
            unit_payload,
            unit_frames,
        })
    }

    /// Read units from `unit` on. `must_exist` says the unit is known to be
    /// in the video (it is not a guess at the end). ffmpeg starts a little before the unit's
    /// first frame; if it still starts after it (a copy whose timing a site
    /// changed), it starts again further back, then from the beginning.
    fn with_units<V: SeekVideo, T>(
        &self,
        video: &mut V,
        unit: u64,
        must_exist: bool,
        ctx: &Ctx,
        run: impl FnOnce(&mut FrameReader<'_, '_, V::Source>) -> Result<T, AtvError>,
    ) -> Result<T, AtvError> {
        let index = u32::try_from(unit).map_err(|_| AtvError::Corrupt)?;
        let per = self.unit_frames;
        let first = unit
            .checked_mul(per)
            .and_then(|frame| frame.checked_add(HEADER_FRAMES))
            .ok_or(AtvError::Corrupt)?;
        let mut run = Some(run);
        for margin in [2 * per, 8 * per + 30, 64 * per + 120, u64::MAX] {
            let start = first.saturating_sub(margin);
            let mut source = video.frames_from(start)?;
            let mut frames =
                FrameReader::open_at(&mut source, self.resolution, &self.header, index, ctx);
            match frames.prime() {
                Ok(()) => {
                    let run = run.take().ok_or(AtvError::Corrupt)?;
                    return run(&mut frames);
                }
                // Started after the unit; or, for a unit known to be in the
                // video, started so late that no frame came at all.
                Err(_)
                    if start > 0
                        && (frames.started_late() || (must_exist && frames.saw_nothing())) =>
                {
                    ctx.clear_failure();
                }
                Err(error) => return Err(stream_error(ctx, error)),
            }
        }
        Err(AtvError::Corrupt)
    }

    /// Find where the sealed stream ends, by reading from about its last
    /// unit (as the video's length says) to the frame marked last.
    fn find_body<V: SeekVideo>(&self, video: &mut V, ctx: &Ctx) -> Result<Body, AtvError> {
        let estimate = video.frame_count().map_or(0, |frames| {
            frames.saturating_sub(HEADER_FRAMES) / self.unit_frames
        });
        let mut unit = estimate.saturating_sub(1);
        let mut step = 1u64;
        let total = loop {
            let counted = self.with_units(video, unit, false, ctx, |frames| {
                io::copy(frames, &mut io::sink()).map_err(|error| stream_error(ctx, error))
            });
            match counted {
                Ok(count) => break unit * self.unit_payload + count,
                // Past the end: the length was a little off. Step back.
                Err(AtvError::Truncated) if unit > 0 => {
                    ctx.clear_failure();
                    unit = unit.saturating_sub(step);
                    step = step.saturating_mul(2);
                }
                Err(error) => return Err(error),
            }
        };
        let sealed = total
            .checked_sub(self.slot_block.len() as u64)
            .filter(|sealed| *sealed > 0)
            .ok_or(AtvError::Corrupt)?;
        if self.sealing.is_none() {
            return Ok(Body {
                chunks: 0,
                last_chunk: 0,
                len: sealed,
            });
        }
        let chunks = sealed.div_ceil(SEALED_CHUNK);
        let last_chunk = (sealed - (chunks - 1) * SEALED_CHUNK) as usize;
        if last_chunk <= TAG_LEN {
            return Err(AtvError::Corrupt);
        }
        Ok(Body {
            chunks,
            last_chunk,
            len: sealed - chunks * TAG_LEN as u64,
        })
    }

    /// Run `read` with the decrypted body from byte `offset` on.
    fn with_body<V: SeekVideo, T>(
        &self,
        video: &mut V,
        body: &Body,
        offset: u64,
        ctx: &Ctx,
        read: impl FnOnce(&mut dyn Read) -> Result<T, AtvError>,
    ) -> Result<T, AtvError> {
        let lead = self.slot_block.len() as u64;
        let chunk = offset / CHUNK_LEN as u64;
        let (sealed_at, inside) = match self.sealing {
            Some(_) => (lead + chunk * SEALED_CHUNK, offset % CHUNK_LEN as u64),
            None => (lead + offset, 0),
        };
        let unit = sealed_at / self.unit_payload;
        self.with_units(video, unit, true, ctx, |frames| {
            skip(frames, sealed_at % self.unit_payload, ctx)?;
            match &self.sealing {
                Some(sealing) => {
                    let mut opener = ChunkOpener {
                        inner: frames,
                        sealing,
                        counter: chunk,
                        body,
                        ctx,
                        plain: Vec::new(),
                        position: 0,
                    };
                    skip(&mut opener, inside, ctx)?;
                    read(&mut opener)
                }
                None => read(frames),
            }
        })
    }

    fn read_plain<V: SeekVideo>(
        &self,
        video: &mut V,
        body: &Body,
        offset: u64,
        len: u64,
        ctx: &Ctx,
    ) -> Result<Vec<u8>, AtvError> {
        if offset.checked_add(len).is_none_or(|end| end > body.len) {
            return Err(AtvError::Corrupt);
        }
        self.with_body(video, body, offset, ctx, |reader| {
            let mut bytes = vec![0u8; len as usize];
            reader
                .read_exact(&mut bytes)
                .map_err(|error| stream_error(ctx, error))?;
            Ok(bytes)
        })
    }

    /// Read and check the end of the body: the trailer, then the seek
    /// table's footer with the file list and signature, then the table.
    fn read_tail<V: SeekVideo>(
        &self,
        video: &mut V,
        body: &Body,
        ctx: &Ctx,
    ) -> Result<CheckedTail, AtvError> {
        let trailer_len = index::TRAILER_LEN as u64;
        let trailer_at = body.len.checked_sub(trailer_len).ok_or(AtvError::Corrupt)?;
        let bytes = self.read_plain(video, body, trailer_at, trailer_len, ctx)?;
        let signature_len = if self.header.signed { SIGNATURE_LEN } else { 0 };
        let trailer = Trailer::from_bytes(&bytes, body.len, signature_len)?;
        if trailer.tail_len() > decode::MAX_TAIL {
            return Err(AtvError::Corrupt);
        }
        let z_len = trailer.z_len;
        let footer_at = z_len
            .checked_sub(TABLE_FOOTER_LEN)
            .ok_or(AtvError::Corrupt)?;
        let end = self.read_plain(
            video,
            body,
            footer_at,
            TABLE_FOOTER_LEN + trailer.tail_len(),
            ctx,
        )?;
        let (footer, tail) = end.split_at(TABLE_FOOTER_LEN as usize);
        let count = u64::from(u32::from_le_bytes([
            footer[0], footer[1], footer[2], footer[3],
        ]));
        let entries_len = count.checked_mul(8).ok_or(AtvError::Corrupt)?;
        let table_len = TABLE_HEADER_LEN + entries_len + TABLE_FOOTER_LEN;
        let table_at = z_len.checked_sub(table_len).ok_or(AtvError::Corrupt)?;
        // The table has 8 bytes for each piece of at least 1 byte of tar.
        if entries_len > z_len {
            return Err(AtvError::Corrupt);
        }
        let mut table =
            self.read_plain(video, body, table_at, TABLE_HEADER_LEN + entries_len, ctx)?;
        table.extend_from_slice(footer);
        decode::check_tail(
            &self.header,
            &self.raw,
            &self.slot_block,
            z_len,
            &table,
            tail,
        )
    }
}

/// Decrypts sealed chunks from chunk `counter` on.
struct ChunkOpener<'r, 'c, R: Read> {
    inner: &'r mut R,
    sealing: &'r Sealing,
    counter: u64,
    body: &'r Body,
    ctx: &'r Ctx<'c>,
    plain: Vec<u8>,
    position: usize,
}

impl<R: Read> Read for ChunkOpener<'_, '_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.position == self.plain.len() {
            if self.counter >= self.body.chunks {
                return Ok(0);
            }
            let last = self.counter + 1 == self.body.chunks;
            let len = if last {
                self.body.last_chunk
            } else {
                SEALED_CHUNK as usize
            };
            let mut sealed = vec![0u8; len];
            self.inner.read_exact(&mut sealed).map_err(|error| {
                if error.kind() == io::ErrorKind::UnexpectedEof {
                    self.ctx.fail(AtvError::Truncated)
                } else {
                    error
                }
            })?;
            let counter =
                u32::try_from(self.counter).map_err(|_| self.ctx.fail(AtvError::Corrupt))?;
            // The key was checked against the header's commitment, so a
            // chunk that does not open was changed or damaged.
            self.plain = self
                .sealing
                .open_chunk(counter, last, &sealed)
                .ok_or_else(|| {
                    self.ctx.fail(AtvError::Damaged {
                        frame: self.ctx.frames_done(),
                    })
                })?;
            self.position = 0;
            self.counter += 1;
        }
        let count = out.len().min(self.plain.len() - self.position);
        out[..count].copy_from_slice(&self.plain[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::decode::v5_tests::{
        Lock, OPEN, RES, assert_sample, encode_v5, password, person, sample, with_ctx,
    };
    use crate::frames::tests::MemorySource;
    use crate::testutil::noise;
    use crate::types::Cell;

    /// A video in memory that can be read from any frame, and counts how
    /// many frames were read.
    struct MemoryVideo {
        frames: Vec<Vec<u8>>,
        /// Frames dropped from the front of every source, to act like a seek
        /// that lands late.
        late_by: u64,
        starts: Vec<u64>,
    }

    impl MemoryVideo {
        fn new(frames: Vec<Vec<u8>>) -> Self {
            MemoryVideo {
                frames,
                late_by: 0,
                starts: Vec::new(),
            }
        }
    }

    impl SeekVideo for MemoryVideo {
        type Source = MemorySource;

        fn frames_from(&mut self, frame: u64) -> Result<MemorySource, AtvError> {
            self.starts.push(frame);
            let start = if frame == 0 { 0 } else { frame + self.late_by };
            let start = (start as usize).min(self.frames.len());
            Ok(MemorySource::new(self.frames[start..].to_vec()))
        }

        fn frame_count(&self) -> Option<u64> {
            Some(self.frames.len() as u64)
        }
    }

    fn only(video: &mut MemoryVideo, out: &Path, names: &[&str]) -> Result<DecodeReport, AtvError> {
        only_with(video, out, names, None, None)
    }

    fn only_with(
        video: &mut MemoryVideo,
        out: &Path,
        names: &[&str],
        protection: Option<&Protection>,
        identity: Option<&Identity>,
    ) -> Result<DecodeReport, AtvError> {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        with_ctx(|ctx| {
            restore_only(video, RES, out, &names, protection, identity, None, ctx)
                .map_err(|error| ctx.resolve(error))
        })
    }

    #[test]
    fn patterns_match_paths_folders_and_names() {
        assert!(matches("album/one.bin", "album/one.bin"));
        assert!(matches("album", "album/raw/two.txt"));
        assert!(!matches("alb", "album/one.bin"));
        assert!(matches("two.txt", "album/raw/two.txt"));
        assert!(!matches("raw/two.txt", "album/raw/two.txt"));
        assert!(matches("*.txt", "album/raw/two.txt"));
        assert!(!matches("raw/*.txt", "album/raw/two.txt"));
        assert!(matches("album/raw/*.txt", "album/raw/two.txt"));
        assert!(matches("t?o.txt", "album/raw/two.txt"));
        assert!(matches("??.txt", "صور/ب١.txt"));
        assert!(!matches("*.jpg", "album/raw/two.txt"));
        assert!(matches("*", "notes.txt"));
    }

    #[test]
    fn listing_reads_only_the_ends_of_the_video() {
        let dir = tempfile::tempdir().unwrap();
        let encoded = encode_v5(&sample(dir.path()), Mode::Lossless, true, &OPEN);
        let mut video = MemoryVideo::new(encoded.frames);
        let list = with_ctx(|ctx| list_from(&mut video, RES, None, None, None, ctx)).unwrap();
        assert_eq!(list.files, 7);
        // Files are listed by type and name, so the copy comes first and
        // "one.bin" is the one stored as a duplicate of it.
        let copy = list
            .entries
            .iter()
            .find(|e| e.kind == EntryKind::Duplicate)
            .unwrap();
        assert_eq!(copy.path, "album/one.bin");
        assert_eq!(
            copy.duplicate_of.as_deref(),
            Some("album/raw/copy of one.bin")
        );
        assert_eq!(list.total_bytes, 300_000 * 2 + 3 + 9_000_000 + 17);
        // Never from the start except for the header.
        assert!(video.starts.iter().skip(1).all(|start| *start > 20));
    }

    #[test]
    fn one_file_comes_back_without_reading_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample(dir.path());
        for compress in [true, false] {
            let encoded = encode_v5(&inputs, Mode::Lossless, compress, &OPEN);
            let mut video = MemoryVideo::new(encoded.frames);
            let out = dir.path().join(format!("one-{compress}"));
            let report = only(&mut video, &out, &["notes.txt"]).unwrap();
            assert_eq!(
                fs::read(out.join("notes.txt")).unwrap(),
                b"remember the milk"
            );
            assert!(!out.join("album").exists());
            assert_eq!(report.files.len(), 1);
            assert_eq!(report.sha256, encoded.sha256);
        }
    }

    #[test]
    fn folders_duplicates_and_patterns_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let encoded = encode_v5(&sample(dir.path()), Mode::Lossless, true, &OPEN);
        let mut video = MemoryVideo::new(encoded.frames);
        let out = dir.path().join("raw");
        let report = only(&mut video, &out, &["album/raw"]).unwrap();
        assert_eq!(
            fs::read(out.join("album/raw/copy of one.bin")).unwrap(),
            noise(300_000, 1)
        );
        assert_eq!(fs::read(out.join("album/raw/two.txt")).unwrap(), b"two");
        assert!(out.join("album/raw/deeper/empty.txt").is_file());
        assert!(!out.join("album/one.bin").exists());
        assert_eq!(report.files.len(), 4);

        // A folder found by its name alone brings what is under it.
        let out = dir.path().join("by-name");
        only(&mut video, &out, &["deeper"]).unwrap();
        assert!(out.join("album/raw/deeper/also empty.txt").is_file());
        assert!(!out.join("album/raw/two.txt").exists());

        let out = dir.path().join("bins");
        only(&mut video, &out, &["*.bin"]).unwrap();
        assert_eq!(
            fs::read(out.join("album/big.bin")).unwrap(),
            noise(9_000_000, 5)
        );
        assert_eq!(
            fs::read(out.join("album/one.bin")).unwrap(),
            noise(300_000, 1)
        );

        let out = dir.path().join("all");
        only(&mut video, &out, &["*"]).unwrap();
        assert_sample(&out);

        assert!(matches!(
            only(&mut video, &dir.path().join("none"), &["missing.txt"]),
            Err(AtvError::InvalidInput { .. })
        ));
    }

    #[test]
    fn a_seek_that_lands_late_starts_again_further_back() {
        let dir = tempfile::tempdir().unwrap();
        let encoded = encode_v5(&sample(dir.path()), Mode::Lossless, true, &OPEN);
        let mut video = MemoryVideo::new(encoded.frames);
        video.late_by = 5;
        let out = dir.path().join("late");
        only(&mut video, &out, &["album/big.bin"]).unwrap();
        assert_eq!(
            fs::read(out.join("album/big.bin")).unwrap(),
            noise(9_000_000, 5)
        );
    }

    #[test]
    fn locked_and_signed_videos_restore_one_file_in_robust_mode() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample(dir.path());
        let protection = password();
        let encoded = encode_v5(
            &inputs,
            Mode::Lossless,
            true,
            &Lock {
                protection: Some(&protection),
                ..OPEN
            },
        );
        let mut video = MemoryVideo::new(encoded.frames);
        assert!(matches!(
            only(&mut video, &dir.path().join("x"), &["notes.txt"]),
            Err(AtvError::KeyRequired { .. })
        ));
        let out = dir.path().join("pw");
        only_with(
            &mut video,
            &out,
            &["album/big.bin"],
            Some(&protection),
            None,
        )
        .unwrap();
        assert_eq!(
            fs::read(out.join("album/big.bin")).unwrap(),
            noise(9_000_000, 5)
        );

        let small = vec![dir.path().join("a.bin"), dir.path().join("b.txt")];
        fs::write(&small[0], noise(3_000_000, 8)).unwrap();
        fs::write(&small[1], b"bee").unwrap();
        let (alice, _) = person(dir.path(), "Alice");
        let (bob, bob_public) = person(dir.path(), "Bob");
        let encoded = encode_v5(
            &small,
            Mode::Robust {
                cell: Cell::C4,
                parity: 32,
            },
            true,
            &Lock {
                protection: None,
                recipients: &[bob_public],
                signer: Some(&alice),
                time_lock: None,
            },
        );
        let mut video = MemoryVideo::new(encoded.frames);
        // Seeks that land a few frames into a group start again further back.
        video.late_by = 7;
        let out = dir.path().join("robust");
        let report = only_with(&mut video, &out, &["b.txt"], None, Some(&bob)).unwrap();
        assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"bee");
        assert_eq!(report.signer.unwrap().name, "Alice");
        let list = with_ctx(|ctx| list_from(&mut video, RES, None, Some(&bob), None, ctx)).unwrap();
        assert_eq!(list.files, 2);
    }

    #[test]
    fn older_videos_have_no_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, b"old").unwrap();
        let frames = crate::decode::tests::encode_frames_v4(&[file]);
        let mut video = MemoryVideo::new(frames);
        let error = only(&mut video, &dir.path().join("o"), &["a.txt"]).unwrap_err();
        assert!(error.to_string().contains("before ATV kept a list"));
    }

    #[test]
    fn a_signed_public_post_is_checked_without_any_secret() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample(dir.path());
        let (alice, alice_public) = person(dir.path(), "Alice");
        let encoded = encode_v5(
            &inputs,
            Mode::Lossless,
            true,
            &Lock {
                signer: Some(&alice),
                ..OPEN
            },
        );
        let mut video = MemoryVideo::new(encoded.frames.clone());
        // Listing reads only the ends of the video and checks the signature.
        let list = with_ctx(|ctx| list_from(&mut video, RES, None, None, None, ctx)).unwrap();
        let signer = list.signer.unwrap();
        assert_eq!(signer.name, "Alice");
        assert_eq!(signer.fingerprint, alice_public.fingerprint());
        let out = dir.path().join("one");
        let report = only(&mut video, &out, &["notes.txt"]).unwrap();
        assert_eq!(report.signer.unwrap().name, "Alice");
        // A full restore checks it too.
        let out = dir.path().join("all");
        let report = crate::decode::v5_tests::restore_v5(encoded.frames, &out, None, None).unwrap();
        assert_eq!(report.signer.unwrap().name, "Alice");
        assert_sample(&out);
    }
}
