//! Making a live video with ffmpeg (spec 5.4e, desktop only).
//!
//! 1. ffmpeg re-encodes the input as AV1 (SVT-AV1) and Opus in fragmented
//!    MP4, with a key frame exactly every 2 seconds, so each fragment is one
//!    segment that plays on its own. SVT-AV1's capped quality mode (`-crf`
//!    with `-maxrate`) keeps fragments near the cap; one that is still over
//!    its room makes the whole inner video be encoded again with a lower cap.
//! 2. Each fragment is sealed with its own nonce into a temporary file, and
//!    only its Merkle leaf is kept in memory.
//! 3. The frames are drawn and piped to ffmpeg as for any Robust video.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::AtvError;
use crate::ffmpeg::{self, Encoder, FfmpegTools};
use crate::live::{LiveOptions, LiveReport, Tier};
use crate::live_format::{self as fmt, LiveInfo, SEGMENT_HEADER_LEN, SEGMENT_MS, TAG_LEN};
use crate::live_stream::{self, LiveContent, LiveGrid};
use crate::progress::Ctx;
use crate::robust::GROUP_FRAMES;
use crate::types::{CancelToken, Event, Mode, Resolution, Stage, VideoCodec};

/// Strong repair for every live video.
const PARITY: u8 = 64;
/// The first cap is this share of a segment's room; capped CRF overshoots.
const FIRST_CAP: f64 = 0.80;
const MAX_ENCODES: u32 = 5;
/// The quality SVT-AV1 aims for under the cap.
const CRF: &str = "32";

pub(crate) fn encode(
    opts: &LiveOptions,
    on_event: &mut dyn FnMut(Event),
    cancel: &CancelToken,
) -> Result<LiveReport, AtvError> {
    if !opts.tools.svt_av1 {
        return Err(AtvError::FfmpegNotFound {
            detail: format!(
                "the ffmpeg at {} has no SVT-AV1 or Opus encoder, which live videos need; install ffmpeg's full build (Settings, Tools)",
                opts.tools.ffmpeg.display()
            ),
        });
    }
    if opts.protection.is_some() == !opts.recipients.is_empty() {
        return Err(AtvError::invalid(
            "a live video must be locked: with a password or key file, or for people",
        ));
    }
    let work = work_folder(&opts.output)?;
    let result = encode_in(opts, &work, on_event, cancel);
    let _ = fs::remove_dir_all(&work);
    if result.is_err() {
        let _ = fs::remove_file(&opts.output);
    }
    result
}

fn work_folder(output: &Path) -> Result<PathBuf, AtvError> {
    let name = output
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "live".to_string());
    let folder = output.with_file_name(format!(".{name}.atv-live"));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder)?;
    Ok(folder)
}

fn encode_in(
    opts: &LiveOptions,
    work: &Path,
    on_event: &mut dyn FnMut(Event),
    cancel: &CancelToken,
) -> Result<LiveReport, AtvError> {
    let ctx = Ctx::new(on_event, cancel, Stage::Preparing);
    ctx.emit_now();
    let tier = opts.tier;
    let source = probe_source(&opts.tools, &opts.input)?;
    let grid = LiveGrid::new(Resolution::P1080, tier.cell(), PARITY);
    let data_groups = usize::from(tier.data_groups());
    let estimate = ((source.seconds * 1000.0) / f64::from(SEGMENT_MS))
        .ceil()
        .max(1.0) as u32;
    // Room for one sealed fragment, with the payload header and the longest
    // proof a little larger video could need.
    let room = (data_groups * grid.payload_len)
        .saturating_sub(SEGMENT_HEADER_LEN + TAG_LEN + 32 * fmt::max_proof_len(estimate * 2));
    let room_kbit = room as f64 * 8.0 / (f64::from(SEGMENT_MS) / 1000.0) / 1000.0;
    let (audio_kbit, _) = tier.audio();

    // 1. The inner video, encoded until every fragment fits.
    let inner = work.join("inner.mp4");
    let mut cap = (room_kbit * FIRST_CAP - f64::from(audio_kbit)).max(100.0);
    let mut encodes = 0;
    let fragments = loop {
        encodes += 1;
        inner_encode(opts, &source, &inner, cap, cancel)?;
        let split = split_fragments(&inner)?;
        let largest = split.fragments.iter().map(|f| f.1).max().unwrap_or(0);
        if largest as usize <= room {
            break split;
        }
        if encodes >= MAX_ENCODES {
            return Err(AtvError::invalid(format!(
                "the inner video could not be made to fit: a segment needs {largest} bytes and the room is {room}"
            )));
        }
        cap *= room as f64 / largest as f64 * 0.95;
    };
    let count = u32::try_from(fragments.fragments.len())
        .map_err(|_| AtvError::invalid("the video is too long"))?;
    if count == 0 {
        return Err(AtvError::invalid("the inner video has no segments"));
    }
    let largest = fragments.fragments.iter().map(|f| f.1).max().unwrap_or(0);
    let (width, height, level) = probe_inner(&opts.tools, &inner)?;

    // 2. Lock, then seal every segment into a temporary file.
    let lock = live_stream::lock_live(
        Mode::Robust {
            cell: tier.cell(),
            parity: PARITY,
        },
        opts.protection.as_ref(),
        &opts.recipients,
    )?;
    let sealed_path = work.join("sealed.bin");
    let mut sealed_file = File::create(&sealed_path)?;
    let mut inner_file = File::open(&inner)?;
    let mut offsets = Vec::with_capacity(count as usize);
    let mut leaves = Vec::with_capacity(count as usize);
    let mut at = 0u64;
    for (s, &(start, len)) in fragments.fragments.iter().enumerate() {
        ctx.check_cancel().map_err(|_| AtvError::Cancelled)?;
        let mut fragment = vec![0u8; len as usize];
        inner_file.seek(SeekFrom::Start(start))?;
        inner_file.read_exact(&mut fragment)?;
        let s = s as u32;
        let last = u8::from(s + 1 == count);
        let sealed = fmt::seal(
            &lock.key,
            &lock.header,
            &lock.raw,
            &lock.slot_block,
            s,
            last,
            &fragment,
        )?;
        leaves.push(fmt::leaf(s, &sealed));
        sealed_file.write_all(&sealed)?;
        offsets.push((at, sealed.len()));
        at += sealed.len() as u64;
    }
    drop(sealed_file);
    let mut setup = vec![0u8; fragments.setup_len as usize];
    inner_file.seek(SeekFrom::Start(0))?;
    inner_file.read_exact(&mut setup)?;
    drop(inner_file);

    // 3. Draw the frames.
    let mut content = LiveContent {
        info: LiveInfo {
            tier: tier.code(),
            fps: tier.fps() as u8,
            data_groups: tier.data_groups(),
            lead_in_groups: 0,
            segment_ms: SEGMENT_MS,
            segment_count: count,
            duration_ms: (source.seconds * 1000.0).round() as u64,
            width: width as u16,
            height: height as u16,
            video_codec: format!("av01.0.{level:02}M.08"),
            audio_codec: if source.audio {
                "opus".to_string()
            } else {
                String::new()
            },
        },
        setup,
        leaves,
    };
    ctx.set_stage(Stage::WritingFrames);
    ctx.set_frames_total(Some(
        u64::from(count) * (data_groups as u64 + 1) * GROUP_FRAMES as u64,
    ));
    let mut encoder = Encoder::spawn(
        &opts.tools,
        grid.layout,
        &Mode::Robust {
            cell: tier.cell(),
            parity: PARITY,
        },
        tier.fps(),
        VideoCodec::H264,
        &opts.output,
    )?;
    let mut sealed_reader = File::open(&sealed_path)?;
    let mut next = |s: u32| -> io::Result<Vec<u8>> {
        let (start, len) = offsets
            .get(s as usize)
            .copied()
            .ok_or_else(|| io::Error::other("no such segment"))?;
        let mut bytes = vec![0u8; len];
        sealed_reader.seek(SeekFrom::Start(start))?;
        sealed_reader.read_exact(&mut bytes)?;
        Ok(bytes)
    };
    let frames = live_stream::write_live(
        &mut encoder,
        &grid,
        &lock,
        &opts.sign_with,
        &mut content,
        &mut next,
        &ctx,
    )
    .map_err(|error| ctx.resolve(error))?;
    encoder.finish()?;
    Ok(LiveReport {
        output: opts.output.clone(),
        segments: count,
        frames,
        file_bytes: fs::metadata(&opts.output)?.len(),
        inner_width: width,
        inner_height: height,
        seconds: source.seconds,
        largest_segment: largest,
        segment_room: room as u64,
        encodes,
    })
}

struct Source {
    seconds: f64,
    audio: bool,
}

fn probe_source(tools: &FfmpegTools, input: &Path) -> Result<Source, AtvError> {
    let path = input.to_string_lossy();
    let json = ffmpeg::stdout_of(
        &tools.ffprobe,
        &[
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type",
            "-of",
            "json",
            &path,
        ],
    )
    .ok_or_else(|| {
        AtvError::invalid(format!(
            "{} is not a video ffmpeg can read",
            input.display()
        ))
    })?;
    let value: serde_json::Value = serde_json::from_str(&json)
        .map_err(|_| AtvError::invalid("ffprobe's answer could not be read"))?;
    let seconds = value["format"]["duration"]
        .as_str()
        .and_then(|text| text.parse::<f64>().ok())
        .filter(|seconds| *seconds > 0.0)
        .ok_or_else(|| AtvError::invalid(format!("{} has no length", input.display())))?;
    let streams = value["streams"].as_array().cloned().unwrap_or_default();
    let kind = |k: &str| streams.iter().any(|s| s["codec_type"].as_str() == Some(k));
    if !kind("video") {
        return Err(AtvError::invalid(format!(
            "{} has no video",
            input.display()
        )));
    }
    Ok(Source {
        seconds,
        audio: kind("audio"),
    })
}

fn inner_encode(
    opts: &LiveOptions,
    source: &Source,
    out: &Path,
    cap_kbit: f64,
    cancel: &CancelToken,
) -> Result<(), AtvError> {
    let tier: Tier = opts.tier;
    let fps = 30u32;
    let key_every = fps * SEGMENT_MS / 1000;
    let height = tier.inner_height();
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |items: &[&str]| args.extend(items.iter().map(OsString::from));
    push(&["-y", "-hide_banner", "-loglevel", "error", "-i"]);
    args.push(std::path::absolute(&opts.input)?.into_os_string());
    let mut push = |items: &[&str]| args.extend(items.iter().map(OsString::from));
    push(&["-map", "0:v:0"]);
    if source.audio {
        push(&["-map", "0:a:0"]);
    }
    let filter =
        format!("scale=-2:'trunc(min({height},ih)/2)*2':flags=lanczos,fps={fps},format=yuv420p");
    let cap = format!("{}k", cap_kbit.round() as u64);
    let keys = format!("{key_every}");
    let svt = format!("keyint={key_every}:scd=0");
    push(&[
        "-vf",
        &filter,
        "-c:v",
        "libsvtav1",
        "-preset",
        "8",
        "-crf",
        CRF,
    ]);
    push(&["-maxrate", &cap, "-g", &keys, "-svtav1-params", &svt]);
    if source.audio {
        let (kbit, channels) = tier.audio();
        let rate = format!("{kbit}k");
        let channels = channels.to_string();
        push(&["-c:a", "libopus", "-b:a", &rate, "-ac", &channels]);
    }
    push(&[
        "-f",
        "mp4",
        "-movflags",
        "+frag_keyframe+empty_moov+default_base_moof+skip_trailer",
    ]);
    args.push(std::path::absolute(out)?.into_os_string());
    ffmpeg::run_to_end(&opts.tools.ffmpeg, &args, cancel)
}

/// A fragmented MP4 cut into its setup (everything before the first `moof`)
/// and its fragments (`moof` then `mdat`), as (offset, length).
pub(crate) struct Fragments {
    pub setup_len: u64,
    pub fragments: Vec<(u64, u64)>,
}

pub(crate) fn split_fragments(path: &Path) -> Result<Fragments, AtvError> {
    let mut file = File::open(path)?;
    let total = file.metadata()?.len();
    let bad = || AtvError::invalid("ffmpeg made an MP4 that could not be cut into segments");
    let mut at = 0u64;
    let mut setup_len = None;
    let mut fragments = Vec::new();
    let mut fragment_start = None;
    while at < total {
        let mut head = [0u8; 8];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut head)?;
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        if size == 1 {
            let mut large = [0u8; 8];
            file.read_exact(&mut large)?;
            size = u64::from_be_bytes(large);
        } else if size == 0 {
            size = total - at;
        }
        if size < 8 || at + size > total {
            return Err(bad());
        }
        match &head[4..8] {
            b"moof" => {
                setup_len.get_or_insert(at);
                if fragment_start.is_some() {
                    return Err(bad());
                }
                fragment_start = Some(at);
            }
            b"mdat" => {
                let start = fragment_start.take().ok_or_else(bad)?;
                fragments.push((start, at + size - start));
            }
            _ if setup_len.is_some() => return Err(bad()),
            _ => {}
        }
        at += size;
    }
    Ok(Fragments {
        setup_len: setup_len.ok_or_else(bad)?,
        fragments,
    })
}

fn probe_inner(tools: &FfmpegTools, inner: &Path) -> Result<(u32, u32, u32), AtvError> {
    let path = inner.to_string_lossy();
    let json = ffmpeg::stdout_of(
        &tools.ffprobe,
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,level",
            "-of",
            "json",
            &path,
        ],
    )
    .ok_or_else(|| AtvError::invalid("the inner video could not be read back"))?;
    let value: serde_json::Value = serde_json::from_str(&json)
        .map_err(|_| AtvError::invalid("ffprobe's answer could not be read"))?;
    let stream = &value["streams"][0];
    let number = |key: &str| stream[key].as_u64().map(|n| n as u32);
    match (number("width"), number("height"), number("level")) {
        (Some(w), Some(h), Some(level)) => Ok((w, h, level)),
        _ => Err(AtvError::invalid(
            "the inner video's size could not be read",
        )),
    }
}
