use std::collections::HashMap;

use aes_gcm::{
    aead::{AeadInPlace, KeyInit},
    Aes256Gcm, Nonce, Tag,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use hmac::Hmac;
use md5::Md5;
use pbkdf2::pbkdf2;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

use crate::dom::Element;
use crate::error::{Result, XodError};

const FILE_ENC_MAGIC: &[u8; 8] = b"XODENC2\0";
const PBKDF2_ITERATIONS: u32 = 100_000;
const PROP_KEY_AAD: &[u8] = b"XOD property key v1";
const LEGACY_PROP_KEY_AAD: &[u8] = b"XOD legacy property key v1";
const LEGACY_SALT: &[u8] = b"XOD++::PropertyEncryptionSalt::v2";
const LEGACY_CONSTANT: &str = "XOD++DefaultPropertySecretKey";

/// Computes lowercase hex SHA-256 of a password string, matching XOD's passphrase derivation.
pub fn password_passphrase(password: &str) -> String {
    let digest = Sha256::digest(password.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn derive_pbkdf2_sha256(secret: &str, salt: &[u8]) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2::<Hmac<Sha256>>(secret.as_bytes(), salt, PBKDF2_ITERATIONS, &mut key)
        .expect("HMAC-SHA256 PBKDF2 cannot fail");
    key
}

fn aes_256_gcm_open(key: &[u8; 32], payload: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    if payload.len() < 28 {
        return Err(XodError::Crypto(
            "AES-GCM payload shorter than 12-byte nonce + 16-byte tag".to_string(),
        ));
    }
    let nonce = Nonce::from_slice(&payload[0..12]);
    let tag = Tag::from_slice(&payload[12..28]);
    let mut buf = payload[28..].to_vec();
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| XodError::Crypto("invalid AES-256 key length".to_string()))?;
    cipher
        .decrypt_in_place_detached(nonce, aad, &mut buf, tag)
        .map_err(|_| XodError::Crypto("AES-256-GCM authentication failed".to_string()))?;
    Ok(buf)
}

/// Wraps plaintext bytes in XOD's `XODENC2\0` AES-256-GCM envelope (PLAN-046 section 3.2).
///
/// `salt` and `nonce` are supplied by the caller so `xod-core` remains deterministic and
/// free of OS RNG dependencies on `wasm32-unknown-unknown`.
pub fn encrypt_file_xodenc2(
    plain: &[u8],
    password: &str,
    salt: [u8; 16],
    nonce: [u8; 12],
) -> Result<Vec<u8>> {
    let passphrase = password_passphrase(password);
    let key = derive_pbkdf2_sha256(&passphrase, &salt);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| XodError::Crypto("invalid AES-256 key length".to_string()))?;
    let mut ct = plain.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), FILE_ENC_MAGIC, &mut ct)
        .map_err(|_| XodError::Crypto("AES-256-GCM encryption failed".to_string()))?;
    let mut out = Vec::with_capacity(8 + 16 + 12 + 16 + ct.len());
    out.extend_from_slice(FILE_ENC_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(tag.as_slice());
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Hash algorithms supported by XOD's `[Crypto(...)]` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoHash {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

/// Computes lowercase hex hash matching XOD's `[Crypto]` hash properties.
pub fn hash_property(plain: &str, method: CryptoHash) -> String {
    let hex = |bytes: &[u8]| -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    };
    match method {
        CryptoHash::Md5 => hex(&Md5::digest(plain.as_bytes())),
        CryptoHash::Sha1 => hex(&Sha1::digest(plain.as_bytes())),
        CryptoHash::Sha256 => hex(&Sha256::digest(plain.as_bytes())),
        CryptoHash::Sha512 => hex(&Sha512::digest(plain.as_bytes())),
    }
}

/// Wraps a 32-byte database `PropertyKey` using PBKDF2-SHA256 + AES-256-GCM (`XOD property key v1` AAD),
/// returning `(salt_base64, wrapped_payload_base64)` ready for `<PropertyKey>`.
pub fn wrap_property_key(
    data_key: &[u8; 32],
    secret: &str,
    salt: [u8; 16],
    nonce: [u8; 12],
) -> Result<(String, String)> {
    let kek = derive_pbkdf2_sha256(secret, &salt);
    let cipher = Aes256Gcm::new_from_slice(&kek)
        .map_err(|_| XodError::Crypto("invalid KEK length".to_string()))?;
    let mut ct = data_key.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), PROP_KEY_AAD, &mut ct)
        .map_err(|_| XodError::Crypto("PropertyKey wrap failed".to_string()))?;
    let mut payload = Vec::with_capacity(12 + 16 + ct.len());
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(tag.as_slice());
    payload.extend_from_slice(&ct);
    Ok((BASE64.encode(salt), BASE64.encode(payload)))
}

/// Encrypts a scalar property string as `enc:aes256k:<base64(nonce|tag|ct)>` (PLAN-046 section 7.6).
pub fn encrypt_property_aes256k(
    plain: &str,
    data_key: &[u8; 32],
    nonce: [u8; 12],
) -> Result<String> {
    let cipher = Aes256Gcm::new_from_slice(data_key)
        .map_err(|_| XodError::Crypto("invalid data key length".to_string()))?;
    let mut ct = plain.as_bytes().to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), &[], &mut ct)
        .map_err(|_| XodError::Crypto("property encryption failed".to_string()))?;
    let mut payload = Vec::with_capacity(12 + 16 + ct.len());
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(tag.as_slice());
    payload.extend_from_slice(&ct);
    Ok(format!("enc:aes256k:{}", BASE64.encode(payload)))
}

/// Unwraps `XODENC2\0` whole-file encryption envelopes (PLAN-046 section 3.2).
///
/// Derived PBKDF2 keys are cached per 16-byte salt so reading a database with
/// many pages does not pay PBKDF2 repeatedly when salts match.
pub struct FileUnwrapper {
    passphrase: Option<String>,
    key_cache: HashMap<[u8; 16], [u8; 32]>,
}

impl FileUnwrapper {
    pub fn new(password: Option<&str>) -> Self {
        Self {
            passphrase: password.filter(|p| !p.is_empty()).map(password_passphrase),
            key_cache: HashMap::new(),
        }
    }

    pub fn unwrap<'a>(&mut self, buf: &'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>> {
        if buf.len() < 8 || &buf[0..8] != FILE_ENC_MAGIC {
            return Ok(std::borrow::Cow::Borrowed(buf));
        }
        let Some(passphrase) = self.passphrase.as_deref() else {
            return Err(XodError::Crypto(
                "an encrypted file and no password".to_string(),
            ));
        };
        if buf.len() < 8 + 16 + 12 + 16 {
            return Err(XodError::Crypto(
                "XODENC2 envelope truncated before header end".to_string(),
            ));
        }
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&buf[8..24]);
        let key = *self
            .key_cache
            .entry(salt)
            .or_insert_with(|| derive_pbkdf2_sha256(passphrase, &salt));
        let plain = aes_256_gcm_open(&key, &buf[24..], FILE_ENC_MAGIC)?;
        Ok(std::borrow::Cow::Owned(plain))
    }
}

/// Decrypts `[Crypto(AES256)]` property values (`enc:aes256k:` and legacy `enc:aes256:`),
/// per PLAN-046 section 7.6.
///
/// Legacy PBKDF2 keys are derived lazily on the first `enc:aes256:` value so
/// databases without legacy encrypted properties pay zero PBKDF2 cost.
pub struct PropertyDecrypter {
    data_key: Option<[u8; 32]>,
    passphrase: Option<String>,
    wrapped_legacy_keys: Vec<String>,
    legacy_keys: std::cell::OnceCell<Vec<[u8; 32]>>,
}

impl PropertyDecrypter {
    pub fn from_database_root(
        db_root: &Element,
        password: Option<&str>,
        application_key: Option<&str>,
    ) -> Result<Self> {
        let passphrase = password.filter(|p| !p.is_empty()).map(password_passphrase);
        let mut data_key = None;

        if let Some(key_elm) = db_root.child("PropertyKey") {
            let secret = if key_elm.attr("protector") == Some("application") {
                application_key.filter(|s| !s.is_empty())
            } else {
                passphrase.as_deref()
            };
            if let Some(secret) = secret {
                let salt_b64 = key_elm
                    .attr("salt")
                    .ok_or_else(|| XodError::Crypto("PropertyKey missing salt".to_string()))?;
                let salt = BASE64
                    .decode(salt_b64)
                    .map_err(|e| XodError::Crypto(format!("invalid PropertyKey salt: {e}")))?;
                let wrapped_b64 = key_elm.text.as_deref().unwrap_or("");
                let wrapped = BASE64
                    .decode(wrapped_b64)
                    .map_err(|e| XodError::Crypto(format!("invalid PropertyKey payload: {e}")))?;
                let kek = derive_pbkdf2_sha256(secret, &salt);
                let raw_key = aes_256_gcm_open(&kek, &wrapped, PROP_KEY_AAD)?;
                if raw_key.len() != 32 {
                    return Err(XodError::Crypto(format!(
                        "unwrapped PropertyKey has length {}, expected 32",
                        raw_key.len()
                    )));
                }
                let mut dk = [0u8; 32];
                dk.copy_from_slice(&raw_key);
                data_key = Some(dk);
            }
        }

        let wrapped_legacy_keys = db_root
            .children_named("LegacyPropertyKey")
            .filter_map(|e| e.text.clone())
            .collect();

        Ok(Self {
            data_key,
            passphrase,
            wrapped_legacy_keys,
            legacy_keys: std::cell::OnceCell::new(),
        })
    }

    fn legacy_keys(&self) -> Result<&[[u8; 32]]> {
        if let Some(keys) = self.legacy_keys.get() {
            return Ok(keys);
        }
        let mut keys = Vec::new();
        if let Some(ref pass) = self.passphrase {
            keys.push(derive_pbkdf2_sha256(pass, LEGACY_SALT));
        }
        keys.push(derive_pbkdf2_sha256(LEGACY_CONSTANT, LEGACY_SALT));

        if let Some(dk) = self.data_key {
            for b64 in &self.wrapped_legacy_keys {
                let payload = BASE64.decode(b64).map_err(|e| {
                    XodError::Crypto(format!("invalid LegacyPropertyKey payload: {e}"))
                })?;
                let raw_key = aes_256_gcm_open(&dk, &payload, LEGACY_PROP_KEY_AAD)?;
                if raw_key.len() == 32 {
                    let mut lk = [0u8; 32];
                    lk.copy_from_slice(&raw_key);
                    keys.push(lk);
                }
            }
        }
        let _ = self.legacy_keys.set(keys);
        Ok(self.legacy_keys.get().unwrap())
    }

    /// Decrypts a single `enc:aes256k:...` or `enc:aes256:...` value.
    pub fn decrypt(&self, value: &str) -> Result<String> {
        if let Some(b64) = value.strip_prefix("enc:aes256k:") {
            let dk = self.data_key.ok_or_else(|| {
                XodError::Crypto("an AES256 value and no key for it".to_string())
            })?;
            let payload = BASE64
                .decode(b64)
                .map_err(|e| XodError::Crypto(format!("invalid enc:aes256k payload: {e}")))?;
            let plain = aes_256_gcm_open(&dk, &payload, &[])?;
            return String::from_utf8(plain)
                .map_err(|e| XodError::Crypto(format!("decrypted property is not utf-8: {e}")));
        }
        if let Some(b64) = value.strip_prefix("enc:aes256:") {
            let payload = BASE64
                .decode(b64)
                .map_err(|e| XodError::Crypto(format!("invalid enc:aes256 payload: {e}")))?;
            for key in self.legacy_keys()? {
                if let Ok(plain) = aes_256_gcm_open(key, &payload, &[]) {
                    return String::from_utf8(plain).map_err(|e| {
                        XodError::Crypto(format!("decrypted property is not utf-8: {e}"))
                    });
                }
            }
            return Err(XodError::Crypto(
                "a 2.0 AES256 value no key opens".to_string(),
            ));
        }
        Err(XodError::Crypto(format!(
            "unsupported encrypted property prefix: {value}"
        )))
    }
}
