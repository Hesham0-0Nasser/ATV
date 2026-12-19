//! The C-style exports behave as their safe versions, on the native build.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use atv_wasm::*;

fn buffer(bytes: &[u8]) -> *mut u8 {
    let ptr = atv_alloc(bytes.len());
    assert!(!ptr.is_null());
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
    ptr
}

fn read(ptr: *const u8, len: usize) -> Vec<u8> {
    unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
}

#[test]
fn seal_then_open_round_trips_and_a_flipped_bit_is_refused() {
    let key = buffer(&[3u8; 32]);
    let nonce = buffer(&[4u8; 24]);
    let aad = buffer(b"header");
    let plain = b"a segment of video".to_vec();
    let mut space = plain.clone();
    space.extend_from_slice(&[0u8; 16]);
    let buf = buffer(&space);
    unsafe {
        assert_eq!(atv_seal(key, nonce, aad, 6, buf, plain.len()), 0);
        assert_ne!(read(buf, plain.len()), plain);
        let sealed = read(buf, plain.len() + 16);
        assert_eq!(atv_open(key, nonce, aad, 6, buf, plain.len()), 0);
        assert_eq!(read(buf, plain.len()), plain);
        let mut bad = sealed.clone();
        bad[0] ^= 1;
        let bad = buffer(&bad);
        assert_eq!(atv_open(key, nonce, aad, 6, bad, plain.len()), -1);
    }
}

#[test]
fn a_test_signature_verifies_through_the_exports() {
    let secret = buffer(&[5u8; 32]);
    let header = buffer(&[1u8; 128]);
    let sha = buffer(&[2u8; 32]);
    let len = atv_signature_len() as usize;
    let out = atv_alloc(len);
    unsafe {
        assert_eq!(atv_sign_test(secret, header, sha, out), len as i32);
        assert_eq!(atv_verify(out, len, header, sha), 1);
        let other = buffer(&[3u8; 32]);
        assert_eq!(atv_verify(out, len, header, other), 0);
    }
}

#[test]
fn sha256_matches_a_known_value() {
    let data = buffer(b"abc");
    let out = atv_alloc(32);
    unsafe { assert_eq!(atv_sha256(data, 3, out), 0) };
    let hex: String = read(out, 32).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn bad_grids_and_null_pointers_are_refused() {
    assert!(atv_group_new(720, 4, 64).is_null());
    assert!(atv_group_new(1080, 2, 64).is_null());
    let reader = atv_group_new(1080, 4, 64);
    assert!(!reader.is_null());
    unsafe {
        assert_eq!(atv_group_cells(reader), 480 * 270);
        assert_eq!(
            atv_group_recover(reader, std::ptr::null(), 0, std::ptr::null_mut()),
            -2
        );
        assert_eq!(atv_read_tag(reader, std::ptr::null()), -1);
        atv_group_free(reader);
    }
}
