//! Decoding (spec section 4):
//! ffmpeg -> frames -> [decrypt] -> body -> [zstd] -> SHA-256 check -> files,
//! and `probe`, which reads only the header frame.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::archive::{self, Staging};
use sha2::{Digest, Sha256};

use crate::crypto::{self, Key, OpenReader, Protection, Sealing};
use crate::error::AtvError;
use crate::ffmpeg::{self, Decoder, FfmpegTools, StreamInfo};
use crate::format::header::{HEADER_LEN, Header, RULE_ALL_GROUPS, RULE_TIME_ONLY};
use crate::format::index::{self, Index, Trailer};
use crate::format::seekable::{self, Piece, PieceReader};
use crate::format::slots;
use crate::format::{Layout, grid};
use crate::frames::{self, FrameReader, FrameSource, HEADER_FRAMES};
use crate::identity::{self, Identity, SIGNATURE_LEN, STANZA_LEN, Signed, Signer};
use crate::progress::Ctx;
use crate::stream::{HASH_LEN, HashingReader, TrailerReader};
use crate::timelock;
use crate::types::{
    CancelToken, DecodeOptions, DecodeReport, Event, Mode, Resolution, RestoredFile, Stage,
    TimeLockInfo, VideoInfo,
};

/// The zstd stream inside a video. zstd itself failing means the data is not
/// what ATV wrote: damaged, or changed after it was made. A failure from
/// further up (damage, a wrong key, cancel) was parked first and is kept.
struct Unpacking<'a, 'c, R: Read> {
    zstd: zstd::stream::read::Decoder<'static, io::BufReader<R>>,
    ctx: &'a Ctx<'c>,
}

impl<R: Read> Read for Unpacking<'_, '_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.zstd
            .read(out)
            .map_err(|_| self.ctx.fail(AtvError::Corrupt))
    }
}

/// Turn a video back into the original files.
///
/// Files are restored into a hidden temporary folder inside the output folder
/// and only moved into place once the whole video has been read and its
/// checksum has matched. A failed or cancelled job leaves nothing behind, and
/// an existing file is never replaced.
///
/// For an encrypted video, `KeyRequired` says which secrets are missing and
/// `WrongKey` says the ones given do not open it; both are reported before
/// anything is written.
pub fn decode(
    opts: &DecodeOptions,
    on_event: &mut dyn FnMut(Event),
    cancel: &CancelToken,
) -> Result<DecodeReport, AtvError> {
    let ctx = Ctx::new(on_event, cancel, Stage::ReadingFrames);
    run(opts, &ctx).map_err(|error| ctx.resolve(error))
}

fn run(opts: &DecodeOptions, ctx: &Ctx) -> Result<DecodeReport, AtvError> {
    if !opts.only.is_empty() {
        return crate::selective::decode_only(opts, ctx);
    }
    ctx.emit_now();
    let stream = ffmpeg::probe_stream(&opts.tools, &opts.video)?;
    let sizing = sizing(&opts.tools, &opts.video, &stream)?;
    ctx.set_frames_total(
        stream
            .frames
            .map(|frames| frames.saturating_sub(HEADER_FRAMES)),
    );
    let mut decoder = Decoder::spawn(&opts.tools, &opts.video, None, sizing.scale_to)?;
    // A live video restores to its inner video (spec 5.4e).
    let (header, raw) = frames::read_header(
        &mut decoder,
        sizing.resolution,
        &mut Vec::new(),
        &mut Vec::new(),
    )?;
    if header.live {
        return restore_live(&mut decoder, sizing.resolution, &header, &raw, opts, ctx);
    }
    drop(decoder);
    let mut decoder = Decoder::spawn(&opts.tools, &opts.video, None, sizing.scale_to)?;
    restore(
        &mut decoder,
        sizing.resolution,
        &opts.output_dir,
        opts.protection.as_ref(),
        opts.identity.as_ref(),
        opts.beacon.as_deref(),
        ctx,
    )
}

/// What a time capsule's lock says, from its parsed slots. `None` for a
/// video that is not a time capsule.
pub(crate) fn time_lock_info(
    header: &Header,
    slot_block: &[u8],
) -> Result<Option<TimeLockInfo>, AtvError> {
    if !header.time_locked() {
        return Ok(None);
    }
    let parsed = slots::parse(header, slot_block)?;
    let slot = slots::time_lock(header, &parsed).ok_or(AtvError::NotAtvVideo)?;
    let time = timelock::TimeSlot::parse(&slot.body)?;
    Ok(Some(TimeLockInfo {
        opens_at: time.opens_at(),
        round: time.round,
        anyone_after: header.unlock_rule == RULE_TIME_ONLY,
    }))
}

/// Read a time capsule's lock from the start of the video. A nicety for
/// [`probe`]: a failure gives `None`, and decoding says what is wrong.
fn probe_time_lock(
    tools: &FfmpegTools,
    video: &Path,
    resolution: Resolution,
    scale_to: Option<Resolution>,
) -> Option<TimeLockInfo> {
    let mut decoder = Decoder::spawn(tools, video, None, scale_to).ok()?;
    let mut ignore = |_: Event| {};
    let cancel = CancelToken::new();
    let ctx = Ctx::new(&mut ignore, &cancel, Stage::ReadingFrames);
    let (mut frames, header, _raw) = FrameReader::open(&mut decoder, resolution, &ctx).ok()?;
    let slot_block = read_slot_block(&mut frames, &header, &ctx).ok()?;
    time_lock_info(&header, &slot_block).ok().flatten()
}

/// At which ATV size a video's frames are read, and whether ffmpeg must
/// scale them back to that size first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sizing {
    pub resolution: Resolution,
    /// `Some` when the file is not at an ATV size: a site resized it.
    pub scale_to: Option<Resolution>,
}

/// Work out how to read a video (spec 5.1 and 5.5).
///
/// A video at an ATV size is read as it is. A video with the same 16:9
/// shape at another size is a copy that a site resized: it is scaled back,
/// to 1080p or to 4K, whichever gives a readable header frame. The header's
/// CRC makes a wrong guess fail instead of reading garbage. Any other shape
/// is refused.
pub(crate) fn sizing(
    tools: &FfmpegTools,
    video: &Path,
    stream: &StreamInfo,
) -> Result<Sizing, AtvError> {
    let (width, height) = (stream.width, stream.height);
    if let Some(native) = Resolution::from_dimensions(width, height) {
        // Almost always an ATV video at its own size. But a site can also
        // shrink a 4K video to exactly 1920 x 1080 (YouTube serves that copy
        // while it still makes the 4K one), or enlarge a 1080p one to 4K: if
        // no header is found as it is, try the other ATV size.
        if header_found(tools, video, native, None)? {
            return Ok(Sizing {
                resolution: native,
                scale_to: None,
            });
        }
        let other = match native {
            Resolution::P1080 => Resolution::P2160,
            Resolution::P2160 => Resolution::P1080,
        };
        if header_found(tools, video, other, Some(other))? {
            return Ok(Sizing {
                resolution: other,
                scale_to: Some(other),
            });
        }
        return Err(AtvError::NotAtvVideo);
    }
    if !is_16_by_9(width, height) {
        return Err(AtvError::UnsupportedResolution { width, height });
    }
    // Try the nearer size first.
    let order = if height > 1080 {
        [Resolution::P2160, Resolution::P1080]
    } else {
        [Resolution::P1080, Resolution::P2160]
    };
    for candidate in order {
        if header_found(tools, video, candidate, Some(candidate))? {
            return Ok(Sizing {
                resolution: candidate,
                scale_to: Some(candidate),
            });
        }
    }
    Err(AtvError::NotAtvVideo)
}

/// Whether an ATV header frame can be read with the frames seen at
/// `resolution`, scaled there first when `scale_to` is set. Errors other
/// than "no header" (ffmpeg failing, a newer format version) are passed on.
fn header_found(
    tools: &FfmpegTools,
    video: &Path,
    resolution: Resolution,
    scale_to: Option<Resolution>,
) -> Result<bool, AtvError> {
    let mut decoder = Decoder::spawn(tools, video, Some(HEADER_FRAMES as u32), scale_to)?;
    match frames::read_header(&mut decoder, resolution, &mut Vec::new(), &mut Vec::new()) {
        Ok(_) => Ok(true),
        Err(AtvError::NotAtvVideo) => Ok(false),
        Err(error) => Err(error),
    }
}

/// True for a 16:9 frame, allowing 1% for sizes rounded to whole or even pixels.
pub(crate) fn is_16_by_9(width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let wide = u64::from(width) * 9;
    let tall = u64::from(height) * 16;
    wide.abs_diff(tall) * 100 <= tall
}

/// What reading a whole video gave.
pub(crate) struct Finished<T> {
    /// What `consume` returned.
    pub value: T,
    /// The SHA-256 of the tar stream; it matched the one stored in the video.
    pub sha256: [u8; HASH_LEN],
    /// The signer, when the video is signed (the signature was checked).
    pub signer: Option<Signer>,
}

/// Read a whole video from `source`, hand its tar stream to `consume`, and
/// check the SHA-256 that ends the body (and the signature after it, if any).
///
/// `unlock` is asked for the key once the header and the recipient stanzas
/// are known; it returns `None` for a video that is not encrypted. The first
/// encrypted chunk is opened before `consume` is called, so a wrong key is
/// reported before `consume` has done anything. `check_stage`, if given, is
/// announced when the final hash is compared.
pub(crate) fn read_video<S: FrameSource, T>(
    source: &mut S,
    resolution: Resolution,
    ctx: &Ctx,
    check_stage: Option<Stage>,
    unlock: impl FnOnce(&Header, &[u8; HEADER_LEN], &[u8]) -> Result<Option<Key>, AtvError>,
    consume: impl FnOnce(&mut dyn Read) -> Result<T, AtvError>,
) -> Result<Finished<T>, AtvError> {
    let (mut frames, header, raw) = FrameReader::open(source, resolution, ctx)?;
    if header.indexed() {
        let slot_block = read_slot_block(&mut frames, &header, ctx)?;
        let key = unlock(&header, &raw, &slot_block)?;
        return read_body_v5(
            &mut frames,
            &header,
            &raw,
            &slot_block,
            key,
            ctx,
            check_stage,
            consume,
        );
    }
    // Recipient stanzas come right after the header frames, before the sealed body.
    let mut stanzas = vec![0u8; usize::from(header.recipients) * STANZA_LEN];
    frames.read_exact(&mut stanzas).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            ctx.resolve(AtvError::Truncated)
        } else {
            ctx.resolve(error.into())
        }
    })?;
    let key = unlock(&header, &raw, &stanzas)?;
    let mut body: Box<dyn Read + '_> = match (&key, header.encrypted) {
        (Some(key), true) => Box::new(OpenReader::open(&mut frames, key, &header, &raw, ctx)?),
        (None, false) => Box::new(&mut frames),
        // `unlock` and the header disagree; never read ciphertext as data.
        _ => {
            return Err(AtvError::KeyRequired {
                password: header.password_used,
                key_file: header.key_file_used,
            });
        }
    };

    // The body is the packed data followed by the SHA-256 of the tar stream.
    let signature_len = if header.signed { SIGNATURE_LEN } else { 0 };
    let mut trailer = TrailerReader::new(&mut body, HASH_LEN + signature_len);
    let (value, actual) = {
        let packed: Box<dyn Read + '_> = if header.compressed {
            let mut zstd = zstd::stream::read::Decoder::new(&mut trailer)?;
            // Videos may use windows above zstd's default 128 MiB (spec 4.1).
            zstd.window_log_max(crate::encode::ZSTD_WINDOW_LOG_READ)?;
            Box::new(Unpacking { zstd, ctx })
        } else {
            Box::new(&mut trailer)
        };
        let mut hashing = HashingReader::new(packed);
        let value = consume(&mut hashing)?;
        // Whatever follows the end of the archive is still part of the hash.
        io::copy(&mut hashing, &mut io::sink())?;
        (value, hashing.finish())
    };

    if let Some(stage) = check_stage {
        ctx.set_stage(stage);
    }
    let stored = trailer.trailer().ok_or(AtvError::IntegrityFailed)?;
    let (stored_hash, signature) = stored.split_at(HASH_LEN);
    if stored_hash != actual {
        return Err(AtvError::IntegrityFailed);
    }
    let signer = if header.signed {
        Some(identity::verify(signature, &raw, &actual)?)
    } else {
        None
    };
    Ok(Finished {
        value,
        sha256: actual,
        signer,
    })
}

/// Read `buffer.len()` bytes of the stream; the stream ending first means the
/// video was cut short.
fn read_lead(reader: &mut impl Read, buffer: &mut [u8], ctx: &Ctx) -> Result<(), AtvError> {
    reader.read_exact(buffer).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            ctx.resolve(AtvError::Truncated)
        } else {
            ctx.resolve(error.into())
        }
    })
}

/// Format 5: read the slot block that follows the header frames. Each slot
/// header gives its body's length, so it is read in steps; [`slots::parse`]
/// checks it all afterwards.
pub(crate) fn read_slot_block(
    reader: &mut impl Read,
    header: &Header,
    ctx: &Ctx,
) -> Result<Vec<u8>, AtvError> {
    if header.slots == 0 {
        return Ok(Vec::new());
    }
    let mut block = vec![0u8; slots::BLOCK_HEADER_LEN];
    read_lead(reader, &mut block, ctx)?;
    for _ in 0..header.slots {
        let start = block.len();
        block.resize(start + slots::SLOT_HEADER_LEN, 0);
        read_lead(reader, &mut block[start..], ctx)?;
        let len = usize::from(u16::from_le_bytes([block[start + 2], block[start + 3]]));
        let start = block.len();
        block.resize(start + len, 0);
        read_lead(reader, &mut block[start..], ctx)?;
    }
    Ok(block)
}

/// Format 5: open the slot that fits what was given and return the stream
/// key, after checking the file key against the header's commitment
/// (`Corrupt` when it doesn't match: the video was built to show different
/// people different content). `None` for a video that is not encrypted.
///
/// A time capsule's time lock is opened first (spec 5.4d), so before its
/// date the answer is `TimeLocked`, whatever else was given.
pub(crate) fn unlock_v5(
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    protection: Option<&Protection>,
    identity: Option<&Identity>,
    beacon: Option<&[u8]>,
) -> Result<Option<Key>, AtvError> {
    let parsed = slots::parse(header, slot_block)?;
    if !header.encrypted {
        return Ok(None);
    }
    let time_key = match slots::time_lock(header, &parsed) {
        Some(slot) => {
            let source = match beacon {
                Some(signature) => timelock::Beacon::Given(signature),
                None => timelock::Beacon::Fetch,
            };
            Some(timelock::open(&slot.body, &header.salt, source)?)
        }
        None => None,
    };
    let file_key = match (header.unlock_rule, time_key) {
        (RULE_TIME_ONLY, Some(time_key)) => time_key,
        (RULE_TIME_ONLY, None) => return Err(AtvError::NotAtvVideo),
        (rule, time_key) => {
            let group_key = if header.recipients > 0 {
                let identity = identity.ok_or(AtvError::IdentityRequired)?;
                identity::open_with(identity, &slots::person_stanzas(&parsed), raw)?
            } else {
                let slot = parsed.first().ok_or(AtvError::NotAtvVideo)?;
                crypto::open_password_slot(protection, &slot.body, header, raw)?
            };
            match (rule, time_key) {
                (RULE_ALL_GROUPS, Some(time_key)) => {
                    timelock::combine(&group_key, &time_key, &header.salt)?
                }
                (RULE_ALL_GROUPS, None) => return Err(AtvError::NotAtvVideo),
                _ => group_key,
            }
        }
    };
    crypto::check_commitment(&file_key, header)?;
    crypto::v5_stream_key(&file_key, header).map(Some)
}

/// The most a format 5 body may hold after Z: the packed file list (at most
/// its unpacked limit, plus room for zstd's framing), a signature, the trailer.
pub(crate) const MAX_TAIL: u64 = index::MAX_INDEX_LEN as u64 + 1024 * 1024 + SIGNATURE_LEN as u64;

/// The body's sealing for a format 5 video: its stream key, bound to the
/// header and the slot block.
pub(crate) fn sealing_v5(
    key: &Key,
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
) -> Result<Sealing, AtvError> {
    Ok(Sealing::with_associated(
        key,
        header,
        crypto::associated_data(header, raw, Some(slot_block)),
    )?)
}

/// What the end of a format 5 body vouches for, once checked.
pub(crate) struct CheckedTail {
    pub index: Index,
    pub pieces: Vec<Piece>,
    pub signer: Option<Signer>,
}

/// Check the end of a format 5 body: `tail` is everything after Z, whose
/// length was `z_len`, and `table` is Z's seek table. The trailer must fit,
/// the file list must match its hash and pass the strict checks, the seek
/// table must match the list, and a signed video's signature must cover the
/// header, the slots and the list. Nothing here trusts the list before its
/// hash and signature are checked.
pub(crate) fn check_tail(
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    z_len: u64,
    table: &[u8],
    tail: &[u8],
) -> Result<CheckedTail, AtvError> {
    let signature_len = if header.signed { SIGNATURE_LEN } else { 0 };
    let trailer_at = tail
        .len()
        .checked_sub(index::TRAILER_LEN)
        .ok_or(AtvError::Corrupt)?;
    let trailer = Trailer::from_bytes(
        &tail[trailer_at..],
        z_len + tail.len() as u64,
        signature_len,
    )?;
    if trailer.z_len != z_len {
        return Err(AtvError::Corrupt);
    }
    let (packed, rest) = tail.split_at(trailer.index_len as usize);
    let signature = &rest[..signature_len];
    let record = index::unpack(packed)?;
    let index_sha256 = index::record_hash(&record);
    if index_sha256 != trailer.index_sha256 {
        return Err(AtvError::Corrupt);
    }
    // A signature is checked before the list is believed.
    let signer = if header.signed {
        let slots_sha256: [u8; 32] = Sha256::digest(slot_block).into();
        Some(identity::verify_over(
            signature,
            raw,
            Signed::Indexed {
                slots: &slots_sha256,
                index: &index_sha256,
            },
        )?)
    } else {
        None
    };
    let index = Index::from_bytes(&record)?;
    if seekable::table_hash(table) != index.table_sha256 {
        return Err(AtvError::Corrupt);
    }
    let pieces = seekable::parse_seek_table(table, index.piece_size, index.tar_len)?;
    Ok(CheckedTail {
        index,
        pieces,
        signer,
    })
}

/// Format 5, front to back: the sealed body is Z (the tar as pieces, then
/// the seek table), then the file list, the signature and the trailer.
#[allow(clippy::too_many_arguments)]
fn read_body_v5<S: FrameSource, T>(
    frames: &mut FrameReader<'_, '_, S>,
    header: &Header,
    raw: &[u8; HEADER_LEN],
    slot_block: &[u8],
    key: Option<Key>,
    ctx: &Ctx,
    check_stage: Option<Stage>,
    consume: impl FnOnce(&mut dyn Read) -> Result<T, AtvError>,
) -> Result<Finished<T>, AtvError> {
    let mut body: Box<dyn Read + '_> = match (&key, header.encrypted) {
        (Some(key), true) => Box::new(OpenReader::with_sealing(
            frames,
            sealing_v5(key, header, raw, slot_block)?,
            ctx,
        )?),
        (None, false) => Box::new(frames),
        _ => {
            return Err(AtvError::KeyRequired {
                password: header.password_used,
                key_file: header.key_file_used,
            });
        }
    };
    let fail = |error: AtvError| ctx.fail(error);
    let pieces = PieceReader::new(&mut body, &fail)?;
    let mut hashing = HashingReader::new(pieces);
    let value = consume(&mut hashing)?;
    io::copy(&mut hashing, &mut io::sink())?;
    let (actual, pieces) = hashing.finish_with();
    let (seen, table, z_len, body) = pieces.finish()?;
    let mut tail = Vec::new();
    body.take(MAX_TAIL + 1).read_to_end(&mut tail)?;
    if tail.len() as u64 > MAX_TAIL {
        return Err(AtvError::Corrupt);
    }
    if let Some(stage) = check_stage {
        ctx.set_stage(stage);
    }
    let checked = check_tail(header, raw, slot_block, z_len, &table, &tail)?;
    if checked.pieces != seen {
        return Err(AtvError::Corrupt);
    }
    if actual != checked.index.tar_sha256 {
        return Err(AtvError::IntegrityFailed);
    }
    Ok(Finished {
        value,
        sha256: actual,
        signer: checked.signer,
    })
}

/// Read a whole video from `source` and restore its files into `output_dir`.
pub(crate) fn restore<S: FrameSource>(
    source: &mut S,
    resolution: Resolution,
    output_dir: &Path,
    protection: Option<&Protection>,
    identity: Option<&Identity>,
    beacon: Option<&[u8]>,
    ctx: &Ctx,
) -> Result<DecodeReport, AtvError> {
    let indexed = std::cell::Cell::new(false);
    let done = read_video(
        source,
        resolution,
        ctx,
        Some(Stage::CheckingIntegrity),
        |header, raw, stanzas| {
            if header.indexed() {
                indexed.set(true);
                unlock_v5(header, raw, stanzas, protection, identity, beacon)
            } else if header.recipients > 0 {
                let identity = identity.ok_or(AtvError::IdentityRequired)?;
                let file_key = identity::open_with(identity, stanzas, raw)?;
                crypto::key_from_file_key(&file_key, header).map(Some)
            } else if header.encrypted {
                crypto::unlock(protection, header).map(Some)
            } else {
                Ok(None)
            }
        },
        |tar| {
            let staging = Staging::create(output_dir)?;
            // Format 5 stores a duplicate once; it comes back as a copy.
            let extracted = archive::extract_with(tar, staging.path(), indexed.get(), ctx)?;
            Ok((staging, extracted))
        },
    )?;
    let (staging, extracted) = done.value;
    let sha256 = done.sha256;

    let moved = staging.commit(output_dir)?;
    let files = extracted
        .files
        .into_iter()
        .map(|file| RestoredFile {
            path: renamed(&file.path, &moved),
            size: file.size,
        })
        .collect();
    ctx.emit_now();
    Ok(DecodeReport {
        output_dir: output_dir.to_path_buf(),
        items: moved
            .iter()
            .map(|(_, final_name)| output_dir.join(final_name))
            .collect(),
        files,
        total_bytes: extracted.total_bytes,
        sha256,
        repaired_bytes: ctx.repaired_bytes(),
        skipped_entries: extracted.skipped,
        signer: done.signer,
    })
}

/// Restore a live video: its inner video (AV1 and Opus in fragmented MP4)
/// is written as `<video name>.mp4` in the output folder. Every segment must
/// come back and check out, or nothing is kept (`Damaged`).
fn restore_live<S: FrameSource>(
    source: &mut S,
    resolution: Resolution,
    header: &Header,
    raw: &[u8; HEADER_LEN],
    opts: &DecodeOptions,
    ctx: &Ctx,
) -> Result<DecodeReport, AtvError> {
    use sha2::Digest as _;
    let Mode::Robust { cell, parity } = header.mode else {
        return Err(AtvError::NotAtvVideo);
    };
    ctx.set_stage(Stage::ReadingFrames);
    let grid = crate::live_stream::LiveGrid::new(resolution, cell, parity);
    fs::create_dir_all(&opts.output_dir)?;
    let stem = opts
        .video
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "live video".to_string());
    let mut name = format!("{stem}.mp4");
    let mut n = 2;
    while opts.output_dir.join(&name).exists() {
        name = format!("{stem} ({n}).mp4");
        n += 1;
    }
    let part = opts.output_dir.join(format!(".{name}.part"));
    let result = (|| {
        let file = File::create(&part)?;
        let mut out = HashingWriter {
            inner: io::BufWriter::new(file),
            hasher: Sha256::new(),
        };
        let read = crate::live_stream::read_live(
            source,
            &grid,
            header,
            raw,
            opts.protection.as_ref(),
            opts.identity.as_ref(),
            &mut out,
            ctx,
        )?;
        out.inner.flush()?;
        if let Some(&first) = read.lost.first() {
            return Err(AtvError::Damaged {
                frame: u64::from(first) * u64::from(read.info.groups_per_segment()) * 15,
            });
        }
        Ok((read, out.hasher.finalize()))
    })();
    let (read, digest) = match result {
        Ok(done) => done,
        Err(error) => {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
    };
    let path = opts.output_dir.join(&name);
    fs::rename(&part, &path)?;
    ctx.emit_now();
    Ok(DecodeReport {
        output_dir: opts.output_dir.clone(),
        items: vec![path],
        files: vec![RestoredFile {
            path: PathBuf::from(&name),
            size: read.bytes,
        }],
        total_bytes: read.bytes,
        sha256: digest.into(),
        repaired_bytes: read.repaired,
        skipped_entries: 0,
        signer: Some(read.signer),
    })
}

/// Passes bytes on and hashes them.
struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        sha2::Digest::update(&mut self.hasher, &buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Apply the top-level renames made while moving items into the output folder.
pub(crate) fn renamed(path: &Path, moved: &[(OsString, OsString)]) -> PathBuf {
    let mut parts = path.components();
    let Some(first) = parts.next() else {
        return path.to_path_buf();
    };
    let first = first.as_os_str();
    let final_name = moved
        .iter()
        .find(|(original, _)| original.as_os_str() == first)
        .map_or(first, |(_, final_name)| final_name.as_os_str());
    let rest = parts.as_path();
    if rest.as_os_str().is_empty() {
        // Joining an empty path would add a trailing separator.
        PathBuf::from(final_name)
    } else {
        Path::new(final_name).join(rest)
    }
}

/// Read what a video says about itself, without decoding its data.
///
/// The header frames are read, and the first data frame for a thumbnail
/// picture. For an encrypted video this tells which of password and key file
/// are needed; it never reveals file names or sizes.
pub fn probe(video: &Path, tools: &FfmpegTools) -> Result<VideoInfo, AtvError> {
    let stream = ffmpeg::probe_stream(tools, video)?;
    let sizing = sizing(tools, video, &stream)?;
    let resolution = sizing.resolution;
    let mut decoder = Decoder::spawn(
        tools,
        video,
        Some(HEADER_FRAMES as u32 + 1),
        sizing.scale_to,
    )?;
    let mut gray = Vec::new();
    let (header, _raw) = frames::read_header(&mut decoder, resolution, &mut gray, &mut Vec::new())?;
    // The frames left of the first three end with the first data frame. The
    // thumbnail is a nicety, so a failure to read it is not an error.
    let mut preview = None;
    while decoder.read_frame(&mut gray).unwrap_or(false) {
        preview = Some(grid::preview_from_gray(
            &gray,
            Layout::for_mode(resolution, &header.mode),
        ));
    }
    drop(decoder);
    let time_lock = if header.time_locked() {
        probe_time_lock(tools, video, resolution, sizing.scale_to)
    } else {
        None
    };
    Ok(VideoInfo {
        time_lock,
        preview,
        resized_from: sizing.scale_to.map(|_| (stream.width, stream.height)),
        resolution,
        mode: header.mode,
        format_version: header.version,
        compressed: header.compressed,
        encrypted: header.encrypted,
        needs_password: header.password_used,
        needs_key_file: header.key_file_used,
        needs_identity: header.recipients > 0,
        recipients: header.recipients,
        signed: header.signed,
        live: header.live,
        codec: stream.codec,
        seconds: stream.seconds,
        frames: stream.frames,
        file_bytes: stream.file_bytes,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;

    use super::*;
    use crate::crypto::{CHUNK_LEN, TAG_LEN, generate_key_file};
    use crate::encode::{People, lock_video, verify, write_video};
    use crate::format::block::{self, BLOCK_HEADER_LEN};
    use crate::format::{Layout, grid};
    use crate::frames::tests::{MemorySink, MemorySource};
    use crate::testutil::noise;
    use crate::types::{Cell, Mode};

    const RES: Resolution = Resolution::P1080;
    /// Payload bytes in one frame at this resolution.
    const PAYLOAD: usize = 259_184;

    fn with_ctx<T>(body: impl FnOnce(&Ctx) -> T) -> T {
        let mut ignore = |_event: Event| {};
        let cancel = CancelToken::new();
        let ctx = Ctx::new(&mut ignore, &cancel, Stage::Preparing);
        body(&ctx)
    }

    /// A video held in memory, with what is needed to verify it.
    struct Encoded {
        frames: Vec<Vec<u8>>,
        raw: [u8; HEADER_LEN],
        key: Option<Key>,
        sha256: [u8; 32],
    }

    /// A format 4 video of `inputs`, for tests elsewhere.
    pub(crate) fn encode_frames_v4(inputs: &[PathBuf]) -> Vec<Vec<u8>> {
        encode_to_memory(inputs, true, None).frames
    }

    fn encode_to_memory(
        inputs: &[PathBuf],
        compress: bool,
        protection: Option<&Protection>,
    ) -> Encoded {
        encode_mode_to_memory(inputs, Mode::Lossless, compress, protection)
    }

    fn encode_mode_to_memory(
        inputs: &[PathBuf],
        mode: Mode,
        compress: bool,
        protection: Option<&Protection>,
    ) -> Encoded {
        encode_version_to_memory(inputs, mode, compress, protection, None)
    }

    /// As above, but `version` overrides the format version, to make the
    /// version-1 Robust videos that earlier releases wrote.
    fn encode_version_to_memory(
        inputs: &[PathBuf],
        mode: Mode,
        compress: bool,
        protection: Option<&Protection>,
        version: Option<u8>,
    ) -> Encoded {
        with_ctx(|ctx| {
            let plan = archive::plan(inputs, ctx).unwrap();
            let mut header = Header::plain(mode);
            if let Some(version) = version {
                header.version = version;
            }
            header.compressed = compress;
            let key = protection.map(|protection| crypto::lock(protection, &mut header).unwrap());
            let raw = header.to_bytes();
            let mut sink = MemorySink::default();
            let (sha256, _) = write_video(
                &plan,
                &header,
                &raw,
                key.as_ref(),
                &People::default(),
                RES,
                crate::encode::ZSTD_LEVEL,
                ctx,
                &mut sink,
            )
            .unwrap();
            Encoded {
                frames: sink.frames,
                raw,
                key,
                sha256,
            }
        })
    }

    fn decode_from_memory(
        frames: Vec<Vec<u8>>,
        out: &Path,
        protection: Option<&Protection>,
    ) -> Result<DecodeReport, AtvError> {
        with_ctx(|ctx| {
            let mut source = MemorySource::new(frames);
            restore(&mut source, RES, out, protection, None, None, ctx)
                .map_err(|error| ctx.resolve(error))
        })
    }

    fn verify_in_memory(encoded: &Encoded, frames: Vec<Vec<u8>>) -> Result<(), AtvError> {
        with_ctx(|ctx| {
            let mut source = MemorySource::new(frames);
            verify(
                &mut source,
                RES,
                &encoded.raw,
                encoded.key.as_ref(),
                &encoded.sha256,
                ctx,
            )
        })
    }

    fn sample_inputs(dir: &Path) -> Vec<PathBuf> {
        let folder = dir.join("album");
        fs::create_dir_all(folder.join("raw")).unwrap();
        fs::write(folder.join("one.bin"), noise(300_000, 1)).unwrap();
        fs::write(folder.join("raw/two.bin"), noise(10, 2)).unwrap();
        let single = dir.join("notes.txt");
        fs::write(&single, b"remember the milk").unwrap();
        vec![folder, single]
    }

    fn assert_sample_restored(out: &Path) {
        assert_eq!(
            fs::read(out.join("album/one.bin")).unwrap(),
            noise(300_000, 1)
        );
        assert_eq!(
            fs::read(out.join("album/raw/two.bin")).unwrap(),
            noise(10, 2)
        );
        assert_eq!(
            fs::read(out.join("notes.txt")).unwrap(),
            b"remember the milk"
        );
    }

    /// Change one payload byte of a frame and redo the frame's own CRC, so
    /// only the layers above the frame can notice.
    fn tamper(frame: &mut [u8], payload_offset: usize) {
        let info = block::open(frame).unwrap();
        assert!(payload_offset < info.payload_len);
        frame[BLOCK_HEADER_LEN + payload_offset] ^= 0x01;
        block::seal(frame, info.index, info.payload_len, info.last);
    }

    /// A password-only protection. A short word becomes a long phrase, so it
    /// passes the strength rule (spec 6.4); "right" and "wrong" stay different,
    /// and an empty one stays empty.
    fn password(text: &str) -> Protection {
        let phrase = if text.is_empty() {
            String::new()
        } else {
            format!("ATV test passphrase: {text}")
        };
        Protection {
            password: Some(phrase.into()),
            key_file: None,
        }
    }

    fn key_file_in(dir: &Path, name: &str) -> Protection {
        let path = dir.join(name);
        generate_key_file(&path).unwrap();
        Protection {
            password: None,
            key_file: Some(path),
        }
    }

    #[test]
    fn the_whole_pipeline_round_trips_in_memory() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let encoded = encode_to_memory(&inputs, false, None);
        assert!(
            encoded.frames.len() >= 4,
            "two header frames, two or more data frames"
        );

        let out = tempfile::tempdir().unwrap();
        let report = decode_from_memory(encoded.frames, out.path(), None).unwrap();
        assert_eq!(report.sha256, encoded.sha256);
        assert_eq!(report.total_bytes, 300_000 + 10 + 17);
        assert_eq!(report.files.len(), 3);
        assert_eq!(
            report.items,
            [out.path().join("album"), out.path().join("notes.txt")]
        );
        assert_sample_restored(out.path());
        let names: Vec<_> = fs::read_dir(out.path())
            .unwrap()
            .map(|item| item.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "the staging folder is gone: {names:?}");
    }

    #[test]
    fn every_combination_of_compression_and_protection_round_trips() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let keys = tempfile::tempdir().unwrap();
        let key_only = key_file_in(keys.path(), "a.atvkey");
        let both = Protection {
            password: Some("both of them".into()),
            key_file: key_only.key_file.clone(),
        };
        let protections = [
            None,
            Some(password("only a password")),
            Some(key_only),
            Some(both),
        ];
        for compress in [false, true] {
            for protection in &protections {
                let encoded = encode_to_memory(&inputs, compress, protection.as_ref());
                // Read the header back the way a decoder would.
                let gray = crate::testutil::mono_to_gray(&encoded.frames[0]);
                let (header, _) =
                    crate::format::header::read_frame(&gray, RES, &mut Vec::new()).unwrap();
                assert_eq!(header.compressed, compress);
                assert_eq!(header.encrypted, protection.is_some());

                let out = tempfile::tempdir().unwrap();
                let report =
                    decode_from_memory(encoded.frames.clone(), out.path(), protection.as_ref())
                        .unwrap_or_else(|error| {
                            panic!("compress {compress}, {protection:?}: {error}")
                        });
                assert_eq!(report.sha256, encoded.sha256);
                assert_sample_restored(out.path());
                verify_in_memory(&encoded, encoded.frames.clone()).unwrap();
            }
        }
    }

    #[test]
    fn compression_makes_compressible_data_smaller() {
        let source = tempfile::tempdir().unwrap();
        let file = source.path().join("log.txt");
        fs::write(&file, "the same line again and again\n".repeat(100_000)).unwrap();
        let plain = encode_to_memory(std::slice::from_ref(&file), false, None);
        let packed = encode_to_memory(std::slice::from_ref(&file), true, None);
        assert_eq!(
            plain.frames.len(),
            2 + 12,
            "3 MB of text without compression"
        );
        assert_eq!(packed.frames.len(), 2 + 1, "and with it");
        assert_eq!(
            plain.sha256, packed.sha256,
            "the hash is of the data before compression"
        );

        let out = tempfile::tempdir().unwrap();
        decode_from_memory(packed.frames, out.path(), None).unwrap();
        assert_eq!(
            fs::read_to_string(out.path().join("log.txt")).unwrap(),
            "the same line again and again\n".repeat(100_000)
        );
    }

    #[test]
    fn a_copy_far_away_is_stored_once() {
        // a/copy.bin, a/other.bin, b/copy.bin: the two copies are 8 MiB apart,
        // beyond zstd's usual 2 MiB window at level 3 (spec 4.1).
        const MIB: usize = 1 << 20;
        let source = tempfile::tempdir().unwrap();
        let (a, b) = (source.path().join("a"), source.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let copy = noise(4 * MIB, 1);
        fs::write(a.join("copy.bin"), &copy).unwrap();
        fs::write(a.join("other.bin"), noise(4 * MIB, 2)).unwrap();
        fs::write(b.join("copy.bin"), &copy).unwrap();

        let packed = encode_to_memory(&[a, b], true, None);
        let data_frames = packed.frames.len() - 2;
        let two_files = (8 * MIB).div_ceil(PAYLOAD);
        assert!(
            data_frames <= two_files + 1,
            "12 MiB with 4 MiB repeated should take about 8 MiB: {data_frames} frames, {two_files} for 8 MiB"
        );

        let out = tempfile::tempdir().unwrap();
        decode_from_memory(packed.frames, out.path(), None).unwrap();
        assert_eq!(
            fs::read(out.path().join("b").join("copy.bin")).unwrap(),
            copy
        );
    }

    #[test]
    fn measuring_the_compressed_size_predicts_the_frames_exactly() {
        let source = tempfile::tempdir().unwrap();
        let (a, b) = (source.path().join("a"), source.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let copy = noise(700_000, 3);
        fs::write(a.join("copy.bin"), &copy).unwrap();
        fs::write(a.join("log.txt"), "a line of text\n".repeat(200_000)).unwrap();
        fs::write(b.join("copy.bin"), &copy).unwrap();
        let inputs = [a, b];

        let packed = crate::encode::measure_packed(&inputs, &CancelToken::new()).unwrap();
        let predicted = crate::encode::estimate_packed(packed, RES, &Mode::Lossless);
        let unmeasured = crate::encode::estimate(3_400_000, RES, &Mode::Lossless);
        let made = encode_to_memory(&inputs, true, None);
        assert_eq!(predicted.frames, made.frames.len() as u64);
        assert!(
            predicted.frames < unmeasured.frames,
            "{predicted:?} {unmeasured:?}"
        );

        let cancel = CancelToken::new();
        cancel.cancel();
        let stopped = crate::encode::measure_packed(&inputs, &cancel);
        assert!(matches!(stopped, Err(AtvError::Cancelled)), "{stopped:?}");
    }

    #[test]
    fn the_wrong_password_is_refused_before_anything_is_written() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let encoded = encode_to_memory(&inputs, true, Some(&password("right")));
        let parent = tempfile::tempdir().unwrap();
        let out = parent.path().join("out");
        let result = decode_from_memory(encoded.frames, &out, Some(&password("wrong")));
        assert!(matches!(result, Err(AtvError::WrongKey)), "{result:?}");
        assert!(!out.exists(), "the output folder was not even created");
    }

    #[test]
    fn the_wrong_key_file_is_refused() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let keys = tempfile::tempdir().unwrap();
        let right = key_file_in(keys.path(), "right.atvkey");
        let wrong = key_file_in(keys.path(), "wrong.atvkey");
        let encoded = encode_to_memory(&inputs, false, Some(&right));
        let out = tempfile::tempdir().unwrap();
        let result = decode_from_memory(encoded.frames.clone(), out.path(), Some(&wrong));
        assert!(matches!(result, Err(AtvError::WrongKey)), "{result:?}");

        // With both in use, having only one right is not enough.
        let both = Protection {
            password: Some("pw".into()),
            key_file: right.key_file.clone(),
        };
        let encoded = encode_to_memory(&inputs, false, Some(&both));
        let half_right = Protection {
            password: Some("pw".into()),
            key_file: wrong.key_file.clone(),
        };
        let result = decode_from_memory(encoded.frames.clone(), out.path(), Some(&half_right));
        assert!(matches!(result, Err(AtvError::WrongKey)), "{result:?}");
        let other_half = Protection {
            password: Some("not pw".into()),
            key_file: right.key_file.clone(),
        };
        let result = decode_from_memory(encoded.frames, out.path(), Some(&other_half));
        assert!(matches!(result, Err(AtvError::WrongKey)), "{result:?}");
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
    }

    #[test]
    fn missing_secrets_are_asked_for() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let keys = tempfile::tempdir().unwrap();
        let both = Protection {
            password: Some("pw".into()),
            key_file: key_file_in(keys.path(), "k.atvkey").key_file,
        };
        let encoded = encode_to_memory(&inputs, false, Some(&both));
        let out = tempfile::tempdir().unwrap();
        for given in [None, Some(password("pw"))] {
            let result = decode_from_memory(encoded.frames.clone(), out.path(), given.as_ref());
            assert!(
                matches!(
                    result,
                    Err(AtvError::KeyRequired {
                        password: true,
                        key_file: true
                    })
                ),
                "{result:?}"
            );
        }
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_encrypted_video_reveals_no_names_or_content() {
        let source = tempfile::tempdir().unwrap();
        let file = source.path().join("very-secret-name.txt");
        fs::write(&file, "TOP-SECRET-CONTENT ".repeat(2000)).unwrap();
        let contains = |frames: &[Vec<u8>], needle: &[u8]| {
            frames
                .iter()
                .any(|frame| frame.windows(needle.len()).any(|window| window == needle))
        };

        // Without encryption both are plainly there, so the search itself works.
        let plain = encode_to_memory(std::slice::from_ref(&file), false, None);
        assert!(contains(&plain.frames, b"very-secret-name.txt"));
        assert!(contains(&plain.frames, b"TOP-SECRET-CONTENT"));

        let secret = encode_to_memory(std::slice::from_ref(&file), false, Some(&password("pw")));
        assert!(!contains(&secret.frames, b"very-secret-name"));
        assert!(!contains(&secret.frames, b"TOP-SECRET"));

        // The header says only how to read the video: everything in its
        // reserved area is zero, and no field holds a size or a name.
        assert_eq!(&secret.raw[9..12], &[0; 3]);
        assert_eq!(&secret.raw[59..124], &[0; 65]);
    }

    #[test]
    fn tampering_with_encrypted_data_is_caught() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let protection = password("pw");
        let encoded = encode_to_memory(&inputs, false, Some(&protection));
        let out = tempfile::tempdir().unwrap();

        // In the first encrypted chunk: indistinguishable from a wrong key.
        let mut frames = encoded.frames.clone();
        tamper(&mut frames[2], 100);
        let result = decode_from_memory(frames, out.path(), Some(&protection));
        assert!(matches!(result, Err(AtvError::WrongKey)), "{result:?}");

        // In a later chunk: damage.
        let mut frames = encoded.frames.clone();
        tamper(&mut frames[2], 2 * (CHUNK_LEN + TAG_LEN) + 100);
        let result = decode_from_memory(frames, out.path(), Some(&protection));
        assert!(
            matches!(result, Err(AtvError::Damaged { .. })),
            "{result:?}"
        );
        assert_eq!(
            fs::read_dir(out.path()).unwrap().count(),
            0,
            "nothing is left behind"
        );
    }

    #[test]
    fn swapped_encrypted_chunks_are_caught() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let protection = password("pw");
        let encoded = encode_to_memory(&inputs, false, Some(&protection));
        let mut frames = encoded.frames.clone();
        // Swap the second and third sealed chunks inside the first data frame.
        let info = block::open(&frames[2]).unwrap();
        let sealed_chunk = CHUNK_LEN + TAG_LEN;
        let start = BLOCK_HEADER_LEN + sealed_chunk;
        let (second, third) = frames[2][start..start + 2 * sealed_chunk].split_at_mut(sealed_chunk);
        second.swap_with_slice(third);
        block::seal(&mut frames[2], info.index, info.payload_len, info.last);

        let out = tempfile::tempdir().unwrap();
        let result = decode_from_memory(frames, out.path(), Some(&protection));
        assert!(
            matches!(result, Err(AtvError::Damaged { .. })),
            "{result:?}"
        );
    }

    #[test]
    fn a_cut_off_encrypted_video_is_caught() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let protection = password("pw");
        let encoded = encode_to_memory(&inputs, false, Some(&protection));
        let out = tempfile::tempdir().unwrap();

        let mut frames = encoded.frames.clone();
        frames.pop();
        let result = decode_from_memory(frames, out.path(), Some(&protection));
        assert!(matches!(result, Err(AtvError::Truncated)), "{result:?}");

        // Cut off by marking an earlier frame as the last one: every frame
        // still checks out, but the encrypted stream has no final chunk.
        let mut frames = encoded.frames.clone();
        frames.pop();
        let info = block::open(&frames[2]).unwrap();
        block::seal(&mut frames[2], info.index, info.payload_len, true);
        let result = decode_from_memory(frames, out.path(), Some(&protection));
        assert!(matches!(result, Err(AtvError::Truncated)), "{result:?}");
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
    }

    #[test]
    fn restoring_twice_never_overwrites() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let encoded = encode_to_memory(&inputs, false, None);
        let out = tempfile::tempdir().unwrap();
        decode_from_memory(encoded.frames.clone(), out.path(), None).unwrap();
        fs::write(out.path().join("notes.txt"), b"edited since").unwrap();

        let second = decode_from_memory(encoded.frames, out.path(), None).unwrap();
        assert_eq!(
            second.items,
            [
                out.path().join("album (2)"),
                out.path().join("notes (2).txt")
            ]
        );
        assert!(
            second
                .files
                .iter()
                .any(|file| file.path == Path::new("album (2)/raw/two.bin")),
            "file paths follow the rename: {:?}",
            second.files
        );
        assert_eq!(
            fs::read(out.path().join("notes.txt")).unwrap(),
            b"edited since"
        );
        assert_eq!(
            fs::read(out.path().join("notes (2).txt")).unwrap(),
            b"remember the milk"
        );
    }

    #[test]
    fn data_that_does_not_match_its_hash_is_refused_and_cleaned_up() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        for compress in [false, true] {
            let mut encoded = encode_to_memory(&inputs, compress, None);
            tamper(&mut encoded.frames[2], 2000);
            let parent = tempfile::tempdir().unwrap();
            let out = parent.path().join("out");
            let result = decode_from_memory(encoded.frames, &out, None);
            // Uncompressed, only the final hash can notice. Compressed, zstd
            // usually notices first. Either way nothing may be kept.
            assert!(result.is_err(), "compress {compress}: {result:?}");
            if !compress {
                assert!(
                    matches!(result, Err(AtvError::IntegrityFailed)),
                    "{result:?}"
                );
            }
            assert!(!out.exists(), "nothing is left behind, not even the folder");
        }
    }

    #[test]
    fn a_damaged_frame_leaves_nothing_behind() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let mut encoded = encode_to_memory(&inputs, false, None);
        encoded.frames[3][9000] ^= 0x80;
        let out = tempfile::tempdir().unwrap();
        let result = decode_from_memory(encoded.frames, out.path(), None);
        assert!(
            matches!(result, Err(AtvError::Damaged { frame: 1 })),
            "{result:?}"
        );
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
    }

    #[test]
    fn verify_passes_on_a_good_video() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        for protection in [None, Some(password("pw"))] {
            let encoded = encode_to_memory(&inputs, true, protection.as_ref());
            verify_in_memory(&encoded, encoded.frames.clone()).unwrap();
        }
    }

    #[test]
    fn verify_fails_on_a_tampered_video() {
        let source = tempfile::tempdir().unwrap();
        let big = source.path().join("big.bin");
        fs::write(&big, noise(3 * PAYLOAD, 5)).unwrap();
        let inputs = [big];
        let failed = |encoded: &Encoded, frames: Vec<Vec<u8>>| {
            let result = verify_in_memory(encoded, frames);
            assert!(matches!(result, Err(AtvError::VerifyFailed)), "{result:?}");
        };

        for protection in [None, Some(password("pw"))] {
            let encoded = encode_to_memory(&inputs, false, protection.as_ref());
            assert!(encoded.frames.len() >= 5);

            // A payload byte changed, with the frame CRC redone to match.
            let mut frames = encoded.frames.clone();
            tamper(&mut frames[3], 5000);
            failed(&encoded, frames);

            // A frame damaged, a frame missing, the end cut off.
            let mut frames = encoded.frames.clone();
            frames[3][70_000] ^= 0xFF;
            failed(&encoded, frames);
            let mut frames = encoded.frames.clone();
            frames.remove(3);
            failed(&encoded, frames);
            let mut frames = encoded.frames.clone();
            frames.pop();
            failed(&encoded, frames);

            // No header at all.
            let mut frames = encoded.frames.clone();
            frames[0].fill(0);
            frames[1].fill(0);
            failed(&encoded, frames);
        }

        // A perfectly good video, but not the one that was just written.
        let first = encode_to_memory(&inputs, false, None);
        let other_file = source.path().join("other.bin");
        fs::write(&other_file, noise(1000, 6)).unwrap();
        let second = encode_to_memory(&[other_file], false, None);
        failed(&first, second.frames.clone());
        // And one whose header differs (compressed where it should not be).
        let compressed = encode_to_memory(&inputs, true, None);
        failed(&first, compressed.frames);
    }

    #[test]
    fn cancelling_a_verify_is_reported_as_cancelled() {
        let source = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(source.path());
        let encoded = encode_to_memory(&inputs, false, None);
        let mut ignore = |_event: Event| {};
        let cancel = CancelToken::new();
        cancel.cancel();
        let ctx = Ctx::new(&mut ignore, &cancel, Stage::Verifying);
        let mut source = MemorySource::new(encoded.frames.clone());
        let result = verify(&mut source, RES, &encoded.raw, None, &encoded.sha256, &ctx);
        assert!(matches!(result, Err(AtvError::Cancelled)), "{result:?}");
    }

    const ROBUST_MODES: [Mode; 4] = [
        Mode::Robust {
            cell: Cell::C4,
            parity: 32,
        },
        Mode::Robust {
            cell: Cell::C8,
            parity: 32,
        },
        Mode::Robust {
            cell: Cell::C4,
            parity: 64,
        },
        Mode::Robust {
            cell: Cell::C8,
            parity: 64,
        },
    ];

    /// A small input, so Robust videos stay a handful of frames long.
    fn small_inputs(dir: &Path) -> Vec<PathBuf> {
        let file = dir.join("small.bin");
        fs::write(&file, noise(40_000, 77)).unwrap();
        vec![file]
    }

    /// Paint a solid rectangle over a `monob` frame, as a logo or a blotch would.
    fn blot(frame: &mut [u8], left: usize, top: usize, width: usize, height: usize, white: bool) {
        let stride = 1920 / 8;
        for y in top..top + height {
            for x in left..left + width {
                let mask = 0x80u8 >> (x % 8);
                if white {
                    frame[y * stride + x / 8] |= mask;
                } else {
                    frame[y * stride + x / 8] &= !mask;
                }
            }
        }
    }

    #[test]
    fn robust_videos_round_trip_in_memory() {
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        for mode in ROBUST_MODES {
            for (compress, protection) in [(false, None), (true, Some(password("pw")))] {
                let encoded = encode_mode_to_memory(&inputs, mode, compress, protection.as_ref());
                let out = tempfile::tempdir().unwrap();
                let report =
                    decode_from_memory(encoded.frames.clone(), out.path(), protection.as_ref())
                        .unwrap_or_else(|error| panic!("{mode:?}: {error}"));
                assert_eq!(report.repaired_bytes, 0, "a clean video needs no repair");
                assert_eq!(
                    fs::read(out.path().join("small.bin")).unwrap(),
                    noise(40_000, 77)
                );
                verify_in_memory(&encoded, encoded.frames.clone()).unwrap();
            }
        }
    }

    #[test]
    fn robust_frames_show_blocks_of_the_right_size() {
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        for mode in [ROBUST_MODES[0], ROBUST_MODES[1]] {
            let cell = mode.cell_pixels() as usize;
            let encoded = encode_mode_to_memory(&inputs, mode, false, None);
            let frame = &encoded.frames[2];
            assert_eq!(frame.len(), 1920 * 1080 / 8, "a full-size picture");
            // Every cell is one solid colour: all its pixels equal its first pixel.
            let layout = Layout::for_mode(RES, &mode);
            let mut bits = vec![0u8; layout.capacity()];
            grid::read(&crate::testutil::mono_to_gray(frame), layout, &mut bits);
            let mut redrawn = vec![0u8; frame.len()];
            grid::draw(&bits, layout, &mut redrawn);
            assert_eq!(&redrawn, frame, "{cell} x {cell} cells");
        }
    }

    #[test]
    fn damage_within_the_limit_is_repaired_and_counted() {
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        for mode in ROBUST_MODES {
            let encoded = encode_mode_to_memory(&inputs, mode, false, None);
            let mut frames = encoded.frames.clone();
            // A black blotch and a white one on every data frame, each 64 by
            // 96 pixels. (Kept narrow on purpose: see the note on tall narrow
            // damage in `robust.rs`.)
            for frame in frames.iter_mut().skip(2) {
                blot(frame, 400, 300, 64, 96, false);
                blot(frame, 1200, 700, 64, 96, true);
            }
            let out = tempfile::tempdir().unwrap();
            let report = decode_from_memory(frames.clone(), out.path(), None)
                .unwrap_or_else(|error| panic!("{mode:?}: {error}"));
            assert!(report.repaired_bytes > 0, "{mode:?}: repairs are counted");
            assert_eq!(
                fs::read(out.path().join("small.bin")).unwrap(),
                noise(40_000, 77)
            );

            // Verify sees the same repairs and still passes.
            verify_in_memory(&encoded, frames).unwrap();
        }
    }

    #[test]
    fn damage_beyond_the_limit_is_reported_never_wrong_output() {
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        for mode in ROBUST_MODES {
            let encoded = encode_mode_to_memory(&inputs, mode, false, None);
            let mut frames = encoded.frames.clone();
            // Wipe the top 40% of seven data frames of the first group: far
            // past what parity can rebuild, even woven across the group.
            for frame in &mut frames[3..10] {
                blot(frame, 0, 0, 1920, 432, false);
            }
            let parent = tempfile::tempdir().unwrap();
            let out = parent.path().join("out");
            let result = decode_from_memory(frames.clone(), &out, None);
            assert!(
                matches!(result, Err(AtvError::Damaged { frame: 0 })),
                "{mode:?}: {result:?}"
            );
            assert!(!out.exists(), "{mode:?}: nothing is written");
            let verified = verify_in_memory(&encoded, frames);
            assert!(
                matches!(verified, Err(AtvError::VerifyFailed)),
                "{verified:?}"
            );
        }
    }

    #[test]
    fn version_1_robust_videos_still_restore() {
        // Videos made before format version 2 (13 Nov 2026) must keep working,
        // damage repair included.
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        let password = password("old");
        for mode in ROBUST_MODES {
            let encoded = encode_version_to_memory(&inputs, mode, true, Some(&password), Some(1));
            assert_eq!(encoded.raw[4], 1, "written as version 1");
            let mut frames = encoded.frames.clone();
            blot(&mut frames[2], 0, 0, 300, 60, false);
            let out = tempfile::tempdir().unwrap();
            decode_from_memory(frames, out.path(), Some(&password))
                .unwrap_or_else(|error| panic!("{mode:?}: {error}"));
            assert_eq!(
                fs::read(out.path().join("small.bin")).unwrap(),
                noise(40_000, 77)
            );
        }
    }

    #[test]
    fn frames_with_unreadable_tags_are_placed_by_their_neighbours() {
        // Found with the YouTube 720p imitation at 4K 4 x 4, where tags have
        // the least room: compression broke a few tags while the data was
        // repairable. Here the tags of four frames of one group are destroyed
        // and their data left alone. As missing frames that would be past
        // repair in both versions (68 erasures per codeword against 64
        // parity bytes; 27% of every LDPC codeword); placed by their
        // neighbours, nothing is lost.
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        let mode = Mode::Robust {
            cell: Cell::C8,
            parity: 64,
        };
        let layout = Layout::for_mode(RES, &mode);
        for version in [2u8, 3] {
            let encoded = encode_version_to_memory(&inputs, mode, false, None, Some(version));
            let positions: Vec<u32> = if version == 2 {
                crate::robust::GroupCodec::new(layout, 64)
                    .tag_positions()
                    .to_vec()
            } else {
                crate::robust::LdpcGroupCodec::new(layout, 64)
                    .tag_positions()
                    .to_vec()
            };
            let row_bytes = layout.width / layout.cell / 8;
            let mono_row = layout.width / 8;
            let mut frames = encoded.frames.clone();
            // Data frames 3, 4, 9 and 14 (after the two header frames).
            for data_frame in [3usize, 4, 9, 14] {
                let frame = &mut frames[2 + data_frame];
                for &position in &positions {
                    // Byte `position` is 8 cells in a row; with 8 x 8 cells each
                    // cell is one byte of the 1-bit picture, 8 rows tall.
                    let position = position as usize;
                    let (row, column) = (position / row_bytes, position % row_bytes);
                    for cell in 0..8 {
                        let x = (column * 8 + cell) * layout.cell / 8;
                        for y in 0..layout.cell {
                            frame[(row * layout.cell + y) * mono_row + x] ^= 0xFF;
                        }
                    }
                }
            }
            let out = tempfile::tempdir().unwrap();
            decode_from_memory(frames, out.path(), None)
                .unwrap_or_else(|error| panic!("version {version}: {error}"));
            assert_eq!(
                fs::read(out.path().join("small.bin")).unwrap(),
                noise(40_000, 77)
            );
        }
    }

    #[test]
    fn groups_rebuild_a_wiped_frame_and_a_lost_one() {
        // What one frame alone could never survive in format version 1: its
        // damage is shared with the other 14 frames of its group (spec 5.4,
        // 5.4b). Version 3 treats the wiped frame as lost on a second try.
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        for (mode, version) in ROBUST_MODES
            .into_iter()
            .flat_map(|mode| [(mode, 2u8), (mode, 3)])
        {
            let encoded = encode_version_to_memory(&inputs, mode, false, None, Some(version));
            let mut wiped = encoded.frames.clone();
            blot(&mut wiped[5], 0, 0, 1920, 432, false);
            let out = tempfile::tempdir().unwrap();
            let report = decode_from_memory(wiped, out.path(), None)
                .unwrap_or_else(|error| panic!("{mode:?} v{version} wiped: {error}"));
            assert!(report.repaired_bytes > 0);
            assert_eq!(
                fs::read(out.path().join("small.bin")).unwrap(),
                noise(40_000, 77)
            );

            if let Mode::Robust { parity: 64, .. } = mode {
                let mut lost = encoded.frames.clone();
                lost.remove(8);
                let out = tempfile::tempdir().unwrap();
                decode_from_memory(lost, out.path(), None)
                    .unwrap_or_else(|error| panic!("{mode:?} v{version} lost: {error}"));
                assert_eq!(
                    fs::read(out.path().join("small.bin")).unwrap(),
                    noise(40_000, 77)
                );
            }
        }
    }

    #[test]
    fn a_ruined_frame_followed_by_a_good_copy_is_forgiven() {
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        let mode = ROBUST_MODES[0];
        let encoded = encode_mode_to_memory(&inputs, mode, false, None);
        let mut frames = encoded.frames.clone();
        let mut ruined = frames[3].clone();
        blot(&mut ruined, 0, 0, 1920, 600, true);
        frames.insert(3, ruined);
        // And every frame shown twice, as a frame-rate-doubling site would do.
        let doubled: Vec<_> = frames.iter().flat_map(|f| [f.clone(), f.clone()]).collect();
        let out = tempfile::tempdir().unwrap();
        let report = decode_from_memory(doubled, out.path(), None).unwrap();
        assert_eq!(
            report.repaired_bytes, 0,
            "repairs in unused frames are not counted"
        );
        assert_eq!(
            fs::read(out.path().join("small.bin")).unwrap(),
            noise(40_000, 77)
        );
    }

    #[test]
    fn a_robust_header_survives_damage_to_every_copy() {
        let source = tempfile::tempdir().unwrap();
        let inputs = small_inputs(source.path());
        let encoded = encode_mode_to_memory(&inputs, ROBUST_MODES[1], false, None);
        let mut frames = encoded.frames.clone();
        // A vertical stripe through both header frames hits every copy of the
        // record somewhere; the vote across copies still recovers it.
        for frame in frames.iter_mut().take(2) {
            blot(frame, 960, 0, 8, 1080, true);
        }
        let out = tempfile::tempdir().unwrap();
        decode_from_memory(frames, out.path(), None).unwrap();
        assert_eq!(
            fs::read(out.path().join("small.bin")).unwrap(),
            noise(40_000, 77)
        );
    }

    #[test]
    fn only_the_16_by_9_shape_counts_as_resized() {
        for (width, height) in [
            (1280, 720),
            (854, 480),
            (2560, 1440),
            (1366, 768),
            (640, 360),
        ] {
            assert!(is_16_by_9(width, height), "{width} x {height}");
        }
        for (width, height) in [
            (1080, 1080),
            (1280, 1024),
            (1920, 1200),
            (720, 1280),
            (0, 0),
        ] {
            assert!(!is_16_by_9(width, height), "{width} x {height}");
        }
    }

    #[test]
    fn top_level_renames_are_applied_to_file_paths() {
        let moved = vec![
            (OsString::from("album"), OsString::from("album (2)")),
            (OsString::from("notes.txt"), OsString::from("notes.txt")),
        ];
        // Compared as text: `Path` equality ignores a trailing separator,
        // which is exactly the mistake this test must catch.
        let text = |path: PathBuf| path.into_os_string();
        let expected = |parts: &[&str]| parts.iter().collect::<PathBuf>().into_os_string();
        assert_eq!(
            text(renamed(
                &PathBuf::from(expected(&["album", "raw", "two.bin"])),
                &moved
            )),
            expected(&["album (2)", "raw", "two.bin"])
        );
        assert_eq!(
            text(renamed(Path::new("notes.txt"), &moved)),
            expected(&["notes.txt"])
        );
        assert_eq!(
            text(renamed(Path::new("album"), &moved)),
            expected(&["album (2)"])
        );
        assert_eq!(
            text(renamed(&PathBuf::from(expected(&["other", "x"])), &moved)),
            expected(&["other", "x"])
        );
    }

    // ---------------------------------------------------------------- people (spec 6.5)

    use crate::crypto::SealWriter;
    use crate::identity::{self as ids, Identity, PublicIdentity};
    use crate::identity_file::{generate_identity, read_identity};

    fn new_identity(dir: &Path, name: &str) -> (Identity, PublicIdentity) {
        let path = dir.join(format!("{name}.atvid"));
        let public = generate_identity(&path, name).unwrap();
        (read_identity(&path).unwrap(), public)
    }

    /// Encode in memory for people and/or with a signature.
    fn encode_for_people(
        inputs: &[PathBuf],
        mode: Mode,
        recipients: &[PublicIdentity],
        protection: Option<&Protection>,
        signer: Option<&Identity>,
    ) -> Encoded {
        with_ctx(|ctx| {
            let plan = archive::plan(inputs, ctx).unwrap();
            let mut header = Header::plain(mode);
            header.compressed = true;
            let (key, file_key) =
                lock_video(protection, recipients, signer.is_some(), &mut header).unwrap();
            let raw = header.to_bytes();
            let stanzas = match &file_key {
                Some(file_key) => ids::seal_for(recipients, file_key, &raw).unwrap(),
                None => Vec::new(),
            };
            let people = People {
                stanzas: &stanzas,
                signer,
            };
            let mut sink = MemorySink::default();
            let (sha256, _) = write_video(
                &plan,
                &header,
                &raw,
                key.as_ref(),
                &people,
                RES,
                crate::encode::ZSTD_LEVEL,
                ctx,
                &mut sink,
            )
            .unwrap();
            Encoded {
                frames: sink.frames,
                raw,
                key,
                sha256,
            }
        })
    }

    fn decode_as(
        frames: Vec<Vec<u8>>,
        out: &Path,
        protection: Option<&Protection>,
        identity: Option<&Identity>,
    ) -> Result<DecodeReport, AtvError> {
        with_ctx(|ctx| {
            let mut source = MemorySource::new(frames);
            restore(&mut source, RES, out, protection, identity, None, ctx)
                .map_err(|error| ctx.resolve(error))
        })
    }

    #[test]
    fn a_video_locked_for_two_people_opens_for_each_of_them_and_for_nobody_else() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(dir.path());
        let (alice, alice_public) = new_identity(dir.path(), "Alice");
        let (bob, bob_public) = new_identity(dir.path(), "Bob");
        let (carol, _) = new_identity(dir.path(), "Carol");

        for mode in [Mode::Lossless, ROBUST_MODES[0]] {
            let encoded = encode_for_people(
                &inputs,
                mode,
                &[alice_public.clone(), bob_public.clone()],
                None,
                None,
            );
            let (header, _) = {
                let mut source = MemorySource::new(encoded.frames.clone());
                with_ctx(|ctx| {
                    let (_, header, raw) = FrameReader::open(&mut source, RES, ctx).unwrap();
                    (header, raw)
                })
            };
            assert_eq!(header.version, 4);
            assert_eq!(header.recipients, 2);
            assert!(header.encrypted && !header.password_used && !header.key_file_used);

            for (who, identity) in [("alice", &alice), ("bob", &bob)] {
                let out = dir.path().join(format!("out-{who}-{}", mode.extension()));
                let report = decode_as(encoded.frames.clone(), &out, None, Some(identity)).unwrap();
                assert!(report.signer.is_none());
                assert_sample_restored(&out);
            }

            // Not locked for Carol, and no identity at all.
            let out = dir.path().join(format!("out-carol-{}", mode.extension()));
            assert!(matches!(
                decode_as(encoded.frames.clone(), &out, None, Some(&carol)),
                Err(AtvError::NotARecipient)
            ));
            assert!(matches!(
                decode_as(encoded.frames.clone(), &out, None, None),
                Err(AtvError::IdentityRequired)
            ));
            // A password does not help either.
            let password = Protection {
                password: Some("Copper-Lantern-8314".into()),
                key_file: None,
            };
            assert!(matches!(
                decode_as(encoded.frames.clone(), &out, Some(&password), None),
                Err(AtvError::IdentityRequired)
            ));
            assert!(!out.exists(), "nothing is restored for a refused identity");

            // The video reads back the way verify-after-encode reads it.
            verify_in_memory(&encoded, encoded.frames.clone()).unwrap();
        }
    }

    #[test]
    fn a_signed_video_names_its_signer_to_whoever_can_open_it() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(dir.path());
        let (alice, alice_public) = new_identity(dir.path(), "Alice");
        let (bob, bob_public) = new_identity(dir.path(), "Bob");

        // Locked for Bob, signed by Alice.
        let encoded = encode_for_people(
            &inputs,
            Mode::Lossless,
            std::slice::from_ref(&bob_public),
            None,
            Some(&alice),
        );
        let out = dir.path().join("out");
        let report = decode_as(encoded.frames.clone(), &out, None, Some(&bob)).unwrap();
        assert_sample_restored(&out);
        let signer = report.signer.expect("the video is signed");
        assert_eq!(signer.name, "Alice");
        assert_eq!(signer.fingerprint, alice_public.fingerprint());
        assert_eq!(signer.public, alice_public);
        verify_in_memory(&encoded, encoded.frames.clone()).unwrap();

        // A password-locked video can be signed too.
        let password = Protection {
            password: Some("Copper-Lantern-8314".into()),
            key_file: None,
        };
        let encoded =
            encode_for_people(&inputs, Mode::Lossless, &[], Some(&password), Some(&alice));
        let out = dir.path().join("out-password");
        let report = decode_as(encoded.frames.clone(), &out, Some(&password), None).unwrap();
        assert_eq!(report.signer.unwrap().name, "Alice");
    }

    #[test]
    fn signing_and_locking_rules_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let (alice, alice_public) = new_identity(dir.path(), "Alice");
        let password = Protection {
            password: Some("Copper-Lantern-8314".into()),
            key_file: None,
        };

        let mut header = Header::plain(Mode::Lossless);
        // A signature needs a lock around it.
        assert!(matches!(
            lock_video(None, &[], true, &mut header),
            Err(AtvError::InvalidInput { .. })
        ));
        // People or a password, not both.
        let mut header = Header::plain(Mode::Lossless);
        assert!(matches!(
            lock_video(
                Some(&password),
                std::slice::from_ref(&alice_public),
                false,
                &mut header
            ),
            Err(AtvError::InvalidInput { .. })
        ));
        // At most 64 recipients.
        let mut header = Header::plain(Mode::Lossless);
        let crowd = vec![alice_public.clone(); ids::MAX_RECIPIENTS + 1];
        assert!(matches!(
            lock_video(None, &crowd, false, &mut header),
            Err(AtvError::InvalidInput { .. })
        ));
        let _ = alice;
    }

    #[test]
    fn a_forged_or_misplaced_signature_stops_the_restore() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(dir.path());
        let (alice, _) = new_identity(dir.path(), "Alice");
        let (bob, bob_public) = new_identity(dir.path(), "Bob");

        // Build the video by hand so the signature can be spoiled before it is sealed.
        for spoil in [Spoil::FlipLastByte, Spoil::WrongHash] {
            let frames = with_ctx(|ctx| {
                let plan = archive::plan(&inputs, ctx).unwrap();
                let mut header = Header::plain(Mode::Lossless);
                header.compressed = false;
                let (key, file_key) =
                    lock_video(None, std::slice::from_ref(&bob_public), true, &mut header).unwrap();
                let key = key.unwrap();
                let raw = header.to_bytes();
                let stanzas =
                    ids::seal_for(std::slice::from_ref(&bob_public), &file_key.unwrap(), &raw)
                        .unwrap();
                let mut sink = MemorySink::default();
                {
                    let mut frames = crate::frames::FrameWriter::new(
                        &mut sink,
                        RES,
                        &header.mode,
                        header.version,
                        ctx,
                    );
                    frames.write_header(&raw, RES).unwrap();
                    frames.write_all(&stanzas).unwrap();
                    let sealer = SealWriter::new(&mut frames, &key, &header, &raw).unwrap();
                    let hashing =
                        archive::write_tar(&plan, crate::stream::HashingWriter::new(sealer), ctx)
                            .unwrap();
                    let (sha256, mut sealer) = hashing.finish();
                    sealer.write_all(&sha256).unwrap();
                    let signed_hash = match spoil {
                        Spoil::WrongHash => [7u8; 32],
                        Spoil::FlipLastByte => sha256,
                    };
                    let mut block = ids::sign(&alice, &raw, &signed_hash).unwrap();
                    if matches!(spoil, Spoil::FlipLastByte) {
                        *block.last_mut().unwrap() ^= 1;
                    }
                    sealer.write_all(&block).unwrap();
                    sealer.finish().unwrap();
                    frames.finish().unwrap();
                }
                sink.frames
            });
            let out = dir.path().join("out");
            let result = decode_as(frames, &out, None, Some(&bob));
            assert!(matches!(result, Err(AtvError::BadSignature)), "{result:?}");
            assert!(!out.exists(), "a bad signature leaves nothing behind");
        }
    }

    #[derive(Clone, Copy)]
    enum Spoil {
        FlipLastByte,
        WrongHash,
    }

    #[test]
    fn a_damaged_stanza_means_the_video_is_not_for_you() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(dir.path());
        let (bob, bob_public) = new_identity(dir.path(), "Bob");
        let encoded = encode_for_people(
            &inputs,
            Mode::Lossless,
            std::slice::from_ref(&bob_public),
            None,
            None,
        );
        // The stanza starts at the first data frame's first payload byte.
        let mut frames = encoded.frames.clone();
        let data_frame = HEADER_FRAMES as usize;
        tamper(&mut frames[data_frame], 100);
        let out = dir.path().join("out");
        let result = decode_as(frames, &out, None, Some(&bob));
        assert!(matches!(result, Err(AtvError::NotARecipient)), "{result:?}");
    }

    #[test]
    fn a_video_cut_off_inside_its_stanzas_is_reported_as_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample_inputs(dir.path());
        let (bob, bob_public) = new_identity(dir.path(), "Bob");
        let encoded = encode_for_people(
            &inputs,
            Mode::Lossless,
            std::slice::from_ref(&bob_public),
            None,
            None,
        );
        let frames = encoded.frames[..HEADER_FRAMES as usize].to_vec();
        let out = dir.path().join("out");
        let result = decode_as(frames, &out, None, Some(&bob));
        assert!(matches!(result, Err(AtvError::Truncated)), "{result:?}");
    }
}

#[cfg(test)]
pub(crate) mod v5_tests {
    use std::fs;

    use super::*;
    use crate::encode::{lock_video_v5, write_video_v5};
    use crate::frames::tests::{MemorySink, MemorySource};
    use crate::identity::PublicIdentity;
    use crate::identity_file::{generate_identity, read_identity};
    use crate::testutil::noise;
    use crate::types::{Cell, Mode};

    pub(crate) const RES: Resolution = Resolution::P1080;

    pub(crate) fn with_ctx<T>(body: impl FnOnce(&Ctx) -> T) -> T {
        let mut ignore = |_event: crate::types::Event| {};
        let cancel = CancelToken::new();
        let ctx = Ctx::new(&mut ignore, &cancel, Stage::Preparing);
        body(&ctx)
    }

    /// A format 5 video held in memory.
    pub(crate) struct EncodedV5 {
        pub frames: Vec<Vec<u8>>,
        pub sha256: [u8; 32],
    }

    pub(crate) struct Lock<'a> {
        pub protection: Option<&'a Protection>,
        pub recipients: &'a [PublicIdentity],
        pub signer: Option<&'a Identity>,
        pub time_lock: Option<crate::types::TimeLock>,
    }

    pub(crate) const OPEN: Lock<'static> = Lock {
        protection: None,
        recipients: &[],
        signer: None,
        time_lock: None,
    };

    pub(crate) fn encode_v5(
        inputs: &[PathBuf],
        mode: Mode,
        compress: bool,
        lock: &Lock,
    ) -> EncodedV5 {
        with_ctx(|ctx| {
            let mut plan = archive::plan(inputs, ctx).unwrap();
            archive::order_for_index(&mut plan);
            let hashes = archive::hash_files(&plan, ctx).unwrap();
            let mut header = Header::v5(mode);
            header.compressed = compress;
            let locked = lock_video_v5(
                lock.protection,
                lock.recipients,
                lock.time_lock.as_ref(),
                lock.signer.is_some(),
                &mut header,
            )
            .unwrap();
            let mut sink = MemorySink::default();
            let (sha256, _) = write_video_v5(
                &plan,
                Some(&hashes),
                &header,
                &locked,
                lock.signer,
                RES,
                compress.then_some(crate::encode::ZSTD_LEVEL),
                ctx,
                &mut sink,
            )
            .unwrap();
            EncodedV5 {
                frames: sink.frames,
                sha256,
            }
        })
    }

    pub(crate) fn restore_v5(
        frames: Vec<Vec<u8>>,
        out: &Path,
        protection: Option<&Protection>,
        identity: Option<&Identity>,
    ) -> Result<DecodeReport, AtvError> {
        restore_v5_with(frames, out, protection, identity, None)
    }

    pub(crate) fn restore_v5_with(
        frames: Vec<Vec<u8>>,
        out: &Path,
        protection: Option<&Protection>,
        identity: Option<&Identity>,
        beacon: Option<&[u8]>,
    ) -> Result<DecodeReport, AtvError> {
        with_ctx(|ctx| {
            let mut source = MemorySource::new(frames);
            restore(&mut source, RES, out, protection, identity, beacon, ctx)
                .map_err(|error| ctx.resolve(error))
        })
    }

    /// A folder with a repeated file, an empty file and a nested folder.
    pub(crate) fn sample(dir: &Path) -> Vec<PathBuf> {
        let folder = dir.join("album");
        fs::create_dir_all(folder.join("raw/deeper")).unwrap();
        fs::write(folder.join("one.bin"), noise(300_000, 1)).unwrap();
        fs::write(folder.join("raw/copy of one.bin"), noise(300_000, 1)).unwrap();
        fs::write(folder.join("raw/two.txt"), b"two").unwrap();
        fs::write(folder.join("raw/deeper/empty.txt"), b"").unwrap();
        fs::write(folder.join("raw/deeper/also empty.txt"), b"").unwrap();
        fs::write(folder.join("big.bin"), noise(9_000_000, 5)).unwrap();
        let single = dir.join("notes.txt");
        fs::write(&single, b"remember the milk").unwrap();
        vec![folder, single]
    }

    pub(crate) fn assert_sample(out: &Path) {
        assert_eq!(
            fs::read(out.join("album/one.bin")).unwrap(),
            noise(300_000, 1)
        );
        assert_eq!(
            fs::read(out.join("album/raw/copy of one.bin")).unwrap(),
            noise(300_000, 1)
        );
        assert_eq!(fs::read(out.join("album/raw/two.txt")).unwrap(), b"two");
        assert_eq!(
            fs::read(out.join("album/raw/deeper/empty.txt")).unwrap(),
            b""
        );
        assert_eq!(
            fs::read(out.join("album/big.bin")).unwrap(),
            noise(9_000_000, 5)
        );
        assert_eq!(
            fs::read(out.join("notes.txt")).unwrap(),
            b"remember the milk"
        );
    }

    pub(crate) fn person(dir: &Path, name: &str) -> (Identity, PublicIdentity) {
        let path = dir.join(format!("{name}.atvid"));
        let public = generate_identity(&path, name).unwrap();
        (read_identity(&path).unwrap(), public)
    }

    pub(crate) fn password() -> Protection {
        Protection {
            password: Some("ATV test passphrase: format five".into()),
            key_file: None,
        }
    }

    #[test]
    fn a_plain_v5_video_round_trips_with_duplicates_copied() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample(dir.path());
        for compress in [true, false] {
            let encoded = encode_v5(&inputs, Mode::Lossless, compress, &OPEN);
            let out = dir.path().join(format!("out-{compress}"));
            let report = restore_v5(encoded.frames, &out, None, None).unwrap();
            assert_sample(&out);
            assert_eq!(report.sha256, encoded.sha256);
            assert_eq!(report.files.len(), 7);
        }
    }

    #[test]
    fn a_password_v5_video_needs_its_password() {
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
        assert!(matches!(
            restore_v5(encoded.frames.clone(), &dir.path().join("a"), None, None),
            Err(AtvError::KeyRequired { password: true, .. })
        ));
        let wrong = Protection {
            password: Some("ATV test passphrase: something else".into()),
            key_file: None,
        };
        assert!(matches!(
            restore_v5(
                encoded.frames.clone(),
                &dir.path().join("b"),
                Some(&wrong),
                None
            ),
            Err(AtvError::WrongKey)
        ));
        let out = dir.path().join("c");
        restore_v5(encoded.frames, &out, Some(&protection), None).unwrap();
        assert_sample(&out);
    }

    #[test]
    fn a_signed_v5_video_for_people_round_trips_in_robust_mode() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = vec![dir.path().join("note.txt")];
        fs::write(&inputs[0], noise(50_000, 3)).unwrap();
        let (alice, _) = person(dir.path(), "Alice");
        let (bob, bob_public) = person(dir.path(), "Bob");
        let (carol, carol_public) = person(dir.path(), "Carol");
        let encoded = encode_v5(
            &inputs,
            Mode::Robust {
                cell: Cell::C4,
                parity: 32,
            },
            true,
            &Lock {
                protection: None,
                recipients: &[bob_public, carol_public],
                signer: Some(&alice),
                time_lock: None,
            },
        );
        for (who, identity) in [("bob", &bob), ("carol", &carol)] {
            let out = dir.path().join(who);
            let report = restore_v5(encoded.frames.clone(), &out, None, Some(identity)).unwrap();
            assert_eq!(report.signer.unwrap().name, "Alice");
            assert_eq!(fs::read(out.join("note.txt")).unwrap(), noise(50_000, 3));
        }
        assert!(matches!(
            restore_v5(encoded.frames, &dir.path().join("x"), None, Some(&alice)),
            Err(AtvError::NotARecipient)
        ));
    }

    #[test]
    fn the_signature_covers_the_slots_and_the_file_list() {
        // Someone who can open a video must not be able to pass it on to
        // others, re-locked, under the first signer's name: the new slots
        // change what was signed.
        let dir = tempfile::tempdir().unwrap();
        let (alice, _) = person(dir.path(), "Alice");
        let raw = Header::v5(Mode::Lossless).to_bytes();
        let slots_for_bob = [1u8; 32];
        let slots_for_carol = [2u8; 32];
        let index = [3u8; 32];
        let signed = Signed::Indexed {
            slots: &slots_for_bob,
            index: &index,
        };
        let block = identity::sign_over(&alice, &raw, signed, None).unwrap();
        assert_eq!(
            identity::verify_over(&block, &raw, signed).unwrap().name,
            "Alice"
        );
        for changed in [
            Signed::Indexed {
                slots: &slots_for_carol,
                index: &index,
            },
            Signed::Indexed {
                slots: &slots_for_bob,
                index: &[4u8; 32],
            },
            Signed::Files(&index),
        ] {
            assert!(matches!(
                identity::verify_over(&block, &raw, changed),
                Err(AtvError::BadSignature)
            ));
        }
    }

    #[test]
    fn a_file_key_that_does_not_match_the_commitment_is_refused() {
        let mut header = Header::v5(Mode::Lossless);
        let file_key = crypto::lock_v5(Some(&password()), 0, &mut header).unwrap();
        crypto::check_commitment(&file_key, &header).unwrap();
        let mut other = header.clone();
        other.commitment[0] ^= 1;
        assert!(matches!(
            crypto::check_commitment(&file_key, &other),
            Err(AtvError::Corrupt)
        ));
    }

    #[test]
    fn a_v5_video_cut_short_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample(dir.path());
        let protection = password();
        for protection in [None, Some(&protection)] {
            let encoded = encode_v5(&inputs, Mode::Lossless, true, &Lock { protection, ..OPEN });
            let mut frames = encoded.frames;
            frames.pop();
            let result = restore_v5(frames, &dir.path().join("cut"), protection, None);
            assert!(matches!(result, Err(AtvError::Truncated)), "{result:?}");
        }
    }

    // Time capsules (spec 5.4d). Round 1000 of the real quicknet beacon is
    // in the past and its signature is known, so a video locked to it opens
    // here without the network; a far-off round is still locked.

    fn round_1000() -> Vec<u8> {
        crate::timelock::parse_beacon(crate::timelock::tests::ROUND_1000_SIGNATURE).unwrap()
    }

    fn capsule(anyone_after: bool) -> Option<crate::types::TimeLock> {
        Some(crate::types::TimeLock {
            round: crate::timelock::tests::ROUND_1000,
            anyone_after,
        })
    }

    /// A round about thirty years from now: never fetched, always locked.
    fn far_off(anyone_after: bool) -> Option<crate::types::TimeLock> {
        let round = crate::timelock::round_for(crate::timelock::now() + 30 * 365 * 86_400);
        Some(crate::types::TimeLock {
            round,
            anyone_after,
        })
    }

    fn slot_block_of(frames: &[Vec<u8>]) -> (Header, [u8; HEADER_LEN], Vec<u8>) {
        with_ctx(|ctx| {
            let mut source = MemorySource::new(frames.to_vec());
            let (mut reader, header, raw) = FrameReader::open(&mut source, RES, ctx).unwrap();
            let block = read_slot_block(&mut reader, &header, ctx).unwrap();
            (header, raw, block)
        })
    }

    #[test]
    fn a_time_capsule_with_a_password_needs_both() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample(dir.path());
        let protection = password();
        let encoded = encode_v5(
            &inputs,
            Mode::Lossless,
            true,
            &Lock {
                protection: Some(&protection),
                time_lock: capsule(false),
                ..OPEN
            },
        );
        let (header, _, block) = slot_block_of(&encoded.frames);
        assert_eq!(header.unlock_rule, RULE_ALL_GROUPS);
        let info = time_lock_info(&header, &block).unwrap().unwrap();
        assert_eq!(info.round, 1000);
        assert!(!info.anyone_after);
        assert_eq!(info.opens_at, Some(1_692_803_367 + 999 * 3));

        let beacon = round_1000();
        // The beacon alone opens nothing.
        let result = restore_v5_with(
            encoded.frames.clone(),
            &dir.path().join("a"),
            None,
            None,
            Some(&beacon),
        );
        assert!(
            matches!(result, Err(AtvError::KeyRequired { .. })),
            "{result:?}"
        );
        let mut wrong = beacon.clone();
        wrong[10] ^= 1;
        let result = restore_v5_with(
            encoded.frames.clone(),
            &dir.path().join("b"),
            Some(&protection),
            None,
            Some(&wrong),
        );
        assert!(matches!(result, Err(AtvError::BadBeacon)), "{result:?}");
        assert!(!dir.path().join("b").exists());

        let out = dir.path().join("c");
        restore_v5_with(encoded.frames, &out, Some(&protection), None, Some(&beacon)).unwrap();
        assert_sample(&out);
    }

    #[test]
    fn a_time_capsule_for_people_is_signed_and_opens_for_each_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = vec![dir.path().join("note.txt")];
        fs::write(&inputs[0], noise(50_000, 3)).unwrap();
        let (alice, _) = person(dir.path(), "Alice");
        let (bob, bob_public) = person(dir.path(), "Bob");
        let (carol, carol_public) = person(dir.path(), "Carol");
        let (dave, _) = person(dir.path(), "Dave");
        let encoded = encode_v5(
            &inputs,
            Mode::Lossless,
            false,
            &Lock {
                protection: None,
                recipients: &[bob_public, carol_public],
                signer: Some(&alice),
                time_lock: capsule(false),
            },
        );
        let (header, _, _) = slot_block_of(&encoded.frames);
        assert_eq!(header.recipients, 2);
        assert_eq!(header.slots, 3);
        let beacon = round_1000();
        for (name, who) in [("bob", &bob), ("carol", &carol)] {
            let out = dir.path().join(name);
            let report =
                restore_v5_with(encoded.frames.clone(), &out, None, Some(who), Some(&beacon))
                    .unwrap();
            assert!(report.signer.is_some());
            assert_eq!(fs::read(out.join("note.txt")).unwrap(), noise(50_000, 3));
        }
        let result = restore_v5_with(
            encoded.frames,
            &dir.path().join("dave"),
            None,
            Some(&dave),
            Some(&beacon),
        );
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn a_time_capsule_for_anyone_opens_with_the_beacon_alone() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = sample(dir.path());
        let encoded = encode_v5(
            &inputs,
            Mode::Lossless,
            true,
            &Lock {
                time_lock: capsule(true),
                ..OPEN
            },
        );
        let (header, _, block) = slot_block_of(&encoded.frames);
        assert!(header.encrypted);
        assert_eq!(header.unlock_rule, RULE_TIME_ONLY);
        assert_eq!(header.recipients, 0);
        assert!(!header.password_used && !header.key_file_used);
        assert!(
            time_lock_info(&header, &block)
                .unwrap()
                .unwrap()
                .anyone_after
        );
        let out = dir.path().join("out");
        restore_v5_with(encoded.frames, &out, None, None, Some(&round_1000())).unwrap();
        assert_sample(&out);
    }

    #[test]
    fn before_its_date_a_time_capsule_is_locked_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = vec![dir.path().join("note.txt")];
        fs::write(&inputs[0], b"not yet").unwrap();
        let protection = password();
        for (protection, anyone) in [(None, true), (Some(&protection), false)] {
            let encoded = encode_v5(
                &inputs,
                Mode::Lossless,
                true,
                &Lock {
                    protection,
                    time_lock: far_off(anyone),
                    ..OPEN
                },
            );
            let out = dir.path().join("out");
            // No beacon given: the date is checked before anything is
            // fetched, so this needs no network.
            let result = restore_v5_with(encoded.frames.clone(), &out, protection, None, None);
            assert!(
                matches!(result, Err(AtvError::TimeLocked { opens_at }) if opens_at > crate::timelock::now()),
                "{result:?}"
            );
            assert!(!out.exists());
            // A beacon for another round doesn't open it either.
            let result =
                restore_v5_with(encoded.frames, &out, protection, None, Some(&round_1000()));
            assert!(matches!(result, Err(AtvError::BadBeacon)), "{result:?}");
            assert!(!out.exists());
        }
    }

    #[test]
    fn a_time_capsule_with_a_changed_round_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = vec![dir.path().join("note.txt")];
        fs::write(&inputs[0], b"hello").unwrap();
        let encoded = encode_v5(
            &inputs,
            Mode::Lossless,
            true,
            &Lock {
                time_lock: capsule(true),
                ..OPEN
            },
        );
        let (header, raw, mut block) = slot_block_of(&encoded.frames);
        // The round sits after the chain hash in the last slot's body.
        let round_at = block.len() - crate::timelock::SLOT_LEN + 32;
        block[round_at] ^= 1;
        let result = unlock_v5(&header, &raw, &block, None, None, Some(&round_1000()));
        assert!(matches!(result, Err(AtvError::BadBeacon)), "{result:?}");
    }

    #[test]
    fn a_time_capsule_needs_a_lock_to_combine_with_and_a_real_round() {
        let none: &[PublicIdentity] = &[];
        let mut header = Header::v5(Mode::Lossless);
        assert!(lock_video_v5(None, none, capsule(false).as_ref(), false, &mut header).is_err());
        let mut header = Header::v5(Mode::Lossless);
        assert!(
            lock_video_v5(
                Some(&password()),
                none,
                capsule(true).as_ref(),
                false,
                &mut header
            )
            .is_err()
        );
        let mut header = Header::v5(Mode::Lossless);
        let zero = Some(crate::types::TimeLock {
            round: 0,
            anyone_after: true,
        });
        assert!(lock_video_v5(None, none, zero.as_ref(), false, &mut header).is_err());
    }
}
