//! ADB RSA key material for the classic AUTH handshake (#8).
//!
//! ADB devices authenticate the host with a 2048-bit RSA key: the device
//! sends a 20-byte token, the host replies with `AUTH SIGNATURE`
//! (PKCS#1 v1.5 with SHA-1 DigestInfo over the token) or, when the key is
//! not yet authorized, `AUTH RSAPUBLICKEY` in the Android "android_pubkey"
//! format (base64 of the little-endian RSAPublicKey struct + " user@host\0").
//!
//! adb's `RSA_sign(NID_sha1, token, 20)` treats the token as the *already
//! hashed* digest, so we build the SHA-1 DigestInfo ourselves and do the raw
//! RSA op instead of double-hashing through a generic `SigningKey`.

use std::io;
use std::path::Path;

use anyhow::{Context, Result};
use rsa::pkcs1::{DecodeRsaPrivateKey, EncodeRsaPrivateKey};
use rsa::traits::{PrivateKeyParts, PublicKeyParts};
use rsa::{BigUint, RsaPrivateKey};
use tokio::task;

/// RSA key size adb expects (ANDROID_PUBKEY_ENCODED_SIZE assumes 2048 bits).
const KEY_BITS: usize = 2048;
/// Byte size of the modulus (and of the signature).
const KEY_BYTES: usize = KEY_BITS / 8;
/// u32 words of the modulus in the encoded public key.
const KEY_WORDS: usize = KEY_BYTES / 4;
/// ASN.1 DigestInfo prefix for SHA-1 (`SEQUENCE { OID 1.3.14.3.2.26, NULL }`
/// followed by an OCTET STRING of 20 bytes).
const SHA1_DIGEST_INFO_PREFIX: [u8; 15] = [
    0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04, 0x14,
];

/// Size of the encoded android public key struct:
/// `key_bits` + `n0inv` + `n[64]` + `rr[64]` + `exponent`, all u32 LE.
pub(crate) const ANDROID_PUBKEY_ENCODED_SIZE: usize = 3 * 4 + KEY_WORDS * 4 * 2;

/// An ADB RSA key (2048-bit) with its DER-encoded private parts.
#[derive(Clone)]
pub(crate) struct AdbKey {
    private: RsaPrivateKey,
}

impl std::fmt::Debug for AdbKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdbKey").finish_non_exhaustive()
    }
}

impl AdbKey {
    /// Generates a fresh 2048-bit key. CPU-heavy (seconds of pure-Rust
    /// big-integer work), so it runs on the blocking pool.
    pub(crate) async fn generate() -> Result<Self> {
        Self::generate_with_bits(KEY_BITS).await
    }

    /// Generates a key of an arbitrary size (tests use smaller keys for
    /// speed; the android_pubkey format requires [`KEY_BITS`]).
    pub(crate) async fn generate_with_bits(bits: usize) -> Result<Self> {
        task::spawn_blocking(move || {
            let mut rng = rsa::rand_core::OsRng;
            let private =
                RsaPrivateKey::new(&mut rng, bits).context("Failed to generate ADB RSA key")?;
            Ok(Self { private })
        })
        .await
        .context("ADB key generation task panicked")?
    }

    /// Loads a PKCS#1 DER key from `path`, generating and persisting a new
    /// one when the file does not exist yet.
    pub(crate) async fn load_or_create(path: &Path) -> Result<Self> {
        match tokio::fs::read(path).await {
            Ok(der) => Self::from_pkcs1_der(&der),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let key = Self::generate().await?;
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .with_context(|| format!("Failed to create {}", parent.display()))?;
                }
                let der = key.private.to_pkcs1_der()?;
                tokio::fs::write(path, der.as_bytes())
                    .await
                    .with_context(|| format!("Failed to save ADB key to {}", path.display()))?;
                Ok(key)
            }
            Err(error) => Err(anyhow::Error::new(error)
                .context(format!("Failed to read ADB key at {}", path.display()))),
        }
    }

    pub(crate) fn from_pkcs1_der(der: &[u8]) -> Result<Self> {
        let private = RsaPrivateKey::from_pkcs1_der(der)
            .map_err(|error| anyhow::anyhow!("Invalid ADB key DER: {error}"))?;
        Ok(Self { private })
    }

    /// Signs a 20-byte AUTH token the way `RSA_sign(NID_sha1)` does:
    /// DigestInfo(SHA-1) || token, PKCS#1 v1.5 type-1 padded, raw RSA.
    pub(crate) fn sign_token(&self, token: &[u8]) -> Result<Vec<u8>> {
        if token.len() != 20 {
            anyhow::bail!("ADB AUTH token must be 20 bytes, got {}", token.len());
        }
        let mut digest_info = Vec::with_capacity(SHA1_DIGEST_INFO_PREFIX.len() + 20);
        digest_info.extend_from_slice(&SHA1_DIGEST_INFO_PREFIX);
        digest_info.extend_from_slice(token);
        let signature = self.raw_pkcs1v15_sign(&digest_info)?;
        Ok(signature)
    }

    /// PKCS#1 v1.5 type-1 padding + raw RSA private-key operation.
    fn raw_pkcs1v15_sign(&self, digest_info: &[u8]) -> Result<Vec<u8>> {
        // EM = 0x00 || 0x01 || PS(0xff) || 0x00 || T
        let t_len = digest_info.len();
        let padding_len = KEY_BYTES - t_len - 3;
        anyhow::ensure!(
            padding_len >= 8,
            "ADB key too small for PKCS#1 v1.5 signature of {t_len} bytes"
        );
        let mut em = Vec::with_capacity(KEY_BYTES);
        em.push(0x00);
        em.push(0x01);
        em.resize(KEY_BYTES - t_len - 1, 0xff);
        em.push(0x00);
        em.extend_from_slice(digest_info);

        let (n, d) = (self.private.n(), self.private.d());
        let m = BigUint::from_bytes_be(&em);
        let signature = m.modpow(d, n);
        let bytes = signature.to_bytes_be();
        let mut fixed = vec![0_u8; KEY_BYTES];
        fixed[KEY_BYTES - bytes.len()..].copy_from_slice(&bytes);
        Ok(fixed)
    }

    /// Encodes the public key in Android's `android_pubkey` format and wraps
    /// it as the `AUTH RSAPUBLICKEY` payload:
    /// `base64(struct) + " " + user + "\0"` (this is what `adbkey.pub` holds).
    pub(crate) fn public_key_blob(&self) -> Vec<u8> {
        let encoded = self.encode_android_pubkey();
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&encoded);
        let mut blob = b64.into_bytes();
        blob.extend_from_slice(b" yaas@\0");
        blob
    }

    /// Little-endian `RSAPublicKey` struct: key_bits, n0inv, n[64], rr[64],
    /// exponent (all u32 LE words of the big-endian integers).
    pub(crate) fn encode_android_pubkey(&self) -> Vec<u8> {
        let n = self.private.n().to_bytes_be();
        let n = {
            let mut fixed = vec![0_u8; KEY_BYTES];
            fixed[KEY_BYTES - n.len()..].copy_from_slice(&n);
            fixed
        };
        let big_n = BigUint::from_bytes_be(&n);
        // n0inv = -n^{-1} mod 2^32, via Newton iteration on the low word
        // (n mod 2^32) — no big-integer modular inverse needed.
        let n_low = u32::from_be_bytes(n[KEY_BYTES - 4..].try_into().expect("modulus word"));
        let n0inv = {
            let mut x: u64 = 1; // odd seed; converges to n_low^{-1} mod 2^32
            for _ in 0..5 {
                x = x.wrapping_mul(2_u64.wrapping_sub(n_low as u64).wrapping_mul(x)) & 0xffff_ffff;
            }
            (x as u32).wrapping_neg()
        };
        // rr = R^2 mod n with R = 2^2048
        let r = BigUint::from(1_u8) << KEY_BITS;
        let rr = (&r * &r) % big_n;
        let rr_bytes = rr.to_bytes_be();
        let mut rr_fixed = vec![0_u8; KEY_BYTES];
        rr_fixed[KEY_BYTES - rr_bytes.len()..].copy_from_slice(&rr_bytes);

        // Serialize u32 words: the struct stores each word little-endian and
        // the integer words go least-significant first.
        let words_le = |big_endian_bytes: &[u8], out: &mut Vec<u8>| {
            for word in big_endian_bytes.chunks_exact(4).rev() {
                let value = u32::from_be_bytes(word.try_into().expect("word"));
                out.extend_from_slice(&value.to_le_bytes());
            }
        };

        let mut out = Vec::with_capacity(ANDROID_PUBKEY_ENCODED_SIZE);
        out.extend_from_slice(&(KEY_BITS as u32).to_le_bytes());
        out.extend_from_slice(&n0inv.to_le_bytes());
        words_le(&n, &mut out);
        words_le(&rr_fixed, &mut out);
        // Public exponent (65537) as u32 LE; its big-endian encoding is
        // usually 3 bytes, so pad to 4 before the read.
        let e_bytes = self.private.e().to_bytes_be();
        let mut e_be4 = [0_u8; 4];
        let e_start = 4usize.saturating_sub(e_bytes.len());
        e_be4[e_start..].copy_from_slice(&e_bytes);
        out.extend_from_slice(&u32::from_be_bytes(e_be4).to_le_bytes());
        debug_assert_eq!(out.len(), ANDROID_PUBKEY_ENCODED_SIZE);
        out
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use base64::Engine as _;

    use super::*;

    async fn test_key() -> Arc<AdbKey> {
        // One 2048-bit keygen shared by all tests (pure-Rust keygen is slow;
        // android_pubkey requires 2048 bits, so no smaller test key).
        static KEY: tokio::sync::OnceCell<Arc<AdbKey>> = tokio::sync::OnceCell::const_new();
        KEY.get_or_init(|| async { Arc::new(AdbKey::generate().await.expect("keygen")) })
            .await
            .clone()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn generates_and_signs_token() {
        let key = test_key().await;
        let token = [7_u8; 20];
        let signature = key.sign_token(&token).unwrap();
        assert_eq!(signature.len(), KEY_BYTES);

        // Verify by raw public op: signature^e mod n must equal the padded EM.
        let m = BigUint::from_bytes_be(&signature)
            .modpow(&rsa::BigUint::from(65537_u32), key.private.n());
        let mut digest_info = SHA1_DIGEST_INFO_PREFIX.to_vec();
        digest_info.extend_from_slice(&token);
        let mut em = vec![0x00, 0x01];
        em.resize(KEY_BYTES - digest_info.len() - 1, 0xff);
        em.push(0x00);
        em.extend_from_slice(&digest_info);
        assert_eq!(m, BigUint::from_bytes_be(&em));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_wrong_token_size() {
        let key = test_key().await;
        assert!(key.sign_token(&[0_u8; 19]).is_err());
        assert!(key.sign_token(&[0_u8; 21]).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn encodes_android_pubkey_struct() {
        let key = test_key().await;
        let encoded = key.encode_android_pubkey();
        assert_eq!(encoded.len(), ANDROID_PUBKEY_ENCODED_SIZE);
        // First word: key bits (2048) little-endian.
        assert_eq!(&encoded[0..4], &2048_u32.to_le_bytes());
        // Last word: public exponent 65537 little-endian.
        let exp_start = encoded.len() - 4;
        assert_eq!(&encoded[exp_start..], &65537_u32.to_le_bytes());
        // The modulus words must reconstruct the key's modulus. Each word is a
        // u32 little-endian, and the words run least-significant first, so read
        // the chunks in reverse order to get the big-endian integer.
        let mut n_be = Vec::with_capacity(KEY_BYTES);
        for word in encoded[8..8 + KEY_BYTES].chunks_exact(4).rev() {
            let value = u32::from_le_bytes(word.try_into().unwrap());
            n_be.extend_from_slice(&value.to_be_bytes());
        }
        assert_eq!(BigUint::from_bytes_be(&n_be), *key.private.n());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn public_key_blob_is_base64_plus_user() {
        let key = test_key().await;
        let blob = key.public_key_blob();
        let blob_str = String::from_utf8(blob).unwrap();
        assert!(blob_str.ends_with(" yaas@\0"));
        let (b64, _rest) = blob_str.split_once(' ').unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(decoded.len(), ANDROID_PUBKEY_ENCODED_SIZE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn round_trips_through_der_file() {
        let key = test_key().await;
        let der = key.private.to_pkcs1_der().unwrap();
        let loaded = AdbKey::from_pkcs1_der(der.as_bytes()).unwrap();
        let token = [3_u8; 20];
        assert_eq!(loaded.sign_token(&token).unwrap(), key.sign_token(&token).unwrap());
    }
}
