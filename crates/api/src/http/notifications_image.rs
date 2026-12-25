//! Image extraction helper for `POST /api/v1/notifications/settings/default-image`.
//!
//! Supports raw `image/jpeg` / `image/png` bytes, `multipart/form-data` (`file` field),
//! and JSON `{"data_url": "data:image/...;base64,..."}`.

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;

use crate::http::err;
use crate::notifications::default_image::DEFAULT_IMAGE_MAX_UPLOAD_BYTES;

pub(super) fn extract_uploaded_image_bytes(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Vec<u8>, Response> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.starts_with("multipart/form-data") {
        extract_multipart_file(headers, body)
    } else if ct.starts_with("application/json") {
        extract_json_data_url(body)
    } else {
        if body.is_empty() {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "notification.image_empty",
                "图片内容不能为空",
            ));
        }
        if body.len() > DEFAULT_IMAGE_MAX_UPLOAD_BYTES {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "notification.image_too_large",
                "图片大小超过 5 MiB 上限",
            ));
        }
        Ok(body.to_vec())
    }
}

fn extract_json_data_url(body: &Bytes) -> Result<Vec<u8>, Response> {
    let val: serde_json::Value = serde_json::from_slice(body).map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "notification.image_invalid",
            "无效的 JSON 图片上传载荷",
        )
    })?;
    let data_url = val
        .get("data_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let (_, encoded) = data_url.split_once(',').ok_or_else(|| {
        err(
            StatusCode::BAD_REQUEST,
            "notification.image_invalid",
            "data_url 格式无效",
        )
    })?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| {
            err(
                StatusCode::BAD_REQUEST,
                "notification.image_invalid",
                "图片 Base64 编码无效",
            )
        })?;
    if decoded.is_empty() || decoded.len() > DEFAULT_IMAGE_MAX_UPLOAD_BYTES {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "notification.image_too_large",
            "图片为空或超过 5 MiB 上限",
        ));
    }
    Ok(decoded)
}

fn extract_multipart_file(headers: &HeaderMap, body: &[u8]) -> Result<Vec<u8>, Response> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                "notification.image_invalid",
                "缺少 Content-Type",
            )
        })?;
    let boundary = ct
        .split(';')
        .skip(1)
        .find_map(|part| {
            let trimmed = part.trim();
            if trimmed.len() >= 9 && trimmed[..9].eq_ignore_ascii_case("boundary=") {
                Some(trimmed[9..].trim_matches('"').to_string())
            } else {
                None
            }
        })
        .filter(|b| !b.is_empty())
        .ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                "notification.image_invalid",
                "缺少 multipart boundary",
            )
        })?;

    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut cursor = 0usize;
    while let Some(pos) = find_subslice(&body[cursor..], delim_bytes) {
        let part_start = cursor + pos + delim_bytes.len();
        if body[part_start..].starts_with(b"--") {
            break;
        }
        let header_start = if body[part_start..].starts_with(b"\r\n") {
            part_start + 2
        } else {
            part_start
        };
        let Some(hdr_end_rel) = find_subslice(&body[header_start..], b"\r\n\r\n") else {
            break;
        };
        let hdr_bytes = &body[header_start..header_start + hdr_end_rel];
        let hdr_str = String::from_utf8_lossy(hdr_bytes);
        let data_start = header_start + hdr_end_rel + 4;
        let Some(next_delim_rel) = find_subslice(&body[data_start..], delim_bytes) else {
            break;
        };
        let mut data_end = data_start + next_delim_rel;
        if data_end >= 2 && &body[data_end - 2..data_end] == b"\r\n" {
            data_end -= 2;
        }
        if is_file_part(&hdr_str) {
            let file_bytes = &body[data_start..data_end];
            if file_bytes.is_empty() || file_bytes.len() > DEFAULT_IMAGE_MAX_UPLOAD_BYTES {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "notification.image_too_large",
                    "图片为空或超过 5 MiB 上限",
                ));
            }
            return Ok(file_bytes.to_vec());
        }
        cursor = data_start + next_delim_rel;
    }

    Err(err(
        StatusCode::BAD_REQUEST,
        "notification.image_invalid",
        "未找到 multipart file 字段",
    ))
}

fn is_file_part(headers: &str) -> bool {
    headers.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("content-disposition:")
            && (lower.contains("name=\"file\"") || lower.contains("name=file"))
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
