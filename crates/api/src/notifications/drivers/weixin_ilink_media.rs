//! AES-128-ECB (PKCS#7) media encryption and CDN image upload helpers
//! for Personal WeChat iLink (`weixin_ilink`).

use std::net::SocketAddr;

use aes::Aes128;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use serde_json::{Value, json};

use super::telegram_http::{SEND_TIMEOUT, read_response_text};
use super::url_guard::{is_public_url, validate_remote_url};
use super::wecom_bot_protocol::md5_hex;
use super::weixin_ilink_protocol::{
    STALE_TOKEN_ERRCODE, build_no_redirect_direct_agent, extract_errcode, extract_errmsg,
    post_json, redact_ilink,
};

pub(super) enum UploadImageOutcome {
    Uploaded {
        download_param: String,
        aes_key_hex: String,
        cipher_size: usize,
    },
    Stale(String),
    Failed(String),
}

pub(super) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Encrypts plaintext using AES-128-ECB with PKCS#7 padding.
pub(super) fn encrypt_aes128_ecb_pkcs7(plaintext: &[u8], key: &[u8; 16]) -> Vec<u8> {
    let pad_len = 16 - (plaintext.len() % 16);
    let mut buf = Vec::with_capacity(plaintext.len() + pad_len);
    buf.extend_from_slice(plaintext);
    buf.resize(plaintext.len() + pad_len, pad_len as u8);
    let cipher = Aes128::new(GenericArray::from_slice(key));
    for block in buf.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
    }
    buf
}

pub(super) fn upload_image_to_cdn(
    agent: &ureq::Agent,
    base_url: &str,
    cdn_base_url: &str,
    self_listen: Option<SocketAddr>,
    bot_token: &str,
    to_user_id: &str,
    plaintext: &[u8],
) -> UploadImageOutcome {
    if plaintext.is_empty() {
        return UploadImageOutcome::Failed("image payload is empty".to_string());
    }
    let aes_key = uuid::Uuid::new_v4().into_bytes();
    let aes_key_hex = hex_encode(&aes_key);
    let filekey = hex_encode(&uuid::Uuid::new_v4().into_bytes());
    let rawfilemd5 = md5_hex(plaintext);
    let ciphertext = encrypt_aes128_ecb_pkcs7(plaintext, &aes_key);

    let payload = match request_upload_url(
        agent,
        base_url,
        bot_token,
        to_user_id,
        &filekey,
        plaintext.len(),
        &rawfilemd5,
        ciphertext.len(),
        &aes_key_hex,
    ) {
        Ok(val) => val,
        Err(outcome) => return outcome,
    };

    let upload_url =
        match resolve_cdn_upload_url(&payload, base_url, cdn_base_url, &filekey, self_listen) {
            Ok(u) => u,
            Err(err) => return UploadImageOutcome::Failed(err),
        };
    let upload_agent =
        build_no_redirect_direct_agent(SEND_TIMEOUT, self_listen, !is_public_url(base_url));
    let mut cdn_resp = match upload_agent
        .post(&upload_url)
        .header("Content-Type", "application/octet-stream")
        .send(&ciphertext[..])
    {
        Ok(resp) => resp,
        Err(err) => {
            return UploadImageOutcome::Failed(redact_ilink(
                &format!("CDN upload transport error: {err}"),
                bot_token,
            ));
        }
    };
    let cdn_status = cdn_resp.status().as_u16();
    if !(200..300).contains(&cdn_status) {
        let _ = read_response_text(&mut cdn_resp);
        return UploadImageOutcome::Failed(format!("CDN upload HTTP {cdn_status}"));
    }
    let Some(download_param) = cdn_resp
        .headers()
        .get("x-encrypted-param")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return UploadImageOutcome::Failed("CDN upload missing x-encrypted-param header".into());
    };
    UploadImageOutcome::Uploaded {
        download_param,
        aes_key_hex,
        cipher_size: ciphertext.len(),
    }
}

#[allow(clippy::too_many_arguments)]
fn request_upload_url(
    agent: &ureq::Agent,
    base_url: &str,
    bot_token: &str,
    to_user_id: &str,
    filekey: &str,
    rawsize: usize,
    rawfilemd5: &str,
    filesize: usize,
    aes_key_hex: &str,
) -> Result<Value, UploadImageOutcome> {
    let url = format!("{}/ilink/bot/getuploadurl", base_url.trim_end_matches('/'));
    let body = json!({
        "filekey": filekey,
        "media_type": 1,
        "to_user_id": to_user_id,
        "rawsize": rawsize,
        "rawfilemd5": rawfilemd5,
        "filesize": filesize,
        "no_need_thumb": true,
        "aeskey": aes_key_hex,
    });
    let (status, text) = post_json(agent, &url, body, Some(bot_token), true).map_err(|err| {
        UploadImageOutcome::Failed(redact_ilink(
            &format!("getuploadurl failed: {err}"),
            bot_token,
        ))
    })?;
    if !(200..300).contains(&status) {
        return Err(UploadImageOutcome::Failed(format!(
            "getuploadurl HTTP {status}"
        )));
    }
    let payload: Value = serde_json::from_str(&text)
        .map_err(|_| UploadImageOutcome::Failed("getuploadurl invalid JSON".to_string()))?;
    if let Some(code) = extract_errcode(&payload)
        && code != 0
    {
        if code == STALE_TOKEN_ERRCODE {
            return Err(UploadImageOutcome::Stale(redact_ilink(
                &format!(
                    "微信登录凭据已失效（errcode -14: {}），请重新扫码绑定",
                    extract_errmsg(&payload)
                ),
                bot_token,
            )));
        }
        return Err(UploadImageOutcome::Failed(redact_ilink(
            &format!("getuploadurl errcode {code}: {}", extract_errmsg(&payload)),
            bot_token,
        )));
    }
    Ok(payload)
}

fn resolve_cdn_upload_url(
    payload: &Value,
    base_url: &str,
    cdn_base_url: &str,
    filekey: &str,
    self_listen: Option<SocketAddr>,
) -> Result<String, String> {
    let raw_full = payload
        .get("upload_full_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let candidate = if let Some(full) = raw_full {
        full.to_string()
    } else {
        let upload_param = payload
            .get("upload_param")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "getuploadurl missing upload_param and upload_full_url".to_string())?;
        let mut url = url::Url::parse(&format!("{}/upload", cdn_base_url.trim_end_matches('/')))
            .map_err(|err| format!("invalid cdn_base_url: {err}"))?;
        url.query_pairs_mut()
            .append_pair("encrypted_query_param", upload_param)
            .append_pair("filekey", filekey);
        url.to_string()
    };
    let validated = validate_remote_url(&candidate, base_url, self_listen, true)?;
    Ok(validated.to_string())
}
