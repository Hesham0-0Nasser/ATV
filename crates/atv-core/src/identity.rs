//! Identities (spec 6.5): hybrid post-quantum key pairs that lock a video for
//! people and sign it.
//!
//! An identity is one 32-byte secret, from which four keys are derived with
//! HKDF-SHA256: ML-KEM-1024 and X25519 for locking, ML-DSA-87 and Ed25519 for
//! signing. Every operation uses both halves, so breaking it needs the
//! post-quantum and the classical algorithm broken (owner's decision, 5 Dec 2026).
//!
//! - Locking for people: the video's random file key is wrapped once per
//!   recipient in a stanza (an ephemeral X25519 key, an ML-KEM-1024
//!   ciphertext and the wrapped key). Stanzas name nobody, so the video does
//!   not reveal who can open it.
//! - Signing: a signature block after the body's hash, inside the encryption
//!   when there is one, with the signer's public key and name.
//!
//! Nothing here logs, prints or stores a secret, and no error contains one.

use std::fmt;
use std::io;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::{AeadInOut, KeyInit as _, XChaCha20Poly1305, XNonce};
use ed25519_dalek::Signer as _;
use hkdf::Hkdf;
use ml_dsa::{Keypair as _, MlDsa87};
use ml_kem::{Decapsulate as _, KeyExport as _, MlKem1024};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as XPublic, StaticSecret as XSecret};
use zeroize::Zeroizing;

use crate::crypto::{Key, hex_digit, random_bytes};
use crate::error::AtvError;
use crate::format::header::{HEADER_BODY_LEN, HEADER_LEN};

pub(crate) const SECRET_LEN: usize = 32;
pub(crate) const ID_MAGIC: &str = "ATV-ID-1";
const PUB_MAGIC: &str = "ATV-PUB-1";

const X25519_LEN: usize = 32;
const KEM_KEY_LEN: usize = 1568;
const KEM_CIPHERTEXT_LEN: usize = 1568;
const ED25519_KEY_LEN: usize = 32;
const ED25519_SIGNATURE_LEN: usize = 64;
const DSA_KEY_LEN: usize = 2592;
const DSA_SIGNATURE_LEN: usize = 4627;
const TAG_LEN: usize = 16;

/// A public identity: X25519 | ML-KEM-1024 | Ed25519 | ML-DSA-87 public keys.
pub(crate) const PUBLIC_LEN: usize = X25519_LEN + KEM_KEY_LEN + ED25519_KEY_LEN + DSA_KEY_LEN;
/// One recipient stanza: ephemeral X25519 key | ML-KEM ciphertext | wrapped file key and tag.
pub(crate) const STANZA_LEN: usize = X25519_LEN + KEM_CIPHERTEXT_LEN + SECRET_LEN + TAG_LEN;
/// The longest name, in UTF-8 bytes; the signature block stores it in 64.
pub const MAX_NAME_LEN: usize = 63;
const NAME_FIELD_LEN: usize = MAX_NAME_LEN + 1;
/// The signature block: signer's public identity | name | Ed25519 | ML-DSA-87 signatures.
pub(crate) const SIGNATURE_LEN: usize =
    PUBLIC_LEN + NAME_FIELD_LEN + ED25519_SIGNATURE_LEN + DSA_SIGNATURE_LEN;
/// The most people one video can be locked for (the header stores the count in a byte).
pub const MAX_RECIPIENTS: usize = 64;

const SUBKEY_SALT: &[u8] = b"ATV identity v1";
const WRAP_INFO: &[u8] = b"ATV v1 recipient";
const SIGNATURE_CONTEXT: &[u8] = b"ATV v1 signature";
/// Format 5's label and ML-DSA context: the signature covers the slot block
/// and the file list too (spec 6.6, review point 1).
const SIGNATURE_CONTEXT_V5: &[u8] = b"ATV v5 signature";
/// Context for live videos (spec 5.4d).
const SIGNATURE_CONTEXT_LIVE: &[u8] = b"ATV v5 live signature";

/// Your identity: the secret that opens videos locked for you and signs as you.
/// Kept in an `.atvid` file (see `identity_file`): plain, locked with a
/// passphrase, or sealed by the phone's secure hardware.
#[derive(Clone)]
pub struct Identity {
    name: String,
    secret: Zeroizing<[u8; SECRET_LEN]>,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("name", &self.name)
            .field("secret", &"hidden")
            .finish()
    }
}

/// Someone's public identity, shared as an `.atvpub` file: lock videos for
/// them, and check their signatures.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicIdentity {
    name: String,
    key: Box<[u8; PUBLIC_LEN]>,
}

impl fmt::Debug for PublicIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicIdentity")
            .field("name", &self.name)
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

/// Who signed a video, as its signature block says (checked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signer {
    /// The name the signer gave themselves. Anyone can choose any name:
    /// trust the fingerprint, or a match with someone you already know.
    pub name: String,
    pub fingerprint: String,
    pub public: PublicIdentity,
}

/// The four key pairs of an identity, derived from its secret.
struct Keys {
    x25519: XSecret,
    kem: ml_kem::DecapsulationKey<MlKem1024>,
    ed25519: ed25519_dalek::SigningKey,
    dsa: ml_dsa::SigningKey<MlDsa87>,
}

fn subkey<const N: usize>(
    secret: &[u8; SECRET_LEN],
    label: &[u8],
) -> Result<Zeroizing<[u8; N]>, AtvError> {
    let mut out = Zeroizing::new([0u8; N]);
    Hkdf::<Sha256>::new(Some(SUBKEY_SALT), secret)
        .expand(label, out.as_mut_slice())
        .map_err(|_| AtvError::Io(io::Error::other("key derivation failed")))?;
    Ok(out)
}

impl Identity {
    pub(crate) fn from_secret(name: String, secret: Zeroizing<[u8; SECRET_LEN]>) -> Identity {
        Identity { name, secret }
    }

    /// The 32-byte secret, for the code that stores it.
    pub(crate) fn secret(&self) -> &[u8; SECRET_LEN] {
        &self.secret
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn keys(&self) -> Result<Keys, AtvError> {
        let kem_seed = subkey::<64>(&self.secret, b"ml-kem-1024")?;
        let x25519 = subkey::<32>(&self.secret, b"x25519")?;
        let ed25519 = subkey::<32>(&self.secret, b"ed25519")?;
        let dsa = subkey::<32>(&self.secret, b"ml-dsa-87")?;
        Ok(Keys {
            x25519: XSecret::from(*x25519),
            kem: ml_kem::DecapsulationKey::<MlKem1024>::from_seed(ml_kem::Seed::from(*kem_seed)),
            ed25519: ed25519_dalek::SigningKey::from_bytes(&ed25519),
            dsa: ml_dsa::SigningKey::<MlDsa87>::from_seed(&ml_dsa::Seed::from(*dsa)),
        })
    }

    /// The public identity to share with people.
    pub fn public(&self) -> Result<PublicIdentity, AtvError> {
        let keys = self.keys()?;
        let mut key = Box::new([0u8; PUBLIC_LEN]);
        let (x, rest) = key.split_at_mut(X25519_LEN);
        let (kem, rest) = rest.split_at_mut(KEM_KEY_LEN);
        let (ed, dsa) = rest.split_at_mut(ED25519_KEY_LEN);
        x.copy_from_slice(XPublic::from(&keys.x25519).as_bytes());
        kem.copy_from_slice(&keys.kem.encapsulation_key().to_bytes());
        ed.copy_from_slice(keys.ed25519.verifying_key().as_bytes());
        dsa.copy_from_slice(&keys.dsa.verifying_key().encode());
        Ok(PublicIdentity {
            name: self.name.clone(),
            key,
        })
    }

    /// The text of a plain (format 1) `.atvid` file.
    pub(crate) fn to_text(&self) -> Zeroizing<String> {
        let mut text = Zeroizing::new(String::new());
        text.push_str(ID_MAGIC);
        text.push_str("\nname: ");
        text.push_str(&self.name);
        text.push_str("\nsecret: ");
        for byte in self.secret.iter() {
            text.push(hex_digit(byte >> 4));
            text.push(hex_digit(byte & 0x0F));
        }
        text.push('\n');
        text
    }
}

/// The parts of a public identity, each checked to be a valid key.
struct PublicParts {
    x25519: XPublic,
    kem: ml_kem::EncapsulationKey<MlKem1024>,
    ed25519: ed25519_dalek::VerifyingKey,
    dsa: ml_dsa::VerifyingKey<MlDsa87>,
}

fn parts(key: &[u8; PUBLIC_LEN]) -> Option<PublicParts> {
    let (x, rest) = key.split_at(X25519_LEN);
    let (kem, rest) = rest.split_at(KEM_KEY_LEN);
    let (ed, dsa) = rest.split_at(ED25519_KEY_LEN);
    let x: [u8; X25519_LEN] = x.try_into().ok()?;
    let ed: [u8; ED25519_KEY_LEN] = ed.try_into().ok()?;
    let kem = ml_kem::EncapsulationKey::<MlKem1024>::new(&kem.try_into().ok()?).ok()?;
    Some(PublicParts {
        x25519: XPublic::from(x),
        kem,
        ed25519: ed25519_dalek::VerifyingKey::from_bytes(&ed).ok()?,
        dsa: ml_dsa::VerifyingKey::<MlDsa87>::decode(&dsa.try_into().ok()?),
    })
}

impl PublicIdentity {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A short code to compare by phone or in person: the first 80 bits of
    /// the SHA-256 of the public keys, as `ATV-XXXX-XXXX-XXXX-XXXX-XXXX`.
    /// The name is not part of it, so a changed name keeps the fingerprint.
    pub fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.key.as_slice());
        let mut out = String::from("ATV");
        for group in digest[..10].chunks(2) {
            out.push('-');
            for byte in group {
                out.push(hex_digit(byte >> 4).to_ascii_uppercase());
                out.push(hex_digit(byte & 0x0F).to_ascii_uppercase());
            }
        }
        out
    }

    /// The text of an `.atvpub` file.
    pub fn to_text(&self) -> String {
        format!(
            "{PUB_MAGIC}\nname: {}\nkey: {}\n",
            self.name,
            BASE64.encode(self.key.as_slice())
        )
    }

    /// Read an `.atvpub` file's text, for example pasted into the app.
    pub fn from_text(text: &str) -> Result<PublicIdentity, AtvError> {
        let invalid = || AtvError::invalid("that is not an ATV public identity (.atvpub)");
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        if lines.next() != Some(PUB_MAGIC) {
            return Err(invalid());
        }
        let name = lines
            .next()
            .and_then(|line| line.strip_prefix("name:"))
            .ok_or_else(invalid)?;
        let encoded = lines
            .next()
            .and_then(|line| line.strip_prefix("key:"))
            .ok_or_else(invalid)?;
        if lines.next().is_some() {
            return Err(invalid());
        }
        let name = check_name(name)?;
        let bytes = BASE64.decode(encoded.trim()).map_err(|_| invalid())?;
        let key: Box<[u8; PUBLIC_LEN]> =
            bytes.into_boxed_slice().try_into().map_err(|_| invalid())?;
        if parts(&key).is_none() {
            return Err(invalid());
        }
        Ok(PublicIdentity { name, key })
    }
}

/// A name: trimmed, 1 to 63 bytes of UTF-8, no control characters.
pub(crate) fn check_name(name: &str) -> Result<String, AtvError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AtvError::invalid("an identity needs a name"));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(AtvError::invalid(format!(
            "that name is too long: at most {MAX_NAME_LEN} bytes"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(AtvError::invalid("a name cannot hold control characters"));
    }
    Ok(name.to_string())
}

// ------------------------------------------------------------- recipients

/// The key that wraps the file key in one stanza: HKDF-SHA256 over both
/// shared secrets, bound to the ephemeral key, the recipient's X25519 key
/// and the ML-KEM ciphertext (spec 6.5).
fn wrap_key(
    kem_secret: &[u8],
    x_secret: &[u8],
    ephemeral: &[u8; X25519_LEN],
    recipient_x: &[u8; X25519_LEN],
    ciphertext: &[u8],
) -> Result<Key, AtvError> {
    let mut material = Zeroizing::new(Vec::with_capacity(64));
    material.extend_from_slice(kem_secret);
    material.extend_from_slice(x_secret);
    let mut info = Vec::with_capacity(WRAP_INFO.len() + 2 * X25519_LEN + ciphertext.len());
    info.extend_from_slice(WRAP_INFO);
    info.extend_from_slice(ephemeral);
    info.extend_from_slice(recipient_x);
    info.extend_from_slice(ciphertext);
    let mut key: Key = Zeroizing::new([0u8; SECRET_LEN]);
    Hkdf::<Sha256>::new(None, &material)
        .expand(&info, key.as_mut_slice())
        .map_err(|_| AtvError::Io(io::Error::other("key derivation failed")))?;
    Ok(key)
}

/// Lock `file_key` for each recipient. Returns the stanzas, back to back.
/// `raw` is the finished header, whose first 124 bytes are bound to each one.
pub(crate) fn seal_for(
    recipients: &[PublicIdentity],
    file_key: &Key,
    raw: &[u8; HEADER_LEN],
) -> Result<Vec<u8>, AtvError> {
    let mut block = Vec::with_capacity(recipients.len() * STANZA_LEN);
    for recipient in recipients {
        let unusable = || {
            AtvError::invalid(format!(
                "the public identity of {} is not valid",
                recipient.name
            ))
        };
        let parts = parts(&recipient.key).ok_or_else(unusable)?;
        let ephemeral_seed = Zeroizing::new(random_bytes::<32>()?);
        let ephemeral = XSecret::from(*ephemeral_seed);
        let ephemeral_public = *XPublic::from(&ephemeral).as_bytes();
        let x_shared = ephemeral.diffie_hellman(&parts.x25519);
        if !x_shared.was_contributory() {
            return Err(unusable());
        }
        // ML-KEM encapsulation with 32 fresh random bytes from the system.
        let m = Zeroizing::new(random_bytes::<32>()?);
        let (ciphertext, kem_shared) = parts.kem.encapsulate_deterministic(&ml_kem::B32::from(*m));
        let key = wrap_key(
            &kem_shared,
            x_shared.as_bytes(),
            &ephemeral_public,
            parts.x25519.as_bytes(),
            &ciphertext,
        )?;
        let mut wrapped = Zeroizing::new(**file_key);
        let tag = XChaCha20Poly1305::new_from_slice(key.as_slice())
            .map_err(|_| AtvError::Io(io::Error::other("bad key length")))?
            // The wrap key is new for every stanza, so a fixed nonce is safe.
            .encrypt_inout_detached(
                &XNonce::default(),
                &raw[..HEADER_BODY_LEN],
                InOutBuf::from(wrapped.as_mut_slice()),
            )
            .map_err(|_| AtvError::Io(io::Error::other("encryption failed")))?;
        block.extend_from_slice(&ephemeral_public);
        block.extend_from_slice(&ciphertext);
        block.extend_from_slice(wrapped.as_slice());
        block.extend_from_slice(&tag);
    }
    Ok(block)
}

/// Find the stanza meant for `identity` and unwrap the file key.
/// `NotARecipient` when none is.
pub(crate) fn open_with(
    identity: &Identity,
    block: &[u8],
    raw: &[u8; HEADER_LEN],
) -> Result<Key, AtvError> {
    let keys = identity.keys()?;
    let own_x = *XPublic::from(&keys.x25519).as_bytes();
    for stanza in block.chunks_exact(STANZA_LEN) {
        let (ephemeral, rest) = stanza.split_at(X25519_LEN);
        let (ciphertext, rest) = rest.split_at(KEM_CIPHERTEXT_LEN);
        let (wrapped, tag) = rest.split_at(SECRET_LEN);
        let Ok(ephemeral) = <[u8; X25519_LEN]>::try_from(ephemeral) else {
            continue;
        };
        let x_shared = keys.x25519.diffie_hellman(&XPublic::from(ephemeral));
        if !x_shared.was_contributory() {
            continue;
        }
        let Ok(ciphertext_array) = ciphertext.try_into() else {
            continue;
        };
        // ML-KEM rejects implicitly: a stanza for someone else gives a
        // random secret, and then the tag below does not match.
        let kem_shared = keys.kem.decapsulate(&ciphertext_array);
        let key = wrap_key(
            &kem_shared,
            x_shared.as_bytes(),
            &ephemeral,
            &own_x,
            ciphertext,
        )?;
        let Ok(cipher) = XChaCha20Poly1305::new_from_slice(key.as_slice()) else {
            continue;
        };
        let mut file_key: Key = Zeroizing::new([0u8; SECRET_LEN]);
        file_key.copy_from_slice(wrapped);
        let Ok(tag) = tag.try_into() else {
            continue;
        };
        if cipher
            .decrypt_inout_detached(
                &XNonce::default(),
                &raw[..HEADER_BODY_LEN],
                InOutBuf::from(file_key.as_mut_slice()),
                tag,
            )
            .is_ok()
        {
            return Ok(file_key);
        }
    }
    Err(AtvError::NotARecipient)
}

// ------------------------------------------------------------- signatures

/// What is signed: a label, the header, the digests that tie the rest of the
/// video to it, and the signer's public keys and name as stored in the block.
/// Format 4's digest is the hash of the files; format 5's are the hash of the
/// slot block and the hash of the file list.
fn signed_message(
    label: &[u8],
    raw: &[u8; HEADER_LEN],
    digests: &[u8],
    public: &[u8],
    name_field: &[u8],
) -> Vec<u8> {
    let mut message = Vec::with_capacity(
        label.len() + 1 + HEADER_BODY_LEN + digests.len() + public.len() + name_field.len(),
    );
    message.extend_from_slice(label);
    message.push(0);
    message.extend_from_slice(&raw[..HEADER_BODY_LEN]);
    message.extend_from_slice(digests);
    message.extend_from_slice(public);
    message.extend_from_slice(name_field);
    message
}

/// What a signature is made over: the format's label and its digests.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Signed<'a> {
    /// Format 4: the hash of the files.
    Files(&'a [u8; 32]),
    /// Format 5: the hash of the slot block, then the hash of the file list.
    Indexed {
        slots: &'a [u8; 32],
        index: &'a [u8; 32],
    },
    /// Live (spec 5.4d): the hash of the slot block, the hash of the live
    /// info and setup data, and the Merkle root over the sealed segments.
    #[allow(dead_code)] // live encoder and reader, next part of step 3
    Live {
        slots: &'a [u8; 32],
        info: &'a [u8; 32],
        root: &'a [u8; 32],
    },
}

impl Signed<'_> {
    fn label(&self) -> &'static [u8] {
        match self {
            Signed::Files(_) => SIGNATURE_CONTEXT,
            Signed::Indexed { .. } => SIGNATURE_CONTEXT_V5,
            Signed::Live { .. } => SIGNATURE_CONTEXT_LIVE,
        }
    }

    fn digests(&self) -> Vec<u8> {
        match self {
            Signed::Files(sha256) => sha256.to_vec(),
            Signed::Indexed { slots, index } => [slots.as_slice(), index.as_slice()].concat(),
            Signed::Live { slots, info, root } => {
                [slots.as_slice(), info.as_slice(), root.as_slice()].concat()
            }
        }
    }
}

/// The signature block for a video whose header is `raw` and whose files
/// hash to `sha256`, signed by `identity` with both Ed25519 and ML-DSA-87.
pub(crate) fn sign(
    identity: &Identity,
    raw: &[u8; HEADER_LEN],
    sha256: &[u8; 32],
) -> Result<Vec<u8>, AtvError> {
    sign_over(identity, raw, Signed::Files(sha256), None)
}

/// The signature block for any format. Format 4 signs deterministically, as
/// it always has. Format 5 uses hedged ML-DSA: 32 fresh random bytes mixed
/// into every signature, as FIPS 204 recommends against fault attacks
/// (spec 6.6, review low point). `rnd` fixes those bytes for test vectors.
pub(crate) fn sign_over(
    identity: &Identity,
    raw: &[u8; HEADER_LEN],
    signed: Signed<'_>,
    rnd: Option<[u8; 32]>,
) -> Result<Vec<u8>, AtvError> {
    let keys = identity.keys()?;
    let public = identity.public()?;
    let mut name_field = [0u8; NAME_FIELD_LEN];
    name_field[0] = public.name.len() as u8;
    name_field[1..=public.name.len()].copy_from_slice(public.name.as_bytes());
    let label = signed.label();
    let message = signed_message(
        label,
        raw,
        &signed.digests(),
        public.key.as_slice(),
        &name_field,
    );
    let ed = keys.ed25519.sign(&message);
    let dsa = match signed {
        Signed::Files(_) => keys
            .dsa
            .expanded_key()
            .sign_deterministic(&message, label)
            .map_err(|_| AtvError::Io(io::Error::other("signing failed")))?,
        Signed::Indexed { .. } | Signed::Live { .. } => {
            let rnd = match rnd {
                Some(rnd) => rnd,
                None => random_bytes::<32>()?,
            };
            // FIPS 204 ML-DSA.Sign: the message is 0, the context's length,
            // the context, then the message itself.
            let context_len = [0u8, label.len() as u8];
            keys.dsa
                .expanded_key()
                .sign_internal(&[&context_len, label, &message], &ml_dsa::B32::from(rnd))
        }
    };
    let mut block = Vec::with_capacity(SIGNATURE_LEN);
    block.extend_from_slice(public.key.as_slice());
    block.extend_from_slice(&name_field);
    block.extend_from_slice(&ed.to_bytes());
    block.extend_from_slice(&dsa.encode());
    Ok(block)
}

/// Check a signature block. `BadSignature` unless both signatures are valid
/// for this header and these files.
pub(crate) fn verify(
    block: &[u8],
    raw: &[u8; HEADER_LEN],
    sha256: &[u8; 32],
) -> Result<Signer, AtvError> {
    verify_over(block, raw, Signed::Files(sha256))
}

/// Check a signature block of any format. `BadSignature` unless both
/// signatures are valid for this header and these digests.
pub(crate) fn verify_over(
    block: &[u8],
    raw: &[u8; HEADER_LEN],
    signed: Signed<'_>,
) -> Result<Signer, AtvError> {
    if block.len() != SIGNATURE_LEN {
        return Err(AtvError::BadSignature);
    }
    let (public, rest) = block.split_at(PUBLIC_LEN);
    let (name_field, rest) = rest.split_at(NAME_FIELD_LEN);
    let (ed, dsa) = rest.split_at(ED25519_SIGNATURE_LEN);
    let key: Box<[u8; PUBLIC_LEN]> = public
        .to_vec()
        .into_boxed_slice()
        .try_into()
        .map_err(|_| AtvError::BadSignature)?;
    let parts = parts(&key).ok_or(AtvError::BadSignature)?;
    let name_len = usize::from(name_field[0]);
    if name_len == 0
        || name_len > MAX_NAME_LEN
        || name_field[name_len + 1..].iter().any(|&b| b != 0)
    {
        return Err(AtvError::BadSignature);
    }
    let name = std::str::from_utf8(&name_field[1..=name_len])
        .ok()
        .and_then(|name| check_name(name).ok())
        .ok_or(AtvError::BadSignature)?;
    let label = signed.label();
    let message = signed_message(label, raw, &signed.digests(), public, name_field);
    let ed: [u8; ED25519_SIGNATURE_LEN] = ed.try_into().map_err(|_| AtvError::BadSignature)?;
    let ed_ok = parts
        .ed25519
        .verify_strict(&message, &ed25519_dalek::Signature::from_bytes(&ed))
        .is_ok();
    let dsa_ok = dsa
        .try_into()
        .ok()
        .and_then(|encoded| ml_dsa::Signature::<MlDsa87>::decode(&encoded))
        .is_some_and(|signature| parts.dsa.verify_with_context(&message, label, &signature));
    // Both halves must hold.
    if !(ed_ok && dsa_ok) {
        return Err(AtvError::BadSignature);
    }
    let public = PublicIdentity {
        name: name.clone(),
        key,
    };
    Ok(Signer {
        fingerprint: public.fingerprint(),
        name,
        public,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::header::Header;
    use crate::identity_file::{
        generate_identity, read_identity, read_public_identity, write_public_identity,
    };
    use crate::types::Mode;
    use std::fs;
    use std::path::Path;

    fn new_identity(dir: &Path, name: &str) -> (Identity, PublicIdentity) {
        let path = dir.join(format!("{name}.atvid"));
        let public = generate_identity(&path, name).unwrap();
        (read_identity(&path).unwrap(), public)
    }

    fn raw_header() -> [u8; HEADER_LEN] {
        let mut header = Header::plain(Mode::Lossless);
        header.version = crate::format::header::VERSION_4;
        header.encrypted = true;
        header.recipients = 2;
        header.salt = [3; 16];
        header.to_bytes()
    }

    #[test]
    fn the_sizes_are_the_standard_ones() {
        let dir = tempfile::tempdir().unwrap();
        let (identity, public) = new_identity(dir.path(), "Sizes");
        let keys = identity.keys().unwrap();
        assert_eq!(keys.kem.encapsulation_key().to_bytes().len(), KEM_KEY_LEN);
        assert_eq!(keys.dsa.verifying_key().encode().len(), DSA_KEY_LEN);
        assert_eq!(public.key.len(), PUBLIC_LEN);
        let block = seal_for(
            std::slice::from_ref(&public),
            &Zeroizing::new([1; 32]),
            &raw_header(),
        )
        .unwrap();
        assert_eq!(block.len(), STANZA_LEN);
        let signature = sign(&identity, &raw_header(), &[5; 32]).unwrap();
        assert_eq!(signature.len(), SIGNATURE_LEN);
    }

    #[test]
    fn identities_and_public_files_round_trip_and_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("me.atvid");
        let public = generate_identity(&path, "  Hesham Nasser  ").unwrap();
        assert_eq!(public.name(), "Hesham Nasser");
        let identity = read_identity(&path).unwrap();
        assert_eq!(
            identity.public().unwrap(),
            public,
            "the same keys come back"
        );
        assert!(generate_identity(&path, "Other").is_err(), "never replaced");

        let fingerprint = public.fingerprint();
        assert_eq!(fingerprint.len(), "ATV-XXXX-XXXX-XXXX-XXXX-XXXX".len());
        let pub_path = dir.path().join("me.atvpub");
        write_public_identity(&pub_path, &public).unwrap();
        let read_back = read_public_identity(&pub_path).unwrap();
        assert_eq!(read_back, public);
        assert_eq!(read_back.fingerprint(), fingerprint);
        assert!(write_public_identity(&pub_path, &public).is_err());
        // The secret never shows in debug output.
        assert!(!format!("{identity:?}").contains(&fs::read_to_string(&path).unwrap()[30..60]));
    }

    #[test]
    fn bad_names_and_bad_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(generate_identity(&dir.path().join("a.atvid"), "   ").is_err());
        assert!(generate_identity(&dir.path().join("b.atvid"), &"x".repeat(64)).is_err());
        assert!(generate_identity(&dir.path().join("c.atvid"), "line\nbreak").is_err());
        assert!(PublicIdentity::from_text("ATV-PUB-1\nname: x\nkey: AAAA\n").is_err());
        assert!(PublicIdentity::from_text("hello").is_err());
        let not_id = dir.path().join("d.atvid");
        fs::write(&not_id, "ATV-KEY-1\n00\n").unwrap();
        assert!(read_identity(&not_id).is_err());
    }

    #[test]
    fn every_recipient_and_only_they_can_open() {
        let dir = tempfile::tempdir().unwrap();
        let (alice, alice_pub) = new_identity(dir.path(), "Alice");
        let (bob, bob_pub) = new_identity(dir.path(), "Bob");
        let (eve, _) = new_identity(dir.path(), "Eve");
        let raw = raw_header();
        let file_key: Key = Zeroizing::new(random_bytes().unwrap());
        let block = seal_for(&[alice_pub, bob_pub], &file_key, &raw).unwrap();
        assert_eq!(block.len(), 2 * STANZA_LEN);
        assert_eq!(*open_with(&alice, &block, &raw).unwrap(), *file_key);
        assert_eq!(*open_with(&bob, &block, &raw).unwrap(), *file_key);
        assert!(matches!(
            open_with(&eve, &block, &raw),
            Err(AtvError::NotARecipient)
        ));

        // A changed header, or a changed stanza, unlocks nothing.
        let mut other_raw = raw;
        other_raw[30] ^= 1;
        assert!(matches!(
            open_with(&alice, &block, &other_raw),
            Err(AtvError::NotARecipient)
        ));
        for position in [5, X25519_LEN + 700, STANZA_LEN - 3] {
            let mut damaged = block.clone();
            damaged[position] ^= 0x40;
            assert!(matches!(
                open_with(&alice, &damaged, &raw),
                Err(AtvError::NotARecipient)
            ));
        }
        // The same people locked twice give different stanzas (fresh randomness).
        let again = seal_for(&[alice.public().unwrap()], &file_key, &raw).unwrap();
        assert_ne!(again[..STANZA_LEN], block[..STANZA_LEN]);
    }

    #[test]
    fn signatures_hold_only_for_the_signed_video() {
        let dir = tempfile::tempdir().unwrap();
        let (signer, public) = new_identity(dir.path(), "Signer");
        let raw = raw_header();
        let sha = [9u8; 32];
        let block = sign(&signer, &raw, &sha).unwrap();
        let checked = verify(&block, &raw, &sha).unwrap();
        assert_eq!(checked.name, "Signer");
        assert_eq!(checked.fingerprint, public.fingerprint());
        assert_eq!(checked.public, public);

        // Other files, another header, or any changed byte: refused.
        assert!(matches!(
            verify(&block, &raw, &[8; 32]),
            Err(AtvError::BadSignature)
        ));
        let mut other_raw = raw;
        other_raw[40] ^= 1;
        assert!(matches!(
            verify(&block, &other_raw, &sha),
            Err(AtvError::BadSignature)
        ));
        // Each region: signer keys, name, Ed25519, ML-DSA.
        for position in [
            10,
            PUBLIC_LEN + 2,
            PUBLIC_LEN + NAME_FIELD_LEN + 5,
            SIGNATURE_LEN - 10,
        ] {
            let mut forged = block.clone();
            forged[position] ^= 0x01;
            assert!(
                matches!(verify(&forged, &raw, &sha), Err(AtvError::BadSignature)),
                "{position}"
            );
        }
        // Someone else's keys with the signer's signatures: refused.
        let (_, other) = new_identity(dir.path(), "Mallory");
        let mut swapped = block.clone();
        swapped[..PUBLIC_LEN].copy_from_slice(other.key.as_slice());
        assert!(matches!(
            verify(&swapped, &raw, &sha),
            Err(AtvError::BadSignature)
        ));
        assert!(matches!(
            verify(&block[1..], &raw, &sha),
            Err(AtvError::BadSignature)
        ));
    }
}
