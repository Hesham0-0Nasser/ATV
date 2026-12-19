//! The 128-byte header record and the header frame that carries it (spec 5.3).
//!
//! The header is not secret. It says how to read the video, never what is in it.

use super::{Layout, grid};
use crate::error::AtvError;
use crate::types::{Cell, Mode, Resolution};

/// Size of one header record.
pub(crate) const HEADER_LEN: usize = 128;
/// The part of the record covered by its CRC. The same bytes are the
/// associated data that binds the header to encrypted content.
pub(crate) const HEADER_BODY_LEN: usize = 124;
/// Format version 1: Robust codewords woven inside each frame. Still written
/// for Lossless videos (which have no codewords) and always read.
pub(crate) const VERSION_1: u8 = 1;
/// Format version 2 (owner's decision, 13 Nov 2026): Robust codewords placed
/// diagonally and woven across groups of 15 frames, each frame carrying its
/// own protected tag (spec 5.4).
pub(crate) const VERSION_2: u8 = 2;
/// Format version 3 (owner's decision, 14 Nov 2026): Robust repair is an
/// LDPC code that uses how grey each cell came back, woven across groups of
/// 15 frames with version 2's frame tags (spec 5.4b). Written for every
/// Robust video; versions 1 and 2 are still read.
pub(crate) const VERSION_3: u8 = 3;
/// Format version 4 (owner's decision, 5 Dec 2026): version 3's rules (and
/// version 1's for Lossless) plus identities: the video is locked for people
/// (recipient stanzas before the sealed stream) and/or signed (a signature
/// block after the hash). Written only when one of those is used, so older
/// ATV builds say "made by a newer version" instead of failing oddly (spec 6.5).
pub(crate) const VERSION_4: u8 = 4;
/// Format version 5 (spec 6.6): the same pixels as versions 1 and 3, with a
/// typed slot block (people, or a password and/or key file, each wrapping one
/// random file key), a key commitment in the header, the body compressed in
/// independent pieces followed by a file list (the index), the signature and
/// a fixed trailer, so one file can be restored without reading the rest.
pub(crate) const VERSION_5: u8 = 5;
/// The highest format version this build reads.
pub(crate) const LATEST_VERSION: u8 = VERSION_5;

/// Byte offsets of the key commitment inside the record (version 5).
const COMMITMENT: std::ops::Range<usize> = 59..91;
/// Version 5 unlock rule (header byte 10): any one slot opens the video.
pub(crate) const RULE_ANY_SLOT: u8 = 0;
/// Time capsule, combined: one slot from every group (group 0: people or
/// the password slot; group 1: the time lock slot, last).
pub(crate) const RULE_ALL_GROUPS: u8 = 1;
/// Time capsule, anyone after the date: the one slot is a time lock.
pub(crate) const RULE_TIME_ONLY: u8 = 2;

/// The most slots a version 5 video can carry (and people a video can be locked for).
pub(crate) const MAX_SLOTS: u8 = 64;

const MAGIC: [u8; 4] = *b"ATV1";
/// Header byte 5 for a live video (spec 5.4e). 2 is kept for the camera's
/// Screen mode.
const LIVE_MODE: u8 = 3;

const FLAG_COMPRESSED: u8 = 1 << 0;
const FLAG_ENCRYPTED: u8 = 1 << 1;
const FLAG_PASSWORD: u8 = 1 << 2;
const FLAG_KEY_FILE: u8 = 1 << 3;
const FLAG_RECIPIENTS: u8 = 1 << 4;
const FLAG_SIGNED: u8 = 1 << 5;
/// Version 5: the body ends with a file list. Always set in version 5.
const FLAG_INDEXED: u8 = 1 << 6;
/// Version 5: every flag bit this build knows.
const FLAGS_V5: u8 = FLAG_COMPRESSED
    | FLAG_ENCRYPTED
    | FLAG_PASSWORD
    | FLAG_KEY_FILE
    | FLAG_RECIPIENTS
    | FLAG_SIGNED
    | FLAG_INDEXED;

/// Everything the header record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Header {
    /// 1 to 5; see [`VERSION_1`] to [`VERSION_5`].
    pub version: u8,
    pub mode: Mode,
    pub compressed: bool,
    pub encrypted: bool,
    pub password_used: bool,
    pub key_file_used: bool,
    /// How many people the video is locked for (recipient stanzas), 0 for none.
    pub recipients: u8,
    /// The body ends with a signature block (spec 6.5).
    pub signed: bool,
    /// Argon2 memory in KiB, iterations and parallelism. All zero without a password.
    pub argon_memory_kib: u32,
    pub argon_iterations: u32,
    pub argon_parallelism: u32,
    /// Random salt. Zero when not encrypted.
    pub salt: [u8; 16],
    /// Random stream nonce prefix. Zero when not encrypted.
    pub nonce_prefix: [u8; 19],
    /// Version 5: the number of slots in the slot block (people, or the one
    /// password slot). Always 0 before version 5, which counts `recipients`.
    pub slots: u8,
    /// Version 5: commitment to the file key (spec 6.6). Zero when not encrypted.
    pub commitment: [u8; 32],
    /// A live video (spec 5.4e): Robust frames carrying AV1 segments, mode
    /// byte 3. Always version 5, locked and signed.
    pub live: bool,
    /// Version 5: how the slots open the video, [`RULE_ANY_SLOT`] unless it
    /// is a time capsule.
    pub unlock_rule: u8,
}

impl Header {
    /// A header for a video with no compression and no encryption.
    pub(crate) fn plain(mode: Mode) -> Self {
        Header {
            version: match mode {
                Mode::Lossless => VERSION_1,
                Mode::Robust { .. } => VERSION_3,
            },
            mode,
            compressed: false,
            encrypted: false,
            password_used: false,
            key_file_used: false,
            recipients: 0,
            signed: false,
            argon_memory_kib: 0,
            argon_iterations: 0,
            argon_parallelism: 0,
            salt: [0; 16],
            nonce_prefix: [0; 19],
            slots: 0,
            commitment: [0; 32],
            live: false,
            unlock_rule: RULE_ANY_SLOT,
        }
    }

    /// A version 5 header for a video with no compression and no encryption.
    pub(crate) fn v5(mode: Mode) -> Self {
        Header {
            version: VERSION_5,
            ..Header::plain(mode)
        }
    }

    /// Whether this is a version 5 video, with a slot block and a file list.
    pub(crate) fn indexed(&self) -> bool {
        self.version >= VERSION_5
    }

    /// Whether this is a time capsule (spec 5.4d): its last slot is a time lock.
    pub(crate) fn time_locked(&self) -> bool {
        self.indexed() && self.unlock_rule != RULE_ANY_SLOT
    }

    /// The record as it is stored, CRC included.
    pub(crate) fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut raw = [0u8; HEADER_LEN];
        raw[0..4].copy_from_slice(&MAGIC);
        raw[4] = self.version;
        let (mode, cell, parity) = match self.mode {
            Mode::Lossless => (0, 1, 0),
            Mode::Robust { cell, parity } if self.live => (LIVE_MODE, cell.pixels() as u8, parity),
            Mode::Robust { cell, parity } => (1, cell.pixels() as u8, parity),
        };
        raw[5] = mode;
        raw[6] = cell;
        let mut flags = 0;
        if self.compressed {
            flags |= FLAG_COMPRESSED;
        }
        if self.encrypted {
            flags |= FLAG_ENCRYPTED;
        }
        if self.password_used {
            flags |= FLAG_PASSWORD;
        }
        if self.key_file_used {
            flags |= FLAG_KEY_FILE;
        }
        let count = if self.indexed() {
            self.slots
        } else {
            self.recipients
        };
        if count > 0 {
            flags |= FLAG_RECIPIENTS;
        }
        if self.signed {
            flags |= FLAG_SIGNED;
        }
        if self.indexed() {
            flags |= FLAG_INDEXED;
        }
        raw[7] = flags;
        raw[8] = parity;
        raw[9] = count;
        // 10 is the unlock rule (version 5: 0 any one slot, 1 and 2 time
        // capsules); 11 reserved
        if self.indexed() {
            raw[10] = self.unlock_rule;
        }
        raw[12..16].copy_from_slice(&self.argon_memory_kib.to_le_bytes());
        raw[16..20].copy_from_slice(&self.argon_iterations.to_le_bytes());
        raw[20..24].copy_from_slice(&self.argon_parallelism.to_le_bytes());
        raw[24..40].copy_from_slice(&self.salt);
        raw[40..59].copy_from_slice(&self.nonce_prefix);
        if self.indexed() {
            raw[COMMITMENT].copy_from_slice(&self.commitment);
        }
        // 91..124 reserved
        let crc = crc32fast::hash(&raw[..HEADER_BODY_LEN]);
        raw[HEADER_BODY_LEN..].copy_from_slice(&crc.to_le_bytes());
        raw
    }

    /// Read a stored record. Fails with `NotAtvVideo` when the magic, CRC or
    /// field values are wrong, and `UnsupportedVersion` for a newer format.
    pub(crate) fn from_bytes(raw: &[u8; HEADER_LEN]) -> Result<Self, AtvError> {
        if !looks_valid(raw) {
            return Err(AtvError::NotAtvVideo);
        }
        let version = raw[4];
        if !(VERSION_1..=LATEST_VERSION).contains(&version) {
            return Err(AtvError::UnsupportedVersion { version });
        }
        let parity = raw[8];
        let mode = match (raw[5], raw[6]) {
            (0, 1) if parity == 0 => Mode::Lossless,
            (1, 4) if valid_parity(parity) => Mode::Robust {
                cell: Cell::C4,
                parity,
            },
            (1, 8) if valid_parity(parity) => Mode::Robust {
                cell: Cell::C8,
                parity,
            },
            // Mode 3: live (spec 5.4e), Robust frames, version 5 only.
            (LIVE_MODE, 4) if valid_parity(parity) && version == VERSION_5 => Mode::Robust {
                cell: Cell::C4,
                parity,
            },
            (LIVE_MODE, 8) if valid_parity(parity) && version == VERSION_5 => Mode::Robust {
                cell: Cell::C8,
                parity,
            },
            // Mode 2 is kept for the camera's Screen mode (spec 6.6, "Room
            // for later"): a newer ATV, not a broken file.
            (2, _) if version == VERSION_5 => return Err(AtvError::UnsupportedVersion { version }),
            _ => return Err(AtvError::NotAtvVideo),
        };
        // Versions 2 and 3 change only Robust repair; versions 4 and 5 work
        // with either mode.
        if (version == VERSION_2 || version == VERSION_3) && mode == Mode::Lossless {
            return Err(AtvError::NotAtvVideo);
        }
        let flags = raw[7];
        let encrypted = flags & FLAG_ENCRYPTED != 0;
        let password_used = flags & FLAG_PASSWORD != 0;
        let key_file_used = flags & FLAG_KEY_FILE != 0;
        let count = raw[9];
        let signed = flags & FLAG_SIGNED != 0;
        // Checks every version shares (spec 6.6, strict parsing): the count
        // and its flag agree, there are at most 64, and a password or key
        // file is never combined with people.
        if (flags & FLAG_RECIPIENTS != 0) != (count > 0) || count > MAX_SLOTS {
            return Err(AtvError::NotAtvVideo);
        }
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&raw[24..40]);
        let mut nonce_prefix = [0u8; 19];
        nonce_prefix.copy_from_slice(&raw[40..59]);
        let mut header = Header {
            version,
            mode,
            compressed: flags & FLAG_COMPRESSED != 0,
            encrypted,
            password_used,
            key_file_used,
            recipients: 0,
            signed,
            argon_memory_kib: le_u32(&raw[12..16]),
            argon_iterations: le_u32(&raw[16..20]),
            argon_parallelism: le_u32(&raw[20..24]),
            salt,
            nonce_prefix,
            slots: 0,
            commitment: [0; 32],
            live: raw[5] == LIVE_MODE,
            unlock_rule: RULE_ANY_SLOT,
        };
        if version == VERSION_5 {
            check_v5(raw, &mut header)?;
            return Ok(header);
        }
        let recipients = count;
        if recipients > 0 && (password_used || key_file_used) {
            return Err(AtvError::NotAtvVideo);
        }
        // Identities only come with version 4.
        if (recipients > 0 || signed) != (version == VERSION_4) {
            return Err(AtvError::NotAtvVideo);
        }
        // An encrypted video needs at least one secret, a plain one has none.
        if encrypted != (password_used || key_file_used || recipients > 0) {
            return Err(AtvError::NotAtvVideo);
        }
        header.recipients = recipients;
        Ok(header)
    }
}

/// The rules for a version 5 record: anything a version 5 writer never
/// produces is refused (spec 6.6, review point 6). Fills in the slot count,
/// the recipient count and the key commitment.
fn check_v5(raw: &[u8; HEADER_LEN], header: &mut Header) -> Result<(), AtvError> {
    let flags = raw[7];
    let count = raw[9];
    let unlock_rule = raw[10];
    let secret = header.password_used || header.key_file_used;
    let refuse = || Err(AtvError::NotAtvVideo);
    if flags & !FLAGS_V5 != 0 || flags & FLAG_INDEXED == 0 {
        return refuse();
    }
    // Rules 1 and 2 are time capsules (spec 5.4d); others belong to a newer ATV.
    if unlock_rule > RULE_TIME_ONLY {
        return Err(AtvError::UnsupportedVersion {
            version: header.version,
        });
    }
    if raw[11] != 0 || raw[91..HEADER_BODY_LEN].iter().any(|&byte| byte != 0) {
        return refuse();
    }
    // A signed video that is not locked is allowed: a public post that
    // anyone can open and check (the signature is then readable by all).
    // Encrypted: at least one slot, and exactly one when it is the
    // password slot. Plain: no slots and no secrets.
    let slots_fit = match (header.encrypted, unlock_rule) {
        (false, RULE_ANY_SLOT) => count == 0 && !secret,
        (false, _) => false,
        (true, RULE_ANY_SLOT) => count >= 1 && (!secret || count == 1),
        // Group 0 (people, or the one password slot) and the time lock.
        (true, RULE_ALL_GROUPS) => count >= 2 && (!secret || count == 2),
        (true, _) => count == 1 && !secret,
    };
    if !slots_fit {
        return refuse();
    }
    // A live video is always locked and signed (owner's decision, 16 Dec 2026),
    // and is never a time capsule: the live player has no time lock to open.
    if header.live && !(header.encrypted && header.signed && unlock_rule == RULE_ANY_SLOT) {
        return refuse();
    }
    let argon = raw[12..24].iter().any(|&byte| byte != 0);
    if argon != header.password_used {
        return refuse();
    }
    let mut commitment = [0u8; 32];
    commitment.copy_from_slice(&raw[COMMITMENT]);
    // The salt, nonce prefix and commitment are random on an encrypted video
    // and zero on a plain one.
    if !header.encrypted
        && (header.salt != [0; 16] || header.nonce_prefix != [0; 19] || commitment != [0; 32])
    {
        return refuse();
    }
    header.slots = count;
    header.recipients = match unlock_rule {
        _ if secret => 0,
        RULE_ANY_SLOT => count,
        RULE_ALL_GROUPS => count - 1,
        _ => 0,
    };
    header.unlock_rule = unlock_rule;
    header.commitment = commitment;
    Ok(())
}

/// Parity must be even and leave room for data in a 255-byte codeword.
fn valid_parity(parity: u8) -> bool {
    parity >= 2 && parity.is_multiple_of(2) && parity <= 128
}

fn le_u32(bytes: &[u8]) -> u32 {
    let mut four = [0u8; 4];
    four.copy_from_slice(bytes);
    u32::from_le_bytes(four)
}

/// True when the record has the magic and its CRC matches.
fn looks_valid(raw: &[u8; HEADER_LEN]) -> bool {
    raw[0..4] == MAGIC
        && crc32fast::hash(&raw[..HEADER_BODY_LEN]) == le_u32(&raw[HEADER_BODY_LEN..])
}

/// Draw the header frame as `monob` pixels: the record repeated back to back
/// in 8 x 8 cells, with the leftover bytes zero.
pub(crate) fn draw_frame(raw: &[u8; HEADER_LEN], resolution: Resolution) -> Vec<u8> {
    let layout = Layout::for_header(resolution);
    let mut bits = vec![0u8; layout.capacity()];
    for copy in bits.chunks_exact_mut(HEADER_LEN) {
        copy.copy_from_slice(raw);
    }
    let mut mono = vec![0u8; layout.mono_len()];
    grid::draw(&bits, layout, &mut mono);
    mono
}

/// Look for a header in a `gray` frame. `scratch` is reused between calls.
///
/// Returns the header and its raw bytes from the first copy with the right
/// magic and a valid CRC. `NotAtvVideo` when no copy qualifies.
pub(crate) fn read_frame(
    gray: &[u8],
    resolution: Resolution,
    scratch: &mut Vec<u8>,
) -> Result<(Header, [u8; HEADER_LEN]), AtvError> {
    let layout = Layout::for_header(resolution);
    scratch.resize(layout.capacity(), 0);
    grid::read(gray, layout, scratch);
    find(scratch)
}

/// Scan thresholded frame bytes for the first good copy of the record.
///
/// If no single copy survived (a heavily re-compressed video can damage a
/// few cells in every one), each bit is decided by a vote across all the
/// copies, and the result is accepted only if its CRC is right.
pub(crate) fn find(bits: &[u8]) -> Result<(Header, [u8; HEADER_LEN]), AtvError> {
    let (copies, _) = bits.as_chunks::<HEADER_LEN>();
    for raw in copies {
        if looks_valid(raw) {
            return Header::from_bytes(raw).map(|header| (header, *raw));
        }
    }
    if copies.len() >= 3 {
        let voted = majority(copies);
        if looks_valid(&voted) {
            return Header::from_bytes(&voted).map(|header| (header, voted));
        }
    }
    Err(AtvError::NotAtvVideo)
}

/// For every bit, the value most of the copies agree on.
fn majority(copies: &[[u8; HEADER_LEN]]) -> [u8; HEADER_LEN] {
    let mut voted = [0u8; HEADER_LEN];
    for (position, out) in voted.iter_mut().enumerate() {
        for bit in 0..8 {
            let mask = 0x80u8 >> bit;
            let ones = copies
                .iter()
                .filter(|copy| copy[position] & mask != 0)
                .count();
            if 2 * ones > copies.len() {
                *out |= mask;
            }
        }
    }
    voted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::mono_to_gray;

    fn sample() -> Header {
        Header {
            version: VERSION_3,
            mode: Mode::Robust {
                cell: Cell::C4,
                parity: 32,
            },
            compressed: true,
            encrypted: true,
            password_used: true,
            key_file_used: false,
            recipients: 0,
            signed: false,
            argon_memory_kib: 65_536,
            argon_iterations: 3,
            argon_parallelism: 4,
            salt: [7; 16],
            nonce_prefix: [9; 19],
            slots: 0,
            commitment: [0; 32],
            live: false,
            unlock_rule: 0,
        }
    }

    /// Recompute the CRC after a test has edited a record on purpose.
    fn reseal(raw: &mut [u8; HEADER_LEN]) {
        let crc = crc32fast::hash(&raw[..HEADER_BODY_LEN]);
        raw[HEADER_BODY_LEN..].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn record_round_trips() {
        for header in [sample(), Header::plain(Mode::Lossless)] {
            let raw = header.to_bytes();
            assert_eq!(Header::from_bytes(&raw).unwrap(), header);
        }
    }

    #[test]
    fn record_layout_is_the_documented_one() {
        let raw = sample().to_bytes();
        assert_eq!(&raw[0..4], b"ATV1");
        assert_eq!(raw[4], 3, "version");
        assert_eq!(raw[5], 1, "mode: robust");
        assert_eq!(raw[6], 4, "cell size");
        assert_eq!(raw[7], 0b0111, "flags: compressed, encrypted, password");
        assert_eq!(raw[8], 32, "parity");
        assert_eq!(&raw[9..12], &[0; 3]);
        assert_eq!(&raw[12..16], &65_536u32.to_le_bytes());
        assert_eq!(&raw[16..20], &3u32.to_le_bytes());
        assert_eq!(&raw[20..24], &4u32.to_le_bytes());
        assert_eq!(&raw[24..40], &[7; 16]);
        assert_eq!(&raw[40..59], &[9; 19]);
        assert_eq!(&raw[59..124], &[0; 65]);
        assert_eq!(&raw[124..128], &crc32fast::hash(&raw[..124]).to_le_bytes());
    }

    #[test]
    fn a_flipped_bit_fails_the_crc() {
        let mut raw = sample().to_bytes();
        raw[30] ^= 0x01;
        assert!(matches!(
            Header::from_bytes(&raw),
            Err(AtvError::NotAtvVideo)
        ));
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let mut raw = sample().to_bytes();
        raw[0..4].copy_from_slice(b"ATV2");
        reseal(&mut raw);
        assert!(matches!(
            Header::from_bytes(&raw),
            Err(AtvError::NotAtvVideo)
        ));
    }

    #[test]
    fn a_newer_version_is_reported_as_such() {
        let mut raw = sample().to_bytes();
        raw[4] = 6;
        reseal(&mut raw);
        assert!(matches!(
            Header::from_bytes(&raw),
            Err(AtvError::UnsupportedVersion { version: 6 })
        ));
    }

    #[test]
    fn version_4_carries_recipients_and_a_signature() {
        for mode in [
            Mode::Lossless,
            Mode::Robust {
                cell: Cell::C4,
                parity: 32,
            },
        ] {
            let mut header = Header::plain(mode);
            header.version = VERSION_4;
            header.encrypted = true;
            header.recipients = 3;
            header.signed = true;
            header.salt = [7; 16];
            let raw = header.to_bytes();
            assert_eq!(raw[9], 3);
            assert_eq!(
                raw[7] & (FLAG_RECIPIENTS | FLAG_SIGNED),
                FLAG_RECIPIENTS | FLAG_SIGNED
            );
            assert_eq!(Header::from_bytes(&raw).unwrap(), header);
        }
        // Identities without version 4, or version 4 without identities, are not ATV's.
        let mut header = Header::plain(Mode::Lossless);
        header.signed = true;
        assert!(matches!(
            Header::from_bytes(&header.to_bytes()),
            Err(AtvError::NotAtvVideo)
        ));
        let mut header = Header::plain(Mode::Lossless);
        header.version = VERSION_4;
        assert!(matches!(
            Header::from_bytes(&header.to_bytes()),
            Err(AtvError::NotAtvVideo)
        ));
        // A recipient count without its flag is refused too.
        let mut header = Header::plain(Mode::Lossless);
        header.version = VERSION_4;
        header.encrypted = true;
        header.recipients = 1;
        let mut raw = header.to_bytes();
        raw[7] &= !FLAG_RECIPIENTS;
        reseal(&mut raw);
        assert!(matches!(
            Header::from_bytes(&raw),
            Err(AtvError::NotAtvVideo)
        ));
    }

    #[test]
    fn every_robust_version_is_read_and_new_videos_are_version_3() {
        for version in [VERSION_1, VERSION_2, VERSION_3] {
            let mut raw = sample().to_bytes();
            raw[4] = version;
            reseal(&mut raw);
            assert_eq!(
                Header::from_bytes(&raw).map(|h| h.version).ok(),
                Some(version)
            );
        }
        let robust = Mode::Robust {
            cell: Cell::C8,
            parity: 64,
        };
        assert_eq!(Header::plain(robust).version, VERSION_3);
        assert_eq!(Header::plain(Mode::Lossless).version, VERSION_1);
        // Lossless has no repair, so only version 1 makes sense for it.
        let mut raw = Header::plain(Mode::Lossless).to_bytes();
        raw[4] = VERSION_3;
        reseal(&mut raw);
        assert!(matches!(
            Header::from_bytes(&raw),
            Err(AtvError::NotAtvVideo)
        ));
    }

    #[test]
    fn impossible_field_values_are_rejected() {
        // Lossless with a cell size, Robust with odd parity, encrypted with no secret.
        let edits: [fn(&mut [u8; HEADER_LEN]); 3] = [
            |raw| {
                raw[5] = 0;
                raw[6] = 4;
            },
            |raw| raw[8] = 33,
            |raw| raw[7] = FLAG_ENCRYPTED,
        ];
        for edit in edits {
            let mut raw = sample().to_bytes();
            edit(&mut raw);
            reseal(&mut raw);
            assert!(matches!(
                Header::from_bytes(&raw),
                Err(AtvError::NotAtvVideo)
            ));
        }
    }

    #[test]
    fn header_frame_holds_the_documented_number_of_copies() {
        let raw = sample().to_bytes();
        for (resolution, copies) in [(Resolution::P1080, 31), (Resolution::P2160, 126)] {
            let layout = Layout::for_header(resolution);
            let mono = draw_frame(&raw, resolution);
            let mut bits = vec![0u8; layout.capacity()];
            grid::read(&mono_to_gray(&mono), layout, &mut bits);
            let (chunks, rest) = bits.as_chunks::<HEADER_LEN>();
            assert_eq!(chunks.len(), copies);
            assert!(chunks.iter().all(|chunk| chunk == &raw));
            assert!(rest.iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn header_frame_round_trips_through_pixels() {
        let header = sample();
        let raw = header.to_bytes();
        let mut scratch = Vec::new();
        for resolution in [Resolution::P1080, Resolution::P2160] {
            let gray = mono_to_gray(&draw_frame(&raw, resolution));
            let (found, found_raw) = read_frame(&gray, resolution, &mut scratch).unwrap();
            assert_eq!(found, header);
            assert_eq!(found_raw, raw);
        }
    }

    #[test]
    fn a_later_copy_is_used_when_the_first_ones_are_damaged() {
        let header = sample();
        let raw = header.to_bytes();
        let mut bits = Vec::new();
        for _ in 0..31 {
            bits.extend_from_slice(&raw);
        }
        // Damage the first twenty copies in different places.
        for copy in 0..20 {
            bits[copy * HEADER_LEN + copy * 5] ^= 0xFF;
        }
        let (found, _) = find(&bits).unwrap();
        assert_eq!(found, header);
    }

    #[test]
    fn a_vote_recovers_the_header_when_every_copy_is_damaged() {
        let header = sample();
        let raw = header.to_bytes();
        let mut bits = Vec::new();
        for _ in 0..31 {
            bits.extend_from_slice(&raw);
        }
        // Every copy is damaged, each in a different place.
        for copy in 0..31 {
            bits[copy * HEADER_LEN + copy * 4] ^= 0x81;
            bits[copy * HEADER_LEN + 127 - copy] ^= 0x18;
        }
        let (found, found_raw) = find(&bits).unwrap();
        assert_eq!(found, header);
        assert_eq!(found_raw, raw);
    }

    #[test]
    fn a_frame_with_no_good_copy_is_not_an_atv_video() {
        let raw = sample().to_bytes();
        let mut bits = Vec::new();
        for _ in 0..31 {
            bits.extend_from_slice(&raw);
        }
        // The same bit wrong in every copy: a vote cannot help, the CRC catches it.
        for copy in 0..31 {
            bits[copy * HEADER_LEN + 60] ^= 0x10;
        }
        assert!(matches!(find(&bits), Err(AtvError::NotAtvVideo)));
        assert!(matches!(find(&[0u8; 4050]), Err(AtvError::NotAtvVideo)));
    }

    fn v5_sample() -> Header {
        let mut header = Header::v5(Mode::Lossless);
        header.compressed = true;
        header.encrypted = true;
        header.slots = 2;
        header.recipients = 2;
        header.signed = true;
        header.salt = [7; 16];
        header.nonce_prefix = [9; 19];
        header.commitment = [0xC3; 32];
        header
    }

    #[test]
    fn time_capsule_unlock_rules_round_trip_and_must_fit_the_slots() {
        // Two people and a time lock, both needed.
        let mut combined = v5_sample();
        combined.slots = 3;
        combined.unlock_rule = RULE_ALL_GROUPS;
        let raw = combined.to_bytes();
        assert_eq!(raw[10], RULE_ALL_GROUPS);
        let back = Header::from_bytes(&raw).unwrap();
        assert_eq!(back.recipients, 2);
        assert!(back.time_locked());
        // A password and a time lock.
        let mut password = v5_sample();
        password.slots = 2;
        password.recipients = 0;
        password.password_used = true;
        password.argon_memory_kib = 65_536;
        password.argon_iterations = 3;
        password.argon_parallelism = 4;
        password.unlock_rule = RULE_ALL_GROUPS;
        let back = Header::from_bytes(&password.to_bytes()).unwrap();
        assert_eq!((back.recipients, back.unlock_rule), (0, RULE_ALL_GROUPS));
        // Anyone after the date: one time slot and no secret.
        let mut anyone = v5_sample();
        anyone.slots = 1;
        anyone.recipients = 0;
        anyone.unlock_rule = RULE_TIME_ONLY;
        let back = Header::from_bytes(&anyone.to_bytes()).unwrap();
        assert_eq!((back.recipients, back.unlock_rule), (0, RULE_TIME_ONLY));
        // Rules that don't fit their slots are refused.
        let mut lone = v5_sample();
        lone.slots = 1;
        lone.recipients = 1;
        lone.unlock_rule = RULE_ALL_GROUPS;
        assert!(Header::from_bytes(&lone.to_bytes()).is_err());
        let mut secret = anyone.clone();
        secret.password_used = true;
        secret.argon_memory_kib = 65_536;
        secret.argon_iterations = 3;
        secret.argon_parallelism = 4;
        assert!(Header::from_bytes(&secret.to_bytes()).is_err());
        let mut plain = anyone;
        plain.encrypted = false;
        assert!(Header::from_bytes(&plain.to_bytes()).is_err());
    }

    #[test]
    fn a_live_video_is_never_a_time_capsule() {
        let mut live = v5_sample();
        live.mode = Mode::Robust {
            cell: Cell::C4,
            parity: 32,
        };
        live.live = true;
        let back = Header::from_bytes(&live.to_bytes()).unwrap();
        assert!(back.live && !back.time_locked());
        let mut capsule = live;
        capsule.slots = 3;
        capsule.unlock_rule = RULE_ALL_GROUPS;
        assert!(Header::from_bytes(&capsule.to_bytes()).is_err());
    }

    #[test]
    fn version_5_layout_is_the_documented_one() {
        let header = v5_sample();
        let raw = header.to_bytes();
        assert_eq!(raw[4], 5);
        assert_eq!(
            raw[7],
            FLAG_COMPRESSED | FLAG_ENCRYPTED | FLAG_RECIPIENTS | FLAG_SIGNED | FLAG_INDEXED
        );
        assert_eq!(raw[9], 2, "slot count");
        assert_eq!(raw[10], 0, "unlock rule: any one slot");
        assert_eq!(&raw[59..91], &[0xC3; 32], "key commitment");
        assert_eq!(&raw[91..124], &[0; 33]);
        assert_eq!(Header::from_bytes(&raw).unwrap(), header);

        // A password slot: one slot, no people.
        let mut password = Header::v5(Mode::Lossless);
        password.encrypted = true;
        password.password_used = true;
        password.slots = 1;
        password.argon_memory_kib = 64;
        password.argon_iterations = 1;
        password.argon_parallelism = 1;
        password.salt = [1; 16];
        password.commitment = [2; 32];
        let read = Header::from_bytes(&password.to_bytes()).unwrap();
        assert_eq!(read, password);
        assert_eq!(read.recipients, 0);

        let plain = Header::v5(Mode::Lossless);
        assert_eq!(Header::from_bytes(&plain.to_bytes()).unwrap(), plain);

        // Signed but open to anyone: a public post.
        let mut public = Header::v5(Mode::Lossless);
        public.signed = true;
        assert_eq!(Header::from_bytes(&public.to_bytes()).unwrap(), public);
    }

    #[test]
    fn version_5_refuses_what_its_writer_never_makes() {
        let edits: [fn(&mut [u8; HEADER_LEN]); 12] = [
            |raw| raw[7] |= 1 << 7,          // unknown flag
            |raw| raw[7] &= !FLAG_INDEXED,   // indexed flag missing
            |raw| raw[11] = 1,               // reserved byte
            |raw| raw[100] = 1,              // reserved byte
            |raw| raw[9] = 65,               // too many slots
            |raw| raw[9] = 0,                // count without its flag
            |raw| raw[7] |= FLAG_PASSWORD,   // password with people
            |raw| raw[7] &= !FLAG_ENCRYPTED, // slots but not encrypted
            |raw| raw[12] = 1,               // Argon2 without a password
            |raw| raw[5] = 3,                // unknown mode
            |raw| {
                // plain but with a salt
                raw[7] = FLAG_INDEXED;
                raw[9] = 0;
            },
            |raw| {
                // a password slot must be the only slot
                raw[7] = FLAG_ENCRYPTED | FLAG_PASSWORD | FLAG_RECIPIENTS | FLAG_INDEXED;
                raw[12] = 1;
            },
        ];
        for (number, edit) in edits.iter().enumerate() {
            let mut raw = v5_sample().to_bytes();
            edit(&mut raw);
            reseal(&mut raw);
            assert!(
                matches!(Header::from_bytes(&raw), Err(AtvError::NotAtvVideo)),
                "edit {number}"
            );
        }
        // Reserved values that a newer ATV may use say "newer version".
        for edit in [
            (|raw: &mut [u8; HEADER_LEN]| raw[10] = 3) as fn(&mut [u8; HEADER_LEN]),
            |raw| raw[5] = 2,
        ] {
            let mut raw = v5_sample().to_bytes();
            edit(&mut raw);
            reseal(&mut raw);
            assert!(matches!(
                Header::from_bytes(&raw),
                Err(AtvError::UnsupportedVersion { version: 5 })
            ));
        }
    }

    #[test]
    fn version_4_also_refuses_people_with_a_password_and_too_many_people() {
        let mut header = Header::plain(Mode::Lossless);
        header.version = VERSION_4;
        header.encrypted = true;
        header.recipients = 1;
        let mut raw = header.to_bytes();
        raw[7] |= FLAG_PASSWORD;
        reseal(&mut raw);
        assert!(matches!(
            Header::from_bytes(&raw),
            Err(AtvError::NotAtvVideo)
        ));
        let mut raw = header.to_bytes();
        raw[9] = 65;
        reseal(&mut raw);
        assert!(matches!(
            Header::from_bytes(&raw),
            Err(AtvError::NotAtvVideo)
        ));
    }
}
