//! Enterprise WeChat (WeCom) webhook callback signature verification,
//! AES-256-CBC (32-byte PKCS#7) encryption/decryption, and XML parsing.

use aes::Aes256;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use sha1::{Digest, Sha1};

// WeCom's official documentation example EncodingAESKey has non-zero trailing
// Base64 bits (accepted by Python/Go/Java SDKs). Only key decoding allows them.
const WECOM_KEY_BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical)
        .with_decode_allow_trailing_bits(true),
);

type Aes256CbcDec = cbc::Decryptor<Aes256>;
type Aes256CbcEnc = cbc::Encryptor<Aes256>;

const WECOM_PKCS7_BLOCK_SIZE: usize = 32;
const AES_BLOCK_SIZE: usize = 16;
const RANDOM_PREFIX_LEN: usize = 16;
const MSG_LEN_PREFIX_LEN: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WecomCryptoError {
    #[error("invalid WeCom callback signature")]
    InvalidSignature,
    #[error("invalid WeCom EncodingAESKey: {0}")]
    InvalidAesKey(String),
    #[error("invalid WeCom encrypted payload: {0}")]
    InvalidPayload(String),
    #[error("failed to decrypt WeCom payload")]
    DecryptFailed,
    #[error("WeCom receive_id does not match configured corp_id")]
    CorpIdMismatch,
    #[error("invalid WeCom XML: {0}")]
    InvalidXml(String),
    #[error("missing required XML field '{0}'")]
    MissingField(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WecomXmlMessage {
    pub to_user_name: String,
    pub from_user_name: String,
    pub msg_type: String,
    pub content: Option<String>,
    pub event: Option<String>,
    pub event_key: Option<String>,
    pub msg_id: Option<String>,
    pub create_time: Option<i64>,
    pub agent_id: Option<i64>,
}

/// Computes the lowercase hex SHA-1 signature over sorted `[token, timestamp, nonce, encrypt]`.
pub fn compute_signature(token: &str, timestamp: &str, nonce: &str, encrypt: &str) -> String {
    let mut parts = [token, timestamp, nonce, encrypt];
    parts.sort_unstable();
    let mut hasher = Sha1::new();
    for part in parts {
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Verifies a WeCom callback SHA-1 signature using constant-time byte comparison.
pub fn verify_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    encrypt: &str,
    expected_sig: &str,
) -> Result<(), WecomCryptoError> {
    let computed = compute_signature(token, timestamp, nonce, encrypt);
    let candidate = expected_sig.trim().to_ascii_lowercase();
    if candidate.len() != computed.len()
        || !constant_time_eq(candidate.as_bytes(), computed.as_bytes())
    {
        return Err(WecomCryptoError::InvalidSignature);
    }
    Ok(())
}

/// Decodes a 43-character Base64 WeCom `EncodingAESKey` into a 32-byte AES-256 key.
pub fn decode_aes_key(encoding_aes_key: &str) -> Result<[u8; 32], WecomCryptoError> {
    let trimmed = encoding_aes_key.trim();
    if trimmed.len() != 43 {
        return Err(WecomCryptoError::InvalidAesKey(
            "must be exactly 43 Base64 characters".to_string(),
        ));
    }
    let padded = format!("{trimmed}=");
    let decoded = WECOM_KEY_BASE64
        .decode(padded.as_bytes())
        .map_err(|err| WecomCryptoError::InvalidAesKey(err.to_string()))?;
    let key: [u8; 32] = decoded
        .try_into()
        .map_err(|_| WecomCryptoError::InvalidAesKey("must decode to 32 bytes".to_string()))?;
    Ok(key)
}

/// Decrypts a Base64 WeCom ciphertext using AES-256-CBC and validates 32-byte PKCS#7 padding
/// and trailing `receive_id == expected_corp_id`.
pub fn decrypt_payload(
    encoding_aes_key: &str,
    expected_corp_id: &str,
    encrypt_b64: &str,
) -> Result<String, WecomCryptoError> {
    let key = decode_aes_key(encoding_aes_key)?;
    let iv = &key[..AES_BLOCK_SIZE];
    let compact: String = encrypt_b64
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    let mut buf = BASE64_STD
        .decode(compact.as_bytes())
        .map_err(|err| WecomCryptoError::InvalidPayload(err.to_string()))?;
    if buf.is_empty() || !buf.len().is_multiple_of(AES_BLOCK_SIZE) {
        return Err(WecomCryptoError::DecryptFailed);
    }
    let plain = Aes256CbcDec::new(&key.into(), iv.into())
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .map_err(|_| WecomCryptoError::DecryptFailed)?;
    let unpadded = wecom_pkcs7_unpad(plain)?;
    if unpadded.len() < RANDOM_PREFIX_LEN + MSG_LEN_PREFIX_LEN {
        return Err(WecomCryptoError::DecryptFailed);
    }
    let len_bytes: [u8; 4] = unpadded[RANDOM_PREFIX_LEN..RANDOM_PREFIX_LEN + MSG_LEN_PREFIX_LEN]
        .try_into()
        .map_err(|_| WecomCryptoError::DecryptFailed)?;
    let msg_len = u32::from_be_bytes(len_bytes) as usize;
    let msg_start = RANDOM_PREFIX_LEN + MSG_LEN_PREFIX_LEN;
    let msg_end = msg_start
        .checked_add(msg_len)
        .ok_or(WecomCryptoError::DecryptFailed)?;
    if msg_end > unpadded.len() {
        return Err(WecomCryptoError::DecryptFailed);
    }
    let receive_id = &unpadded[msg_end..];
    if !constant_time_eq(receive_id, expected_corp_id.as_bytes()) {
        return Err(WecomCryptoError::CorpIdMismatch);
    }
    String::from_utf8(unpadded[msg_start..msg_end].to_vec())
        .map_err(|err| WecomCryptoError::InvalidPayload(format!("invalid UTF-8: {err}")))
}

/// Encrypts plaintext into a Base64 WeCom AES-256-CBC payload (32-byte PKCS#7 padded).
pub fn encrypt_payload(
    encoding_aes_key: &str,
    corp_id: &str,
    plaintext: &str,
) -> Result<String, WecomCryptoError> {
    let key = decode_aes_key(encoding_aes_key)?;
    let iv = &key[..AES_BLOCK_SIZE];
    let random_prefix = uuid::Uuid::new_v4().into_bytes();
    let msg_bytes = plaintext.as_bytes();
    let corp_bytes = corp_id.as_bytes();
    let msg_len = u32::try_from(msg_bytes.len())
        .map_err(|_| WecomCryptoError::InvalidPayload("plaintext too large".to_string()))?;

    let raw_len = random_prefix.len() + MSG_LEN_PREFIX_LEN + msg_bytes.len() + corp_bytes.len();
    let pad_len = WECOM_PKCS7_BLOCK_SIZE - (raw_len % WECOM_PKCS7_BLOCK_SIZE);
    let mut buf = Vec::with_capacity(raw_len + pad_len);
    buf.extend_from_slice(&random_prefix);
    buf.extend_from_slice(&msg_len.to_be_bytes());
    buf.extend_from_slice(msg_bytes);
    buf.extend_from_slice(corp_bytes);
    buf.resize(raw_len + pad_len, pad_len as u8);

    let total_len = buf.len();
    let ciphertext = Aes256CbcEnc::new(&key.into(), iv.into())
        .encrypt_padded_mut::<NoPadding>(&mut buf, total_len)
        .map_err(|_| WecomCryptoError::InvalidPayload("encryption failed".to_string()))?;
    Ok(BASE64_STD.encode(ciphertext))
}

/// Verifies the callback signature and decrypts a WeCom URL-verification `echostr`.
pub fn verify_and_decrypt_echostr(
    token: &str,
    aes_key: &str,
    corp_id: &str,
    sig: &str,
    ts: &str,
    nonce: &str,
    echostr: &str,
) -> Result<String, WecomCryptoError> {
    verify_signature(token, ts, nonce, echostr, sig)?;
    decrypt_payload(aes_key, corp_id, echostr)
}

/// Extracts `<Encrypt>` from outer callback XML, verifies signature, decrypts, and parses the inner XML.
pub fn verify_and_decrypt_message(
    token: &str,
    aes_key: &str,
    corp_id: &str,
    sig: &str,
    ts: &str,
    nonce: &str,
    body_xml: &str,
) -> Result<WecomXmlMessage, WecomCryptoError> {
    let encrypt = extract_encrypt_field(body_xml)?;
    verify_signature(token, ts, nonce, &encrypt, sig)?;
    let inner_xml = decrypt_payload(aes_key, corp_id, &encrypt)?;
    parse_message_xml(&inner_xml)
}

fn extract_encrypt_field(body_xml: &str) -> Result<String, WecomCryptoError> {
    let doc = roxmltree::Document::parse(body_xml)
        .map_err(|err| WecomCryptoError::InvalidXml(err.to_string()))?;
    let val = child_text(doc.root_element(), "Encrypt")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or(WecomCryptoError::MissingField("Encrypt"))?;
    Ok(val)
}

fn parse_message_xml(xml: &str) -> Result<WecomXmlMessage, WecomCryptoError> {
    let doc = roxmltree::Document::parse(xml)
        .map_err(|err| WecomCryptoError::InvalidXml(err.to_string()))?;
    let root = doc.root_element();
    let required = |name: &'static str| {
        child_text(root, name)
            .filter(|s| !s.is_empty())
            .ok_or(WecomCryptoError::MissingField(name))
    };
    let to_user_name = required("ToUserName")?;
    let from_user_name = required("FromUserName")?;
    let msg_type = required("MsgType")?;
    let content = child_text(root, "Content");
    let event = child_text(root, "Event")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let event_key = child_text(root, "EventKey")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let msg_id = child_text(root, "MsgId").filter(|s| !s.is_empty());
    let create_time = child_text(root, "CreateTime").and_then(|s| s.trim().parse::<i64>().ok());
    let agent_id = child_text(root, "AgentID").and_then(|s| s.trim().parse::<i64>().ok());
    Ok(WecomXmlMessage {
        to_user_name,
        from_user_name,
        msg_type,
        content,
        event,
        event_key,
        msg_id,
        create_time,
        agent_id,
    })
}

fn child_text(parent: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    let node = parent
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == tag)?;
    let mut out = String::new();
    for child in node.children() {
        if let Some(t) = child.text() {
            out.push_str(t);
        }
    }
    Some(out)
}

fn wecom_pkcs7_unpad(plain: &[u8]) -> Result<&[u8], WecomCryptoError> {
    let &last = plain.last().ok_or(WecomCryptoError::DecryptFailed)?;
    let pad = last as usize;
    if pad == 0 || pad > WECOM_PKCS7_BLOCK_SIZE || pad > plain.len() {
        return Err(WecomCryptoError::DecryptFailed);
    }
    let start = plain.len() - pad;
    let mut diff = 0u8;
    for &byte in &plain[start..] {
        diff |= byte ^ last;
    }
    if diff != 0 {
        return Err(WecomCryptoError::DecryptFailed);
    }
    Ok(&plain[..start])
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
