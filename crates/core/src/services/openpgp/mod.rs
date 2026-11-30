//! Minimal OpenPGP (RFC 4880) **verification** of a detached signature.
//!
//! Terraform verifies a provider's `SHA256SUMS` against the namespace's keys
//! client-side, but a signature the instance stores without checking is only
//! refused at the first `terraform init`, by whoever runs it. This checks it at
//! upload, where the publisher is the one who sees the error (issue #281).
//!
//! rpgp and sequoia both pull in the `rsa` crate, banned by `deny.toml`
//! (RUSTSEC-2023-0071). That advisory is a timing leak of a *private* key; a
//! verifier holds none, and `aws-lc-rs` — already the RSA of the apk signer —
//! verifies PKCS#1 v1.5 without it. So this hand-rolls the parsing, like
//! `adapters::repo::openpgp` does for signing, and delegates the maths.
//!
//! Covered: v4 keys and v4 binary-document signatures (`gpg --detach-sign`),
//! RSA ≥ 2048 bits and Ed25519 (legacy EdDSA id 22 and RFC 9580 id 27), SHA-2.
//! Anything else is [`PgpVerdict::Unsupported`]: not refused, because Terraform
//! may still accept it, and it verifies regardless.
//!
//! A key Terraform would refuse is refused here too, after go-crypto's rules
//! (`checkSignatureDetails` and `KeysByIdUsage`, judged at *now*): a revoked
//! primary key or signing subkey, an expired one, a key whose self-signature
//! withholds the signing flag, and an expired signature. The self-signatures carrying those facts are read,
//! not verified: the key block is the one the namespace registered, and a
//! forged self-signature could only make it refuse more.

use aws_lc_rs::signature::{
    RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384,
    RSA_PKCS1_2048_8192_SHA512,
};
use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::error::CoreError;

const ALGO_RSA: u8 = 1;
const ALGO_RSA_SIGN: u8 = 3;
const ALGO_EDDSA_LEGACY: u8 = 22;
const ALGO_ED25519: u8 = 27;
const ED25519_OID: [u8; 9] = [0x2B, 0x06, 0x01, 0x04, 0x01, 0xDA, 0x47, 0x0F, 0x01];
const HASH_SHA256: u8 = 8;
const HASH_SHA384: u8 = 9;
const HASH_SHA512: u8 = 10;

/// What a check could establish. A signature that verifies under none of the
/// keys it names is an `Err`, not a verdict.
#[derive(Debug, PartialEq, Eq)]
pub enum PgpVerdict {
    /// Verified under the key with this long id (uppercase hex).
    Verified { key_id: String },
    /// Could not be checked here; the reason says why.
    Unsupported(String),
}

/// Verify `signature` (binary or armored) over `data` with any of the
/// armored public key blocks in `keys`.
pub fn verify_detached(
    keys: &[&str],
    signature: &[u8],
    data: &[u8],
) -> Result<PgpVerdict, CoreError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    verify_detached_at(keys, signature, data, now)
}

/// [`verify_detached`], with key and signature validity judged at `now`
/// (seconds since the Unix epoch).
fn verify_detached_at(
    keys: &[&str],
    signature: &[u8],
    data: &[u8],
    now: u64,
) -> Result<PgpVerdict, CoreError> {
    let sig_bytes = dearmor_if_armored(signature)?;
    let sig = match parse_signature(&sig_bytes)? {
        Ok(sig) => sig,
        Err(reason) => return Ok(PgpVerdict::Unsupported(reason)),
    };
    let Some(issuer) = sig.issuer else {
        return Ok(PgpVerdict::Unsupported(
            "the signature names no issuer key".into(),
        ));
    };
    if let Some(at) = sig.expires_at() {
        if at <= now {
            return Err(CoreError::InvalidInput(format!(
                "the signature expired at {at} (Unix time)"
            )));
        }
    }

    let mut unreadable = false;
    for armored in keys {
        let Ok(bytes) = dearmor_if_armored(armored.as_bytes()) else {
            unreadable = true;
            continue;
        };
        let Ok(found) = usable_keys(&bytes, now) else {
            unreadable = true;
            continue;
        };
        for key in found {
            if key.key_id != issuer {
                continue;
            }
            let key_id = hex::encode_upper(key.key_id);
            if let Some(why) = key.unusable_at(now) {
                return Err(CoreError::InvalidInput(format!("key {key_id} {why}")));
            }
            return match verify_with(&key, &sig, data)? {
                Some(reason) => Ok(PgpVerdict::Unsupported(reason)),
                None => Ok(PgpVerdict::Verified { key_id }),
            };
        }
    }
    let issuer = hex::encode_upper(issuer);
    if unreadable {
        return Ok(PgpVerdict::Unsupported(format!(
            "signed by {issuer}, and a registered key could not be read"
        )));
    }
    Err(CoreError::InvalidInput(format!(
        "signed by key {issuer}, which the namespace does not register"
    )))
}

/// `Ok(None)` when it verifies, `Ok(Some(reason))` when it cannot be checked.
fn verify_with(key: &PublicKey, sig: &Sig, data: &[u8]) -> Result<Option<String>, CoreError> {
    let bad = || CoreError::InvalidInput("the signature does not verify".into());
    let hashed = || {
        let mut m = Vec::with_capacity(data.len() + sig.hashed_prefix.len() + 6);
        m.extend_from_slice(data);
        m.extend_from_slice(&sig.hashed_prefix);
        m.extend_from_slice(&[0x04, 0xFF]);
        m.extend_from_slice(&(sig.hashed_prefix.len() as u32).to_be_bytes());
        m
    };
    match (&key.material, sig.pk_algo) {
        (KeyMaterial::Rsa { n, e }, ALGO_RSA | ALGO_RSA_SIGN) => {
            if bit_len(n) < 2048 {
                return Ok(Some(format!("an RSA key of {} bits", bit_len(n))));
            }
            let params = match sig.hash_algo {
                HASH_SHA256 => &RSA_PKCS1_2048_8192_SHA256,
                HASH_SHA384 => &RSA_PKCS1_2048_8192_SHA384,
                HASH_SHA512 => &RSA_PKCS1_2048_8192_SHA512,
                h => return Ok(Some(format!("hash algorithm {h}"))),
            };
            let s = sig.mpis.first().ok_or_else(bad)?;
            // An MPI drops leading zeros; PKCS#1 wants the modulus length.
            let s = left_pad(s, n.len()).ok_or_else(bad)?;
            RsaPublicKeyComponents {
                n: n.as_slice(),
                e: e.as_slice(),
            }
            .verify(params, &hashed(), &s)
            .map_err(|_| bad())?;
            Ok(None)
        }
        (KeyMaterial::Ed25519(point), ALGO_EDDSA_LEGACY | ALGO_ED25519) => {
            let digest = match sig.hash_algo {
                HASH_SHA256 => Sha256::digest(hashed()).to_vec(),
                HASH_SHA384 => Sha384::digest(hashed()).to_vec(),
                HASH_SHA512 => Sha512::digest(hashed()).to_vec(),
                h => return Ok(Some(format!("hash algorithm {h}"))),
            };
            let raw: Vec<u8> = if sig.pk_algo == ALGO_ED25519 {
                sig.raw_tail.clone()
            } else {
                let (Some(r), Some(s)) = (sig.mpis.first(), sig.mpis.get(1)) else {
                    return Err(bad());
                };
                let mut raw = left_pad(r, 32).ok_or_else(bad)?;
                raw.extend(left_pad(s, 32).ok_or_else(bad)?);
                raw
            };
            let raw: [u8; 64] = raw.as_slice().try_into().map_err(|_| bad())?;
            let vk = VerifyingKey::from_bytes(point).map_err(|_| bad())?;
            vk.verify(&digest, &Signature::from_bytes(&raw))
                .map_err(|_| bad())?;
            Ok(None)
        }
        (KeyMaterial::Other(algo), _) => Ok(Some(format!("public-key algorithm {algo}"))),
        _ => Err(bad()),
    }
}

// ── Parsing ─────────────────────────────────────────────────────────────────

struct Sig {
    pk_algo: u8,
    hash_algo: u8,
    /// Version through the hashed subpackets: what the trailer covers.
    hashed_prefix: Vec<u8>,
    issuer: Option<[u8; 8]>,
    /// Hashed subpacket 2, seconds since the epoch.
    created: Option<u64>,
    /// Hashed subpacket 3, seconds after `created`; 0 is never.
    lifetime: Option<u64>,
    mpis: Vec<Vec<u8>>,
    /// The bytes after the left-16 digest: an id-27 signature is 64 raw bytes.
    raw_tail: Vec<u8>,
}

enum KeyMaterial {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    Ed25519([u8; 32]),
    Other(u8),
}

impl Sig {
    fn expires_at(&self) -> Option<u64> {
        match (self.created, self.lifetime) {
            (Some(c), Some(l)) if l > 0 => Some(c.saturating_add(l)),
            _ => None,
        }
    }
}

struct PublicKey {
    key_id: [u8; 8],
    material: KeyMaterial,
    /// The key packet's creation time.
    created: u64,
    /// From its newest self-signature (a certification for a primary key, the
    /// binding for a subkey): key expiration, seconds after `created`, 0 never…
    lifetime: Option<u64>,
    /// …and key flags, when the self-signature carries them.
    flags: Option<u8>,
    /// Creation time of that self-signature, to tell the newest.
    self_sig_at: Option<u64>,
    /// A key revocation (0x20 for a primary, 0x28 for a subkey) follows it.
    revoked: bool,
    /// For a subkey, its primary key's own reason to be unusable.
    primary_unusable: Option<String>,
    is_subkey: bool,
}

impl PublicKey {
    /// Why a signature by this key must be refused at `now`, if it must.
    fn unusable_at(&self, now: u64) -> Option<String> {
        if let Some(why) = &self.primary_unusable {
            return Some(format!("belongs to a primary key that {why}"));
        }
        if let Some(why) = self.invalid_at(now) {
            return Some(why);
        }
        // go-crypto picks a signer only among keys whose self-signature grants
        // the signing flag. Lenient where it is not: a self-signature that
        // states no flags at all (gpg always states them) is let through.
        if self.flags.is_some_and(|f| f & 0x02 == 0) {
            return Some("is not a signing key (its self-signature withholds the flag)".into());
        }
        None
    }

    /// Revoked or expired: what also disqualifies every subkey of a primary
    /// key. Its flags do not: a certify-only primary with a signing subkey is
    /// gpg's usual shape.
    fn invalid_at(&self, now: u64) -> Option<String> {
        if self.revoked {
            return Some("is revoked".into());
        }
        if let Some(l) = self.lifetime.filter(|&l| l > 0) {
            let at = self.created.saturating_add(l);
            if at <= now {
                return Some(format!("expired at {at} (Unix time)"));
            }
        }
        None
    }
}

fn malformed(what: &str) -> CoreError {
    CoreError::InvalidInput(format!("malformed OpenPGP {what}"))
}

/// A bounds-checked reader: every input here is the caller's.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = (self.0.get(..n)?, self.0.get(n..)?);
        self.0 = tail;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }
    fn u16(&mut self) -> Option<usize> {
        let b = self.take(2)?;
        Some(usize::from(u16::from_be_bytes([*b.first()?, *b.get(1)?])))
    }
    fn mpi(&mut self) -> Option<Vec<u8>> {
        let bits = self.u16()?;
        Some(self.take(bits.div_ceil(8))?.to_vec())
    }
}

/// Split a packet stream into `(tag, body)`, both header formats.
fn packets(mut data: &[u8]) -> Result<Vec<(u8, &[u8])>, CoreError> {
    let err = || malformed("packet");
    let mut out = Vec::new();
    while let Some((&head, rest)) = data.split_first() {
        if head & 0x80 == 0 {
            return Err(err());
        }
        let mut c = Cursor(rest);
        let (tag, len) = if head & 0x40 != 0 {
            let first = c.u8().ok_or_else(err)?;
            let len = match first {
                0..=191 => usize::from(first),
                192..=223 => {
                    ((usize::from(first) - 192) << 8) + usize::from(c.u8().ok_or_else(err)?) + 192
                }
                255 => {
                    let b = c.take(4).ok_or_else(err)?;
                    u32::from_be_bytes(b.try_into().map_err(|_| err())?) as usize
                }
                // Partial lengths are for streamed data, never a key or a signature.
                _ => return Err(err()),
            };
            (head & 0x3F, len)
        } else {
            let len = match head & 0x03 {
                0 => usize::from(c.u8().ok_or_else(err)?),
                1 => c.u16().ok_or_else(err)?,
                2 => {
                    let b = c.take(4).ok_or_else(err)?;
                    u32::from_be_bytes(b.try_into().map_err(|_| err())?) as usize
                }
                _ => c.0.len(),
            };
            ((head >> 2) & 0x0F, len)
        };
        let body = c.take(len).ok_or_else(err)?;
        out.push((tag, body));
        data = c.0;
    }
    Ok(out)
}

/// The first signature packet; the inner `Err` is a reason it cannot be checked.
fn parse_signature(data: &[u8]) -> Result<Result<Sig, String>, CoreError> {
    let err = || malformed("signature");
    let body = packets(data)?
        .into_iter()
        .find_map(|(tag, body)| (tag == 2).then_some(body))
        .ok_or_else(err)?;
    let mut c = Cursor(body);
    let version = c.u8().ok_or_else(err)?;
    if version != 4 {
        return Ok(Err(format!("a version {version} signature")));
    }
    let sig_type = c.u8().ok_or_else(err)?;
    if sig_type != 0x00 {
        return Ok(Err(format!(
            "signature type {sig_type:#04x}, not a binary document"
        )));
    }
    let pk_algo = c.u8().ok_or_else(err)?;
    let hash_algo = c.u8().ok_or_else(err)?;
    let hashed_len = c.u16().ok_or_else(err)?;
    let hashed = c.take(hashed_len).ok_or_else(err)?;
    let hashed_prefix = body.get(..6 + hashed_len).ok_or_else(err)?.to_vec();
    let unhashed_len = c.u16().ok_or_else(err)?;
    let unhashed = c.take(unhashed_len).ok_or_else(err)?;
    let issuer = issuer_in(hashed)?.or(issuer_in(unhashed)?);
    let created = subpacket_u32(hashed, 2)?;
    let lifetime = subpacket_u32(hashed, 3)?;
    c.take(2).ok_or_else(err)?; // left 16 bits of the digest
    let raw_tail = c.0.to_vec();
    let mut mpis = Vec::new();
    if pk_algo != ALGO_ED25519 {
        while !c.0.is_empty() {
            mpis.push(c.mpi().ok_or_else(err)?);
        }
    }
    Ok(Ok(Sig {
        pk_algo,
        hash_algo,
        hashed_prefix,
        issuer,
        created,
        lifetime,
        mpis,
        raw_tail,
    }))
}

/// Every `(type, value)` in a subpacket area, the critical bit cleared.
fn subpackets(mut area: &[u8]) -> Result<Vec<(u8, &[u8])>, CoreError> {
    let err = || malformed("signature subpacket");
    let mut out = Vec::new();
    while !area.is_empty() {
        let mut c = Cursor(area);
        let first = c.u8().ok_or_else(err)?;
        let len = match first {
            0..=191 => usize::from(first),
            192..=254 => {
                ((usize::from(first) - 192) << 8) + usize::from(c.u8().ok_or_else(err)?) + 192
            }
            255 => {
                let b = c.take(4).ok_or_else(err)?;
                u32::from_be_bytes(b.try_into().map_err(|_| err())?) as usize
            }
        };
        let sp = c.take(len).ok_or_else(err)?;
        let (&kind, value) = sp.split_first().ok_or_else(err)?;
        out.push((kind & 0x7F, value));
        area = c.0;
    }
    Ok(out)
}

/// A four-byte big-endian subpacket (times and durations), the last one wins.
fn subpacket_u32(area: &[u8], kind: u8) -> Result<Option<u64>, CoreError> {
    Ok(subpackets(area)?
        .into_iter()
        .filter(|(k, _)| *k == kind)
        .filter_map(|(_, v)| <[u8; 4]>::try_from(v).ok())
        .map(|b| u64::from(u32::from_be_bytes(b)))
        .next_back())
}

/// What a key block's signature packet says about the key before it.
struct SelfSig {
    sig_type: u8,
    created: Option<u64>,
    key_lifetime: Option<u64>,
    flags: Option<u8>,
}

/// `None` for a signature this does not read (not v4, or truncated).
fn parse_self_sig(body: &[u8]) -> Result<Option<SelfSig>, CoreError> {
    let mut c = Cursor(body);
    if c.u8() != Some(4) {
        return Ok(None);
    }
    let (Some(sig_type), Some(_), Some(_), Some(len)) = (c.u8(), c.u8(), c.u8(), c.u16()) else {
        return Ok(None);
    };
    let Some(hashed) = c.take(len) else {
        return Ok(None);
    };
    let flags = subpackets(hashed)?
        .into_iter()
        .filter(|(k, _)| *k == 27)
        .find_map(|(_, v)| v.first().copied());
    Ok(Some(SelfSig {
        sig_type,
        created: subpacket_u32(hashed, 2)?,
        key_lifetime: subpacket_u32(hashed, 9)?,
        flags,
    }))
}

/// The issuer key id from subpacket 16, or a v4 fingerprint's low 64 bits (33).
fn issuer_in(area: &[u8]) -> Result<Option<[u8; 8]>, CoreError> {
    let mut found = None;
    for (kind, value) in subpackets(area)? {
        match (kind, value.len()) {
            (16, 8) => found = value.try_into().ok(),
            (33, 21) if value.first() == Some(&4) => {
                found = value.get(13..).and_then(|v| v.try_into().ok());
            }
            _ => {}
        }
    }
    Ok(found)
}

/// Every v4 primary key and subkey in a key block, with what its
/// self-signatures say; other versions are skipped.
fn public_keys(data: &[u8]) -> Result<Vec<PublicKey>, CoreError> {
    let err = || malformed("public key");
    let mut out: Vec<PublicKey> = Vec::new();
    // Signatures apply to the key packet before them, v4 or not.
    let mut current: Option<usize> = None;
    for (tag, body) in packets(data)? {
        if tag == 2 {
            let (Some(i), Some(sig)) = (current, parse_self_sig(body)?) else {
                continue;
            };
            let Some(key) = out.get_mut(i) else { continue };
            let binding = if key.is_subkey {
                sig.sig_type == 0x18
            } else {
                (0x10..=0x13).contains(&sig.sig_type)
            };
            let revocation = if key.is_subkey { 0x28 } else { 0x20 };
            if sig.sig_type == revocation {
                key.revoked = true;
            } else if binding && sig.created >= key.self_sig_at {
                key.self_sig_at = sig.created;
                key.lifetime = sig.key_lifetime;
                key.flags = sig.flags;
            }
            continue;
        }
        if !matches!(tag, 6 | 14) {
            continue;
        }
        if body.first() != Some(&4) {
            current = None;
            continue;
        }
        let mut h = Sha1::new();
        h.update([0x99]);
        h.update((u16::try_from(body.len()).map_err(|_| err())?).to_be_bytes());
        h.update(body);
        let fingerprint: [u8; 20] = h.finalize().into();
        let key_id: [u8; 8] = fingerprint
            .get(12..)
            .and_then(|v| v.try_into().ok())
            .ok_or_else(err)?;

        let created = body
            .get(1..5)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(|b| u64::from(u32::from_be_bytes(b)))
            .ok_or_else(err)?;
        let mut c = Cursor(body.get(5..).ok_or_else(err)?); // version + creation time
        let algo = c.u8().ok_or_else(err)?;
        let material = match algo {
            ALGO_RSA | ALGO_RSA_SIGN => KeyMaterial::Rsa {
                n: c.mpi().ok_or_else(err)?,
                e: c.mpi().ok_or_else(err)?,
            },
            ALGO_EDDSA_LEGACY => {
                let oid_len = usize::from(c.u8().ok_or_else(err)?);
                let oid = c.take(oid_len).ok_or_else(err)?;
                let point = c.mpi().ok_or_else(err)?;
                match (oid == ED25519_OID, point.split_first()) {
                    (true, Some((0x40, p))) => {
                        KeyMaterial::Ed25519(p.try_into().map_err(|_| err())?)
                    }
                    _ => KeyMaterial::Other(algo),
                }
            }
            ALGO_ED25519 => {
                KeyMaterial::Ed25519(c.take(32).ok_or_else(err)?.try_into().map_err(|_| err())?)
            }
            other => KeyMaterial::Other(other),
        };
        out.push(PublicKey {
            key_id,
            material,
            created,
            lifetime: None,
            flags: None,
            self_sig_at: None,
            revoked: false,
            primary_unusable: None,
            is_subkey: tag == 14,
        });
        current = Some(out.len() - 1);
    }
    Ok(out)
}

/// `public_keys`, with each subkey carrying its primary key's state at `now`.
fn usable_keys(data: &[u8], now: u64) -> Result<Vec<PublicKey>, CoreError> {
    let mut keys = public_keys(data)?;
    let mut primary: Option<String> = None;
    for key in &mut keys {
        if key.is_subkey {
            key.primary_unusable.clone_from(&primary);
        } else {
            primary = key.invalid_at(now);
        }
    }
    Ok(keys)
}

/// Binary input passes through; an ASCII-armored block is decoded (CRC ignored:
/// the signature itself is the integrity check).
fn dearmor_if_armored(data: &[u8]) -> Result<Vec<u8>, CoreError> {
    let Ok(text) = std::str::from_utf8(data) else {
        return Ok(data.to_vec());
    };
    let Some(start) = text.find("-----BEGIN PGP ") else {
        return Ok(data.to_vec());
    };
    let mut b64 = String::new();
    let mut lines = text.get(start..).unwrap_or_default().lines().skip(1);
    for line in lines.by_ref() {
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if !line.contains(": ") {
            // No header block: this line is already body.
            b64.push_str(line);
            break;
        }
    }
    for line in lines {
        let line = line.trim();
        if line.starts_with('=') || line.starts_with("-----END") {
            break;
        }
        b64.push_str(line);
    }
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| malformed("armor"))
}

fn bit_len(n: &[u8]) -> usize {
    match n.iter().position(|&b| b != 0) {
        Some(i) => (n.len() - i) * 8 - n.get(i).map_or(0, |b| b.leading_zeros() as usize),
        None => 0,
    }
}

fn left_pad(v: &[u8], len: usize) -> Option<Vec<u8>> {
    let mut out = vec![0; len.checked_sub(v.len())?];
    out.extend_from_slice(v);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Made by gpg 2 (`--quick-gen-key … sign never`, `--detach-sign sums`).
    const SUMS: &[u8] = include_bytes!("testdata/sums");
    const RSA_KEY: &str = include_str!("testdata/rsa2048.asc");
    const RSA_SIG: &[u8] = include_bytes!("testdata/rsa2048.sig");
    const ED_KEY: &str = include_str!("testdata/ed25519.asc");
    const ED_SIG: &[u8] = include_bytes!("testdata/ed25519.sig");

    fn verified(id: &str) -> PgpVerdict {
        PgpVerdict::Verified { key_id: id.into() }
    }

    #[test]
    fn gpg_signatures_verify() {
        assert_eq!(
            verify_detached(&[RSA_KEY], RSA_SIG, SUMS).unwrap(),
            verified("63D5670FB64AC856")
        );
        assert_eq!(
            verify_detached(&[ED_KEY], ED_SIG, SUMS).unwrap(),
            verified("9CF09FF1369E2D26")
        );
        // The issuer picks the key out of several.
        assert_eq!(
            verify_detached(&[RSA_KEY, ED_KEY], ED_SIG, SUMS).unwrap(),
            verified("9CF09FF1369E2D26")
        );
    }

    #[test]
    fn an_armored_signature_verifies() {
        let armored = format!(
            "-----BEGIN PGP SIGNATURE-----\n\n{}\n=AAAA\n-----END PGP SIGNATURE-----\n",
            base64::engine::general_purpose::STANDARD.encode(RSA_SIG)
        );
        assert_eq!(
            verify_detached(&[RSA_KEY], armored.as_bytes(), SUMS).unwrap(),
            verified("63D5670FB64AC856")
        );
    }

    #[test]
    fn altered_data_is_refused() {
        let mut sums = SUMS.to_vec();
        sums[0] ^= 1;
        for (key, sig) in [(RSA_KEY, RSA_SIG), (ED_KEY, ED_SIG)] {
            assert!(matches!(
                verify_detached(&[key], sig, &sums),
                Err(CoreError::InvalidInput(_))
            ));
        }
    }

    #[test]
    fn a_key_the_namespace_does_not_register_is_refused() {
        let e = verify_detached(&[ED_KEY], RSA_SIG, SUMS).unwrap_err();
        assert!(e.to_string().contains("63D5670FB64AC856"), "{e}");
    }

    // ── Key validity, on key blocks built here ─────────────────────────────
    // The self-signatures carry only what `public_keys` reads (they are not
    // verified); the document signature is a real Ed25519 (id 27) one.

    const T0: u64 = 1_700_000_000;

    fn packet(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0xC0 | tag, 0xFF];
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
        out
    }

    fn sub(kind: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![(value.len() + 1) as u8, kind];
        out.extend(value);
        out
    }

    fn time(t: u64) -> [u8; 4] {
        (t as u32).to_be_bytes()
    }

    fn key_packet(tag: u8, sk: &ed25519_dalek::SigningKey) -> Vec<u8> {
        let mut body = vec![4];
        body.extend(time(T0));
        body.push(ALGO_ED25519);
        body.extend(sk.verifying_key().to_bytes());
        packet(tag, &body)
    }

    /// A self-signature of `sig_type` with these hashed subpackets.
    fn self_sig(sig_type: u8, hashed: &[Vec<u8>]) -> Vec<u8> {
        let hashed: Vec<u8> = hashed.concat();
        let mut body = vec![4, sig_type, ALGO_ED25519, HASH_SHA256];
        body.extend((hashed.len() as u16).to_be_bytes());
        body.extend(&hashed);
        body.extend([0, 0, 0, 0]);
        body.extend([0; 64]);
        packet(2, &body)
    }

    fn certification(at: u64, lifetime: u32, flags: u8) -> Vec<u8> {
        self_sig(
            0x13,
            &[
                sub(2, &time(at)),
                sub(9, &lifetime.to_be_bytes()),
                sub(27, &[flags]),
            ],
        )
    }

    fn armored(blocks: &[Vec<u8>]) -> String {
        format!(
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\n\n{}\n-----END PGP PUBLIC KEY BLOCK-----\n",
            base64::engine::general_purpose::STANDARD.encode(blocks.concat())
        )
    }

    /// A detached binary-document signature by `sk`, created at `T0`.
    fn sign(sk: &ed25519_dalek::SigningKey, key_packet: &[u8], lifetime: Option<u32>) -> Vec<u8> {
        use ed25519_dalek::Signer;
        let key_body = &key_packet[6..];
        let mut h = Sha1::new();
        h.update([0x99]);
        h.update((key_body.len() as u16).to_be_bytes());
        h.update(key_body);
        let fpr: [u8; 20] = h.finalize().into();
        let mut hashed = sub(2, &time(T0));
        hashed.extend(sub(33, &[[4].as_slice(), &fpr].concat()));
        if let Some(l) = lifetime {
            hashed.extend(sub(3, &l.to_be_bytes()));
        }
        let mut body = vec![4, 0x00, ALGO_ED25519, HASH_SHA256];
        body.extend((hashed.len() as u16).to_be_bytes());
        body.extend(&hashed);
        let prefix = body.clone();
        let mut m = SUMS.to_vec();
        m.extend(&prefix);
        m.extend([0x04, 0xFF]);
        m.extend((prefix.len() as u32).to_be_bytes());
        let digest = Sha256::digest(&m);
        body.extend([0, 0]);
        body.extend(&digest[..2]);
        body.extend(sk.sign(&digest).to_bytes());
        packet(2, &body)
    }

    fn uid() -> Vec<u8> {
        packet(13, b"test <t@example.com>")
    }

    fn refusal(r: Result<PgpVerdict, CoreError>) -> String {
        match r {
            Err(CoreError::InvalidInput(m)) => m,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_built_key_verifies_until_it_expires() {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let pk = key_packet(6, &sk);
        let key = armored(&[pk.clone(), uid(), certification(T0, 100, 0x03)]);
        let sig = sign(&sk, &pk, None);
        assert!(matches!(
            verify_detached_at(&[&key], &sig, SUMS, T0 + 50),
            Ok(PgpVerdict::Verified { .. })
        ));
        let m = refusal(verify_detached_at(&[&key], &sig, SUMS, T0 + 100));
        assert!(m.contains("expired"), "{m}");
    }

    #[test]
    fn the_newest_self_signature_decides() {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let pk = key_packet(6, &sk);
        // Extended to never by a later certification, as `gpg --quick-set-expire` does.
        let key = armored(&[
            pk.clone(),
            uid(),
            certification(T0, 100, 0x03),
            certification(T0 + 10, 0, 0x03),
        ]);
        assert!(matches!(
            verify_detached_at(&[&key], &sign(&sk, &pk, None), SUMS, T0 + 1_000),
            Ok(PgpVerdict::Verified { .. })
        ));
    }

    #[test]
    fn a_revoked_or_non_signing_primary_key_is_refused() {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let pk = key_packet(6, &sk);
        let sig = sign(&sk, &pk, None);
        let revoked = armored(&[
            pk.clone(),
            self_sig(0x20, &[sub(2, &time(T0 + 5))]),
            uid(),
            certification(T0, 0, 0x03),
        ]);
        let m = refusal(verify_detached_at(&[&revoked], &sig, SUMS, T0 + 10));
        assert!(m.contains("revoked"), "{m}");
        let certify_only = armored(&[pk, uid(), certification(T0, 0, 0x01)]);
        let m = refusal(verify_detached_at(&[&certify_only], &sig, SUMS, T0 + 10));
        assert!(m.contains("not a signing key"), "{m}");
    }

    #[test]
    fn a_subkey_answers_for_its_binding_and_its_primary() {
        let primary = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let signer = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let subkey = key_packet(14, &signer);
        let sig = sign(&signer, &subkey, None);
        let block = |primary_extra: Vec<u8>, binding_flags: u8| {
            armored(&[
                key_packet(6, &primary),
                primary_extra,
                uid(),
                certification(T0, 0, 0x01),
                subkey.clone(),
                self_sig(0x18, &[sub(2, &time(T0)), sub(27, &[binding_flags])]),
            ])
        };
        assert!(matches!(
            verify_detached_at(&[&block(vec![], 0x02)], &sig, SUMS, T0 + 10),
            Ok(PgpVerdict::Verified { .. })
        ));
        let m = refusal(verify_detached_at(
            &[&block(vec![], 0x0C)],
            &sig,
            SUMS,
            T0 + 10,
        ));
        assert!(m.contains("not a signing key"), "{m}");
        let revoked = self_sig(0x20, &[sub(2, &time(T0))]);
        let m = refusal(verify_detached_at(
            &[&block(revoked, 0x02)],
            &sig,
            SUMS,
            T0 + 10,
        ));
        assert!(m.contains("primary key that is revoked"), "{m}");
    }

    #[test]
    fn an_expired_signature_is_refused() {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let pk = key_packet(6, &sk);
        let key = armored(&[pk.clone(), uid(), certification(T0, 0, 0x03)]);
        let sig = sign(&sk, &pk, Some(10));
        assert!(matches!(
            verify_detached_at(&[&key], &sig, SUMS, T0 + 5),
            Ok(PgpVerdict::Verified { .. })
        ));
        let m = refusal(verify_detached_at(&[&key], &sig, SUMS, T0 + 10));
        assert!(m.contains("signature expired"), "{m}");
    }

    #[test]
    fn garbage_is_an_error_never_a_panic() {
        for n in 0..RSA_SIG.len() {
            let _ = verify_detached(&[RSA_KEY], &RSA_SIG[..n], SUMS);
        }
        for n in 0..RSA_KEY.len() {
            let _ = verify_detached(&[&RSA_KEY[..n]], RSA_SIG, SUMS);
        }
        assert!(verify_detached(&[RSA_KEY], b"\x00junk", SUMS).is_err());
    }
}
