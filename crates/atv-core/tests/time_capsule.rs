//! End-to-end tests for time capsules (spec 5.4d) through the real ffmpeg.
//! Round 1000 of the drand quicknet beacon is in the past and its signature
//! is public, so these videos open without the network when it is given; a
//! round decades ahead stays locked and nothing is fetched. Each test is
//! skipped, with a message, when ffmpeg and ffprobe are not installed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use atv_core::{AtvError, CancelToken, ListOptions, Mode, Protection, Resolution, TimeLock};
use common::{decode_options, encode_options, run_encode, sample_tree, snapshot, tools};

/// Quicknet round 1000's signature (from drand, as the tlock crate's tests use it).
const ROUND_1000: &str = "b44679b9a59af2ec876b1a6b1ad52ea9b1615fc3982b19576350f93447cb1125e342b73a8dd2bacbe47e4b6b63ed5e39";

fn password() -> Protection {
    Protection {
        password: Some("ATV test passphrase: a time capsule".to_string().into()),
        key_file: None,
    }
}

#[test]
fn a_robust_time_capsule_with_a_password_opens_with_its_beacon() {
    let Some(tools) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    sample_tree(&source);
    let inputs = vec![source.join("album"), source.join("notes.txt")];
    let video = dir.path().join("capsule.mp4");
    let mut options = encode_options(&tools, &inputs, &video, Resolution::P1080);
    options.mode = Mode::Robust {
        cell: atv_core::Cell::C8,
        parity: 32,
    };
    options.compress = true;
    options.protection = Some(password());
    options.time_lock = Some(TimeLock {
        round: 1000,
        anyone_after: false,
    });
    options.verify = false;
    let report = run_encode(&options).unwrap();
    assert_eq!(report.opens_at, Some(1_692_803_367 + 999 * 3));

    let info = atv_core::probe(&video, &tools).unwrap();
    let lock = info.time_lock.expect("a time capsule");
    assert_eq!((lock.round, lock.anyone_after), (1000, false));
    assert!(info.needs_password);

    let beacon = atv_core::parse_beacon(ROUND_1000).unwrap();
    let list = atv_core::list(
        &ListOptions {
            video: video.clone(),
            protection: Some(password()),
            identity: None,
            beacon: Some(beacon.clone()),
            tools: tools.clone(),
        },
        &mut |_| {},
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(list.files, 3);

    let out = dir.path().join("out");
    let mut decode = decode_options(&tools, &video, &out, Some(&password()));
    decode.beacon = Some(beacon.clone());
    atv_core::decode(&decode, &mut |_| {}, &CancelToken::new()).unwrap();
    assert_eq!(snapshot(&out), snapshot(&source));

    // The beacon without the password opens nothing.
    let mut no_password = decode_options(&tools, &video, &dir.path().join("x"), None);
    no_password.beacon = Some(beacon);
    let result = atv_core::decode(&no_password, &mut |_| {}, &CancelToken::new());
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn a_time_capsule_for_anyone_stays_shut_until_its_date() {
    let Some(tools) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    sample_tree(&source);
    let inputs = vec![source.join("notes.txt")];
    let video = dir.path().join("later.mkv");
    let mut options = encode_options(&tools, &inputs, &video, Resolution::P1080);
    let in_thirty_years = atv_core::unix_now() + 30 * 365 * 86_400;
    options.time_lock = Some(TimeLock::at(in_thirty_years, true).unwrap());
    let report = run_encode(&options).unwrap();
    assert!(report.encrypted);

    let info = atv_core::probe(&video, &tools).unwrap();
    assert!(info.encrypted && !info.needs_password && !info.needs_identity);
    assert!(info.time_lock.unwrap().anyone_after);

    // No beacon given: the date is checked first, nothing is fetched.
    let out = dir.path().join("out");
    let result = atv_core::decode(
        &decode_options(&tools, &video, &out, None),
        &mut |_| {},
        &CancelToken::new(),
    );
    assert!(
        matches!(result, Err(AtvError::TimeLocked { opens_at }) if opens_at >= in_thirty_years),
        "{result:?}"
    );
    assert!(!out.exists());

    // Another round's beacon is refused.
    let mut wrong = decode_options(&tools, &video, &out, None);
    wrong.beacon = Some(atv_core::parse_beacon(ROUND_1000).unwrap());
    let result = atv_core::decode(&wrong, &mut |_| {}, &CancelToken::new());
    assert!(matches!(result, Err(AtvError::BadBeacon)), "{result:?}");
    assert!(!out.exists());
}

#[test]
fn a_time_capsule_needs_the_current_format_and_a_future_date() {
    let Some(tools) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("a.txt");
    std::fs::write(&input, b"a").unwrap();
    let mut options = encode_options(
        &tools,
        &[input],
        &dir.path().join("v.mkv"),
        Resolution::P1080,
    );
    options.protection = Some(password());
    options.time_lock = Some(TimeLock {
        round: 1000,
        anyone_after: false,
    });
    options.older_format = true;
    assert!(run_encode(&options).is_err());
    assert!(TimeLock::at(atv_core::unix_now() - 60, false).is_err());
    assert!(TimeLock::at(atv_core::unix_now() + 60 * 365 * 86_400, false).is_err());
}
