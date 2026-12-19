//! Public option, report and event types.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::crypto::Protection;
use crate::ffmpeg::FfmpegTools;
use crate::format::index::EntryKind;
use crate::identity::{Identity, PublicIdentity, Signer};

/// Frames per second of every ATV video in format version 1.
pub const FPS: u32 = 30;

/// The two frame sizes ATV writes and reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Resolution {
    /// 1920 x 1080
    P1080,
    /// 3840 x 2160 (4K)
    P2160,
}

impl Resolution {
    pub fn width(self) -> u32 {
        match self {
            Resolution::P1080 => 1920,
            Resolution::P2160 => 3840,
        }
    }

    pub fn height(self) -> u32 {
        match self {
            Resolution::P1080 => 1080,
            Resolution::P2160 => 2160,
        }
    }

    /// The resolution with exactly this frame size, if it is one ATV supports.
    pub fn from_dimensions(width: u32, height: u32) -> Option<Self> {
        match (width, height) {
            (1920, 1080) => Some(Resolution::P1080),
            (3840, 2160) => Some(Resolution::P2160),
            _ => None,
        }
    }

    /// Short name for display: `1080p` or `4K`.
    pub fn label(self) -> &'static str {
        match self {
            Resolution::P1080 => "1080p",
            Resolution::P2160 => "4K",
        }
    }
}

/// Block size used by Robust mode: each bit is drawn as a square of this many pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cell {
    /// 4 x 4 pixels per bit.
    C4,
    /// 8 x 8 pixels per bit.
    C8,
}

impl Cell {
    /// Side of the square in pixels.
    pub fn pixels(self) -> u32 {
        match self {
            Cell::C4 => 4,
            Cell::C8 => 8,
        }
    }
}

/// How bits are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// One pixel per bit, stored with a lossless codec.
    Lossless,
    /// Blocks of pixels plus Reed-Solomon error correction, made to survive re-compression.
    /// `parity` is the number of parity bytes in each 255-byte codeword.
    Robust { cell: Cell, parity: u8 },
}

impl Mode {
    /// Default Reed-Solomon parity bytes per codeword: "strong repair".
    /// The owner chose 64 after WhatsApp's 480p copy of a 32-parity video
    /// failed by 2 bytes in one codeword while a 64-parity copy restored
    /// (spec 8.5). 32 is "standard repair": 14% more data per frame.
    pub const DEFAULT_PARITY: u8 = 64;
    /// Standard repair: more data per frame, less margin.
    pub const STANDARD_PARITY: u8 = 32;

    /// Side in pixels of the square that carries one bit.
    pub fn cell_pixels(&self) -> u32 {
        match self {
            Mode::Lossless => 1,
            Mode::Robust { cell, .. } => cell.pixels(),
        }
    }

    /// The file extension the output video must have for this mode.
    pub fn extension(&self) -> &'static str {
        match self {
            Mode::Lossless => "mkv",
            Mode::Robust { .. } => "mp4",
        }
    }
}

/// The video codec a Robust video is written with. Lossless videos are always FFV1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoCodec {
    /// H.264: fast, and every phone and site plays it.
    #[default]
    H264,
    /// AV1 with its screen-content tools (libaom, palette mode): about half
    /// the size of H.264 for ATV's two-colour blocks, but 10-20x slower to
    /// create (spec 7.1). Meant for YouTube uploads.
    Av1,
}

/// What to encode and how.
#[derive(Debug, Clone)]
pub struct EncodeOptions {
    /// Files and folders to put in the video. Folders are added with everything inside them.
    pub inputs: Vec<PathBuf>,
    /// The video file to write. Its extension must match the mode (`.mkv` for Lossless).
    pub output: PathBuf,
    pub resolution: Resolution,
    pub mode: Mode,
    /// Compress the data with zstd before it is drawn.
    pub compress: bool,
    /// Compress harder (zstd level 19 instead of 3) when `compress` is on:
    /// documents measured 17% smaller, but creating the video is slower.
    /// Restoring is just as fast, and the video format is the same.
    pub smallest: bool,
    /// Encrypt the data with these secrets. `None` leaves the video readable by anyone.
    pub protection: Option<Protection>,
    /// Lock the video for these people instead (spec 6.5): only they can open
    /// it, each with their own identity file. Cannot be combined with
    /// `protection`. At most [`crate::MAX_RECIPIENTS`].
    pub recipients: Vec<PublicIdentity>,
    /// Sign the video as this identity. The video must be locked (by
    /// `protection` or `recipients`): the signature is stored inside the
    /// encryption, so only people who can open the video see who signed it.
    pub sign_with: Option<Identity>,
    /// Decode the finished video and check it matches before reporting success.
    pub verify: bool,
    /// Keep the video file even if verification fails. Normally it is deleted.
    pub keep_unverified: bool,
    /// Frames per second, for Robust mode only: fewer frames per second means
    /// less data per second, which survives harsher re-compression. `None`
    /// means 30. Lossless videos are always 30.
    pub frame_rate: Option<u32>,
    /// Codec for Robust videos; ignored for Lossless.
    pub video_codec: VideoCodec,
    /// Make a time capsule (spec 5.4d): nobody can open the video before
    /// this time, not even the people or password it is locked for.
    /// Needs format 5.
    pub time_lock: Option<TimeLock>,
    /// Make a video that ATV versions from before format 5 can read: no
    /// file list, so it can only be restored whole. Off by default, so new
    /// videos use format 5.
    pub older_format: bool,
    /// Resolved ffmpeg and ffprobe, from [`crate::find_ffmpeg`].
    pub tools: FfmpegTools,
}

/// What to decode and where to put the result.
#[derive(Debug, Clone)]
pub struct DecodeOptions {
    /// The ATV video to read.
    pub video: PathBuf,
    /// Folder to restore into. It is created if missing. Existing files are never overwritten.
    pub output_dir: PathBuf,
    /// The password and/or key file, for an encrypted video.
    pub protection: Option<Protection>,
    /// Your identity, for a video that was locked for people.
    pub identity: Option<Identity>,
    /// A time capsule's drand beacon signature, given by hand (from
    /// another computer or a drand mirror) instead of fetched. Checked
    /// against the beacon's public key before it is used.
    pub beacon: Option<Vec<u8>>,
    /// Restore only the entries these patterns match (format 5): an exact
    /// path, a folder (everything under it), a bare file or folder name found
    /// anywhere, or a pattern with `*` and `?` matched against the name or the
    /// whole path. Empty restores everything.
    pub only: Vec<String>,
    /// Resolved ffmpeg and ffprobe, from [`crate::find_ffmpeg`].
    pub tools: FfmpegTools,
}

/// What to list: a format 5 video and what opens it.
#[derive(Debug, Clone)]
pub struct ListOptions {
    /// The ATV video to read.
    pub video: PathBuf,
    /// The password and/or key file, for an encrypted video.
    pub protection: Option<Protection>,
    /// Your identity, for a video that was locked for people.
    pub identity: Option<Identity>,
    /// A time capsule's beacon signature, as for [`DecodeOptions::beacon`].
    pub beacon: Option<Vec<u8>>,
    /// Resolved ffmpeg and ffprobe, from [`crate::find_ffmpeg`].
    pub tools: FfmpegTools,
}

/// One entry of a format 5 video's file list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedEntry {
    /// The path inside the video, with `/` between folders.
    pub path: String,
    pub kind: EntryKind,
    /// Bytes; 0 for a folder.
    pub size: u64,
    /// Last change, in seconds since 1970 (UTC).
    pub modified: i64,
    /// For a duplicate: the path of the file whose content it shares.
    pub duplicate_of: Option<String>,
    /// SHA-256 of the file's content.
    pub sha256: [u8; 32],
}

/// A format 5 video's file list. It was checked against its hash, and
/// against the signature when the video is signed.
#[derive(Debug, Clone)]
pub struct FileList {
    pub entries: Vec<ListedEntry>,
    /// Number of files (duplicates included, folders not).
    pub files: u64,
    /// Total size of the files.
    pub total_bytes: u64,
    /// Who signed the video, when it is signed. The signature was checked.
    pub signer: Option<Signer>,
}

/// The step a job is on.
///
/// The pipeline streams, so compression, encryption and frame writing happen
/// together; the stage names the step that sets the pace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    /// Encode: listing the inputs and adding up their sizes.
    Preparing,
    /// Encode: reading inputs and writing video frames.
    WritingFrames,
    /// Encode: decoding the finished video to check it.
    Verifying,
    /// Decode: reading video frames and restoring files.
    ReadingFrames,
    /// Decode: comparing the SHA-256 of the restored data.
    CheckingIntegrity,
}

/// A small grey picture of the frame being written or read, for a live preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub width: u32,
    pub height: u32,
    /// `width * height` bytes, one per pixel, row by row. 0 is black, 255 is white.
    pub pixels: Vec<u8>,
}

/// A progress report. Sent at most about 30 times per second.
#[derive(Debug, Clone)]
pub struct Event {
    pub stage: Stage,
    /// Encode: input bytes read so far. Decode: bytes written to restored files so far.
    pub bytes_done: u64,
    /// Encode: total input bytes. Decode: 0, because it is not known until the end.
    pub bytes_total: u64,
    /// Data frames written or read so far.
    pub frames_done: u64,
    /// Expected number of data frames. An estimate; may be missing. When
    /// compression is on it is an upper limit, since the saving is not known ahead.
    pub frames_total: Option<u64>,
    /// Bytes repaired by error correction so far (Robust mode only).
    pub repaired_bytes: u64,
    /// Present at most about 10 times per second.
    pub preview: Option<Preview>,
}

/// Result of a successful encode.
#[derive(Debug, Clone)]
pub struct EncodeReport {
    pub output: PathBuf,
    pub resolution: Resolution,
    pub mode: Mode,
    /// The ATV format version written: 3 for Robust, 1 for Lossless, 4 when
    /// the video is locked for people or signed.
    pub format_version: u8,
    pub compressed: bool,
    pub encrypted: bool,
    /// How many people the video is locked for (0 when it is locked with a
    /// password or key file, or not at all).
    pub recipients: u8,
    /// The video carries your signature.
    pub signed: bool,
    /// When the video opens, for a time capsule (Unix seconds).
    pub opens_at: Option<i64>,
    /// The finished video was decoded again and matched.
    pub verified: bool,
    /// Frames per second of the video.
    pub frame_rate: u32,
    /// Robust mode: bytes that error correction had to repair while verifying
    /// the fresh video. A sign of how much margin is left for re-compression.
    pub verify_repaired_bytes: u64,
    /// Total size of the input files.
    pub input_bytes: u64,
    /// Number of files stored.
    pub file_count: u64,
    /// Total video frames, including the two header frames.
    pub frames: u64,
    /// Length of the video in seconds.
    pub seconds: f64,
    /// Size of the video file.
    pub video_bytes: u64,
    /// SHA-256 of the archived data inside the video.
    pub sha256: [u8; 32],
    /// Symbolic links found inside input folders. They are not stored.
    pub skipped_links: u64,
}

/// One restored file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredFile {
    /// Path relative to the output folder.
    pub path: PathBuf,
    pub size: u64,
}

/// Result of a successful decode.
#[derive(Debug, Clone)]
pub struct DecodeReport {
    pub output_dir: PathBuf,
    /// The top-level files and folders created in `output_dir`, as full paths.
    pub items: Vec<PathBuf>,
    /// Every restored file.
    pub files: Vec<RestoredFile>,
    /// Total size of the restored files.
    pub total_bytes: u64,
    /// SHA-256 of the archived data; it matched the one stored in the video.
    pub sha256: [u8; 32],
    /// Bytes repaired by error correction (Robust mode only).
    pub repaired_bytes: u64,
    /// Archive entries that were not restored (links and special files).
    pub skipped_entries: u64,
    /// Who signed the video, when it is signed. The signature was checked.
    /// The name is the signer's own choice; trust the fingerprint.
    pub signer: Option<Signer>,
}

/// What a video says about itself in its header frame. Nothing here is secret.
#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub resolution: Resolution,
    pub mode: Mode,
    /// The ATV format version the video was made with: 1, 2 or 3 (spec 5.4,
    /// 5.4b). Robust videos are 3 since 14 Nov 2026.
    pub format_version: u8,
    pub compressed: bool,
    pub encrypted: bool,
    /// The video needs a password to decode.
    pub needs_password: bool,
    /// The video needs a key file to decode.
    pub needs_key_file: bool,
    /// The video is locked for specific people and needs an identity file.
    pub needs_identity: bool,
    /// How many people it is locked for (0 when it is not).
    pub recipients: u8,
    /// The video carries a signature (who signed it is only visible after opening it).
    pub signed: bool,
    /// A live video (spec 5.4e): restoring it gives back its inner video,
    /// and the ATV browser extension plays it from YouTube.
    pub live: bool,
    /// Name of the video codec, as ffprobe reports it.
    pub codec: String,
    /// Length in seconds, if ffprobe could tell.
    pub seconds: Option<f64>,
    /// Number of video frames, header frames included. An estimate for most MKV files.
    pub frames: Option<u64>,
    /// Size of the video file.
    pub file_bytes: u64,
    /// A small picture of the first data frame, for a thumbnail.
    pub preview: Option<Preview>,
    /// The file's own frame size when a site resized the video; it is read
    /// scaled back to `resolution`. `None` for a video at its ATV size.
    pub resized_from: Option<(u32, u32)>,
    /// The time capsule's lock, when the video is one.
    pub time_lock: Option<TimeLockInfo>,
}

/// A time capsule (spec 5.4d): the video cannot be opened before round
/// `round` of the drand quicknet beacon, by anyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeLock {
    /// The drand quicknet round; see [`TimeLock::at`].
    pub round: u64,
    /// `true`: anyone with the video can open it after the date, with no
    /// other lock (not protected against quantum computers). `false`: the
    /// people or password it is locked for are needed too.
    pub anyone_after: bool,
}

#[cfg(feature = "native")]
impl TimeLock {
    /// A time lock that opens at `time` (Unix seconds), checked to be in the
    /// future and at most [`crate::MAX_YEARS_AHEAD`] years away.
    pub fn at(time: i64, anyone_after: bool) -> Result<Self, crate::AtvError> {
        Ok(TimeLock {
            round: crate::timelock::check_opening_time(time, crate::timelock::now())?,
            anyone_after,
        })
    }

    /// When it opens, in Unix seconds.
    pub fn opens_at(&self) -> i64 {
        crate::timelock::opens_at(self.round)
    }
}

/// What a video's time lock says, read without opening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeLockInfo {
    /// When it opens, in Unix seconds. `None` for a beacon this ATV doesn't know.
    pub opens_at: Option<i64>,
    pub round: u64,
    pub anyone_after: bool,
}

/// A rough prediction for the summary strip, made before encoding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    /// Total video frames, header frames included.
    pub frames: u64,
    pub seconds: f64,
    pub video_bytes: u64,
}

/// Lets another thread stop a running job.
///
/// Cloning gives a handle to the same flag. A cancelled encode kills ffmpeg and
/// deletes the partial video; a cancelled decode removes the partly restored files.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the job to stop. Safe to call from any thread, any number of times.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}
