//! End-to-end tests for identities (spec 6.5): videos locked for people and
//! signed, through the real ffmpeg. Each test is skipped, with a message,
//! when ffmpeg and ffprobe are not installed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use atv_core::{
    AtvError, Cell, DecodeOptions, Identity, Mode, Protection, PublicIdentity, Resolution,
    generate_identity, read_identity, read_public_identity, write_public_identity,
};
use common::{encode_options, items_in, noise, run_encode, sample_tree, snapshot, tools};

fn new_identity(dir: &Path, name: &str) -> (Identity, PublicIdentity) {
    let secret = dir.join(format!("{name}.atvid"));
    generate_identity(&secret, name).unwrap();
    // The way people share it: a public file, read back.
    let shared = dir.join(format!("{name}.atvpub"));
    write_public_identity(&shared, &read_identity(&secret).unwrap().public().unwrap()).unwrap();
    (
        read_identity(&secret).unwrap(),
        read_public_identity(&shared).unwrap(),
    )
}

fn decode_as(
    tools: &atv_core::FfmpegTools,
    video: &Path,
    out: &Path,
    identity: Option<&Identity>,
) -> Result<atv_core::DecodeReport, AtvError> {
    let options = DecodeOptions {
        video: video.to_path_buf(),
        output_dir: out.to_path_buf(),
        protection: None,
        identity: identity.cloned(),
        beacon: None,
        only: Vec::new(),
        tools: tools.clone(),
    };
    atv_core::decode(&options, &mut |_| {}, &atv_core::CancelToken::new())
}

#[test]
fn a_lossless_video_locked_for_people_and_signed_round_trips() {
    let Some(tools) = tools() else { return };
    let source = tempfile::tempdir().unwrap();
    sample_tree(source.path());
    let keys = tempfile::tempdir().unwrap();
    let (alice, alice_public) = new_identity(keys.path(), "Alice");
    let (bob, bob_public) = new_identity(keys.path(), "Bob");
    let (carol, _) = new_identity(keys.path(), "Carol");

    let work = tempfile::tempdir().unwrap();
    let video = work.path().join("v.mkv");
    let mut options = encode_options(&tools, &items_in(source.path()), &video, Resolution::P1080);
    options.compress = true;
    options.recipients = vec![bob_public.clone()];
    options.sign_with = Some(alice.clone());
    options.verify = true;
    let report = run_encode(&options).unwrap();
    assert!(report.verified && report.encrypted && report.signed);
    assert_eq!(report.recipients, 1);
    assert_eq!(report.format_version, 5);

    // The header says what is needed, and nothing about who.
    let info = atv_core::probe(&video, &tools).unwrap();
    assert!(info.encrypted && info.needs_identity && info.signed);
    assert_eq!(info.recipients, 1);
    assert!(!info.needs_password && !info.needs_key_file);

    // Bob opens it and sees Alice's signature.
    let out = work.path().join("bob");
    let restored = decode_as(&tools, &video, &out, Some(&bob)).unwrap();
    assert_eq!(snapshot(&out), snapshot(source.path()));
    let signer = restored.signer.expect("signed");
    assert_eq!(signer.name, "Alice");
    assert_eq!(signer.fingerprint, alice_public.fingerprint());

    // Carol, someone with no identity, a password: all refused, nothing written.
    let out = work.path().join("carol");
    assert!(matches!(
        decode_as(&tools, &video, &out, Some(&carol)),
        Err(AtvError::NotARecipient)
    ));
    assert!(matches!(
        decode_as(&tools, &video, &out, None),
        Err(AtvError::IdentityRequired)
    ));
    assert!(!out.exists());

    // The video bytes hold no name: neither "Alice" nor "Bob" appears in the file.
    let bytes = fs::read(&video).unwrap();
    for name in ["Alice", "Bob"] {
        assert!(
            !bytes.windows(name.len()).any(|w| w == name.as_bytes()),
            "{name} is visible in the video file"
        );
    }
}

#[test]
fn a_video_can_be_locked_for_several_people_and_for_the_sender() {
    let Some(tools) = tools() else { return };
    let source = tempfile::tempdir().unwrap();
    sample_tree(source.path());
    let keys = tempfile::tempdir().unwrap();
    let (alice, alice_public) = new_identity(keys.path(), "Alice");
    let (bob, bob_public) = new_identity(keys.path(), "Bob");

    let work = tempfile::tempdir().unwrap();
    let video = work.path().join("v.mkv");
    let mut options = encode_options(&tools, &items_in(source.path()), &video, Resolution::P1080);
    options.recipients = vec![alice_public, bob_public];
    let report = run_encode(&options).unwrap();
    assert_eq!(report.recipients, 2);
    assert!(!report.signed);

    for (who, identity) in [("alice", &alice), ("bob", &bob)] {
        let out = work.path().join(who);
        let restored = decode_as(&tools, &video, &out, Some(identity)).unwrap();
        assert_eq!(snapshot(&out), snapshot(source.path()), "{who}");
        assert!(restored.signer.is_none(), "unsigned");
    }
}

#[test]
fn people_and_a_password_cannot_be_mixed_and_an_unlocked_signature_needs_format_5() {
    let Some(tools) = tools() else { return };
    let source = tempfile::tempdir().unwrap();
    sample_tree(source.path());
    let keys = tempfile::tempdir().unwrap();
    let (alice, alice_public) = new_identity(keys.path(), "Alice");
    let work = tempfile::tempdir().unwrap();
    let video = work.path().join("v.mkv");
    let inputs = items_in(source.path());

    let mut options = encode_options(&tools, &inputs, &video, Resolution::P1080);
    options.recipients = vec![alice_public];
    options.protection = Some(Protection {
        password: Some("Copper-Lantern-8314".into()),
        key_file: None,
    });
    assert!(matches!(
        run_encode(&options),
        Err(AtvError::InvalidInput { .. })
    ));

    // Format 4 keeps a signature inside the encryption, so it needs a lock.
    let mut options = encode_options(&tools, &inputs, &video, Resolution::P1080);
    options.sign_with = Some(alice.clone());
    options.older_format = true;
    assert!(matches!(
        run_encode(&options),
        Err(AtvError::InvalidInput { .. })
    ));
    assert!(!video.exists(), "a refused job leaves no file");

    // Format 5 allows it: a public post that anyone can open and check.
    options.older_format = false;
    let report = run_encode(&options).unwrap();
    assert!(report.signed && !report.encrypted);
    let list = atv_core::list(
        &atv_core::ListOptions {
            video: video.clone(),
            protection: None,
            identity: None,
            beacon: None,
            tools: tools.clone(),
        },
        &mut |_| {},
        &atv_core::CancelToken::new(),
    )
    .unwrap();
    assert_eq!(
        list.signer.unwrap().fingerprint,
        alice.public().unwrap().fingerprint()
    );
}

#[test]
fn a_password_locked_video_can_be_signed_too() {
    let Some(tools) = tools() else { return };
    let source = tempfile::tempdir().unwrap();
    sample_tree(source.path());
    let keys = tempfile::tempdir().unwrap();
    let (alice, _) = new_identity(keys.path(), "Alice");
    let work = tempfile::tempdir().unwrap();
    let video = work.path().join("v.mkv");

    let protection = Protection {
        password: Some("Copper-Lantern-8314".into()),
        key_file: None,
    };
    let mut options = encode_options(&tools, &items_in(source.path()), &video, Resolution::P1080);
    options.protection = Some(protection.clone());
    options.sign_with = Some(alice);
    run_encode(&options).unwrap();

    let out = work.path().join("out");
    let restored = common::decode_with(&tools, &video, &out, Some(&protection)).unwrap();
    assert_eq!(restored.signer.unwrap().name, "Alice");
    assert_eq!(snapshot(&out), snapshot(source.path()));
}

/// Compress a video again, the way a hosting site would.
fn reencode(tools: &atv_core::FfmpegTools, input: &Path, output: &Path) {
    let status = Command::new(&tools.ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(input)
        .args([
            "-c:v", "libx264", "-preset", "medium", "-pix_fmt", "yuv420p", "-crf", "28",
        ])
        .arg(output)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_robust_video_for_people_survives_recompression() {
    let Some(tools) = tools() else { return };
    let source = tempfile::tempdir().unwrap();
    fs::create_dir_all(source.path().join("docs")).unwrap();
    fs::write(source.path().join("docs/data.bin"), noise(60_000, 41)).unwrap();
    fs::write(source.path().join("tiny.txt"), b"x").unwrap();
    let keys = tempfile::tempdir().unwrap();
    let (alice, alice_public) = new_identity(keys.path(), "Alice");
    let (bob, bob_public) = new_identity(keys.path(), "Bob");

    let work = tempfile::tempdir().unwrap();
    let video = work.path().join("v.mp4");
    let mut options = encode_options(&tools, &items_in(source.path()), &video, Resolution::P1080);
    options.mode = Mode::Robust {
        cell: Cell::C8,
        parity: 64,
    };
    options.compress = true;
    options.recipients = vec![bob_public];
    options.sign_with = Some(alice);
    options.verify = true;
    let report = run_encode(&options).unwrap();
    assert_eq!(report.format_version, 5);

    let squeezed = work.path().join("squeezed.mp4");
    reencode(&tools, &video, &squeezed);
    let info = atv_core::probe(&squeezed, &tools).unwrap();
    assert!(info.needs_identity && info.signed, "the header survives");

    let out = work.path().join("out");
    let restored = decode_as(&tools, &squeezed, &out, Some(&bob)).unwrap();
    assert_eq!(snapshot(&out), snapshot(source.path()));
    assert_eq!(
        restored.signer.unwrap().fingerprint,
        alice_public.fingerprint()
    );
}
