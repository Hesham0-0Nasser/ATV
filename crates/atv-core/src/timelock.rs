//! Time capsules (spec 5.4d): a format 5 video that cannot be opened before
//! a chosen time, by anyone.
//!
//! A random 16-byte time secret is encrypted with tlock (timelock encryption,
//! <https://eprint.iacr.org/2023/189>) to a round of the drand "quicknet"
//! beacon. The key for round R is the beacon's BLS signature of round R, and
//! the League of Entropy only publishes it when round R comes, so nobody can
//! open the slot sooner. Encrypting needs no network: the chain's public key,
//! start time and period are built in.
//!
//! The `tlock` crate encrypts. Decryption is done here, so that a wrong
//! beacon signature or a changed ciphertext is an error and never a panic
//! (the crate asserts), and every signature is checked against the chain's
//! public key before it is used, whichever server it came from.

use std::io::Read as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ark_bls12_381::{Bls12_381, Fr, G1Affine, G2Affine, g1};
use ark_ec::hashing::HashToCurve;
use ark_ec::hashing::curve_maps::wb::WBMap;
use ark_ec::hashing::map_to_curve_hasher::MapToCurveBasedHasher;
use ark_ec::models::short_weierstrass;
use ark_ec::pairing::Pairing;
use ark_ec::{AffineRepr, CurveGroup};
use ark_ff::PrimeField;
use ark_ff::field_hashers::DefaultFieldHasher;
use ark_serialize::{CanonicalDeserialize, CanonicalSerialize, Compress};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::crypto::{KEY_LEN, Key};
use crate::error::AtvError;

/// Bytes of a time lock slot's body: chain hash, round, tlock ciphertext.
pub(crate) const SLOT_LEN: usize = crate::format::slots::TIME_LOCK_LEN;
/// A tlock ciphertext for a chain that signs in G1: U in G2 (96), V, W (16 each).
const CIPHERTEXT_LEN: usize = 96 + 16 + 16;
const _: () = assert!(SLOT_LEN == 32 + 8 + CIPHERTEXT_LEN);
/// The time secret: tlock encrypts 16 bytes.
const SECRET_LEN: usize = 16;
/// A compressed G1 point: a quicknet beacon signature.
const SIGNATURE_LEN: usize = 48;

const TIME_KEY_INFO: &[u8] = b"ATV v5 time lock";
const ALL_GROUPS_INFO: &[u8] = b"ATV v5 all groups";
/// The hash-to-curve domain of drand's unchained G1 schemes (RFC 9380).
const G1_DOMAIN: &[u8] = b"BLS_SIG_BLS12381G1_XMD:SHA-256_SSWU_RO_NUL_";

/// The furthest ahead a time capsule may open (spec: "refuse past 50 years").
pub const MAX_YEARS_AHEAD: i64 = 50;
/// Beyond this, the app and CLI warn that drand must still be running.
pub const WARN_YEARS_AHEAD: i64 = 5;
const YEAR_SECONDS: i64 = 365 * 24 * 60 * 60 + 6 * 60 * 60;

/// The public servers that serve drand beacons, tried in this order.
pub const BEACON_SERVERS: [&str; 4] = [
    "https://api.drand.sh",
    "https://api2.drand.sh",
    "https://api3.drand.sh",
    "https://drand.cloudflare.com",
];

/// A drand chain ATV knows: everything needed to lock to it offline and to
/// check its signatures.
#[derive(Debug, Clone)]
pub(crate) struct Chain {
    pub hash: [u8; 32],
    /// The group public key, a compressed G2 point.
    pub public_key: [u8; 96],
    /// Unix time of round 1.
    pub genesis: i64,
    /// Seconds between rounds.
    pub period: i64,
}

/// drand quicknet (League of Entropy mainnet, unchained, G1 signatures,
/// RFC 9380 hashing), from <https://api.drand.sh/52db9ba70e0cc0f6eaf7803dd07447a1f5477735fd3f661792ba94600c84e971/info>.
pub(crate) fn quicknet() -> Chain {
    Chain {
        hash: hex32("52db9ba70e0cc0f6eaf7803dd07447a1f5477735fd3f661792ba94600c84e971"),
        public_key: unhex_const(
            "83cf0f2896adee7eb8b5f01fcad3912212c437e0073e911fb90022d3e760183c8c4b450b6a0a6c3ac6a5776a2d1064510d1fec758c921cc22b0e17e63aaf4bcb5ed66304de9cf809bd274ca73bab4af5a6e9c76a4bc09e76eae8991ef5ece45a",
        ),
        genesis: 1_692_803_367,
        period: 3,
    }
}

/// The chain with this hash, if ATV knows it. Tests add a chain whose
/// secret they hold, so they can sign future rounds.
fn chain_for(hash: &[u8; 32]) -> Option<Chain> {
    let main = quicknet();
    if &main.hash == hash {
        return Some(main);
    }
    #[cfg(test)]
    {
        let test = tests::test_chain();
        if &test.hash == hash {
            return Some(test);
        }
    }
    None
}

impl Chain {
    /// When `round` is published (Unix seconds).
    pub fn round_time(&self, round: u64) -> i64 {
        let steps = i64::try_from(round.saturating_sub(1)).unwrap_or(i64::MAX / 4);
        self.genesis
            .saturating_add(steps.saturating_mul(self.period))
    }

    /// The first round published at or after `time` (Unix seconds).
    pub fn round_at_or_after(&self, time: i64) -> u64 {
        let since = time.saturating_sub(self.genesis).max(0);
        let steps = since.div_euclid(self.period) + i64::from(since % self.period != 0);
        u64::try_from(steps).unwrap_or(0) + 1
    }
}

/// When a time capsule locked to `round` of quicknet opens (Unix seconds).
pub fn opens_at(round: u64) -> i64 {
    quicknet().round_time(round)
}

/// The quicknet round to lock to so that a video opens at `time` (Unix
/// seconds) and not a moment before it.
pub fn round_for(time: i64) -> u64 {
    quicknet().round_at_or_after(time)
}

/// The time now, in Unix seconds.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Check a chosen opening time: in the future and at most
/// [`MAX_YEARS_AHEAD`] years from `now`. Returns the round to lock to.
pub fn check_opening_time(time: i64, now: i64) -> Result<u64, AtvError> {
    if time <= now {
        return Err(AtvError::invalid(
            "the time capsule's date has already passed: choose a time in the future",
        ));
    }
    if time > now.saturating_add(MAX_YEARS_AHEAD * YEAR_SECONDS) {
        return Err(AtvError::invalid(format!(
            "a time capsule can open at most {MAX_YEARS_AHEAD} years from now"
        )));
    }
    Ok(round_for(time))
}

/// Whether an opening time is far enough ahead to warn that drand must
/// still be running then.
pub fn is_far_ahead(time: i64, now: i64) -> bool {
    time > now.saturating_add(WARN_YEARS_AHEAD * YEAR_SECONDS)
}

/// A time lock slot, as read from a video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimeSlot {
    pub chain: [u8; 32],
    pub round: u64,
    pub ciphertext: [u8; CIPHERTEXT_LEN],
}

impl TimeSlot {
    pub(crate) fn parse(body: &[u8]) -> Result<Self, AtvError> {
        if body.len() != SLOT_LEN {
            return Err(AtvError::NotAtvVideo);
        }
        let mut chain = [0u8; 32];
        chain.copy_from_slice(&body[..32]);
        let mut round = [0u8; 8];
        round.copy_from_slice(&body[32..40]);
        let mut ciphertext = [0u8; CIPHERTEXT_LEN];
        ciphertext.copy_from_slice(&body[40..]);
        let round = u64::from_le_bytes(round);
        if round == 0 {
            return Err(AtvError::NotAtvVideo);
        }
        Ok(TimeSlot {
            chain,
            round,
            ciphertext,
        })
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(SLOT_LEN);
        body.extend_from_slice(&self.chain);
        body.extend_from_slice(&self.round.to_le_bytes());
        body.extend_from_slice(&self.ciphertext);
        body
    }

    /// When this slot opens, if ATV knows its chain.
    pub(crate) fn opens_at(&self) -> Option<i64> {
        chain_for(&self.chain).map(|chain| chain.round_time(self.round))
    }
}

/// Encode side: make a time lock slot for `round` and return its body and
/// the time key it hides. `salt` is the header's salt.
pub(crate) fn seal(round: u64, salt: &[u8; 16]) -> Result<(Vec<u8>, Key), AtvError> {
    seal_on(&quicknet(), round, salt)
}

pub(crate) fn seal_on(
    chain: &Chain,
    round: u64,
    salt: &[u8; 16],
) -> Result<(Vec<u8>, Key), AtvError> {
    if round == 0 {
        return Err(AtvError::invalid(
            "a time capsule needs a round after the first",
        ));
    }
    let secret: Zeroizing<[u8; SECRET_LEN]> = Zeroizing::new(crate::crypto::random_bytes()?);
    let mut ciphertext = Vec::with_capacity(CIPHERTEXT_LEN);
    tlock::encrypt(&mut ciphertext, secret.as_slice(), &chain.public_key, round).map_err(
        |error| AtvError::Io(std::io::Error::other(format!("time lock failed: {error}"))),
    )?;
    let ciphertext: [u8; CIPHERTEXT_LEN] = ciphertext
        .try_into()
        .map_err(|_| AtvError::Io(std::io::Error::other("time lock gave the wrong size")))?;
    let slot = TimeSlot {
        chain: chain.hash,
        round,
        ciphertext,
    };
    Ok((slot.to_bytes(), time_key(&secret, salt)?))
}

/// Where the beacon signature for opening a time lock comes from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Beacon<'a> {
    /// Given by the person (`--beacon`): checked, never fetched.
    Given(&'a [u8]),
    /// Fetched from [`BEACON_SERVERS`] once the round has come.
    Fetch,
}

/// Decode side: open a time lock slot and return its time key.
/// `TimeLocked` before the round's time (nothing is fetched then),
/// `BeaconUnavailable` when no server answered after it, `BadBeacon` when a
/// given signature is not the round's.
pub(crate) fn open(body: &[u8], salt: &[u8; 16], beacon: Beacon) -> Result<Key, AtvError> {
    open_with(body, salt, beacon, now(), &BEACON_SERVERS)
}

pub(crate) fn open_with(
    body: &[u8],
    salt: &[u8; 16],
    beacon: Beacon,
    now: i64,
    servers: &[&str],
) -> Result<Key, AtvError> {
    let slot = TimeSlot::parse(body)?;
    // A chain ATV doesn't know is a newer ATV's.
    let chain = chain_for(&slot.chain).ok_or(AtvError::UnsupportedVersion {
        version: crate::format::header::VERSION_5,
    })?;
    let opens_at = chain.round_time(slot.round);
    let signature = match beacon {
        Beacon::Given(bytes) => verify(&chain, slot.round, bytes).ok_or(AtvError::BadBeacon)?,
        Beacon::Fetch if now < opens_at => return Err(AtvError::TimeLocked { opens_at }),
        Beacon::Fetch => fetch(&chain, slot.round, servers)?,
    };
    let secret = ibe_decrypt(&signature, &slot.ciphertext).ok_or(AtvError::Corrupt)?;
    time_key(&secret, salt)
}

/// The time key: `HKDF-SHA256(salt = header salt, ikm = time secret, info = "ATV v5 time lock")`.
fn time_key(secret: &[u8; SECRET_LEN], salt: &[u8; 16]) -> Result<Key, AtvError> {
    crate::crypto::hkdf_key(salt, secret, &[TIME_KEY_INFO])
}

/// Combined mode: the file key from group 0's key and the time key,
/// `HKDF-SHA256(salt, group 0 key ‖ time key, info = "ATV v5 all groups")`.
pub(crate) fn combine(group_key: &Key, time_key: &Key, salt: &[u8; 16]) -> Result<Key, AtvError> {
    let mut material = Zeroizing::new([0u8; 2 * KEY_LEN]);
    material[..KEY_LEN].copy_from_slice(group_key.as_slice());
    material[KEY_LEN..].copy_from_slice(time_key.as_slice());
    crate::crypto::hkdf_key(salt, material.as_slice(), &[ALL_GROUPS_INFO])
}

/// The point that a round's signature signs: H(SHA-256(round, big-endian)) in G1.
fn round_point(round: u64) -> Option<G1Affine> {
    let message = Sha256::digest(round.to_be_bytes());
    let hasher = MapToCurveBasedHasher::<
        short_weierstrass::Projective<g1::Config>,
        DefaultFieldHasher<sha2_010::Sha256, 128>,
        WBMap<g1::Config>,
    >::new(G1_DOMAIN)
    .ok()?;
    hasher.hash(&message).ok()
}

/// Check a beacon signature for `round` under the chain's public key:
/// `e(signature, G2) == e(H(round), public key)`. `None` when it is not one.
fn verify(chain: &Chain, round: u64, signature: &[u8]) -> Option<G1Affine> {
    if signature.len() != SIGNATURE_LEN {
        return None;
    }
    let signature = G1Affine::deserialize_compressed(signature).ok()?;
    let public_key = G2Affine::deserialize_compressed(chain.public_key.as_slice()).ok()?;
    if signature.is_zero() || public_key.is_zero() {
        return None;
    }
    let point = round_point(round)?;
    let left = Bls12_381::pairing(signature, G2Affine::generator());
    let right = Bls12_381::pairing(point, public_key);
    (left == right).then_some(signature)
}

/// tlock decryption (Boneh-Franklin with the Fujisaki-Okamoto check, as in
/// drand/tlock): `None` for anything that is not a ciphertext for this key.
fn ibe_decrypt(
    signature: &G1Affine,
    ciphertext: &[u8; CIPHERTEXT_LEN],
) -> Option<Zeroizing<[u8; SECRET_LEN]>> {
    let u = G2Affine::deserialize_compressed(&ciphertext[..96]).ok()?;
    let v = &ciphertext[96..112];
    let w = &ciphertext[112..128];
    // sigma = V xor H2(e(signature, U)), with the pairing serialised
    // compressed and reversed (big-endian), as drand's Go code writes it.
    let gid = Bls12_381::pairing(*signature, u);
    let mut serialised = Vec::new();
    gid.serialize_with_mode(&mut serialised, Compress::Yes)
        .ok()?;
    serialised.reverse();
    let h2 = Sha256::new()
        .chain_update(b"IBE-H2")
        .chain_update(&serialised)
        .finalize();
    let mut sigma = Zeroizing::new([0u8; SECRET_LEN]);
    for (out, (a, b)) in sigma.iter_mut().zip(h2.iter().zip(v)) {
        *out = a ^ b;
    }
    // message = W xor H4(sigma)
    let h4 = Sha256::new()
        .chain_update(b"IBE-H4")
        .chain_update(sigma.as_slice())
        .finalize();
    let mut message = Zeroizing::new([0u8; SECRET_LEN]);
    for (out, (a, b)) in message.iter_mut().zip(h4.iter().zip(w)) {
        *out = a ^ b;
    }
    // Check U = r G2 with r = H3(sigma, message), so only the real
    // ciphertext for this key gets through.
    let h3 = Sha256::new()
        .chain_update(b"IBE-H3")
        .chain_update(sigma.as_slice())
        .chain_update(message.as_slice())
        .finalize();
    let r = expand_to_scalar(&h3)?;
    let expected = (G2Affine::generator() * r).into_affine();
    (expected == u).then_some(message)
}

/// drand's way from a hash to a scalar: SHA-256(i as u16 LE ‖ hash) for
/// i = 1, 2, ..., top bit cleared, taken as a big-endian number, until one
/// is below the group order.
fn expand_to_scalar(hash: &[u8]) -> Option<Fr> {
    for i in 1..u16::MAX {
        let mut candidate: [u8; 32] = Sha256::new()
            .chain_update(i.to_le_bytes())
            .chain_update(hash)
            .finalize()
            .into();
        candidate[0] >>= 1;
        candidate.reverse();
        if Fr::deserialize_compressed(candidate.as_slice()).is_ok() {
            return Some(Fr::from_le_bytes_mod_order(&candidate));
        }
    }
    None
}

/// Fetch and check round `round`'s signature, trying each server in turn.
fn fetch(chain: &Chain, round: u64, servers: &[&str]) -> Result<G1Affine, AtvError> {
    let opens_at = chain.round_time(round);
    let mut problems = Vec::new();
    for server in servers {
        match fetch_one(server, chain, round) {
            Ok(signature) => match verify(chain, round, &signature) {
                Some(signature) => return Ok(signature),
                None => problems.push(format!("{server} gave a signature that is not valid")),
            },
            Err(problem) => problems.push(format!("{server}: {problem}")),
        }
    }
    Err(AtvError::BeaconUnavailable {
        opens_at,
        detail: problems.join("; "),
    })
}

/// Where a quicknet round's beacon can be read by hand, for `--beacon` on a
/// computer that cannot reach drand itself.
pub fn beacon_address(round: u64) -> String {
    beacon_url(BEACON_SERVERS[0], &quicknet(), round)
}

fn beacon_url(server: &str, chain: &Chain, round: u64) -> String {
    format!(
        "{}/{}/public/{round}",
        server.trim_end_matches('/'),
        hex(&chain.hash)
    )
}

fn fetch_one(server: &str, chain: &Chain, round: u64) -> Result<Vec<u8>, String> {
    let url = beacon_url(server, chain, round);
    let config = ureq::Agent::config_builder()
        .user_agent(concat!("ATV/", env!("CARGO_PKG_VERSION")))
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(true)
        .build();
    let mut response = ureq::Agent::new_with_config(config)
        .get(&url)
        .call()
        .map_err(|error| error.to_string())?;
    let mut text = String::new();
    response
        .body_mut()
        .as_reader()
        .take(64 * 1024)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    let answer: serde_json::Value =
        serde_json::from_str(&text).map_err(|_| "the answer was not drand's".to_owned())?;
    if answer.get("round").and_then(serde_json::Value::as_u64) != Some(round) {
        return Err("the answer was for another round".to_owned());
    }
    answer
        .get("signature")
        .and_then(serde_json::Value::as_str)
        .and_then(parse_hex)
        .ok_or_else(|| "the answer had no signature".to_owned())
}

/// Read a beacon signature given as hex (spaces and a `0x` allowed).
pub fn parse_beacon(text: &str) -> Result<Vec<u8>, AtvError> {
    let cleaned: String = text
        .trim()
        .trim_start_matches("0x")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    parse_hex(&cleaned)
        .filter(|bytes| bytes.len() == SIGNATURE_LEN)
        .ok_or_else(|| {
            AtvError::invalid("a beacon signature is 96 hexadecimal characters (48 bytes)")
        })
}

fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    digits
        .chunks(2)
        .map(|pair| {
            Some(crate::crypto::hex_value(pair[0])? << 4 | crate::crypto::hex_value(pair[1])?)
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|byte| {
            [
                crate::crypto::hex_digit(byte >> 4),
                crate::crypto::hex_digit(byte & 0xf),
            ]
        })
        .collect()
}

fn hex32(text: &str) -> [u8; 32] {
    unhex_const(text)
}

/// Built-in constants only: a wrong one is a programming error caught by the tests.
fn unhex_const<const N: usize>(text: &str) -> [u8; N] {
    let mut out = [0u8; N];
    if let Some(bytes) = parse_hex(text) {
        for (slot, byte) in out.iter_mut().zip(bytes) {
            *slot = byte;
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// quicknet round 1000, from
    /// <https://api.drand.sh/52db9ba70e0cc0f6eaf7803dd07447a1f5477735fd3f661792ba94600c84e971/public/1000>.
    pub(crate) const ROUND_1000: u64 = 1000;
    pub(crate) const ROUND_1000_SIGNATURE: &str = "b44679b9a59af2ec876b1a6b1ad52ea9b1615fc3982b19576350f93447cb1125e342b73a8dd2bacbe47e4b6b63ed5e39";

    /// A chain for tests whose secret key is known, so any round can be signed.
    const TEST_SECRET: u64 = 0x0a7c_7e57_cafe_0001;

    pub(crate) fn test_chain() -> Chain {
        let public_key = (G2Affine::generator() * Fr::from(TEST_SECRET)).into_affine();
        let mut bytes = Vec::new();
        public_key.serialize_compressed(&mut bytes).unwrap();
        Chain {
            hash: *b"ATV test chain, not for real use",
            public_key: bytes.try_into().unwrap(),
            genesis: 1_700_000_000,
            period: 3,
        }
    }

    /// The test chain's signature for `round`.
    pub(crate) fn test_sign(round: u64) -> Vec<u8> {
        let point = ark_bls12_381::G1Projective::from(round_point(round).unwrap());
        let signature = (point * Fr::from(TEST_SECRET)).into_affine();
        let mut bytes = Vec::new();
        signature.serialize_compressed(&mut bytes).unwrap();
        bytes
    }

    fn salt() -> [u8; 16] {
        [7; 16]
    }

    #[test]
    fn the_built_in_chain_matches_drands_published_values() {
        let chain = quicknet();
        assert_eq!(
            hex(&chain.hash),
            "52db9ba70e0cc0f6eaf7803dd07447a1f5477735fd3f661792ba94600c84e971"
        );
        assert!(G2Affine::deserialize_compressed(chain.public_key.as_slice()).is_ok());
        // drand's chain hash is SHA-256 over the chain info (period,
        // genesis, public key, group hash, scheme and beacon id), so the
        // key is checked by the signature test below instead.
    }

    #[test]
    fn a_real_quicknet_beacon_verifies_and_others_do_not() {
        let chain = quicknet();
        let signature = parse_beacon(ROUND_1000_SIGNATURE).unwrap();
        assert!(verify(&chain, ROUND_1000, &signature).is_some());
        // The same signature is not round 1001's.
        assert!(verify(&chain, 1001, &signature).is_none());
        // A changed byte, the wrong length and garbage are refused.
        let mut changed = signature.clone();
        changed[20] ^= 1;
        assert!(verify(&chain, ROUND_1000, &changed).is_none());
        assert!(verify(&chain, ROUND_1000, &signature[..47]).is_none());
        assert!(verify(&chain, ROUND_1000, &[0u8; 48]).is_none());
    }

    #[test]
    fn known_answer_from_the_tlock_crate_decrypts() {
        // tlock-rs's test: an encryption of [8; 16] to quicknet round 1000
        // is made fresh, then opened with the real signature by our code.
        let chain = quicknet();
        let mut ciphertext = Vec::new();
        tlock::encrypt(
            &mut ciphertext,
            [8u8; 16].as_slice(),
            &chain.public_key,
            1000,
        )
        .unwrap();
        let signature = G1Affine::deserialize_compressed(
            parse_beacon(ROUND_1000_SIGNATURE).unwrap().as_slice(),
        )
        .unwrap();
        let opened = ibe_decrypt(&signature, &ciphertext.clone().try_into().unwrap()).unwrap();
        assert_eq!(*opened, [8u8; 16]);
        // tlock's own decrypt agrees.
        let mut theirs = Vec::new();
        tlock::decrypt(
            &mut theirs,
            ciphertext.as_slice(),
            &parse_beacon(ROUND_1000_SIGNATURE).unwrap(),
        )
        .unwrap();
        assert_eq!(theirs, vec![8u8; 16]);
    }

    #[test]
    fn a_secret_ending_in_zero_bytes_comes_back_whole() {
        // tlock's decrypt cuts trailing zero bytes; ours does not.
        let chain = quicknet();
        let secret = [1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut ciphertext = Vec::new();
        tlock::encrypt(&mut ciphertext, secret.as_slice(), &chain.public_key, 1000).unwrap();
        let signature = G1Affine::deserialize_compressed(
            parse_beacon(ROUND_1000_SIGNATURE).unwrap().as_slice(),
        )
        .unwrap();
        let opened = ibe_decrypt(&signature, &ciphertext.try_into().unwrap()).unwrap();
        assert_eq!(*opened, secret);
    }

    #[test]
    fn seal_and_open_with_a_given_beacon() {
        let salt = salt();
        let (body, key) = seal(ROUND_1000, &salt).unwrap();
        assert_eq!(body.len(), SLOT_LEN);
        let signature = parse_beacon(ROUND_1000_SIGNATURE).unwrap();
        let opened = open(&body, &salt, Beacon::Given(&signature)).unwrap();
        assert_eq!(*opened, *key);
        // Another salt gives another key.
        let other = open(&body, &[8; 16], Beacon::Given(&signature)).unwrap();
        assert_ne!(*other, *key);
    }

    #[test]
    fn wrong_beacons_and_changed_slots_are_errors_not_panics() {
        let salt = salt();
        let (body, _) = seal_on(&test_chain(), 5_000, &salt).unwrap();
        // The signature of another round.
        let wrong = test_sign(5_001);
        assert!(matches!(
            open(&body, &salt, Beacon::Given(&wrong)),
            Err(AtvError::BadBeacon)
        ));
        // A real signature, but every byte of the ciphertext changed in turn.
        let right = test_sign(5_000);
        for at in 40..SLOT_LEN {
            let mut changed = body.clone();
            changed[at] ^= 0x10;
            let result = open(&changed, &salt, Beacon::Given(&right));
            assert!(result.is_err(), "byte {at}");
        }
        // The round changed: the given signature no longer fits.
        let mut round = body.clone();
        round[32] ^= 1;
        assert!(open(&round, &salt, Beacon::Given(&right)).is_err());
        // A chain ATV doesn't know is a newer ATV's.
        let mut chain = body.clone();
        chain[0] ^= 1;
        assert!(matches!(
            open(&chain, &salt, Beacon::Given(&right)),
            Err(AtvError::UnsupportedVersion { .. })
        ));
        // Round 0 and the wrong size are not ATV slots.
        let mut zero = body.clone();
        zero[32..40].copy_from_slice(&[0; 8]);
        assert!(matches!(TimeSlot::parse(&zero), Err(AtvError::NotAtvVideo)));
        assert!(matches!(
            TimeSlot::parse(&body[1..]),
            Err(AtvError::NotAtvVideo)
        ));
    }

    #[test]
    fn before_the_time_nothing_is_fetched() {
        let chain = test_chain();
        let round = 10_000;
        let (body, _) = seal_on(&chain, round, &salt()).unwrap();
        let opens_at = chain.round_time(round);
        // No servers at all: before the time, the answer is TimeLocked.
        let result = open_with(&body, &salt(), Beacon::Fetch, opens_at - 1, &[]);
        assert!(matches!(result, Err(AtvError::TimeLocked { opens_at: at }) if at == opens_at));
        // After it, with no server answering, BeaconUnavailable.
        let result = open_with(
            &body,
            &salt(),
            Beacon::Fetch,
            opens_at,
            &["http://127.0.0.1:9"],
        );
        assert!(matches!(result, Err(AtvError::BeaconUnavailable { .. })));
    }

    #[test]
    fn rounds_and_times() {
        let chain = quicknet();
        assert_eq!(chain.round_time(1), chain.genesis);
        assert_eq!(chain.round_time(1000), chain.genesis + 999 * 3);
        assert_eq!(chain.round_at_or_after(chain.genesis), 1);
        assert_eq!(chain.round_at_or_after(chain.genesis - 100), 1);
        for offset in 0..10 {
            let time = chain.genesis + 1_000_000 + offset;
            let round = chain.round_at_or_after(time);
            assert!(chain.round_time(round) >= time, "{time}");
            assert!(chain.round_time(round - 1) < time, "{time}");
        }
        let now = 1_765_800_000;
        assert!(check_opening_time(now, now).is_err());
        assert!(check_opening_time(now + 60, now).is_ok());
        assert!(check_opening_time(now + 51 * YEAR_SECONDS, now).is_err());
        assert!(!is_far_ahead(now + YEAR_SECONDS, now));
        assert!(is_far_ahead(now + 6 * YEAR_SECONDS, now));
    }

    #[test]
    fn combining_needs_both_keys() {
        let salt = salt();
        let a: Key = Zeroizing::new([1; KEY_LEN]);
        let b: Key = Zeroizing::new([2; KEY_LEN]);
        let c: Key = Zeroizing::new([3; KEY_LEN]);
        let ab = combine(&a, &b, &salt).unwrap();
        assert_ne!(*ab, *combine(&a, &c, &salt).unwrap());
        assert_ne!(*ab, *combine(&c, &b, &salt).unwrap());
        assert_ne!(*ab, *a);
        assert_ne!(*ab, *b);
    }

    #[test]
    fn beacons_are_read_as_hex() {
        assert_eq!(
            parse_beacon(&format!("0x{ROUND_1000_SIGNATURE}\n"))
                .unwrap()
                .len(),
            48
        );
        assert!(parse_beacon("abc").is_err());
        assert!(parse_beacon(&"zz".repeat(48)).is_err());
    }
}
