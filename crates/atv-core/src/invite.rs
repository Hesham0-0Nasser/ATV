//! Invites (social v1): a person's public identity as a link, an animated
//! QR code or a file, so others can add them as a contact in one step.
//!
//! All three carry the same bytes, the **public bundle**:
//!
//! | Field | Size | Notes |
//! |---|---|---|
//! | Magic `ATVP` and version 1 | 5 B | an ATV public bundle |
//! | Flags | 1 B | reserved, 0 |
//! | Name | 1 + up to 63 B | UTF-8, length first |
//! | Public keys | 4,224 B | X25519, ML-KEM-1024, Ed25519, ML-DSA-87 |
//! | Extensions | 0 B in v1 | tag (1 B), length (2 B, big-endian), value; the inbox address goes here later |
//!
//! - **Link:** `<base>#1.<payload>`, where the payload is the bundle and
//!   the first 4 bytes of its SHA-256, in base64url without padding. The
//!   payload sits after the `#`, so a web page at `<base>` never receives it.
//!   A cut or damaged link fails its checksum and adds nothing.
//! - **Animated QR code:** the bundle split into parts of about 1.1 KB, each
//!   `ATVQ`, version, part number, part count and the first 8 bytes of the
//!   bundle's SHA-256, then the data. Parts of two different codes never mix.
//! - **File:** the `.atvpub` text file, unchanged.
//!
//! The contact ID is the whole SHA-256 of the four public keys, the hash the
//! fingerprint is cut from: the same on every device, and unchanged by a new name.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use crate::error::AtvError;
use crate::identity::{PUBLIC_LEN, PublicIdentity, check_name};

const BUNDLE_MAGIC: &[u8; 4] = b"ATVP";
const BUNDLE_VERSION: u8 = 1;
/// The link format version, written before the payload as `1.`.
const LINK_VERSION: &str = "1";
const CHECKSUM_LEN: usize = 4;
const QR_MAGIC: &[u8; 4] = b"ATVQ";
const QR_VERSION: u8 = 1;
const QR_HASH_LEN: usize = 8;
const QR_HEAD_LEN: usize = QR_MAGIC.len() + 3 + QR_HASH_LEN;
/// Data bytes per QR part: with the 15-byte head, one part fits a version 25
/// code at error correction L (1,269 bytes) with room to spare.
pub const QR_PART_DATA: usize = 1100;
/// A bundle larger than this is refused: v1 bundles are about 4.3 KB, and
/// extensions are small.
const MAX_BUNDLE_LEN: usize = 16 * 1024;

/// Where an invite link points when no web page is set up: opens ATV directly.
pub const APP_LINK_BASE: &str = "atv://i";

/// The stable ID of a person's keys: the SHA-256 of their four public keys,
/// as 64 lower-case hex digits. Contacts are kept by it, never by name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContactId(String);

impl ContactId {
    pub fn of(public: &PublicIdentity) -> ContactId {
        ContactId(hex(&Sha256::digest(key_bytes(public))))
    }

    /// Read an ID as written by [`ContactId::as_str`].
    pub fn parse(text: &str) -> Option<ContactId> {
        let text = text.trim();
        (text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| ContactId(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ContactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A person's invite: their public identity and the bundle that carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    public: PublicIdentity,
    bundle: Vec<u8>,
}

/// Why an invite could not be read, in words for the person.
fn damaged() -> AtvError {
    AtvError::invalid(
        "this invite link is damaged or cut short; ask for their .atvpub file instead",
    )
}

fn not_invite() -> AtvError {
    AtvError::invalid("that is not an ATV invite link, code or public file")
}

impl Invite {
    /// The invite for a public identity, with no extensions.
    pub fn new(public: &PublicIdentity) -> Invite {
        let name = public.name().as_bytes();
        let key = key_bytes(public);
        let mut bundle = Vec::with_capacity(6 + 1 + name.len() + key.len());
        bundle.extend_from_slice(BUNDLE_MAGIC);
        bundle.push(BUNDLE_VERSION);
        bundle.push(0); // flags
        // check_name keeps names at 63 bytes or less.
        bundle.push(name.len() as u8);
        bundle.extend_from_slice(name);
        bundle.extend_from_slice(&key);
        Invite {
            public: public.clone(),
            bundle,
        }
    }

    /// Read a bundle's bytes (from a file, a link or a finished QR code).
    pub fn from_bundle(bundle: &[u8]) -> Result<Invite, AtvError> {
        if bundle.len() > MAX_BUNDLE_LEN || !bundle.starts_with(BUNDLE_MAGIC) {
            return Err(not_invite());
        }
        let rest = &bundle[BUNDLE_MAGIC.len()..];
        let (&version, rest) = rest.split_first().ok_or_else(not_invite)?;
        if version != BUNDLE_VERSION {
            return Err(AtvError::invalid(
                "this invite was made by a newer version of ATV: update ATV to add this person",
            ));
        }
        let (_flags, rest) = rest.split_first().ok_or_else(not_invite)?;
        let (&name_len, rest) = rest.split_first().ok_or_else(not_invite)?;
        let name_len = usize::from(name_len);
        if rest.len() < name_len + PUBLIC_LEN {
            return Err(not_invite());
        }
        let (name, rest) = rest.split_at(name_len);
        let (key, mut extensions) = rest.split_at(PUBLIC_LEN);
        // Extensions: skipped in v1, but they must be well formed.
        while !extensions.is_empty() {
            if extensions.len() < 3 {
                return Err(not_invite());
            }
            let len = usize::from(u16::from_be_bytes([extensions[1], extensions[2]]));
            extensions = extensions.get(3 + len..).ok_or_else(not_invite)?;
        }
        let name = std::str::from_utf8(name).map_err(|_| not_invite())?;
        let name = check_name(name)?;
        let text = format!("ATV-PUB-1\nname: {name}\nkey: {}\n", STANDARD.encode(key));
        let public = PublicIdentity::from_text(&text).map_err(|_| not_invite())?;
        Ok(Invite {
            public,
            bundle: bundle.to_vec(),
        })
    }

    /// Read whatever the person pasted or opened: an invite link (web or
    /// `atv://`), the bare `1.` payload, or the text of an `.atvpub` file.
    pub fn parse(text: &str) -> Result<Invite, AtvError> {
        let text = text.trim();
        if text.starts_with("ATV-PUB-1") {
            return Ok(Invite::new(&PublicIdentity::from_text(text)?));
        }
        let fragment = match text.split_once('#') {
            Some((_, fragment)) => fragment,
            None => text,
        };
        let Some((version, payload)) = fragment.split_once('.') else {
            return Err(if text.contains("://") {
                damaged()
            } else {
                not_invite()
            });
        };
        if version != LINK_VERSION {
            return Err(
                if version.bytes().all(|b| b.is_ascii_digit()) && !version.is_empty() {
                    AtvError::invalid(
                        "this invite was made by a newer version of ATV: update ATV to add this person",
                    )
                } else {
                    not_invite()
                },
            );
        }
        // Chat apps can wrap or pad a long link: ignore white space inside it.
        let payload: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| damaged())?;
        if bytes.len() <= CHECKSUM_LEN {
            return Err(damaged());
        }
        let (bundle, checksum) = bytes.split_at(bytes.len() - CHECKSUM_LEN);
        if Sha256::digest(bundle)[..CHECKSUM_LEN] != *checksum {
            return Err(damaged());
        }
        Invite::from_bundle(bundle).map_err(|error| {
            if bundle.starts_with(BUNDLE_MAGIC) {
                error
            } else {
                damaged()
            }
        })
    }

    pub fn public(&self) -> &PublicIdentity {
        &self.public
    }

    /// The name the person gave themselves. Anyone can choose any name.
    pub fn name(&self) -> &str {
        self.public.name()
    }

    pub fn fingerprint(&self) -> String {
        self.public.fingerprint()
    }

    pub fn contact_id(&self) -> ContactId {
        ContactId::of(&self.public)
    }

    pub fn bundle(&self) -> &[u8] {
        &self.bundle
    }

    /// The link: `<base>#1.<payload>`. `base` is a web page that opens ATV
    /// (for example `https://example.com/i`) or [`APP_LINK_BASE`].
    pub fn link(&self, base: &str) -> String {
        let mut bytes = self.bundle.clone();
        bytes.extend_from_slice(&Sha256::digest(&self.bundle)[..CHECKSUM_LEN]);
        format!(
            "{}#{LINK_VERSION}.{}",
            base.trim_end_matches('#'),
            URL_SAFE_NO_PAD.encode(bytes)
        )
    }

    /// The parts of the animated QR code, each the content of one code,
    /// shown in a loop (about 4 a second).
    pub fn qr_parts(&self) -> Vec<Vec<u8>> {
        let hash = Sha256::digest(&self.bundle);
        let chunks: Vec<&[u8]> = self.bundle.chunks(QR_PART_DATA).collect();
        let count = chunks.len() as u8;
        chunks
            .iter()
            .enumerate()
            .map(|(index, data)| {
                let mut part = Vec::with_capacity(QR_HEAD_LEN + data.len());
                part.extend_from_slice(QR_MAGIC);
                part.push(QR_VERSION);
                part.push(index as u8);
                part.push(count);
                part.extend_from_slice(&hash[..QR_HASH_LEN]);
                part.extend_from_slice(data);
                part
            })
            .collect()
    }
}

/// Where a scan of an animated invite code stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanProgress {
    /// `got` of `of` parts read ("Reading code · 2 of 4").
    Reading { got: usize, of: usize },
    /// Every part read and checked.
    Done(Box<Invite>),
}

/// Puts the parts of an animated invite code back together, in any order,
/// as the camera reads them. A part from another code starts over.
#[derive(Debug, Default, Clone)]
pub struct InviteScanner {
    hash: Option<[u8; QR_HASH_LEN]>,
    parts: Vec<Option<Vec<u8>>>,
}

impl InviteScanner {
    pub fn new() -> InviteScanner {
        InviteScanner::default()
    }

    /// Add what one QR code holds. Codes that are not ATV invite parts are
    /// an error the camera can ignore; an invite link in a plain QR code is
    /// read whole.
    pub fn push(&mut self, content: &[u8]) -> Result<ScanProgress, AtvError> {
        if !content.starts_with(QR_MAGIC) {
            let text = std::str::from_utf8(content).map_err(|_| not_invite())?;
            return Ok(ScanProgress::Done(Box::new(Invite::parse(text)?)));
        }
        if content.len() <= QR_HEAD_LEN {
            return Err(not_invite());
        }
        if content[4] != QR_VERSION {
            return Err(AtvError::invalid(
                "this code was made by a newer version of ATV: update ATV to scan it",
            ));
        }
        let index = usize::from(content[5]);
        let count = usize::from(content[6]);
        if count == 0 || index >= count {
            return Err(not_invite());
        }
        let mut hash = [0u8; QR_HASH_LEN];
        hash.copy_from_slice(&content[7..QR_HEAD_LEN]);
        if self.hash != Some(hash) || self.parts.len() != count {
            self.hash = Some(hash);
            self.parts = vec![None; count];
        }
        self.parts[index] = Some(content[QR_HEAD_LEN..].to_vec());
        let got = self.parts.iter().filter(|part| part.is_some()).count();
        if got < count {
            return Ok(ScanProgress::Reading { got, of: count });
        }
        let bundle: Vec<u8> = self.parts.iter().flatten().flatten().copied().collect();
        if Sha256::digest(&bundle)[..QR_HASH_LEN] != hash {
            // A misread part: start again.
            self.hash = None;
            self.parts.clear();
            return Err(AtvError::invalid(
                "the code was not read cleanly; hold steady and try again",
            ));
        }
        Ok(ScanProgress::Done(Box::new(Invite::from_bundle(&bundle)?)))
    }
}

/// The four public keys, as the `.atvpub` file stores them.
fn key_bytes(public: &PublicIdentity) -> Vec<u8> {
    public
        .to_text()
        .lines()
        .find_map(|line| line.strip_prefix("key: "))
        .and_then(|key| STANDARD.decode(key.trim()).ok())
        .unwrap_or_default()
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0F)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use zeroize::Zeroizing;

    fn person(name: &str, byte: u8) -> PublicIdentity {
        Identity::from_secret(name.to_string(), Zeroizing::new([byte; 32]))
            .public()
            .unwrap()
    }

    #[test]
    fn a_link_carries_the_name_and_keys_and_comes_back_the_same() {
        let bob = person("Bob", 7);
        let invite = Invite::new(&bob);
        assert_eq!(invite.bundle().len(), 6 + 1 + 3 + PUBLIC_LEN);
        let link = invite.link("https://example.com/i");
        assert!(link.starts_with("https://example.com/i#1."));
        // About 5,800 characters, as the spec says.
        assert!((5600..6000).contains(&link.len()), "{}", link.len());
        let back = Invite::parse(&link).unwrap();
        assert_eq!(back.public(), &bob);
        assert_eq!(back, invite);
        // The app link and the bare payload read the same.
        assert_eq!(Invite::parse(&invite.link(APP_LINK_BASE)).unwrap(), invite);
        let bare = link.split_once('#').unwrap().1;
        assert_eq!(Invite::parse(bare).unwrap(), invite);
    }

    #[test]
    fn a_wrapped_link_still_reads() {
        let invite = Invite::new(&person("Bob", 7));
        let link = invite.link(APP_LINK_BASE);
        let wrapped: String = link
            .chars()
            .enumerate()
            .flat_map(|(i, c)| {
                if i > 20 && i % 80 == 0 {
                    vec!['\n', c]
                } else {
                    vec![c]
                }
            })
            .collect();
        assert_eq!(Invite::parse(&wrapped).unwrap(), invite);
    }

    #[test]
    fn a_cut_or_changed_link_adds_nothing() {
        let link = Invite::new(&person("Bob", 7)).link(APP_LINK_BASE);
        let cut = &link[..link.len() - 300];
        let error = Invite::parse(cut).unwrap_err().to_string();
        assert!(error.contains("damaged or cut short"), "{error}");
        let mut changed = link.clone().into_bytes();
        let middle = changed.len() / 2;
        changed[middle] = if changed[middle] == b'A' { b'B' } else { b'A' };
        let error = Invite::parse(std::str::from_utf8(&changed).unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("damaged or cut short"), "{error}");
        assert!(Invite::parse("hello").is_err());
        assert!(Invite::parse("https://example.com/i").is_err());
    }

    #[test]
    fn a_newer_link_asks_for_an_update() {
        let link = Invite::new(&person("Bob", 7)).link(APP_LINK_BASE);
        let newer = link.replace("#1.", "#2.");
        let error = Invite::parse(&newer).unwrap_err().to_string();
        assert!(error.contains("newer version"), "{error}");
    }

    #[test]
    fn a_public_file_reads_as_an_invite() {
        let bob = person("Bob", 7);
        let invite = Invite::parse(&bob.to_text()).unwrap();
        assert_eq!(invite.public(), &bob);
        assert_eq!(invite, Invite::new(&bob));
    }

    #[test]
    fn unknown_extensions_are_skipped_and_broken_ones_refused() {
        let bob = person("Bob", 7);
        let mut bundle = Invite::new(&bob).bundle().to_vec();
        bundle.extend_from_slice(&[9, 0, 3, b'a', b'b', b'c']);
        assert_eq!(Invite::from_bundle(&bundle).unwrap().public(), &bob);
        bundle.extend_from_slice(&[9, 0, 9, b'x']);
        assert!(Invite::from_bundle(&bundle).is_err());
    }

    #[test]
    fn the_contact_id_is_the_hash_the_fingerprint_is_cut_from() {
        let bob = person("Bob", 7);
        let id = ContactId::of(&bob);
        let fingerprint: String = bob.fingerprint().replace(['-'], "")[3..].to_lowercase();
        assert!(id.as_str().starts_with(&fingerprint));
        // A new name keeps the ID.
        let renamed = Identity::from_secret("Robert".to_string(), Zeroizing::new([7; 32]))
            .public()
            .unwrap();
        assert_eq!(ContactId::of(&renamed), id);
        assert_ne!(ContactId::of(&person("Bob", 8)), id);
        assert_eq!(ContactId::parse(id.as_str()), Some(id));
        assert_eq!(ContactId::parse("xyz"), None);
    }

    #[test]
    fn the_animated_code_reads_back_in_any_order() {
        let invite = Invite::new(&person("Bob", 7));
        let parts = invite.qr_parts();
        assert_eq!(parts.len(), 4);
        assert!(
            parts
                .iter()
                .all(|part| part.len() <= QR_HEAD_LEN + QR_PART_DATA)
        );
        let mut scanner = InviteScanner::new();
        assert_eq!(
            scanner.push(&parts[2]).unwrap(),
            ScanProgress::Reading { got: 1, of: 4 }
        );
        // The same part twice counts once.
        assert_eq!(
            scanner.push(&parts[2]).unwrap(),
            ScanProgress::Reading { got: 1, of: 4 }
        );
        scanner.push(&parts[0]).unwrap();
        scanner.push(&parts[3]).unwrap();
        match scanner.push(&parts[1]).unwrap() {
            ScanProgress::Done(done) => assert_eq!(*done, invite),
            other => panic!("not finished: {other:?}"),
        }
    }

    #[test]
    fn parts_of_two_codes_never_mix() {
        let bob = Invite::new(&person("Bob", 7)).qr_parts();
        let eve = Invite::new(&person("Eve", 9)).qr_parts();
        let mut scanner = InviteScanner::new();
        scanner.push(&bob[0]).unwrap();
        scanner.push(&bob[1]).unwrap();
        // Eve's code starts over.
        assert_eq!(
            scanner.push(&eve[2]).unwrap(),
            ScanProgress::Reading { got: 1, of: 4 }
        );
        scanner.push(&eve[0]).unwrap();
        scanner.push(&eve[1]).unwrap();
        match scanner.push(&eve[3]).unwrap() {
            ScanProgress::Done(done) => assert_eq!(done.name(), "Eve"),
            other => panic!("not finished: {other:?}"),
        }
    }

    #[test]
    fn a_plain_qr_code_with_a_link_reads_whole() {
        let invite = Invite::new(&person("Bob", 7));
        let link = invite.link(APP_LINK_BASE);
        let mut scanner = InviteScanner::new();
        assert_eq!(
            scanner.push(link.as_bytes()).unwrap(),
            ScanProgress::Done(Box::new(invite))
        );
        assert!(scanner.push(b"https://example.com").is_err());
    }
}
