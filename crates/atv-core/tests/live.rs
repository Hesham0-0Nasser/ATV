//! Live videos through real ffmpeg (spec 5.4e). They need an ffmpeg with the
//! SVT-AV1 and Opus encoders (gyan.dev's full build): set ATV_TEST_SVT_FFMPEG
//! to one, or have one first on PATH. Skipped with a message otherwise.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use atv_core::live::{LiveOptions, Tier, encode_live};
use atv_core::{
    AtvError, CancelToken, DecodeOptions, FfmpegTools, Identity, Protection, SecretString,
    find_ffmpeg,
};

fn live_tools() -> Option<FfmpegTools> {
    let found = match std::env::var_os("ATV_TEST_SVT_FFMPEG") {
        Some(path) => find_ffmpeg(Some(Path::new(&path))),
        None => find_ffmpeg(None),
    };
    match found {
        Ok(tools) if tools.svt_av1 => Some(tools),
        Ok(tools) => {
            eprintln!(
                "SKIPPED: {} has no SVT-AV1/Opus; set ATV_TEST_SVT_FFMPEG to a full build",
                tools.ffmpeg.display()
            );
            None
        }
        Err(error) => {
            eprintln!("SKIPPED: this test needs ffmpeg ({error})");
            None
        }
    }
}

/// A test clip: moving colour bars and a tone.
fn source(tools: &FfmpegTools, dir: &Path, seconds: u32) -> PathBuf {
    let path = dir.join("source.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"])
        .args(["-f", "lavfi", "-i", "sine=frequency=330:sample_rate=48000"])
        .arg("-t")
        .arg(seconds.to_string())
        .args(["-c:v", "libx264", "-crf", "20", "-c:a", "aac", "-shortest"])
        .arg(&path)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    path
}

fn identity(dir: &Path, name: &str) -> Identity {
    let path = dir.join(format!("{name}.atvid"));
    atv_core::generate_identity(&path, name).unwrap();
    atv_core::read_identity(&path).unwrap()
}

fn decode(
    tools: &FfmpegTools,
    video: &Path,
    out: &Path,
    protection: Option<Protection>,
    identity: Option<Identity>,
) -> Result<atv_core::DecodeReport, AtvError> {
    atv_core::decode(
        &DecodeOptions {
            video: video.to_path_buf(),
            output_dir: out.to_path_buf(),
            protection,
            identity,
            only: Vec::new(),
            tools: tools.clone(),
            beacon: None,
        },
        &mut |_| {},
        &CancelToken::new(),
    )
}

/// Codec name and length of a video, as ffprobe sees it.
fn probe(tools: &FfmpegTools, video: &Path) -> (String, f64) {
    let output = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-select_streams", "v:0"])
        .args([
            "-show_entries",
            "stream=codec_name:format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(video)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let codec = lines.next().unwrap_or_default().trim().to_string();
    let seconds = lines
        .next()
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0.0);
    (codec, seconds)
}

fn password() -> Protection {
    Protection {
        password: Some(SecretString::new(
            "violet harbour lantern seventeen".to_string(),
        )),
        key_file: None,
    }
}

#[test]
fn a_password_live_video_round_trips_to_a_playable_video() {
    let Some(tools) = live_tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let input = source(&tools, dir.path(), 5);
    let output = dir.path().join("live.mp4");
    let maker = identity(dir.path(), "Maker");
    let report = encode_live(
        &LiveOptions {
            input,
            output: output.clone(),
            tier: Tier::Standard,
            protection: Some(password()),
            recipients: Vec::new(),
            sign_with: maker,
            tools: tools.clone(),
        },
        |_| {},
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(report.segments, 3);
    assert!(report.largest_segment <= report.segment_room);

    let info = atv_core::probe(&output, &tools).unwrap();
    assert!(info.live && info.signed && info.needs_password);

    let out = dir.path().join("out");
    let restored = decode(&tools, &output, &out, Some(password()), None).unwrap();
    assert_eq!(restored.signer.unwrap().name, "Maker");
    let video = &restored.items[0];
    let (codec, seconds) = probe(&tools, video);
    assert_eq!(codec, "av1");
    assert!((seconds - 5.0).abs() < 0.5, "{seconds}");

    // A wrong password opens nothing and leaves nothing behind.
    let wrong = Protection {
        password: Some(SecretString::new(
            "another long phrase entirely".to_string(),
        )),
        key_file: None,
    };
    let empty = dir.path().join("empty");
    assert!(matches!(
        decode(&tools, &output, &empty, Some(wrong), None),
        Err(AtvError::WrongKey)
    ));
    assert_eq!(std::fs::read_dir(&empty).map(|d| d.count()).unwrap_or(0), 0);

    // It has no file list.
    assert!(
        atv_core::list(
            &atv_core::ListOptions {
                video: output.clone(),
                protection: Some(password()),
                identity: None,
                tools: tools.clone(),
                beacon: None,
            },
            &mut |_| {},
            &CancelToken::new(),
        )
        .is_err()
    );
}

#[test]
fn a_live_video_for_people_survives_recompression() {
    let Some(tools) = live_tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let input = source(&tools, dir.path(), 3);
    let output = dir.path().join("live.mp4");
    let reader = identity(dir.path(), "Reader");
    encode_live(
        &LiveOptions {
            input,
            output: output.clone(),
            tier: Tier::Standard,
            protection: None,
            recipients: vec![reader.public().unwrap()],
            sign_with: identity(dir.path(), "Maker"),
            tools: tools.clone(),
        },
        |_| {},
        &CancelToken::new(),
    )
    .unwrap();
    let squeezed = dir.path().join("squeezed.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(&output)
        .args([
            "-c:v", "libx264", "-preset", "medium", "-crf", "28", "-pix_fmt", "yuv420p",
        ])
        .arg(&squeezed)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let restored = decode(
        &tools,
        &squeezed,
        &dir.path().join("out"),
        None,
        Some(reader),
    )
    .unwrap();
    assert_eq!(probe(&tools, &restored.items[0]).0, "av1");
    // Someone else cannot open it.
    let other = identity(dir.path(), "Other");
    assert!(matches!(
        decode(
            &tools,
            &output,
            &dir.path().join("other"),
            None,
            Some(other)
        ),
        Err(AtvError::NotARecipient)
    ));
}

#[test]
fn a_live_video_must_be_locked() {
    let Some(tools) = live_tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let result = encode_live(
        &LiveOptions {
            input: dir.path().join("none.mp4"),
            output: dir.path().join("live.mp4"),
            tier: Tier::Standard,
            protection: None,
            recipients: Vec::new(),
            sign_with: identity(dir.path(), "Maker"),
            tools,
        },
        |_| {},
        &CancelToken::new(),
    );
    assert!(matches!(result, Err(AtvError::InvalidInput { .. })));
}
