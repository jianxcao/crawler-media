use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::{dto, provider::MediaItemSnapshot};

pub(in crate::routes) async fn media_source(
    snapshot: &MediaItemSnapshot,
    item_id: &str,
) -> Result<Value, StatusCode> {
    let path = snapshot.file.path.clone();
    let is_strm = is_strm_path(&path);
    let source_path = if is_strm {
        tokio::task::spawn_blocking(move || library::read_strm_url(&path))
            .await
            .map_err(|error| {
                tracing::error!(%error, "Jellyfin STRM source task failed");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
            .ok_or_else(|| {
                tracing::warn!(item_id, "Jellyfin STRM file has no usable URL");
                StatusCode::NOT_FOUND
            })?
    } else {
        path.to_string_lossy().into_owned()
    };
    Ok(build_media_source(snapshot, item_id, source_path, is_strm))
}

/// Render a page of snapshots with `MediaSources` attached to every playable non-series item.
///
/// Any `.strm` URLs in the page are read in a single `spawn_blocking` pass after the Store
/// read lease has already been released. A temporarily empty or unreadable `.strm` omits only
/// that item's `MediaSources` instead of failing the whole list response.
pub(in crate::routes) async fn items_with_media_sources(
    snapshots: Vec<MediaItemSnapshot>,
) -> Result<Vec<Value>, StatusCode> {
    let strm_paths: Vec<(usize, PathBuf)> = snapshots
        .iter()
        .enumerate()
        .filter(|(_, snapshot)| !snapshot.is_series && is_strm_path(&snapshot.file.path))
        .map(|(index, snapshot)| (index, snapshot.file.path.clone()))
        .collect();

    let resolved_strm: Vec<Option<String>> = if strm_paths.is_empty() {
        Vec::new()
    } else {
        let total = snapshots.len();
        tokio::task::spawn_blocking(move || {
            let mut urls = vec![None; total];
            for (index, path) in strm_paths {
                urls[index] = library::read_strm_url(&path);
            }
            urls
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "Jellyfin batch STRM source task failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
    };

    let mut items = Vec::with_capacity(snapshots.len());
    for (index, snapshot) in snapshots.into_iter().enumerate() {
        let source = if snapshot.is_series {
            None
        } else {
            let item_id = snapshot.protocol_id();
            let is_strm = is_strm_path(&snapshot.file.path);
            let source_path = if is_strm {
                resolved_strm.get(index).and_then(|url| url.clone())
            } else {
                Some(snapshot.file.path.to_string_lossy().into_owned())
            };
            source_path.map(|path| build_media_source(&snapshot, &item_id, path, is_strm))
        };
        let mut item = dto::item_dto_json(snapshot);
        if let Some(source) = source {
            if let Some(container) = source.get("Container").and_then(Value::as_str) {
                item["Container"] = json!(container);
            }
            item["MediaSources"] = json!([source]);
        }
        items.push(item);
    }
    Ok(items)
}

fn is_strm_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
}

fn build_media_source(
    snapshot: &MediaItemSnapshot,
    item_id: &str,
    source_path: String,
    is_strm: bool,
) -> Value {
    let protocol = if source_path
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || source_path
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        "Http"
    } else {
        "File"
    };
    let container = source_path
        .split(['?', '#'])
        .next()
        .and_then(|path| Path::new(path).extension())
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let source_id = domain::PhysicalSourceId {
        file_id: snapshot.file.file_id,
        revision: snapshot.file.version.revision,
    }
    .to_wire_string();
    let media_streams =
        dto::media_streams_with_item(&snapshot.metadata.tracks, Some(item_id), Some(&source_id));
    let default_audio_index = default_stream_index(&media_streams, "Audio");
    let default_subtitle_index = default_stream_index(&media_streams, "Subtitle");
    let bitrate = total_bitrate(&snapshot.metadata.tracks);
    let size = (!is_strm)
        .then_some(snapshot.file.size_bytes)
        .flatten()
        .filter(|&bytes| bytes > 0);

    let mut source = json!({
        "Id": source_id,
        "Type": "Default",
        "Path": source_path,
        "Protocol": protocol,
        "Container": container,
        "RunTimeTicks": snapshot.metadata.runtime_ticks,
        "MediaStreams": media_streams,
        "IsRemote": is_strm,
        "SupportsDirectPlay": true,
        "SupportsDirectStream": true,
        "SupportsTranscoding": false,
    });
    if let Some(size) = size {
        source["Size"] = json!(size);
    }
    if let Some(bitrate) = bitrate {
        source["Bitrate"] = json!(bitrate);
    }
    if let Some(index) = default_audio_index {
        source["DefaultAudioStreamIndex"] = json!(index);
    }
    if let Some(index) = default_subtitle_index {
        source["DefaultSubtitleStreamIndex"] = json!(index);
    }
    if let Some(name) = snapshot.metadata.episode_name.as_ref() {
        source["Name"] = json!(name);
    }
    source
}

fn total_bitrate(tracks: &library::Tracks) -> Option<u64> {
    let mut sum: u64 = 0;
    if let Some(video_rate) = tracks.video.as_ref().and_then(|video| video.bit_rate) {
        sum = sum.saturating_add(video_rate);
    }
    for audio in &tracks.audio {
        if let Some(audio_rate) = audio.bit_rate {
            sum = sum.saturating_add(audio_rate);
        }
    }
    (sum > 0).then_some(sum)
}

fn default_stream_index(streams: &[Value], stream_type: &str) -> Option<u64> {
    let matching = |pred: &dyn Fn(&Value) -> bool| {
        streams
            .iter()
            .find(|stream| {
                stream.get("Type").and_then(Value::as_str) == Some(stream_type) && pred(stream)
            })
            .and_then(|stream| stream.get("Index").and_then(Value::as_u64))
    };
    matching(&|stream| stream.get("IsDefault").and_then(Value::as_bool) == Some(true)).or_else(
        || {
            if stream_type == "Audio" {
                matching(&|_| true)
            } else {
                matching(&|stream| stream.get("IsForced").and_then(Value::as_bool) == Some(true))
            }
        },
    )
}
