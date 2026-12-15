//! Where an identity's secret is kept: the `.atvid` file (spec 6.5.4).
//!
//! - Format 1 (`ATV-ID-1`, ATV 0.2): the name and the secret in plain text.
//!   Still read and still written for people who choose no passphrase.
//! - Format 2 (`ATV-ID-2`): the name and the fingerprint stay readable, so
//!   the app can show whose identity it is, and the secret is locked:
//!   - `lock: passphrase` (computers): Argon2id over the passphrase (the same
//!     settings as video passwords: 64 MiB, 3 passes, 4 lanes), then
//!     XChaCha20-Poly1305 over the secret. Every line above the secret is
//!     authenticated, so the name, fingerprint and settings cannot be changed.
//!   - `lock: device` (phones): the secret sealed by the phone's secure
//!     hardware (Android Keystore, iPhone Secure Enclave), which only opens
//!     it after Face ID, a fingerprint or the device code. Such a file opens
//!     on that phone only, so a passphrase-locked backup is the way to move it.
//!
//! A forgotten passphrase cannot be recovered: nobody, ATV included, can open
//! the file without it. That is why the passphrase is optional.
//!
//! Files are written readable by their owner only: mode 0600 on macOS and
//! Linux, and on Windows an access list that names only the current user.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::{AeadInOut, KeyInit as _, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::crypto::{
    ArgonSettings, Key, SecretString, argon2id, hex_digit, hex_value, password_strength,
    random_bytes,
};
use crate::error::AtvError;
use crate::identity::{ID_MAGIC, Identity, PublicIdentity, SECRET_LEN, check_name};

const ID2_MAGIC: &str = "ATV-ID-2";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
/// The key that locks the secret comes from the Argon2id output through
/// HKDF with this label, so it can never equal a video's password key.
const FILE_KEY_INFO: &[u8] = b"ATV identity file v2";
/// The biggest `.atvid` or `.atvpub` file read (the biggest real one is under 7 KB).
const MAX_FILE_LEN: u64 = 16 * 1024;
/// The biggest sealed secret a device keystore may hand back.
const MAX_SEALED_LEN: usize = 4096;

/// How an identity file keeps its secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityLock {
    /// Not locked (format 1): anyone with the file can use it.
    Open,
    /// Locked with a passphrase (format 2, computers).
    Passphrase,
    /// Sealed by this phone's secure hardware (format 2, phones).
    Device,
}

/// What an identity file says about itself, read without opening its secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityFileInfo {
    pub name: String,
    /// The fingerprint of the identity's public keys. For a locked file it is
    /// the one written in the file, checked again when it is unlocked.
    pub fingerprint: String,
    pub lock: IdentityLock,
}

/// A phone's secure key storage: the Android Keystore, or the iPhone's
/// Secure Enclave with its Keychain. The app supplies it (see the GUI's
/// `keystore` module); this crate only stores what it returns.
///
/// The key that seals must live in the secure hardware, never leave it, and
/// open only after the person unlocks (Face ID, fingerprint or device code).
pub trait DeviceKeystore {
    /// Seal the 32-byte identity secret. May ask the person to unlock.
    fn seal(&self, secret: &[u8]) -> Result<Vec<u8>, AtvError>;
    /// Open what `seal` returned. Asks the person to unlock.
    fn open(&self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, AtvError>;
}

/// How to keep the secret when writing an identity file.
#[derive(Clone, Copy)]
pub enum LockWith<'a> {
    /// No lock (format 1). Anyone with the file can use it.
    Nothing,
    /// A passphrase. It must be hard to guess (zxcvbn score 4, like a
    /// video's only password), because it alone protects a copied file.
    Passphrase(&'a SecretString),
    /// This phone's secure hardware.
    Device(&'a dyn DeviceKeystore),
}

impl fmt::Debug for LockWith<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LockWith::Nothing => "Nothing",
            LockWith::Passphrase(_) => "Passphrase(hidden)",
            LockWith::Device(_) => "Device",
        })
    }
}

// ------------------------------------------------------------- public API

/// Create a new identity named `name` and save it to `path`, not locked
/// (format 1). Returns its public identity to share.
pub fn generate_identity(path: &Path, name: &str) -> Result<PublicIdentity, AtvError> {
    create_identity(path, name, LockWith::Nothing)
}

/// Create a new identity named `name` and save it to `path` (never
/// replaced), kept as `lock` says. Returns its public identity to share.
pub fn create_identity(
    path: &Path,
    name: &str,
    lock: LockWith<'_>,
) -> Result<PublicIdentity, AtvError> {
    let identity = Identity::from_secret(check_name(name)?, Zeroizing::new(random_bytes()?));
    let public = identity.public()?;
    let text = identity_text(&identity, lock)?;
    write_private_new(path, &text, "an identity")?;
    Ok(public)
}

/// Save `identity` to a new file at `path` (never replaced), kept as `lock`
/// says. For a backup, or to move an identity to or from a phone.
pub fn write_identity(
    path: &Path,
    identity: &Identity,
    lock: LockWith<'_>,
) -> Result<(), AtvError> {
    let text = identity_text(identity, lock)?;
    write_private_new(path, &text, "an identity")
}

/// Change how the identity file at `path` keeps its secret: add, change or
/// remove its passphrase, or seal it on this phone. `identity` must be the
/// one already in the file (unlocked first, which proves the person may).
/// The file is replaced in one step, so a crash leaves the old or the new
/// file, never half of one. The new file is readable by its owner only.
pub fn relock_identity(
    path: &Path,
    identity: &Identity,
    lock: LockWith<'_>,
) -> Result<(), AtvError> {
    let current = inspect_identity(path)?;
    if current.fingerprint != identity.public()?.fingerprint() {
        return Err(AtvError::invalid(format!(
            "{} holds a different identity; it was not changed",
            path.display()
        )));
    }
    let text = identity_text(identity, lock)?;
    replace_private(path, &text)
}

/// Read an identity file's name, fingerprint and lock, without its secret.
pub fn inspect_identity(path: &Path) -> Result<IdentityFileInfo, AtvError> {
    let text = read_small(path, "an ATV identity (.atvid)")?;
    match parse(&text).ok_or_else(|| not_identity(path))? {
        Parsed::Open(identity) => Ok(IdentityFileInfo {
            fingerprint: identity.public()?.fingerprint(),
            name: identity.name().to_string(),
            lock: IdentityLock::Open,
        }),
        Parsed::Passphrase(locked) => Ok(IdentityFileInfo {
            name: locked.name,
            fingerprint: locked.fingerprint,
            lock: IdentityLock::Passphrase,
        }),
        Parsed::Device(sealed) => Ok(IdentityFileInfo {
            name: sealed.name,
            fingerprint: sealed.fingerprint,
            lock: IdentityLock::Device,
        }),
    }
}

/// Read an identity that is not locked. `IdentityLocked` when it has a
/// passphrase (use [`unlock_identity`]) or is sealed on a phone (use
/// [`open_identity_on_device`]).
pub fn read_identity(path: &Path) -> Result<Identity, AtvError> {
    let text = read_small(path, "an ATV identity (.atvid)")?;
    match parse(&text).ok_or_else(|| not_identity(path))? {
        Parsed::Open(identity) => Ok(identity),
        Parsed::Passphrase(_) | Parsed::Device(_) => Err(AtvError::IdentityLocked),
    }
}

/// Unlock an identity with its passphrase. A file without a passphrase opens
/// as it is. `WrongPassphrase` when the passphrase does not match.
pub fn unlock_identity(path: &Path, passphrase: &SecretString) -> Result<Identity, AtvError> {
    let text = read_small(path, "an ATV identity (.atvid)")?;
    match parse(&text).ok_or_else(|| not_identity(path))? {
        Parsed::Open(identity) => Ok(identity),
        Parsed::Passphrase(locked) => locked.unlock(passphrase),
        Parsed::Device(_) => Err(AtvError::invalid(
            "this identity is kept on a phone; open it there",
        )),
    }
}

/// Open an identity sealed on this phone. A file without a lock opens as it is.
pub fn open_identity_on_device(
    path: &Path,
    keystore: &dyn DeviceKeystore,
) -> Result<Identity, AtvError> {
    let text = read_small(path, "an ATV identity (.atvid)")?;
    match parse(&text).ok_or_else(|| not_identity(path))? {
        Parsed::Open(identity) => Ok(identity),
        Parsed::Passphrase(_) => Err(AtvError::IdentityLocked),
        Parsed::Device(sealed) => sealed.open(keystore),
    }
}

/// Read a public identity from its `.atvpub` file.
pub fn read_public_identity(path: &Path) -> Result<PublicIdentity, AtvError> {
    let text = read_small(path, "an ATV public identity (.atvpub)")?;
    PublicIdentity::from_text(&text)
}

/// Save a public identity as an `.atvpub` file (never replaced).
pub fn write_public_identity(path: &Path, public: &PublicIdentity) -> Result<(), AtvError> {
    write_private_new(path, &public.to_text(), "a public identity file")
}

// ------------------------------------------------------------- the text

/// A passphrase-locked file, parsed.
struct PassphraseFile {
    name: String,
    fingerprint: String,
    settings: ArgonSettings,
    salt: [u8; SALT_LEN],
    nonce: [u8; NONCE_LEN],
    /// The locked secret and its tag.
    locked: [u8; SECRET_LEN + TAG_LEN],
}

/// A device-sealed file, parsed.
struct DeviceFile {
    name: String,
    fingerprint: String,
    sealed: Vec<u8>,
}

enum Parsed {
    Open(Identity),
    Passphrase(PassphraseFile),
    Device(DeviceFile),
}

fn not_identity(path: &Path) -> AtvError {
    AtvError::invalid(format!(
        "{} is not an ATV identity (.atvid)",
        path.display()
    ))
}

fn hex(bytes: &[u8]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(2 * bytes.len()));
    for byte in bytes {
        out.push(hex_digit(byte >> 4));
        out.push(hex_digit(byte & 0x0F));
    }
    out
}

fn unhex<const N: usize>(text: &str) -> Option<Zeroizing<[u8; N]>> {
    let text = text.as_bytes();
    if text.len() != 2 * N {
        return None;
    }
    let mut out = Zeroizing::new([0u8; N]);
    for (byte, pair) in out.iter_mut().zip(text.chunks_exact(2)) {
        *byte = hex_value(pair[0])? << 4 | hex_value(pair[1])?;
    }
    Some(out)
}

/// The lines of a file, trimmed, blank ones left out, each `key: value`
/// split in two (the first line, the magic, has no key).
fn fields(text: &str) -> Option<(&str, Vec<(&str, &str)>)> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let magic = lines.next()?;
    let mut out = Vec::new();
    for line in lines {
        let (key, value) = line.split_once(':')?;
        out.push((key.trim(), value.trim()));
    }
    Some((magic, out))
}

/// Take the fields in exactly this order, or nothing.
fn expect<'a, const N: usize>(fields: &[(&str, &'a str)], keys: [&str; N]) -> Option<[&'a str; N]> {
    if fields.len() != N {
        return None;
    }
    let mut out = [""; N];
    for ((key, value), (slot, wanted)) in fields.iter().zip(out.iter_mut().zip(keys)) {
        if *key != wanted {
            return None;
        }
        *slot = value;
    }
    Some(out)
}

fn parse(text: &str) -> Option<Parsed> {
    let (magic, fields) = fields(text)?;
    match magic {
        ID_MAGIC => {
            let [name, secret] = expect(&fields, ["name", "secret"])?;
            Some(Parsed::Open(Identity::from_secret(
                check_name(name).ok()?,
                unhex::<SECRET_LEN>(secret)?,
            )))
        }
        ID2_MAGIC => {
            let (head, rest) = fields.split_at_checked(3)?;
            let [name, fingerprint, lock] = expect(head, ["name", "fingerprint", "lock"])?;
            let name = check_name(name).ok()?;
            if !valid_fingerprint(fingerprint) {
                return None;
            }
            let fingerprint = fingerprint.to_string();
            match lock {
                "passphrase" => {
                    let [argon, salt, nonce, secret] =
                        expect(rest, ["argon2id", "salt", "nonce", "secret"])?;
                    let mut numbers = argon.split_ascii_whitespace().map(str::parse::<u32>);
                    let settings = ArgonSettings {
                        memory_kib: numbers.next()?.ok()?,
                        iterations: numbers.next()?.ok()?,
                        parallelism: numbers.next()?.ok()?,
                    };
                    if numbers.next().is_some() {
                        return None;
                    }
                    Some(Parsed::Passphrase(PassphraseFile {
                        name,
                        fingerprint,
                        settings,
                        salt: *unhex::<SALT_LEN>(salt)?,
                        nonce: *unhex::<NONCE_LEN>(nonce)?,
                        locked: *unhex::<{ SECRET_LEN + TAG_LEN }>(secret)?,
                    }))
                }
                "device" => {
                    let [sealed] = expect(rest, ["sealed"])?;
                    let sealed = BASE64.decode(sealed).ok()?;
                    if sealed.is_empty() || sealed.len() > MAX_SEALED_LEN {
                        return None;
                    }
                    Some(Parsed::Device(DeviceFile {
                        name,
                        fingerprint,
                        sealed,
                    }))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// `ATV-XXXX-XXXX-XXXX-XXXX-XXXX` with upper-case hexadecimal digits.
fn valid_fingerprint(text: &str) -> bool {
    let mut groups = text.split('-');
    groups.next() == Some("ATV")
        && groups.clone().count() == 5
        && groups.all(|group| {
            group.len() == 4
                && group
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
        })
}

/// The lines of a format 2 file up to its secret. For a passphrase file they
/// are also the associated data of the encryption, so none can be changed.
fn head_text(name: &str, fingerprint: &str, lock: &str) -> String {
    format!("{ID2_MAGIC}\nname: {name}\nfingerprint: {fingerprint}\nlock: {lock}\n")
}

fn passphrase_head(
    name: &str,
    fingerprint: &str,
    settings: ArgonSettings,
    salt: &[u8; SALT_LEN],
    nonce: &[u8; NONCE_LEN],
) -> String {
    format!(
        "{}argon2id: {} {} {}\nsalt: {}\nnonce: {}\n",
        head_text(name, fingerprint, "passphrase"),
        settings.memory_kib,
        settings.iterations,
        settings.parallelism,
        *hex(salt),
        *hex(nonce),
    )
}

/// The key that locks the secret: Argon2id over the passphrase, then HKDF.
fn file_key(
    passphrase: &SecretString,
    salt: &[u8; SALT_LEN],
    settings: ArgonSettings,
) -> Result<Key, AtvError> {
    let stretched = argon2id(passphrase, salt, settings).map_err(|_| {
        AtvError::invalid("this identity file's passphrase settings are not ones this app can use")
    })?;
    let mut key: Key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(None, stretched.as_slice())
        .expand(FILE_KEY_INFO, key.as_mut_slice())
        .map_err(|_| AtvError::Io(io::Error::other("key derivation failed")))?;
    Ok(key)
}

impl PassphraseFile {
    fn unlock(&self, passphrase: &SecretString) -> Result<Identity, AtvError> {
        let key = file_key(passphrase, &self.salt, self.settings)?;
        let head = passphrase_head(
            &self.name,
            &self.fingerprint,
            self.settings,
            &self.salt,
            &self.nonce,
        );
        let mut secret = Zeroizing::new([0u8; SECRET_LEN]);
        secret.copy_from_slice(&self.locked[..SECRET_LEN]);
        let tag = self.locked[SECRET_LEN..]
            .try_into()
            .map_err(|_| AtvError::WrongPassphrase)?;
        XChaCha20Poly1305::new_from_slice(key.as_slice())
            .map_err(|_| AtvError::Io(io::Error::other("bad key length")))?
            .decrypt_inout_detached(
                &XNonce::from(self.nonce),
                head.as_bytes(),
                InOutBuf::from(secret.as_mut_slice()),
                tag,
            )
            .map_err(|_| AtvError::WrongPassphrase)?;
        checked(
            Identity::from_secret(self.name.clone(), secret),
            &self.fingerprint,
        )
    }
}

impl DeviceFile {
    fn open(&self, keystore: &dyn DeviceKeystore) -> Result<Identity, AtvError> {
        let opened = keystore.open(&self.sealed)?;
        let secret: [u8; SECRET_LEN] = opened.as_slice().try_into().map_err(|_| {
            AtvError::invalid(
                "the phone's key storage gave back something that is not this identity",
            )
        })?;
        checked(
            Identity::from_secret(self.name.clone(), Zeroizing::new(secret)),
            &self.fingerprint,
        )
    }
}

/// The unlocked identity must have the fingerprint the file shows.
fn checked(identity: Identity, fingerprint: &str) -> Result<Identity, AtvError> {
    if identity.public()?.fingerprint() == fingerprint {
        Ok(identity)
    } else {
        Err(AtvError::invalid(
            "this identity file is damaged: its secret does not match its fingerprint",
        ))
    }
}

/// The whole text of an identity file for `identity`, kept as `lock` says.
fn identity_text(identity: &Identity, lock: LockWith<'_>) -> Result<Zeroizing<String>, AtvError> {
    match lock {
        LockWith::Nothing => Ok(identity.to_text()),
        LockWith::Passphrase(passphrase) => {
            if passphrase.is_empty() {
                return Err(AtvError::invalid("the passphrase cannot be empty"));
            }
            if !password_strength(passphrase.expose()).enough {
                return Err(AtvError::WeakPassphrase);
            }
            passphrase_text(
                identity,
                passphrase,
                ArgonSettings::DEFAULT,
                &random_bytes()?,
                &random_bytes()?,
            )
        }
        LockWith::Device(keystore) => {
            let sealed = keystore.seal(identity.secret())?;
            if sealed.is_empty() || sealed.len() > MAX_SEALED_LEN {
                return Err(AtvError::invalid(
                    "the phone's key storage gave back something ATV cannot keep",
                ));
            }
            let public = identity.public()?;
            let mut text =
                Zeroizing::new(head_text(identity.name(), &public.fingerprint(), "device"));
            text.push_str("sealed: ");
            text.push_str(&BASE64.encode(&sealed));
            text.push('\n');
            Ok(text)
        }
    }
}

/// A passphrase file with the given salt and nonce (fixed only in tests).
fn passphrase_text(
    identity: &Identity,
    passphrase: &SecretString,
    settings: ArgonSettings,
    salt: &[u8; SALT_LEN],
    nonce: &[u8; NONCE_LEN],
) -> Result<Zeroizing<String>, AtvError> {
    let public = identity.public()?;
    let head = passphrase_head(
        identity.name(),
        &public.fingerprint(),
        settings,
        salt,
        nonce,
    );
    let key = file_key(passphrase, salt, settings)?;
    let mut locked = Zeroizing::new([0u8; SECRET_LEN + TAG_LEN]);
    locked[..SECRET_LEN].copy_from_slice(identity.secret());
    let tag = XChaCha20Poly1305::new_from_slice(key.as_slice())
        .map_err(|_| AtvError::Io(io::Error::other("bad key length")))?
        .encrypt_inout_detached(
            &XNonce::from(*nonce),
            head.as_bytes(),
            InOutBuf::from(&mut locked[..SECRET_LEN]),
        )
        .map_err(|_| AtvError::Io(io::Error::other("encryption failed")))?;
    locked[SECRET_LEN..].copy_from_slice(&tag);
    let mut text = Zeroizing::new(head);
    text.push_str("secret: ");
    text.push_str(&hex(locked.as_slice()));
    text.push('\n');
    Ok(text)
}

// ------------------------------------------------------------- the files

/// Read a small text file (identities and public identities are under 7 KB).
fn read_small(path: &Path, what: &str) -> Result<Zeroizing<String>, AtvError> {
    let cannot =
        |error: io::Error| AtvError::invalid(format!("cannot read {}: {error}", path.display()));
    let not_one = || AtvError::invalid(format!("{} is not {what}", path.display()));
    if fs::metadata(path).map_err(cannot)?.len() > MAX_FILE_LEN {
        return Err(not_one());
    }
    let bytes = Zeroizing::new(fs::read(path).map_err(cannot)?);
    let text = std::str::from_utf8(&bytes).map_err(|_| not_one())?;
    Ok(Zeroizing::new(text.to_string()))
}

/// Write `text` to a new file that is never replaced, readable by its owner
/// only.
fn write_private_new(path: &Path, text: &str, what: &str) -> Result<(), AtvError> {
    let mut file = private::create_new(path).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            AtvError::invalid(format!(
                "{} already exists; {what} is never replaced, choose a new name",
                path.display()
            ))
        } else {
            AtvError::Io(error)
        }
    })?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Replace the file at `path` with `text` in one step: write a new private
/// file beside it, then rename it over the old one.
pub(crate) fn replace_private(path: &Path, text: &str) -> Result<(), AtvError> {
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| AtvError::invalid("that is not a file name"))?
        .to_string_lossy();
    let temporary: PathBuf = folder.join(format!(".{name}.{}.tmp", *hex(&random_bytes::<6>()?)));
    let written = (|| -> Result<(), AtvError> {
        let mut file = private::create_new(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Creating files that only their owner can read.
mod private {
    use std::fs::File;
    #[cfg(not(windows))]
    use std::fs::OpenOptions;
    use std::io;
    use std::path::Path;

    /// A new file (never an existing one), readable and writable by the
    /// current user only.
    #[cfg(not(windows))]
    pub(super) fn create_new(path: &Path) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }

    /// On Windows a new file normally inherits its folder's access list,
    /// which often lets other accounts on the computer read it. This one is
    /// created with its own protected list holding a single entry: full
    /// access for the current user (SDDL `D:P(A;;FA;;;<user SID>)`). The
    /// list is set by CreateFileW itself, so there is no moment when the
    /// file exists with a wider one.
    #[cfg(windows)]
    pub(super) fn create_new(path: &Path) -> io::Result<File> {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::FromRawHandle;
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        use windows_sys::Win32::Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
        };

        let descriptor = owner_only::Descriptor::for_current_user()?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.as_ptr(),
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated; `attributes` and its descriptor
        // live until the call returns. No sharing while it is open.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle that nothing else owns.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    #[cfg(windows)]
    mod owner_only {
        use std::ffi::c_void;
        use std::io;
        use std::ptr::null_mut;

        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::{
            GetTokenInformation, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER, TokenUser,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        /// A security descriptor allocated by Windows, freed when dropped.
        pub(super) struct Descriptor(PSECURITY_DESCRIPTOR);

        impl Drop for Descriptor {
            fn drop(&mut self) {
                // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
                unsafe { LocalFree(self.0) };
            }
        }

        struct Token(HANDLE);

        impl Drop for Token {
            fn drop(&mut self) {
                // SAFETY: a handle opened by OpenProcessToken.
                unsafe { CloseHandle(self.0) };
            }
        }

        impl Descriptor {
            pub(super) fn as_ptr(&self) -> *mut c_void {
                self.0
            }

            pub(super) fn for_current_user() -> io::Result<Descriptor> {
                let sid = current_user_sid()?;
                let sddl: Vec<u16> = format!("D:P(A;;FA;;;{sid})")
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
                // SAFETY: `sddl` is NUL-terminated UTF-16; Windows allocates the result.
                let ok = unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        sddl.as_ptr(),
                        SDDL_REVISION_1,
                        &mut descriptor,
                        null_mut(),
                    )
                };
                if ok == 0 || descriptor.is_null() {
                    return Err(io::Error::last_os_error());
                }
                Ok(Descriptor(descriptor))
            }
        }

        /// The current user's SID as text, such as `S-1-5-21-…-1001`.
        fn current_user_sid() -> io::Result<String> {
            let mut handle: HANDLE = null_mut();
            // SAFETY: the pseudo-handle of this process; `handle` receives a token.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = Token(handle);
            let mut needed = 0u32;
            // SAFETY: asks only for the size.
            unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed) };
            if needed == 0 {
                return Err(io::Error::last_os_error());
            }
            // u64 words keep the buffer aligned for TOKEN_USER.
            let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
            // SAFETY: the buffer holds `needed` bytes.
            let ok = unsafe {
                GetTokenInformation(
                    token.0,
                    TokenUser,
                    buffer.as_mut_ptr().cast(),
                    needed,
                    &mut needed,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: Windows filled the buffer with a TOKEN_USER.
            let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
            let mut text: *mut u16 = null_mut();
            // SAFETY: `sid` points into `buffer`, which is still alive.
            if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 || text.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a NUL-terminated string allocated by Windows.
            let result = unsafe {
                let mut len = 0;
                while *text.add(len) != 0 {
                    len += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
            };
            // SAFETY: allocated by ConvertSidToStringSidW.
            unsafe { LocalFree(text.cast()) };
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Cheap Argon2 settings, so tests stay fast. Real files use the defaults.
    const CHEAP: ArgonSettings = ArgonSettings {
        memory_kib: 64,
        iterations: 1,
        parallelism: 1,
    };
    const GOOD: &str = "violet harbour lantern seventeen";

    fn identity(name: &str, byte: u8) -> Identity {
        Identity::from_secret(name.to_string(), Zeroizing::new([byte; SECRET_LEN]))
    }

    /// A stand-in for a phone's keystore: XOR with a key it keeps, so tests
    /// can tell sealing happened and can make opening fail.
    struct FakeKeystore {
        key: u8,
        refuse: Cell<bool>,
        opened: Cell<u32>,
    }

    impl FakeKeystore {
        fn new(key: u8) -> Self {
            FakeKeystore {
                key,
                refuse: Cell::new(false),
                opened: Cell::new(0),
            }
        }
    }

    impl DeviceKeystore for FakeKeystore {
        fn seal(&self, secret: &[u8]) -> Result<Vec<u8>, AtvError> {
            let mut out = b"FAKE".to_vec();
            out.extend(secret.iter().map(|b| b ^ self.key));
            Ok(out)
        }
        fn open(&self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, AtvError> {
            self.opened.set(self.opened.get() + 1);
            if self.refuse.get() {
                return Err(AtvError::invalid("unlock was cancelled"));
            }
            let body = sealed
                .strip_prefix(b"FAKE")
                .ok_or(AtvError::WrongPassphrase)?;
            Ok(Zeroizing::new(body.iter().map(|b| b ^ self.key).collect()))
        }
    }

    #[test]
    fn a_passphrase_file_unlocks_only_with_its_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("me.atvid");
        let passphrase = SecretString::from(GOOD);
        let public = create_identity(&path, "Hesham", LockWith::Passphrase(&passphrase)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("ATV-ID-2\nname: Hesham\n"));
        assert!(text.contains("lock: passphrase\nargon2id: 65536 3 4\n"));

        // Readable without the secret, and refused without the passphrase.
        let info = inspect_identity(&path).unwrap();
        assert_eq!(info.name, "Hesham");
        assert_eq!(info.fingerprint, public.fingerprint());
        assert_eq!(info.lock, IdentityLock::Passphrase);
        assert!(matches!(
            read_identity(&path),
            Err(AtvError::IdentityLocked)
        ));
        assert!(matches!(
            unlock_identity(&path, &SecretString::from("violet harbour lantern sixteen")),
            Err(AtvError::WrongPassphrase)
        ));
        let opened = unlock_identity(&path, &passphrase).unwrap();
        assert_eq!(opened.public().unwrap(), public);
    }

    #[test]
    fn the_passphrase_is_normalised_like_video_passwords() {
        let me = identity("Zoë", 4);
        // "é" typed as one character, then as e + combining accent.
        let composed = SecretString::from("caf\u{e9} lantern harbour violet");
        let decomposed = SecretString::from("cafe\u{301} lantern harbour violet");
        let text = passphrase_text(&me, &composed, CHEAP, &[1; 16], &[2; 24]).unwrap();
        let Some(Parsed::Passphrase(file)) = parse(&text) else {
            panic!("not a passphrase file")
        };
        assert_eq!(file.unlock(&decomposed).unwrap().secret(), me.secret());
    }

    #[test]
    fn every_line_of_a_passphrase_file_is_protected() {
        let me = identity("Hesham", 7);
        let passphrase = SecretString::from(GOOD);
        let text = passphrase_text(&me, &passphrase, CHEAP, &[1; 16], &[2; 24]).unwrap();
        let unlock = |text: &str| match parse(text) {
            Some(Parsed::Passphrase(file)) => file.unlock(&passphrase).map(|_| ()),
            _ => Err(AtvError::invalid("unparsed")),
        };
        assert!(unlock(&text).is_ok());
        // A changed name, fingerprint, setting, salt, nonce or secret: refused.
        let fingerprint = me.public().unwrap().fingerprint();
        let other = identity("Other", 8).public().unwrap().fingerprint();
        for (from, to) in [
            ("name: Hesham", "name: Mallory"),
            (fingerprint.as_str(), other.as_str()),
            ("argon2id: 64 1 1", "argon2id: 64 2 1"),
            ("salt: 0101", "salt: 0201"),
            ("nonce: 0202", "nonce: 0302"),
        ] {
            let changed = text.replacen(from, to, 1);
            assert_ne!(changed, *text, "{from}");
            assert!(unlock(&changed).is_err(), "{from} -> {to}");
        }
        let secret_at = text.find("secret: ").unwrap() + 10;
        let mut changed = text.as_bytes().to_vec();
        changed[secret_at] = if changed[secret_at] == b'0' {
            b'1'
        } else {
            b'0'
        };
        assert!(unlock(std::str::from_utf8(&changed).unwrap()).is_err());
    }

    #[test]
    fn weak_or_empty_passphrases_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for weak in ["", "password1", "hesham2004"] {
            let result = create_identity(
                &dir.path().join(format!("{}.atvid", weak.len())),
                "Me",
                LockWith::Passphrase(&SecretString::from(weak)),
            );
            assert!(result.is_err(), "{weak}");
        }
        assert!(matches!(
            create_identity(
                &dir.path().join("w.atvid"),
                "Me",
                LockWith::Passphrase(&SecretString::from("password1"))
            ),
            Err(AtvError::WeakPassphrase)
        ));
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "nothing written"
        );
    }

    #[test]
    fn format_1_files_still_open_and_can_be_locked_and_unlocked_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.atvid");
        // A file exactly as ATV 0.2 wrote it.
        fs::write(
            &path,
            format!("ATV-ID-1\nname: Old\nsecret: {}\n", "ab".repeat(32)),
        )
        .unwrap();
        let info = inspect_identity(&path).unwrap();
        assert_eq!(info.lock, IdentityLock::Open);
        let old = read_identity(&path).unwrap();
        assert_eq!(*old.secret(), [0xab; 32]);
        assert_eq!(info.fingerprint, old.public().unwrap().fingerprint());
        // A passphrase given for an open file is not needed, and not checked.
        assert!(unlock_identity(&path, &SecretString::from("anything")).is_ok());

        let passphrase = SecretString::from(GOOD);
        relock_identity(&path, &old, LockWith::Passphrase(&passphrase)).unwrap();
        assert_eq!(
            inspect_identity(&path).unwrap().lock,
            IdentityLock::Passphrase
        );
        assert!(matches!(
            read_identity(&path),
            Err(AtvError::IdentityLocked)
        ));
        let unlocked = unlock_identity(&path, &passphrase).unwrap();
        assert_eq!(unlocked.secret(), old.secret());

        // Change it, then remove it.
        let newer = SecretString::from("copper meadow quietly ninety");
        relock_identity(&path, &unlocked, LockWith::Passphrase(&newer)).unwrap();
        assert!(unlock_identity(&path, &passphrase).is_err());
        let again = unlock_identity(&path, &newer).unwrap();
        relock_identity(&path, &again, LockWith::Nothing).unwrap();
        assert_eq!(read_identity(&path).unwrap().secret(), old.secret());
        // No temporary file is left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn relocking_refuses_a_file_that_holds_someone_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.atvid");
        generate_identity(&path, "A").unwrap();
        let before = fs::read(&path).unwrap();
        let stranger = identity("B", 9);
        assert!(relock_identity(&path, &stranger, LockWith::Nothing).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_device_file_opens_only_through_the_keystore() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phone.atvid");
        let keystore = FakeKeystore::new(0x5a);
        let public = create_identity(&path, "Phone", LockWith::Device(&keystore)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("lock: device\nsealed: "));
        let info = inspect_identity(&path).unwrap();
        assert_eq!(info.lock, IdentityLock::Device);
        assert_eq!(info.fingerprint, public.fingerprint());
        assert_eq!(
            keystore.opened.get(),
            0,
            "inspecting does not ask to unlock"
        );
        assert!(matches!(
            read_identity(&path),
            Err(AtvError::IdentityLocked)
        ));
        assert!(unlock_identity(&path, &SecretString::from(GOOD)).is_err());

        let opened = open_identity_on_device(&path, &keystore).unwrap();
        assert_eq!(opened.public().unwrap(), public);
        keystore.refuse.set(true);
        assert!(open_identity_on_device(&path, &keystore).is_err());
        // Another phone's keystore opens to the wrong secret: caught.
        assert!(open_identity_on_device(&path, &FakeKeystore::new(0x11)).is_err());

        // Back up with a passphrase, to move it to another device.
        keystore.refuse.set(false);
        let backup = dir.path().join("backup.atvid");
        let passphrase = SecretString::from(GOOD);
        write_identity(&backup, &opened, LockWith::Passphrase(&passphrase)).unwrap();
        assert_eq!(
            unlock_identity(&backup, &passphrase)
                .unwrap()
                .public()
                .unwrap(),
            public
        );
        assert!(
            write_identity(&backup, &opened, LockWith::Nothing).is_err(),
            "never replaced"
        );
    }

    #[test]
    fn broken_files_are_refused() {
        let me = identity("Me", 3);
        let text =
            passphrase_text(&me, &SecretString::from(GOOD), CHEAP, &[1; 16], &[2; 24]).unwrap();
        for broken in [
            text.replace("lock: passphrase", "lock: magic"),
            text.replace("argon2id: 64 1 1", "argon2id: 64 1"),
            text.replace("argon2id: 64 1 1", "argon2id: 64 1 1 1"),
            text.replace("nonce:", "nonse:"),
            text.replace("fingerprint: ATV-", "fingerprint: XYZ-"),
            text.replacen("salt: 01", "salt: 0", 1),
            format!("{}extra: 1\n", *text),
            "ATV-ID-2\nname: Me\n".to_string(),
            "ATV-ID-3\n".to_string(),
        ] {
            assert!(parse(&broken).is_none(), "{broken}");
        }
        // Hostile Argon2 settings are refused before any work is done.
        let hostile = text.replace("argon2id: 64 1 1", "argon2id: 4294967295 1 1");
        let Some(Parsed::Passphrase(file)) = parse(&hostile) else {
            panic!("should parse")
        };
        assert!(matches!(
            file.unlock(&SecretString::from(GOOD)),
            Err(AtvError::InvalidInput { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("me.atvid");
        let me = generate_identity(&path, "Me").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let identity = read_identity(&path).unwrap();
        assert_eq!(identity.public().unwrap(), me);
        relock_identity(
            &path,
            &identity,
            LockWith::Passphrase(&SecretString::from(GOOD)),
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// On Windows the file's access list must name the current user only.
    /// Checked with `icacls`, which every Windows has.
    #[cfg(windows)]
    #[test]
    fn files_are_private_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("me.atvid");
        generate_identity(&path, "Me").unwrap();
        let output = std::process::Command::new("icacls")
            .arg(&path)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&output.stdout).to_string();
        let entries: Vec<&str> = listing.lines().filter(|line| line.contains(":(")).collect();
        assert_eq!(entries.len(), 1, "{listing}");
        assert!(entries[0].contains("(F)"), "{listing}");
        assert!(!listing.contains("(I)"), "nothing inherited: {listing}");
        assert!(read_identity(&path).is_ok());
    }

    /// Known-answer test: a fixed identity locked with a fixed passphrase,
    /// salt and nonce at the default Argon2id settings. If this changes,
    /// files written by earlier versions would stop opening.
    #[test]
    fn format_2_test_vector() {
        let vector = include_str!("../../../test-vectors/identity/locked.atvid");
        let secret = include_str!("../../../test-vectors/identity/secret.hex").trim();
        let passphrase = SecretString::from(GOOD);
        let me = Identity::from_secret(
            "Test Vector".to_string(),
            unhex::<SECRET_LEN>(secret).unwrap(),
        );
        let salt: [u8; SALT_LEN] = core::array::from_fn(|i| i as u8);
        let nonce: [u8; NONCE_LEN] = core::array::from_fn(|i| 0xa0 + i as u8);
        let made =
            passphrase_text(&me, &passphrase, ArgonSettings::DEFAULT, &salt, &nonce).unwrap();
        assert_eq!(*made, vector.replace("\r\n", "\n"), "the writer changed");
        let Some(Parsed::Passphrase(file)) = parse(vector) else {
            panic!("the vector does not parse")
        };
        assert_eq!(file.unlock(&passphrase).unwrap().secret(), me.secret());
    }
}
