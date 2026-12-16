//! ATV live decode core for WebAssembly (build plan step 2).
//!
//! A thin wrapper around [`atv_core::live`] with plain C-style exports, so
//! the browser extension can load the `.wasm` file without any generated
//! glue code. The page writes inputs into memory it got from [`atv_alloc`],
//! calls a function, and reads the result back. Every export checks its
//! inputs and reports failure with a negative number; nothing panics.
//!
//! The safe functions in [`safe`] do the work; native tests call them, so the
//! WebAssembly build and the native build run exactly the same code.

use atv_core::live::{FRAMES_PER_GROUP, GroupReader};
use atv_core::{Cell, Resolution};

pub mod safe {
    //! The same functions without raw pointers.
    use super::*;
    use chacha20poly1305::aead::inout::InOutBuf;
    use chacha20poly1305::{AeadInOut, KeyInit as _, XChaCha20Poly1305, XNonce};
    use sha2::{Digest, Sha256};

    /// A group reader for a grid given as its height (1080 or 2160) and
    /// cell size (4 or 8), and a repair strength (32 or 64).
    pub fn group_reader(height: u32, cell: u32, parity: u32) -> Option<GroupReader> {
        let resolution = match height {
            1080 => Resolution::P1080,
            2160 => Resolution::P2160,
            _ => return None,
        };
        let cell = match cell {
            4 => Cell::C4,
            8 => Cell::C8,
            _ => return None,
        };
        GroupReader::new(resolution, cell, u8::try_from(parity).ok()?).ok()
    }

    /// Repair a group from 15 frames of confidences laid end to end; bit `f`
    /// of `present` says frame `f` was read (a missing frame's bytes are
    /// ignored). Returns bytes repaired, or `None` past repair.
    pub fn recover(
        reader: &GroupReader,
        soft: &[u8],
        present: u32,
        block: &mut [u8],
    ) -> Option<u64> {
        let cells = reader.cells();
        if soft.len() != cells * FRAMES_PER_GROUP {
            return None;
        }
        let frames: Vec<Option<&[u8]>> = soft
            .chunks_exact(cells)
            .enumerate()
            .map(|(f, frame)| (present & (1 << f) != 0).then_some(frame))
            .collect();
        reader.recover(&frames, block)
    }

    /// Seal `plain` in place with XChaCha20-Poly1305 and return the tag.
    pub fn seal(
        key: &[u8; 32],
        nonce: &[u8; 24],
        aad: &[u8],
        plain: &mut [u8],
    ) -> Option<[u8; 16]> {
        let tag = XChaCha20Poly1305::new_from_slice(key)
            .ok()?
            .encrypt_inout_detached(&XNonce::from(*nonce), aad, InOutBuf::from(plain))
            .ok()?;
        let mut out = [0u8; 16];
        out.copy_from_slice(tag.as_slice());
        Some(out)
    }

    /// Open `sealed` in place; `false` when the tag does not match.
    pub fn open(
        key: &[u8; 32],
        nonce: &[u8; 24],
        aad: &[u8],
        sealed: &mut [u8],
        tag: &[u8; 16],
    ) -> bool {
        let Ok(cipher) = XChaCha20Poly1305::new_from_slice(key) else {
            return false;
        };
        cipher
            .decrypt_inout_detached(
                &XNonce::from(*nonce),
                aad,
                InOutBuf::from(sealed),
                &(*tag).into(),
            )
            .is_ok()
    }

    pub fn sha256(data: &[u8]) -> [u8; 32] {
        Sha256::digest(data).into()
    }
}

// ---------- C-style exports ----------
//
// Safety for every export below: the caller (the extension's JavaScript)
// passes pointers into this module's own memory, got from `atv_alloc`, with
// at least the stated number of bytes. Null pointers are refused.

/// Reserve `len` bytes of memory (aligned to 8) and return where; 0 when
/// `len` is 0 or too large.
#[unsafe(no_mangle)]
pub extern "C" fn atv_alloc(len: usize) -> *mut u8 {
    let Ok(layout) = std::alloc::Layout::from_size_align(len, 8) else {
        return std::ptr::null_mut();
    };
    if len == 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: the layout has a non-zero size.
    unsafe { std::alloc::alloc(layout) }
}

/// Give back memory from [`atv_alloc`] with the same `len`.
///
/// # Safety
/// `ptr` must come from `atv_alloc(len)` and not be freed twice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    if let Ok(layout) = std::alloc::Layout::from_size_align(len, 8) {
        // SAFETY: the caller promises ptr came from atv_alloc(len).
        unsafe { std::alloc::dealloc(ptr, layout) };
    }
}

unsafe fn slice<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    // SAFETY: the caller promises ptr points to len readable bytes.
    (!ptr.is_null()).then(|| unsafe { std::slice::from_raw_parts(ptr, len) })
}

unsafe fn slice_mut<'a>(ptr: *mut u8, len: usize) -> Option<&'a mut [u8]> {
    // SAFETY: the caller promises ptr points to len writable bytes.
    (!ptr.is_null()).then(|| unsafe { std::slice::from_raw_parts_mut(ptr, len) })
}

unsafe fn array<'a, const N: usize>(ptr: *const u8) -> Option<&'a [u8; N]> {
    // SAFETY: as for `slice`, with N bytes.
    unsafe { slice(ptr, N) }.and_then(|s| s.try_into().ok())
}

/// A group reader (see [`safe::group_reader`]); null for a bad grid. Free it
/// with [`atv_group_free`].
#[unsafe(no_mangle)]
pub extern "C" fn atv_group_new(height: u32, cell: u32, parity: u32) -> *mut GroupReader {
    match safe::group_reader(height, cell, parity) {
        Some(reader) => Box::into_raw(Box::new(reader)),
        None => std::ptr::null_mut(),
    }
}

/// # Safety
/// `reader` must come from [`atv_group_new`] and not be freed twice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_group_free(reader: *mut GroupReader) {
    if !reader.is_null() {
        // SAFETY: the caller promises it came from atv_group_new.
        drop(unsafe { Box::from_raw(reader) });
    }
}

/// # Safety
/// `reader` must be a live pointer from [`atv_group_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_group_cells(reader: *const GroupReader) -> u32 {
    // SAFETY: as stated.
    unsafe { reader.as_ref() }.map_or(0, |r| r.cells() as u32)
}

/// # Safety
/// `reader` must be a live pointer from [`atv_group_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_group_block_len(reader: *const GroupReader) -> u32 {
    // SAFETY: as stated.
    unsafe { reader.as_ref() }.map_or(0, |r| r.block_len() as u32)
}

/// Repair a group: `soft` holds 15 x cells bytes, `block` gets block_len
/// bytes. Returns bytes repaired, -1 past repair, -2 for bad arguments.
///
/// # Safety
/// See the module note; `reader` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_group_recover(
    reader: *const GroupReader,
    soft: *const u8,
    present: u32,
    block: *mut u8,
) -> i64 {
    // SAFETY: as stated.
    let Some(reader) = (unsafe { reader.as_ref() }) else {
        return -2;
    };
    let cells = reader.cells();
    // SAFETY: the caller passes buffers of the sizes the reader reports.
    let (Some(soft), Some(block)) = (unsafe { slice(soft, cells * FRAMES_PER_GROUP) }, unsafe {
        slice_mut(block, reader.block_len())
    }) else {
        return -2;
    };
    match safe::recover(reader, soft, present, block) {
        Some(repaired) => i64::try_from(repaired).unwrap_or(i64::MAX),
        None => -1,
    }
}

/// A frame's data-frame index from its tag, or -1.
///
/// # Safety
/// `soft` holds cells bytes; `reader` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_read_tag(reader: *const GroupReader, soft: *const u8) -> i64 {
    // SAFETY: as stated.
    let Some(reader) = (unsafe { reader.as_ref() }) else {
        return -1;
    };
    // SAFETY: as stated.
    match unsafe { slice(soft, reader.cells()) }.and_then(|soft| reader.read_tag(soft)) {
        Some(index) => i64::from(index),
        None => -1,
    }
}

/// Argon2id with ATV's settings: 32 bytes to `out`. 0 on success, -1 on failure.
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_argon2id(
    password: *const u8,
    password_len: usize,
    salt: *const u8,
    salt_len: usize,
    out: *mut u8,
) -> i32 {
    // SAFETY: as stated.
    let (Some(password), Some(salt), Some(out)) = (
        unsafe { slice(password, password_len) },
        unsafe { slice(salt, salt_len) },
        unsafe { slice_mut(out, 32) },
    ) else {
        return -1;
    };
    let Ok(password) = std::str::from_utf8(password) else {
        return -1;
    };
    match atv_core::live::argon2id_key(password, salt) {
        Ok(key) => {
            out.copy_from_slice(key.as_slice());
            0
        }
        Err(_) => -1,
    }
}

/// Seal `len` bytes in place and write the 16-byte tag after them (so the
/// buffer needs len + 16 bytes). 0 on success.
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_seal(
    key: *const u8,
    nonce: *const u8,
    aad: *const u8,
    aad_len: usize,
    buf: *mut u8,
    len: usize,
) -> i32 {
    // SAFETY: as stated.
    let (Some(key), Some(nonce), Some(aad), Some(buf)) = (
        unsafe { array::<32>(key) },
        unsafe { array::<24>(nonce) },
        unsafe { slice(aad, aad_len) },
        unsafe { slice_mut(buf, len + 16) },
    ) else {
        return -1;
    };
    let (plain, tag_out) = buf.split_at_mut(len);
    match safe::seal(key, nonce, aad, plain) {
        Some(tag) => {
            tag_out.copy_from_slice(&tag);
            0
        }
        None => -1,
    }
}

/// Open `len` bytes in place whose 16-byte tag follows them. 0 when the tag
/// matches, -1 otherwise.
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_open(
    key: *const u8,
    nonce: *const u8,
    aad: *const u8,
    aad_len: usize,
    buf: *mut u8,
    len: usize,
) -> i32 {
    // SAFETY: as stated.
    let (Some(key), Some(nonce), Some(aad), Some(buf)) = (
        unsafe { array::<32>(key) },
        unsafe { array::<24>(nonce) },
        unsafe { slice(aad, aad_len) },
        unsafe { slice_mut(buf, len + 16) },
    ) else {
        return -1;
    };
    let (sealed, tag) = buf.split_at_mut(len);
    let Ok(tag) = <[u8; 16]>::try_from(&*tag) else {
        return -1;
    };
    if safe::open(key, nonce, aad, sealed, &tag) {
        0
    } else {
        -1
    }
}

/// SHA-256 of `len` bytes into `out` (32 bytes). 0 on success.
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_sha256(data: *const u8, len: usize, out: *mut u8) -> i32 {
    // SAFETY: as stated.
    let (Some(data), Some(out)) = (unsafe { slice(data, len) }, unsafe { slice_mut(out, 32) })
    else {
        return -1;
    };
    out.copy_from_slice(&safe::sha256(data));
    0
}

/// Length of a signature block (format 4 and 5).
#[unsafe(no_mangle)]
pub extern "C" fn atv_signature_len() -> u32 {
    8979
}

/// Make a test signature block from a raw secret (deterministic) into
/// `out` (`atv_signature_len()` bytes). Returns its length, or -1.
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_sign_test(
    secret: *const u8,
    header: *const u8,
    sha256: *const u8,
    out: *mut u8,
) -> i32 {
    // SAFETY: as stated.
    let (Some(secret), Some(header), Some(sha256), Some(out)) = (
        unsafe { array::<32>(secret) },
        unsafe { array::<128>(header) },
        unsafe { array::<32>(sha256) },
        unsafe { slice_mut(out, 8979) },
    ) else {
        return -1;
    };
    match atv_core::live::sign_with_secret(*secret, "ATV test", header, sha256) {
        Ok(block) if block.len() == out.len() => {
            out.copy_from_slice(&block);
            block.len() as i32
        }
        _ => -1,
    }
}

/// Check a signature block (both halves). 1 valid, 0 not valid.
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_verify(
    block: *const u8,
    block_len: usize,
    header: *const u8,
    sha256: *const u8,
) -> i32 {
    // SAFETY: as stated.
    let (Some(block), Some(header), Some(sha256)) = (
        unsafe { slice(block, block_len) },
        unsafe { array::<128>(header) },
        unsafe { array::<32>(sha256) },
    ) else {
        return 0;
    };
    i32::from(atv_core::live::verify_signature(block, header, sha256).is_ok())
}

// ---------- live decode (spec 5.4d) ----------

use atv_core::AtvError;
use atv_core::live::LiveSession;
use std::cell::RefCell;

thread_local! {
    /// The last variable-length answer ([`atv_result_ptr`], [`atv_result_len`]).
    static RESULT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// Why the last session failed to open ([`atv_last_error`]).
    static LAST_ERROR: RefCell<u32> = const { RefCell::new(0) };
}

fn set_result(bytes: Vec<u8>) -> i64 {
    let len = bytes.len() as i64;
    RESULT.with(|r| *r.borrow_mut() = bytes);
    len
}

/// Where the last variable-length answer is (valid until the next call).
#[unsafe(no_mangle)]
pub extern "C" fn atv_result_ptr() -> *const u8 {
    RESULT.with(|r| r.borrow().as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn atv_result_len() -> usize {
    RESULT.with(|r| r.borrow().len())
}

/// 1 wrong password or key, 2 not for you or no identity, 3 changed or
/// not a live video, 4 the signature is not valid, 5 anything else.
#[unsafe(no_mangle)]
pub extern "C" fn atv_last_error() -> u32 {
    LAST_ERROR.with(|e| *e.borrow())
}

fn error_code(error: &AtvError) -> u32 {
    match error {
        AtvError::WrongKey | AtvError::KeyRequired { .. } => 1,
        AtvError::NotARecipient | AtvError::IdentityRequired => 2,
        AtvError::Corrupt | AtvError::NotAtvVideo | AtvError::UnsupportedVersion { .. } => 3,
        AtvError::BadSignature => 4,
        _ => 5,
    }
}

/// A live frame's tag: returns its data-frame index (or -1 when unreadable
/// or not live) and writes 8 bytes to `out`: segment (u32 LE), kind, group,
/// last-group flag, 0.
///
/// # Safety
/// `soft` holds cells bytes, `out` 8 bytes; `reader` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_read_live_tag(
    reader: *const GroupReader,
    soft: *const u8,
    out: *mut u8,
) -> i64 {
    // SAFETY: as stated.
    let Some(reader) = (unsafe { reader.as_ref() }) else {
        return -1;
    };
    // SAFETY: as stated.
    let (Some(soft), Some(out)) = (unsafe { slice(soft, reader.cells()) }, unsafe {
        slice_mut(out, 8)
    }) else {
        return -1;
    };
    match reader.read_live_tag(soft) {
        Some(tag) => {
            out[..4].copy_from_slice(&tag.segment.to_le_bytes());
            out[4] = tag.kind;
            out[5] = tag.group;
            out[6] = u8::from(tag.last_group);
            out[7] = 0;
            i64::from(tag.index)
        }
        None => -1,
    }
}

/// Payload bytes of one live group.
///
/// # Safety
/// `reader` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_payload_len(reader: *const GroupReader) -> u32 {
    // SAFETY: as stated.
    unsafe { reader.as_ref() }.map_or(0, |r| r.payload_len() as u32)
}

/// Repair a live group (15 x cells bytes in `soft`, bit `f` of `present`
/// for each frame read) and check its CRC; the payload goes to `out`
/// (`atv_payload_len` bytes). 0 when it came back, -1 when it is lost.
///
/// # Safety
/// See the module note; `reader` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_recover_payload(
    reader: *const GroupReader,
    soft: *const u8,
    present: u32,
    out: *mut u8,
) -> i32 {
    // SAFETY: as stated.
    let Some(reader) = (unsafe { reader.as_ref() }) else {
        return -1;
    };
    let cells = reader.cells();
    // SAFETY: as stated.
    let (Some(soft), Some(out)) = (unsafe { slice(soft, cells * FRAMES_PER_GROUP) }, unsafe {
        slice_mut(out, reader.payload_len())
    }) else {
        return -1;
    };
    let frames: Vec<Option<&[u8]>> = soft
        .chunks_exact(cells)
        .enumerate()
        .map(|(f, frame)| (present & (1 << f) != 0).then_some(frame))
        .collect();
    match reader.recover_payload(&frames) {
        Some(payload) => {
            out.copy_from_slice(&payload);
            0
        }
        None => -1,
    }
}

/// Open a live video's lead-in (its data groups' payloads end to end) with
/// a password. Null on failure; see [`atv_last_error`].
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_session_open_password(
    lead_in: *const u8,
    lead_in_len: usize,
    password: *const u8,
    password_len: usize,
) -> *mut LiveSession {
    // SAFETY: as stated.
    let (Some(lead_in), Some(password)) = (unsafe { slice(lead_in, lead_in_len) }, unsafe {
        slice(password, password_len)
    }) else {
        LAST_ERROR.with(|e| *e.borrow_mut() = 5);
        return std::ptr::null_mut();
    };
    let Ok(password) = std::str::from_utf8(password) else {
        LAST_ERROR.with(|e| *e.borrow_mut() = 1);
        return std::ptr::null_mut();
    };
    match LiveSession::open_with_password(lead_in, password) {
        Ok(session) => {
            LAST_ERROR.with(|e| *e.borrow_mut() = 0);
            Box::into_raw(Box::new(session))
        }
        Err(error) => {
            LAST_ERROR.with(|e| *e.borrow_mut() = error_code(&error));
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// `session` must come from a session opener and not be freed twice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_session_free(session: *mut LiveSession) {
    if !session.is_null() {
        // SAFETY: as stated.
        drop(unsafe { Box::from_raw(session) });
    }
}

fn json_text(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What the session's lead-in says, as JSON in the result buffer.
///
/// # Safety
/// `session` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_session_info(session: *const LiveSession) -> i64 {
    // SAFETY: as stated.
    let Some(s) = (unsafe { session.as_ref() }) else {
        return -1;
    };
    let signer = s.signer();
    let json = format!(
        "{{\"segments\":{},\"dataGroups\":{},\"leadInGroups\":{},\"fps\":{},\"durationMs\":{},\"width\":{},\"height\":{},\"videoCodec\":{},\"audioCodec\":{},\"signer\":{},\"fingerprint\":{}}}",
        s.segment_count(),
        s.data_groups(),
        s.lead_in_groups(),
        s.fps(),
        s.duration_ms(),
        s.width(),
        s.height(),
        json_text(s.video_codec()),
        json_text(s.audio_codec()),
        json_text(&signer.name),
        json_text(&signer.fingerprint),
    );
    set_result(json.into_bytes())
}

/// The inner video's setup data, in the result buffer.
///
/// # Safety
/// `session` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_session_setup(session: *const LiveSession) -> i64 {
    // SAFETY: as stated.
    match unsafe { session.as_ref() } {
        Some(s) => set_result(s.setup().to_vec()),
        None => -1,
    }
}

/// Check and open segment `s` from its data groups' payloads; the fragment
/// goes to the result buffer. -1 when it fails (never play it).
///
/// # Safety
/// See the module note; `session` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_session_open_segment(
    session: *const LiveSession,
    segment: u32,
    payload: *const u8,
    len: usize,
) -> i64 {
    // SAFETY: as stated.
    let (Some(s), Some(payload)) = (unsafe { session.as_ref() }, unsafe { slice(payload, len) })
    else {
        return -1;
    };
    match s.open_segment(segment, payload) {
        Ok(fragment) => set_result(fragment),
        Err(_) => -1,
    }
}

/// Open a live video's lead-in with its 32-byte file key (from the ATV app,
/// or kept from an earlier opening). Null on failure; see [`atv_last_error`].
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_session_open_key(
    lead_in: *const u8,
    lead_in_len: usize,
    key: *const u8,
) -> *mut LiveSession {
    // SAFETY: as stated.
    let (Some(lead_in), Some(key)) = (unsafe { slice(lead_in, lead_in_len) }, unsafe {
        array::<32>(key)
    }) else {
        LAST_ERROR.with(|e| *e.borrow_mut() = 5);
        return std::ptr::null_mut();
    };
    match LiveSession::open_with_file_key(lead_in, key) {
        Ok(session) => {
            LAST_ERROR.with(|e| *e.borrow_mut() = 0);
            Box::into_raw(Box::new(session))
        }
        Err(error) => {
            LAST_ERROR.with(|e| *e.borrow_mut() = error_code(&error));
            std::ptr::null_mut()
        }
    }
}

/// The session's file key, 32 bytes to `out`. 0 on success.
///
/// # Safety
/// `session` must be live; `out` holds 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_session_file_key(session: *const LiveSession, out: *mut u8) -> i32 {
    // SAFETY: as stated.
    let (Some(s), Some(out)) = (unsafe { session.as_ref() }, unsafe { slice_mut(out, 32) }) else {
        return -1;
    };
    out.copy_from_slice(&s.file_key());
    0
}

/// 1 when a lead-in is locked for people, 0 for a password or key file, -1
/// when it cannot be read.
///
/// # Safety
/// See the module note.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atv_locked_for_people(lead_in: *const u8, len: usize) -> i32 {
    // SAFETY: as stated.
    match unsafe { slice(lead_in, len) }.map(LiveSession::locked_for_people) {
        Some(Ok(true)) => 1,
        Some(Ok(false)) => 0,
        _ => -1,
    }
}
