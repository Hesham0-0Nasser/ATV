//! ATV engine: turns any file or folder into a black-and-white pixel video
//! and back.
//!
//! This crate does all the real work and knows nothing about windows or
//! terminals, so any front end can drive it. The design is in
//! `docs/project-spec.md`.
//!
//! - [`find_ffmpeg`] locates the ffmpeg and ffprobe programs.
//! - [`encode`] writes a video, [`decode`] restores the files from one.
//! - [`probe`] reads a video's header; [`estimate`] predicts a video's size.
//! - [`generate_key_file`] makes a key file for encryption.
//! - [`generate_identity`] makes a post-quantum identity: lock videos for
//!   people ([`PublicIdentity`]) and sign them. [`create_identity`] and
//!   [`relock_identity`] keep it locked with a passphrase, or sealed by a
//!   phone's secure hardware ([`DeviceKeystore`]).
//! - [`Invite`] shares a public identity as a link or an animated QR code;
//!   [`ContactBook`] keeps contacts, groups and who is verified (social v1).
//! - [`measure_damage`] compares a copy of a video with its original (for testing sites).
//! - [`find_ytdlp`], [`youtube_details`] and [`download_youtube`] fetch a video from YouTube.
//! - [`latest_release`] and [`install_tool`] keep ffmpeg, yt-dlp and Deno up to date.
//! - [`live`] holds the pieces of live decode that also build for WebAssembly
//!   (without the default "native" feature).
//!
//! Jobs report progress through a callback taking [`Event`] and can be stopped
//! from another thread with a [`CancelToken`]. Nothing here reads a whole input
//! into memory.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
// A style lint new in Rust 1.100. The loops it points at are correct and
// measured; rewriting them would touch code unrelated to the lint.
#![allow(clippy::chunks_exact_to_as_chunks)]
// Without "native" (the WebAssembly build for live decode), the whole-video
// encoder and decoder are left out, so parts only they use go unused.
#![cfg_attr(not(feature = "native"), allow(dead_code, unused_imports))]
// On WebAssembly the standard library's process and file handles are empty
// stand-ins without Drop, so the drops that close pipes and files on real
// systems look pointless to clippy there.
#![cfg_attr(target_family = "wasm", allow(clippy::drop_non_drop))]

mod archive;
mod contacts;
mod crypto;
#[cfg(feature = "native")]
mod decode;
#[cfg(feature = "native")]
mod encode;
mod error;
mod ffmpeg;
mod format;
mod frames;
mod identity;
mod identity_file;
mod invite;
#[cfg(feature = "native")]
mod lab;
mod ldpc;
pub mod live;
#[cfg(feature = "native")]
mod live_encode;
mod live_format;
mod live_stream;
mod progress;
mod robust;
#[cfg(feature = "native")]
mod selective;
mod stream;
#[cfg(test)]
mod testutil;
#[cfg(feature = "native")]
mod timelock;
#[cfg(feature = "native")]
mod tools;
mod types;
mod youtube;

pub use contacts::{AddCheck, AddedVia, Contact, ContactBook, Group, SignerStatus, Verification};
pub use crypto::{
    MIN_PASSWORD_SCORE, PasswordStrength, Protection, SecretString, generate_key_file,
    password_strength,
};
#[cfg(feature = "native")]
pub use decode::{decode, probe};
#[cfg(feature = "native")]
pub use encode::{encode, estimate, estimate_packed, measure_packed};
pub use error::AtvError;
pub use ffmpeg::{FfmpegTools, find_ffmpeg};
pub use format::index::EntryKind;
pub use identity::{Identity, MAX_NAME_LEN, MAX_RECIPIENTS, PublicIdentity, Signer};
pub use identity_file::{
    DeviceKeystore, IdentityFileInfo, IdentityLock, LockWith, create_identity, generate_identity,
    inspect_identity, open_identity_on_device, read_identity, read_public_identity,
    relock_identity, unlock_identity, write_identity, write_public_identity,
};
pub use invite::{APP_LINK_BASE, ContactId, Invite, InviteScanner, QR_PART_DATA, ScanProgress};
#[cfg(feature = "native")]
pub use lab::{DamageReport, measure_damage};
#[cfg(feature = "native")]
pub use selective::list;
#[cfg(feature = "native")]
pub use timelock::{
    BEACON_SERVERS, MAX_YEARS_AHEAD, WARN_YEARS_AHEAD, beacon_address, check_opening_time,
    is_far_ahead, now as unix_now, opens_at as time_capsule_opens_at, parse_beacon,
};
#[cfg(feature = "native")]
pub use tools::{
    Release, Tool, install as install_tool, is_newer, latest_release, managed_program,
    program_file, program_version, wants_update,
};
pub use types::{
    CancelToken, Cell, DecodeOptions, DecodeReport, EncodeOptions, EncodeReport, Estimate, Event,
    FPS, FileList, ListOptions, ListedEntry, Mode, Preview, Resolution, RestoredFile, Stage,
    TimeLock, TimeLockInfo, VideoCodec, VideoInfo,
};
pub use youtube::{
    DownloadProgress, OnlineVideo, YouTubeLink, YtDlp, download as download_youtube,
    find_js_runtime, find_ytdlp, video_details as youtube_details,
};
