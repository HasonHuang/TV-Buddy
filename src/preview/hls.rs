//! HLS 预览清单改写与切片代理。

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::body::Bytes;
use url::Url;

use crate::{preview::Session, state::AppState};

/// 清单类型判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestKind {
    Hls,
    Dash,
    Flv,
    Direct,
}

/// 正文是否以 FLV 魔数开头。
pub fn looks_like_flv(body: &[u8]) -> bool {
    body.starts_with(b"FLV")
}

/// 判定正文是 HLS、DASH、FLV 还是直链媒体。
pub fn classify_manifest_bytes(body: &[u8], content_type: Option<&str>) -> ManifestKind {
    let body = body.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(body);
    if looks_like_flv(body) {
        return ManifestKind::Flv;
    }
    let text = String::from_utf8_lossy(body);
    let kind = classify_manifest(&text);
    if kind == ManifestKind::Direct
        && content_type
            .map(|value| value.to_ascii_lowercase().contains("flv"))
            .unwrap_or(false)
    {
        return ManifestKind::Flv;
    }
    kind
}

/// 单个会话最多记住的 URI 映射数量。
pub const MAX_ITEMS: usize = 4096;

#[derive(Default)]
struct HlsEntries {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

/// 清单里出现过的 URI 映射：关键词 → 上游绝对地址。
#[derive(Default)]
pub struct HlsState {
    items: Mutex<HlsEntries>,
}

impl HlsState {
    pub fn insert_item(&self, key: String, url: String) {
        let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = items.map.get_mut(&key) {
            *slot = url;
            return;
        }
        if items.map.len() >= MAX_ITEMS {
            if let Some(oldest) = items.order.pop_front() {
                items.map.remove(&oldest);
            }
        }
        items.order.push_back(key.clone());
        items.map.insert(key, url);
    }

    fn insert_items(&self, pairs: Vec<(String, String)>) {
        for (key, url) in pairs {
            self.insert_item(key, url);
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(key)
            .cloned()
    }
}

/// HLS 预览的错误分类。
#[derive(Debug)]
pub struct HlsError {
    pub not_found: bool,
    pub message: String,
}

impl HlsError {
    fn not_found(message: impl Into<String>) -> Self {
        Self {
            not_found: true,
            message: message.into(),
        }
    }

    fn upstream(message: impl Into<String>) -> Self {
        Self {
            not_found: false,
            message: message.into(),
        }
    }
}

/// 代理结果。
pub struct ItemResult {
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

/// 判定正文属于 HLS、DASH 还是直链媒体。
pub fn classify_manifest(body: &str) -> ManifestKind {
    let trimmed = body.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with("#EXTM3U") {
        return ManifestKind::Hls;
    }
    if trimmed.starts_with('<') && trimmed.contains("<MPD") {
        return ManifestKind::Dash;
    }
    ManifestKind::Direct
}

fn is_playlist_bytes(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    if rest.starts_with(&[0xef, 0xbb, 0xbf]) {
        rest = &rest[3..];
    }
    while let Some((first, tail)) = rest.split_first() {
        if first.is_ascii_whitespace() {
            rest = tail;
        } else {
            break;
        }
    }
    rest.starts_with(b"#EXTM3U")
}

fn item_ext(url: &Url) -> String {
    url.path()
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| {
            ext.chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|ext| !ext.is_empty())
        .unwrap_or_else(|| "bin".to_string())
}

fn item_url(self_base: &str, sid: &str, absolute: &str) -> (String, String, String) {
    let suffix = crate::proxy::media::suffix(absolute);
    let ext = Url::parse(absolute)
        .ok()
        .map(|url| item_ext(&url))
        .unwrap_or_else(|| "bin".to_string());
    let url = format!(
        "{}/api/preview/{sid}/item/{suffix}.{ext}",
        self_base.trim_end_matches('/')
    );
    (suffix, url, String::new())
}

fn resolve_reference(base_url: &str, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return None;
    }
    if let Ok(url) = Url::parse(reference) {
        return matches!(url.scheme(), "http" | "https").then(|| url.to_string());
    }
    let base = Url::parse(base_url).ok()?;
    let joined = base.join(reference).ok()?;
    matches!(joined.scheme(), "http" | "https").then(|| joined.to_string())
}

fn rewrite_tag_uris(
    line: &str,
    base_url: &str,
    self_base: &str,
    sid: &str,
    mappings: &mut Vec<(String, String)>,
) -> String {
    let mut out = String::with_capacity(line.len() + 32);
    let mut rest = line;
    loop {
        let next = ["URI=\"", "URI='"]
            .iter()
            .filter_map(|needle| rest.find(needle).map(|index| (index, *needle)))
            .min_by_key(|(index, _)| *index);
        let Some((index, needle)) = next else {
            out.push_str(rest);
            return out;
        };
        let quote = if needle.ends_with('"') { '"' } else { '\'' };
        let value_start = index + needle.len();
        out.push_str(&rest[..value_start]);
        let tail = &rest[value_start..];
        let Some(end) = tail.find(quote) else {
            out.push_str(tail);
            return out;
        };
        let raw = &tail[..end];
        if let Some(absolute) = resolve_reference(base_url, raw) {
            let (key, replacement, _) = item_url(self_base, sid, &absolute);
            mappings.push((key, absolute));
            out.push_str(&replacement);
        } else {
            out.push_str(raw);
        }
        out.push(quote);
        rest = &tail[end + 1..];
    }
}

/// 改写 HLS 清单里的相对地址与 URI 标签。
///
/// 返回改写后的正文，以及本次出现的 `(关键词, 上游绝对地址)`。
pub fn rewrite_playlist(
    body: &str,
    base_url: &str,
    self_base: &str,
    sid: &str,
) -> (String, Vec<(String, String)>) {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut mappings = Vec::new();
    let mut out = String::with_capacity(body.len() + 256);
    for (index, line) in body.lines().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with('#') {
            let tag = if trimmed.contains("URI=\"") || trimmed.contains("URI='") {
                rewrite_tag_uris(line, base_url, self_base, sid, &mut mappings)
            } else {
                line.to_string()
            };
            out.push_str(&crate::proxy::media::sanitize_codec_tag(&tag));
            continue;
        }
        match resolve_reference(base_url, trimmed) {
            Some(absolute) => {
                let (key, replacement, _) = item_url(self_base, sid, &absolute);
                mappings.push((key, absolute));
                out.push_str(&replacement);
            }
            None => out.push_str(line),
        }
    }
    if body.ends_with('\n') {
        out.push('\n');
    }
    (out, mappings)
}

async fn fetch_upstream(
    state: &Arc<AppState>,
    session: &Session,
    url: &str,
) -> Result<(String, Bytes, Option<String>), HlsError> {
    let target = session
        .target
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| HlsError::not_found("预览目标缺失"))?;
    let client = match target.proxy.as_ref() {
        Some(proxy) => state.client_for_proxy(proxy),
        None => state.http.clone(),
    };
    let mut request = client.get(url).timeout(Duration::from_secs(15));
    for (name, value) in &target.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request
        .send()
        .await
        .map_err(|error| HlsError::upstream(format!("上游连接失败：{error}")))?;
    if !response.status().is_success() {
        return Err(HlsError::upstream(format!(
            "上游返回 {}",
            response.status()
        )));
    }
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = response
        .bytes()
        .await
        .map_err(|error| HlsError::upstream(format!("读取上游失败：{error}")))?;
    Ok((final_url, bytes, content_type))
}

fn content_type_for(ext: &str, upstream: Option<&str>) -> &'static str {
    match ext {
        "m3u8" | "m3u" => "application/vnd.apple.mpegurl",
        "ts" => "video/mp2t",
        "m4s" | "mp4" | "m4v" | "cmfv" => "video/mp4",
        "m4a" | "cmfa" | "aac" => "audio/mp4",
        "vtt" => "text/vtt",
        "ttml" | "xml" => "application/ttml+xml",
        _ => match upstream {
            Some(value) if value.starts_with("video/") => "video/mp4",
            Some(value) if value.starts_with("audio/") => "audio/mp4",
            _ => "application/octet-stream",
        },
    }
}

/// 拉取并改写会话根清单。
pub async fn fetch_root(
    state: &Arc<AppState>,
    session: &Session,
    self_base: &str,
) -> Result<ItemResult, HlsError> {
    let target = session
        .target
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| HlsError::not_found("预览目标缺失"))?;
    let (final_url, bytes, _) = fetch_upstream(state, session, &target.url).await?;
    if !is_playlist_bytes(&bytes) {
        return Err(HlsError::upstream("上游不是 HLS 清单"));
    }
    let body = String::from_utf8_lossy(&bytes);
    let (rewritten, mappings) = rewrite_playlist(&body, &final_url, self_base, &session.id);
    if let Some(hls) = session.hls.as_ref() {
        hls.insert_items(mappings);
    }
    Ok(ItemResult {
        content_type: "application/vnd.apple.mpegurl",
        body: rewritten.into_bytes(),
    })
}

/// 拉取并代理一个子清单或切片。
pub async fn fetch_item(
    state: &Arc<AppState>,
    session: &Session,
    file: &str,
    self_base: &str,
) -> Result<ItemResult, HlsError> {
    let (key, ext) = file
        .split_once('.')
        .ok_or_else(|| HlsError::not_found("路径不存在"))?;
    if key.len() != 32
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(HlsError::not_found("路径不存在"));
    }
    let hls = session
        .hls
        .as_ref()
        .ok_or_else(|| HlsError::not_found("路径不存在"))?;
    let url = hls
        .get(key)
        .ok_or_else(|| HlsError::not_found("路径不存在"))?;
    let (final_url, bytes, upstream_type) = fetch_upstream(state, session, &url).await?;
    if is_playlist_bytes(&bytes) {
        let body = String::from_utf8_lossy(&bytes);
        let (rewritten, mappings) = rewrite_playlist(&body, &final_url, self_base, &session.id);
        hls.insert_items(mappings);
        return Ok(ItemResult {
            content_type: "application/vnd.apple.mpegurl",
            body: rewritten.into_bytes(),
        });
    }
    Ok(ItemResult {
        content_type: content_type_for(&ext.to_ascii_lowercase(), upstream_type.as_deref()),
        body: bytes.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_manifests() {
        assert_eq!(classify_manifest("\u{feff}  #EXTM3U\n"), ManifestKind::Hls);
        assert_eq!(
            classify_manifest("<?xml version=\"1.0\"?>\n<MPD></MPD>"),
            ManifestKind::Dash
        );
        assert_eq!(classify_manifest("hello mp4"), ManifestKind::Direct);
        assert_eq!(
            classify_manifest_bytes(b"FLV\x01\x05\x00\x00\x00\x09", None),
            ManifestKind::Flv
        );
        assert_eq!(
            classify_manifest_bytes(b"binary", Some("video/x-flv")),
            ManifestKind::Flv
        );
        assert_eq!(
            classify_manifest_bytes(b"#EXTM3U\n", Some("video/x-flv")),
            ManifestKind::Hls
        );
    }

    #[test]
    fn rewrites_media_playlist_relative_to_final_url() {
        let body = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg-1.ts\n";
        let (out, items) = rewrite_playlist(
            body,
            "https://cdn.example/redirect/sub/index.m3u8",
            "http://self/",
            "abc",
        );
        assert!(out.contains("http://self/api/preview/abc/item/"), "{out}");
        assert!(!out.contains("URI=\"init.mp4\""), "{out}");
        assert!(!out.contains("URI=\"key.bin\""), "{out}");
        assert!(!out.contains("\nseg-1.ts\n"), "{out}");
        assert_eq!(items.len(), 3);
        assert!(items
            .iter()
            .any(|(_, url)| url == "https://cdn.example/redirect/sub/seg-1.ts"));
        assert!(items
            .iter()
            .any(|(_, url)| url == "https://cdn.example/redirect/sub/init.mp4"));
        assert!(items
            .iter()
            .any(|(_, url)| url == "https://cdn.example/redirect/sub/key.bin"));
    }

    #[test]
    fn rewrites_master_variants_and_media_uris() {
        let body = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"audio/index.m3u8\"\nv0/index.m3u8\n";
        let (out, items) = rewrite_playlist(
            body,
            "https://cdn.example/live/master.m3u8",
            "http://self",
            "sid1",
        );
        assert!(out.contains("/api/preview/sid1/item/"), "{out}");
        assert!(out.contains("TYPE=AUDIO,GROUP-ID=\"a\""), "{out}");
        assert_eq!(items.len(), 2);
        assert!(items
            .iter()
            .any(|(_, url)| url == "https://cdn.example/live/v0/index.m3u8"));
        assert!(items
            .iter()
            .any(|(_, url)| url == "https://cdn.example/live/audio/index.m3u8"));
    }

    #[test]
    fn rewrites_master_with_malformed_hevc_codecs() {
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:PROGRAM-ID=0,BANDWIDTH=15256000,RESOLUTION=3840x2160,FRAME-RATE=50.00,CODECS=\"hvc1.1.6.L153.B0.2.4.L153.b0,mp4a.40.2,mp4a.40.2\"\nhttps://cdn.example/stream/0.php?u=1\n";
        let (out, items) = rewrite_playlist(
            body,
            "https://cdn.example/live/master.m3u8",
            "http://self",
            "sid1",
        );
        assert!(
            out.contains("CODECS=\"hvc1.1.6.L153.B0.2.4,mp4a.40.2\""),
            "{out}"
        );
        assert!(out.contains("http://self/api/preview/sid1/item/"), "{out}");
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn rewrites_utf8_bom_manifest_without_touching_header() {
        let body = "\u{feff}#EXTM3U\n#EXTINF:4.0,\nseg-1.ts\n";
        let (out, items) = rewrite_playlist(
            body,
            "https://cdn.example/live/index.m3u8",
            "http://self",
            "sid1",
        );
        assert!(out.starts_with("#EXTM3U\n"), "{out}");
        assert!(!out.contains('\u{feff}'), "{out}");
        assert!(out.contains("http://self/api/preview/sid1/item/"), "{out}");
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn caps_item_map_size_and_evicts_oldest() {
        let state = HlsState::default();
        for index in 0..=MAX_ITEMS {
            state.insert_item(format!("k{index}"), format!("u{index}"));
        }
        assert_eq!(state.items.lock().unwrap().map.len(), MAX_ITEMS);
        assert!(state.get("k0").is_none());
        assert_eq!(state.get("k1").as_deref(), Some("u1"));
        let newest = format!("k{MAX_ITEMS}");
        let newest_url = format!("u{MAX_ITEMS}");
        assert_eq!(state.get(&newest).as_deref(), Some(newest_url.as_str()));
    }
}
