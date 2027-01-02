//! 路由级集成测试：起真实 HTTP 服务，用 `reqwest` 观测对外契约。
//!
//! 覆盖 `docs/design/03-http-contract.md` §3–§4 的关键形状。
//! 伪上游也由 axum 提供，避免外部依赖。

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{Json, Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use reqwest::{redirect::Policy, Client, Response as HttpResponse};
use serde_json::json;
use tv_buddy::{config, epg, http, logging::RingBuffer, state::AppState};

const LIVE_BODY: &str = "#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg1.ts\n#EXTINF:4.0,\nseg2.ts\n#EXT-X-ENDLIST\n";
const LIVE: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg1.ts\n#EXTINF:4.0,\nseg2.ts\n#EXT-X-ENDLIST\n";
const BADSEG: &str =
    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nmissing.ts\n";
const MASTER: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1920x1080\nv0/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nv1/index.m3u8\n";
const VARIANT: &str =
    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nv1.ts\n#EXT-X-ENDLIST\n";
const SEGMENT: &[u8] = b"\x47\x40\x00\x10segment-bytes";
/// 伪 HLS 媒体清单：相对切片地址，用于重定向基准测试。
const JUMP_HLS: &str =
    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg.ts\n#EXT-X-ENDLIST\n";
/// 合成 TS 流缓存（8 个关键帧）。
static TS_STREAM: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// 伪 DASH 清单：两条轨道。
const MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT30S">
  <Period>
    <AdaptationSet contentType="video" maxWidth="1280" maxHeight="720">
      <Representation id="v0" codecs="avc1.4d401f" bandwidth="2500000"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="zh">
      <Representation id="a0" codecs="mp4a.40.2" bandwidth="128000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// 伪 DASH 清单：带相对 `<BaseURL>`。
const DASH_BASE_MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <BaseURL>sub/</BaseURL>
  <Period>
    <AdaptationSet contentType="video" maxWidth="640" maxHeight="360">
      <SegmentTemplate timescale="1000" media="chunk-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="2000" r="0"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" codecs="avc1.42c01e" bandwidth="1000000" width="640" height="360"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// 伪 DASH 清单：带 SegmentTimeline 与相对 init/切片。
const DASH_MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT8S">
  <Period>
    <AdaptationSet contentType="video" maxWidth="1280" maxHeight="720">
      <SegmentTemplate timescale="1000" initialization="init-$RepresentationID$.mp4"
        media="chunk-$RepresentationID$-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="2000" r="3"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" codecs="avc1.4d401f" bandwidth="2500000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// 伪 DASH 清单：带 `<ContentProtection>` 的加密流。
const DASH_ENCRYPTED_MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period>
    <AdaptationSet contentType="video">
      <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>
      <SegmentTemplate timescale="1000" initialization="init-v0.mp4"
        media="chunk-v0-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="2000" r="0"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" codecs="avc1.4d401f" bandwidth="2500000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// 伪 DASH 清单：MPD 无 ContentProtection，但 init 段带 `encv`。
const DASH_ENCRYPTED_INIT_MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period>
    <AdaptationSet contentType="video">
      <SegmentTemplate timescale="1000" initialization="enc/init.mp4"
        media="chunk-v0-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="2000" r="0"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" codecs="avc1.4d401f" bandwidth="2500000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// 伪 DASH 清单：视频与音频双轨静态 MPD，用于多轨预览。
const DASH_MULTI_MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period>
    <AdaptationSet contentType="video" maxWidth="1280" maxHeight="720">
      <SegmentTemplate timescale="1000" initialization="multi/init-v.mp4"
        media="multi/v-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="2000" r="1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" codecs="avc1.4d401f" bandwidth="2500000" width="1280" height="720"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" lang="zh">
      <SegmentTemplate timescale="1000" initialization="multi/init-a.mp4"
        media="multi/a-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="2000" r="1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="a0" codecs="mp4a.40.2" bandwidth="128000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// 带 `encv` 的 ftyp+moov 最小 init 段。
static ENCRYPTED_INIT_BYTES: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (payload.len() + 8) as u32;
        let mut out = size.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }
    let mut stsd_payload = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stsd_payload.extend_from_slice(&mp4_box(b"encv", b""));
    let stsd = mp4_box(b"stsd", &stsd_payload);
    let stbl = mp4_box(b"stbl", &stsd);
    let minf = mp4_box(b"minf", &stbl);
    let mdia = mp4_box(b"mdia", &minf);
    let trak = mp4_box(b"trak", &mdia);
    let moov = mp4_box(b"moov", &trak);
    let mut out = mp4_box(b"ftyp", b"cmfc");
    out.extend_from_slice(&moov);
    out
});

/// 多轨预览 MPD 命中次数。
static MULTI_MPD_HITS: AtomicUsize = AtomicUsize::new(0);
/// 预览重抓 MPD 是否失败。
static PREVIEW_MPD_FAIL: AtomicBool = AtomicBool::new(false);

/// 伪 DASH 清单：两条相对 BaseURL，第一条固定失败，用于验证 URL 池回退。
const POOL_MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <BaseURL>a/</BaseURL>
  <BaseURL>b/</BaseURL>
  <Period>
    <AdaptationSet contentType="video" maxWidth="1280" maxHeight="720">
      <SegmentTemplate timescale="1000" media="v-$Number$.m4s" startNumber="1">
        <SegmentTimeline><S d="2000" r="1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" codecs="avc1.4d401f" bandwidth="2500000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

/// URL 池测试：坏上游 A 的命中次数。
static POOL_A_HITS: AtomicUsize = AtomicUsize::new(0);
/// URL 池测试：好上游 B 的命中次数。
static POOL_B_HITS: AtomicUsize = AtomicUsize::new(0);

/// 伪翻译服务：给每条文本加目标语言前缀。
async fn upstream_translate(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    let target = body
        .get("target_lang")
        .and_then(|value| value.as_str())
        .unwrap_or("zh-cn");
    let translations: Vec<String> = body
        .get("texts")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|text| format!("[{target}]译:{text}"))
                .collect()
        })
        .unwrap_or_default();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "translations": translations }).to_string(),
    )
        .into_response()
}

/// 伪单条翻译：只提供 `/translate`，用于回退测试。
async fn upstream_translate_single(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    let target = body
        .get("to")
        .or_else(|| body.get("target_lang"))
        .and_then(|value| value.as_str())
        .unwrap_or("zh-cn");
    let text = body
        .get("text")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "result": format!("[{target}]译:{text}") }).to_string(),
    )
        .into_response()
}

/// 伪 MTranServer v5：要求 Bearer Token，返回 `{results}`。
async fn upstream_translate_v5(
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some("Bearer demo-token")
    {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let target = body
        .get("to")
        .or_else(|| body.get("target_lang"))
        .and_then(|value| value.as_str())
        .unwrap_or("zh-cn");
    let results: Vec<String> = body
        .get("texts")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|text| format!("[{target}]译:{text}"))
                .collect()
        })
        .unwrap_or_default();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "results": results, "detected_languages": ["en"] }).to_string(),
    )
        .into_response()
}

/// 伪上游：同步门控清单。按请求 Host 拼绝对地址。
async fn sync_playlist(headers: axum::http::HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let body = format!(
        "#EXTM3U\n#EXTINF:-1 group-title=\"门控\",正常频道\nhttp://{host}/gate-live.m3u8\n#EXTINF:-1 group-title=\"门控\",失效频道\nhttp://{host}/gate-missing.m3u8\n"
    );
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        body,
    )
        .into_response()
}

/// 伪上游：同 Host 正常与失效频道。用于验证 Host 缓存不跳过可达性。
async fn host_cache_playlist(headers: axum::http::HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let body = format!(
        "#EXTM3U\n#EXTINF:-1 group-title=\"缓存\",A正常\nhttp://{host}/gate-live.m3u8\n#EXTINF:-1 group-title=\"缓存\",B失效\nhttp://{host}/gate-missing.m3u8\n"
    );
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        body,
    )
        .into_response()
}

/// 伪上游：门控探测会阻塞的源，用于验证抓取期间配置变化。
async fn slow_gate_source(headers: axum::http::HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let body = format!(
        "#EXTM3U\n#EXTINF:-1 group-title=\"慢门控\",慢探频道\nhttp://{host}/slow-probe.m3u8\n"
    );
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        body,
    )
        .into_response()
}

/// 伪上游：延迟 500 ms 返回清单，给测试留出改配置的窗口。
async fn slow_probe() -> Response {
    tokio::time::sleep(Duration::from_millis(500)).await;
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        LIVE,
    )
        .into_response()
}

/// 伪上游：同一频道改成失效地址，用于 URL 变化移出测试。
async fn sync_changed_playlist(headers: axum::http::HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let body = format!(
        "#EXTM3U\n#EXTINF:-1 group-title=\"门控\",正常频道\nhttp://{host}/gate-missing.m3u8\n"
    );
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        body,
    )
        .into_response()
}

/// 伪上游：带 `tvg-id` 的托管清单。用于名称规则与删除防回流测试。
async fn rename_playlist(headers: axum::http::HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let body = format!(
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"rename1\" group-title=\"改名组\",原名频道\nhttp://{host}/gate-live.m3u8\n"
    );
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        body,
    )
        .into_response()
}

/// 伪上游：只保留失效频道，用于源移除测试。
async fn sync_removed_playlist(headers: axum::http::HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let body = format!(
        "#EXTM3U\n#EXTINF:-1 group-title=\"门控\",失效频道\nhttp://{host}/gate-missing.m3u8\n"
    );
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        body,
    )
        .into_response()
}

/// 构造一段最小 FLV 直播流：H.264 关键帧间隔 2 秒，带 AAC 音频。
fn flv_preview_fixture() -> Vec<u8> {
    fn tag(tag_type: u8, ts_ms: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(tag_type);
        out.push((payload.len() >> 16) as u8);
        out.push((payload.len() >> 8) as u8);
        out.push(payload.len() as u8);
        out.push((ts_ms >> 16) as u8);
        out.push((ts_ms >> 8) as u8);
        out.push(ts_ms as u8);
        out.push((ts_ms >> 24) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(payload);
        out.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        out
    }
    let mut out = vec![b'F', b'L', b'V', 0x01, 0x05, 0, 0, 0, 9];
    out.extend_from_slice(&0u32.to_be_bytes());
    let sps = [0x67, 0x42, 0x00, 0x1e];
    let pps = [0x68, 0xce, 0x3c, 0x80];
    let mut avc = vec![
        0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1e, 0xff, 0xe1,
    ];
    avc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avc.extend_from_slice(&sps);
    avc.push(1);
    avc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avc.extend_from_slice(&pps);
    out.extend_from_slice(&tag(9, 0, &avc));
    out.extend_from_slice(&tag(8, 0, &[0xaf, 0x00, 0x12, 0x10]));
    let video = |ts: u32, key: bool, nal: &[u8]| {
        let mut data = vec![if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0];
        data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        data.extend_from_slice(nal);
        tag(9, ts, &data)
    };
    out.extend_from_slice(&video(0, true, &[0x65, 1, 2, 3]));
    out.extend_from_slice(&tag(8, 10, &[0xaf, 0x01, 1, 2, 3, 4]));
    out.extend_from_slice(&video(1000, false, &[0x41, 4, 5]));
    out.extend_from_slice(&video(2000, true, &[0x65, 6, 7, 8]));
    out.extend_from_slice(&video(2500, false, &[0x41, 9]));
    out
}

/// 伪上游：按路径返回清单或切片。
async fn upstream_file(
    Path(path): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    incoming: axum::http::HeaderMap,
) -> Response {
    // 回看与自定义头：回显成注释行，便于断言透传。
    if path == "live.m3u8" {
        let seek = query.get("playseek");
        let token = incoming
            .get("x-token")
            .and_then(|value| value.to_str().ok());
        let group = incoming
            .get("x-group")
            .and_then(|value| value.to_str().ok());
        let both = incoming.get("x-both").and_then(|value| value.to_str().ok());
        let user_agent = incoming
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok());
        if seek.is_some() || token.is_some() || group.is_some() {
            let mut extra = String::new();
            if let Some(seek) = seek {
                extra.push_str(&format!("# playseek={seek}\n"));
            }
            if let Some(token) = token {
                extra.push_str(&format!("# x-token={token}\n"));
            }
            if let Some(group) = group {
                extra.push_str(&format!("# x-group={group}\n"));
            }
            if let Some(both) = both {
                extra.push_str(&format!("# x-both={both}\n"));
            }
            if let Some(user_agent) = user_agent {
                extra.push_str(&format!("# user-agent={user_agent}\n"));
            }
            let body = format!("#EXTM3U\n{extra}{LIVE_BODY}");
            return (
                [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                body,
            )
                .into_response();
        }
    }
    // 预览请求头校验：缺少 X-Token 时返回 404。
    if path == "dash/header.mpd" {
        let ok = incoming
            .get("x-token")
            .and_then(|value| value.to_str().ok())
            == Some("preview-token");
        if !ok {
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
        return (
            [(header::CONTENT_TYPE, "application/dash+xml")],
            DASH_MPD.as_bytes(),
        )
            .into_response();
    }
    // 重定向 MPD：入口先 307 到 /proxy/jump-dir/live.mpd，清单内 BaseURL 为相对地址。
    if path == "live.flv" {
        return (
            [(header::CONTENT_TYPE, "video/x-flv")],
            flv_preview_fixture(),
        )
            .into_response();
    }
    if path == "html-page" {
        return (
            [(header::CONTENT_TYPE, "text/html; charset=UTF-8")],
            b"<!DOCTYPE html>\n<html><head><title>welcome</title></head><body>Loading</body></html>"
                .to_vec(),
        )
            .into_response();
    }
    if path == "clip.mp4" {
        let range = incoming
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok());
        if range == Some("bytes=0-3") {
            return (
                StatusCode::PARTIAL_CONTENT,
                [
                    (header::CONTENT_TYPE, "video/mp4"),
                    (header::CONTENT_LENGTH, "4"),
                    (header::CONTENT_RANGE, "bytes 0-3/9"),
                    (header::ACCEPT_RANGES, "bytes"),
                ],
                b"mp4-".to_vec(),
            )
                .into_response();
        }
        return (
            [
                (header::CONTENT_TYPE, "video/mp4"),
                (header::CONTENT_LENGTH, "9"),
                (header::ACCEPT_RANGES, "bytes"),
            ],
            b"mp4-bytes".to_vec(),
        )
            .into_response();
    }
    if path == "jump-mpd" {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, "/proxy/jump-dir/live.mpd")],
        )
            .into_response();
    }
    if path == "jump-hls" {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, "/proxy/jump-hls/live.m3u8")],
        )
            .into_response();
    }
    if path == "jump-master" {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, "/proxy/jump-master/live.m3u8")],
        )
            .into_response();
    }
    if path == "dash/flaky.mpd" {
        if PREVIEW_MPD_FAIL.load(Ordering::SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, "down").into_response();
        }
        return (
            [(header::CONTENT_TYPE, "application/dash+xml")],
            DASH_MPD.as_bytes(),
        )
            .into_response();
    }
    if path == "dash/enc.mpd" {
        return (
            [(header::CONTENT_TYPE, "application/dash+xml")],
            DASH_ENCRYPTED_MPD.as_bytes(),
        )
            .into_response();
    }
    if path == "dash/enc-init.mpd" {
        return (
            [(header::CONTENT_TYPE, "application/dash+xml")],
            DASH_ENCRYPTED_INIT_MPD.as_bytes(),
        )
            .into_response();
    }
    if path == "dash/multi.mpd" {
        MULTI_MPD_HITS.fetch_add(1, Ordering::SeqCst);
        return (
            [(header::CONTENT_TYPE, "application/dash+xml")],
            DASH_MULTI_MPD.as_bytes(),
        )
            .into_response();
    }
    let (mime, body): (&str, &[u8]) = match path.as_str() {
        "live.m3u8" => ("application/vnd.apple.mpegurl", LIVE.as_bytes()),
        "gate-live.m3u8" => ("application/vnd.apple.mpegurl", LIVE.as_bytes()),
        "badseg.m3u8" => ("application/vnd.apple.mpegurl", BADSEG.as_bytes()),
        "sign-error.m3u8" => ("text/html; charset=UTF-8", b"sign error"),
        "text-sign-error.m3u8" => ("text/plain; charset=UTF-8", b"sign error"),
        "text-error" => ("text/plain; charset=UTF-8", b"sign error"),
        "xml-error" => ("application/xml; charset=UTF-8", b"<error>sign error</error>"),
        "tvlist-html" => (
            "text/html; charset=UTF-8",
            b"\n# comment\nCCTV,#genre#\nCCTV-1,http://placeholder.test/c1.m3u8\n",
        ),
        "tvlist-direct-html" => (
            "text/html; charset=UTF-8",
            b"# comment\nCCTV-1,http://placeholder.test/c1.m3u8\n",
        ),
        "bad-seg.m3u8" => (
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg-bad.ts\n#EXT-X-ENDLIST\n",
        ),
        "seg-bad.ts" => ("text/plain; charset=UTF-8", b"sign error"),
        "master.m3u8" => ("application/vnd.apple.mpegurl", MASTER.as_bytes()),
        "v0/index.m3u8" => ("application/vnd.apple.mpegurl", VARIANT.as_bytes()),
        "seg1.ts" | "seg2.ts" | "v0/v1.ts" => ("video/mp2t", SEGMENT),
        "extra.m3u8" => ("application/vnd.apple.mpegurl", EXTRA.as_bytes()),
        "manifest.mpd" => ("application/dash+xml", MPD.as_bytes()),
        "dash/live.mpd" => ("application/dash+xml", DASH_MPD.as_bytes()),
        "dash/base.mpd" => ("application/dash+xml", DASH_BASE_MPD.as_bytes()),
        "proxy/jump-dir/live.mpd" => ("application/dash+xml", DASH_BASE_MPD.as_bytes()),
        "proxy/jump-dir/sub/chunk-1.m4s" => ("video/mp4", b"dash-jump-segment"),
        "proxy/jump-hls/live.m3u8" => ("application/vnd.apple.mpegurl", JUMP_HLS.as_bytes()),
        "proxy/jump-master/live.m3u8" => ("application/vnd.apple.mpegurl", MASTER.as_bytes()),
        "dash/multi/init-v.mp4" => ("video/mp4", b"multi-init-v"),
        "dash/multi/init-a.mp4" => ("video/mp4", b"multi-init-a"),
        "dash/multi/v-1.m4s" | "dash/multi/v-2.m4s" => ("video/mp4", b"multi-video"),
        "dash/multi/a-1.m4s" | "dash/multi/a-2.m4s" => ("video/mp4", b"multi-audio"),
        "dash/init-v0.mp4" => ("video/mp4", b"dash-init"),
        "dash/enc/init.mp4" => ("video/mp4", &ENCRYPTED_INIT_BYTES[..]),
        "dash/sub/chunk-1.m4s" => ("video/mp4", b"dash-base-segment"),
        "dash/chunk-v0-1.m4s"
        | "dash/chunk-v0-2.m4s"
        | "dash/chunk-v0-3.m4s"
        | "dash/chunk-v0-4.m4s" => ("video/mp4", b"dash-segment"),
        "dash/pool/live.mpd" => ("application/dash+xml", POOL_MPD.as_bytes()),
        "dash/pool/a/v-1.m4s" | "dash/pool/a/v-2.m4s" => {
            POOL_A_HITS.fetch_add(1, Ordering::SeqCst);
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
        "dash/pool/b/v-1.m4s" | "dash/pool/b/v-2.m4s" => {
            POOL_B_HITS.fetch_add(1, Ordering::SeqCst);
            ("video/mp4", b"pool-segment")
        }
        "live.ts" => (
            "video/mp2t",
            TS_STREAM.get_or_init(|| ts_stream(8)).as_slice(),
        ),
        _ => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    ([(header::CONTENT_TYPE, mime)], body.to_vec()).into_response()
}

/// 测试夹具：临时目录、伪上游、本实现服务、播放 Token。
struct Fixture {
    dir: PathBuf,
    base: String,
    upstream: String,
    /// 管理员的设备令牌。订阅与播放都用它。
    token: String,
    /// 受限普通用户的设备令牌。只授权 `pg` 组。
    user_token: String,
    client: Client,
    state: Arc<AppState>,
}

impl Fixture {
    /// 用户订阅路径（不含主机），供 [`fetch`] 使用。
    fn sub(&self, token: &str, rest: &str) -> String {
        format!("/sub/{token}/{rest}")
    }

    /// 用户订阅完整地址，供 `client.get` 使用。
    fn sub_url(&self, token: &str, rest: &str) -> String {
        format!("{}{}", self.base, self.sub(token, rest))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("取端口");
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    format!("http://{addr}")
}

async fn wait_ready(client: &Client, base: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(response) = client.get(format!("{base}/api/health")).send().await {
            if response.status() == StatusCode::OK {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("服务未就绪：{base}");
}

async fn fixture() -> Fixture {
    fixture_with(false).await
}

/// 聚合源文本：三条频道，供 `[playlist]` 过滤测试。
const EXTRA: &str = "#EXTM3U\n#EXTINF:-1 tvg-id=\"keep\" group-title=\"远端组\",远端频道\nhttp://placeholder.test/remote.m3u8\n#EXTINF:-1 tvg-id=\"skip\" group-title=\"远端组\",跳过频道\nhttp://placeholder.test/skip.m3u8\n#EXTINF:-1 tvg-id=\"excluded\" group-title=\"远端组\",全局排除\nhttp://placeholder.test/excluded.m3u8\n";

/// 把 JSON 片段合并进基准配置。
///
/// 同名的对象按键合并；`groups` 数组追加；其余覆盖。
fn merge_json(base: &mut serde_json::Value, fragment: &str) {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return;
    }
    let extra: serde_json::Value = serde_json::from_str(trimmed).expect("片段必须是 JSON");
    let Some(extra) = extra.as_object() else {
        return;
    };
    let Some(base) = base.as_object_mut() else {
        return;
    };
    for (key, value) in extra {
        match (base.get_mut(key), value) {
            (Some(serde_json::Value::Array(items)), serde_json::Value::Array(more)) => {
                items.extend(more.iter().cloned());
            }
            (Some(serde_json::Value::Object(current)), serde_json::Value::Object(more)) => {
                for (inner_key, inner_value) in more {
                    current.insert(inner_key.clone(), inner_value.clone());
                }
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// `epg_enabled` 为真时，伪上游额外提供 `/epg.xml`，配置里打开 EPG。
async fn fixture_with(epg_enabled: bool) -> Fixture {
    fixture_with_all(epg_enabled, "").await
}

/// 带额外 JSON 片段的夹具（用于 `[playlist]` 聚合）。
async fn fixture_with_extra(extra: &str) -> Fixture {
    fixture_with_all(false, extra).await
}

/// 带额外 JSON 片段与 `[auth]` 键的夹具。
async fn fixture_with_extra_and_auth(extra: &str, auth_extra: &str) -> Fixture {
    fixture_with_options(false, extra, true, auth_extra).await
}

async fn fixture_with_all(epg_enabled: bool, extra_section: &str) -> Fixture {
    fixture_with_options(epg_enabled, extra_section, true, "").await
}

async fn fixture_with_options(
    epg_enabled: bool,
    extra_section: &str,
    public_viewer_enabled: bool,
    auth_extra: &str,
) -> Fixture {
    let dir = std::env::temp_dir().join(format!("tv-buddy-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("建临时目录");

    let mut upstream_app = Router::new()
        .route("/translate/batch", axum::routing::post(upstream_translate))
        .route(
            "/v5/translate/batch",
            axum::routing::post(upstream_translate_v5),
        )
        .route(
            "/single/translate",
            axum::routing::post(upstream_translate_single),
        )
        .route("/sync.m3u8", get(sync_playlist))
        .route("/rename.m3u8", get(rename_playlist))
        .route("/host-cache-source.m3u8", get(host_cache_playlist))
        .route("/sync-removed.m3u8", get(sync_removed_playlist))
        .route("/sync-changed.m3u8", get(sync_changed_playlist))
        .route("/slow-gate-source.m3u8", get(slow_gate_source))
        .route("/slow-probe.m3u8", get(slow_probe))
        .route("/live2.m3u8", get(|| async { LIVE_BODY }))
        .route("/*path", get(upstream_file));
    if epg_enabled {
        let body = epg_document();
        upstream_app = upstream_app.route(
            "/epg.xml",
            get(move || {
                let body = body.clone();
                async move { ([(header::CONTENT_TYPE, "application/xml")], body) }
            }),
        );
    }
    let upstream = serve(upstream_app).await;
    let extra_section = extra_section.replace("{upstream}", &upstream);
    let auth_extra = auth_extra.replace("{upstream}", &upstream);

    // 夹具直接是 JSON：与运行时存储形态一致。
    let live = format!("{upstream}/live.m3u8");
    let mut config = json!({
        "server": {
            "bind": "127.0.0.1:0",
            "log_level": "error",
            "not_found_url": "http://placeholder.test/404.mp4",
            "error_url": "http://placeholder.test/mistake.mp4"
        },
        "auth": {
            "token_enabled": true,
            "token_failure_url": "http://placeholder.test/Failure.mp4",
            // 本套件按单 IP 连续请求。显式关闭，避免默认的限流与会话上限干扰断言。
            "ip_guard_enabled": false,
            // 本套件默认关签名，保持旧断言可读；签名行为由专用用例覆盖。
            "slice_sign_enabled": false
        },
        "cache": {
            "disk_path": format!("{}/cache", dir.display()),
            "disguise": { "enabled": true, "formats": ["jpg", "png"] }
        },
        "groups": [
            {
                "id": "pg",
                "name": "代理组",
                "mode": "proxy",
                "access": "public",
                "headers": [
                    { "name": "X-Group", "value": "group" },
                    { "name": "X-Both", "value": "group" }
                ],
                "channels": [{
                    "id": "c1",
                    "name": "媒体清单频道",
                    "url": live,
                    "headers": [
                        { "name": "X-Token", "value": "abc123" },
                        { "name": "X-Both", "value": "channel" }
                    ]
                }]
            },
            {
                "id": "pm",
                "name": "主清单组",
                "mode": "proxy",
                "access": "public",
                "channels": [{
                    "id": "c1",
                    "name": "主清单频道",
                    "url": format!("{upstream}/master.m3u8")
                }]
            },
            {
                "id": "ar",
                "name": "归档组",
                "mode": "proxy",
                "access": "archived",
                "channels": [{ "id": "c1", "name": "归档频道", "url": live }]
            },
            {
                "id": "op",
                "name": "开放组",
                "mode": "proxy",
                "access": "open",
                "channels": [{ "id": "c1", "name": "开放频道", "url": live }]
            },
            {
                "id": "pt",
                "name": "透传组",
                "mode": "passthrough",
                "access": "public",
                "channels": [{ "id": "c1", "name": "透传频道", "url": live }]
            },
            {
                "id": "badlist",
                "name": "失败清单组",
                "mode": "proxy",
                "access": "open",
                "channels": [{
                    "id": "c1",
                    "name": "失败清单频道",
                    "url": format!("{upstream}/missing.m3u8")
                }]
            },
            {
                "id": "badseg",
                "name": "失败切片组",
                "mode": "proxy",
                "access": "open",
                "channels": [{
                    "id": "c1",
                    "name": "失败切片频道",
                    "url": format!("{upstream}/badseg.m3u8")
                }]
            }
        ]
    });

    if epg_enabled {
        config["epg"] = json!({
            "enabled": true,
            "public_viewer_enabled": public_viewer_enabled,
            "keep_days": 3,
            "future_days": 1,
            "keep_yesterday": false,
            "match_by_name": true
        });
    } else {
        // 默认值已改为开启；关闭 EPG 的夹具必须显式写回。
        config["epg"] = json!({ "enabled": false });
    }
    merge_json(&mut config, &extra_section);
    if let Some(base) = config.get_mut("auth") {
        merge_json(base, &auth_extra);
    }

    let cfg: config::Config = serde_json::from_value(config).expect("解析配置");
    config::validate(&cfg).expect("校验配置");
    let db_path = dir.join("tv-buddy.db");

    let state =
        Arc::new(AppState::new(db_path, cfg, Arc::new(RingBuffer::default())).expect("建状态"));
    if epg_enabled {
        state
            .epg_store
            .save_source(tv_buddy::epg_store::Source {
                id: "s1".into(),
                name: "本地源".into(),
                kind: "xml".into(),
                enabled: true,
                urls: vec![tv_buddy::epg_store::SourceUrl {
                    url: format!("{upstream}/epg.xml"),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .expect("建 EPG 源");
    }
    // 契约测试固定用 admin/admin 登录。
    tv_buddy::users::ensure_admin(&state.users, "admin").expect("初始管理员");
    let base = serve(http::router(state.clone())).await;

    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("建客户端");
    wait_ready(&client, &base).await;

    // 播放令牌来自用户设备令牌，直接建一个，供测试拼地址。
    let admin = state.users.find_by_username("admin").expect("初始管理员");
    let token = state
        .users
        .create_token(
            &admin.id,
            tv_buddy::users::Purpose::Device,
            None,
            None,
            None,
        )
        .expect("建测试令牌")
        .token;

    // 预热：一次用户订阅请求会抓取聚合源并写状态。
    let _ = client
        .get(format!("{base}/sub/{token}/playlist.m3u"))
        .send()
        .await;

    // 受限普通用户：只授权 `pg` 组，供可见范围与权限测试。
    let user_token = {
        let mut user = tv_buddy::users::User {
            id: String::new(),
            username: "viewer".into(),
            role: tv_buddy::users::Role::User,
            password_hash: tv_buddy::users::password::hash("viewer").expect("散列"),
            allowed_group_ids: vec!["pg".into()],
            channel_filter_enabled: false,
            allowed_channel_ids: Vec::new(),
            web_ui_access: true,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        user = state.users.create_user(user).expect("建普通用户");
        state
            .users
            .create_token(&user.id, tv_buddy::users::Purpose::Device, None, None, None)
            .expect("建普通用户令牌")
            .token
    };

    Fixture {
        dir,
        base,
        upstream,
        token,
        user_token,
        client,
        state,
    }
}

/// 生成带动态时间窗的 XMLTV：一条在窗口内，一条在 1990 年。
fn epg_document() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("取时间")
        .as_secs() as i64;
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="src">
  <channel id="cctv1"><display-name lang="zh">媒体清单频道</display-name></channel>
  <channel id="unused"><display-name>未匹配频道</display-name></channel>
  <programme start="{start}" stop="{stop}" channel="cctv1">
    <title lang="zh">新闻</title>
    <desc>早间新闻</desc>
  </programme>
  <programme start="19900101000000 +0000" stop="19900101010000 +0000" channel="cctv1">
    <title>老节目</title>
  </programme>
  <programme start="{start}" stop="{stop}" channel="unused">
    <title>未匹配节目</title>
  </programme>
</tv>"#,
        start = xmltv_time(now - 1800),
        stop = xmltv_time(now + 1800),
    )
}

/// Unix 秒 → `YYYYMMDDHHMMSS +0000`。
fn xmltv_time(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02} +0000",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// 1970-01-01 起的天数 → 公历。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

async fn fetch(fixture: &Fixture, path: &str) -> HttpResponse {
    fixture
        .client
        .get(format!("{}{}", fixture.base, path))
        .send()
        .await
        .expect("发请求")
}

fn fixture_url(fixture: &Fixture, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else {
        format!("{}{path}", fixture.base)
    }
}

/// 带可选会话头请求一个路径或绝对地址。
async fn get_with_session(fixture: &Fixture, path: &str, session: Option<&str>) -> HttpResponse {
    let mut request = fixture.client.get(fixture_url(fixture, path));
    if let Some(session) = session {
        request = request.bearer_auth(session);
    }
    request.send().await.expect("发请求")
}

/// 断言旧路径与新路径的响应一致：状态码、`cache-control` 与正文。
async fn assert_legacy_matches_new(fixture: &Fixture, old: &str, new: &str, session: Option<&str>) {
    let old_response = get_with_session(fixture, old, session).await;
    let new_response = get_with_session(fixture, new, session).await;
    assert_eq!(
        old_response.status(),
        new_response.status(),
        "{old} vs {new}"
    );
    assert_eq!(
        header(&old_response, "cache-control"),
        header(&new_response, "cache-control"),
        "{old} vs {new}"
    );
    assert_eq!(
        old_response.bytes().await.expect("旧正文"),
        new_response.bytes().await.expect("新正文"),
        "{old} vs {new}"
    );
}

fn local_base_path(body: &str, self_base: &str) -> String {
    let start = body.find("<BaseURL>").expect("BaseURL") + "<BaseURL>".len();
    let end = body[start..].find("</BaseURL>").expect("BaseURL end") + start;
    body[start..end]
        .strip_prefix(self_base)
        .unwrap_or(&body[start..end])
        .to_string()
}

/// Unix 秒转 `yyyyMMddHHMMSS`（**本地**时间，按默认 `+8`）。
fn compact(epoch: i64) -> String {
    let text = tv_buddy::schedule::format_local(epoch, 8);
    text.chars()
        .filter(|ch| ch.is_ascii_digit())
        .collect::<String>()
}

fn header(response: &HttpResponse, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// 取正文里的非标签行。
fn media_lines(body: &str) -> Vec<&str> {
    body.lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
}

/// 断言伪装切片地址形状：绝对地址 + `<16hex>_<32hex>.<ext>`。
fn assert_disguised(fixture: &Fixture, url: &str) {
    let prefix = format!(
        "{}/media/{}/c1/",
        fixture.base,
        if url.contains("/pm/") { "pm" } else { "pg" }
    );
    assert!(
        url.starts_with(&prefix),
        "应为 {prefix} 下的绝对地址：{url}"
    );
    let tail = url.rsplit('/').next().expect("取文件名");
    let (hash, ext) = tail.split_once('.').expect("应含扩展名");
    assert!(["jpg", "png"].contains(&ext), "扩展名应取自配置：{ext}");
    let (left, right) = hash.split_once('_').expect("应含下划线");
    assert_eq!(left.len(), 16, "前缀长度：{left}");
    assert!(
        left.chars().all(|c| c.is_ascii_hexdigit()),
        "前缀应为十六进制：{left}"
    );
    assert_eq!(right.len(), 32, "后缀长度：{right}");
    assert!(
        right.chars().all(|c| c.is_ascii_hexdigit()),
        "后缀应为十六进制：{right}"
    );
}

/// 首页跳转留空时使用默认首页。
///
/// 面板提示「留空显示默认首页」。空串不能原样写进 `Location`：
/// 那会得到 302 但没有跳转目标，客户端停在原地。
#[tokio::test]
async fn empty_home_url_falls_back_to_default() {
    let fixture = fixture_with_all(false, r#"{"server":{"home_url":""}}"#).await;
    let response = fetch(&fixture, "/").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(header(&response, "location"), "/page/panel");
}

#[tokio::test]
async fn health_and_user_playlist() {
    let fixture = fixture().await;

    let response = fetch(&fixture, "/api/health").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.expect("读正文"), "ok");

    let response = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "application/vnd.apple.mpegurl; charset=utf-8"
    );
    assert_eq!(
        header(&response, "content-disposition"),
        "inline; filename=\"playlist.m3u\""
    );
    let body = response.text().await.expect("读正文");
    assert_eq!(
        body.lines().next(),
        Some("#EXTM3U"),
        "EPG 关闭时不注入 x-tvg-url"
    );
    // 归档组停播，不进订阅；其余组都进。
    assert!(body.contains(&format!("/api/play/token/{}/pg/c1.m3u8", fixture.token)));
    assert!(body.contains(&format!("/api/play/token/{}/op/c1.m3u8", fixture.token)));
    // 直通组在订阅里直接给上游地址。
    assert!(body.contains(&format!("{}/live.m3u8", fixture.upstream)));
    assert!(!body.contains("/pt/"));
    assert!(!body.contains("/ar/"), "归档组不进订阅");
}

#[tokio::test]
async fn subscription_uses_canonical_path() {
    let fx = fixture().await;
    let response = fx
        .client
        .get(format!("{}/sub/{}/playlist.m3u", fx.base, fx.token))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读正文");
    assert!(body.contains(&format!("/api/play/token/{}/", fx.token)));
    assert!(!body.contains("/l/"));
}

#[tokio::test]
async fn subscription_alias_matches_canonical() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");

    // 四类订阅端点：v2026.60 别名与本前缀必须返回同一响应。
    for (canonical, alias) in [
        (
            fixture.sub(&fixture.token, "playlist.m3u"),
            format!("/api/sub/{}/playlist.m3u", fixture.token),
        ),
        (
            fixture.sub(&fixture.token, "pg/playlist.m3u"),
            format!("/api/sub/{}/pg/playlist.m3u", fixture.token),
        ),
        (
            fixture.sub(&fixture.token, "epg.xml"),
            format!("/api/sub/{}/epg.xml", fixture.token),
        ),
        (
            fixture.sub(&fixture.token, "epg.xml.gz"),
            format!("/api/sub/{}/epg.xml.gz", fixture.token),
        ),
    ] {
        let canonical_response = fetch(&fixture, &canonical).await;
        let alias_response = fetch(&fixture, &alias).await;
        assert_eq!(
            canonical_response.status(),
            alias_response.status(),
            "{alias}"
        );
        assert_eq!(
            header(&canonical_response, "content-type"),
            header(&alias_response, "content-type"),
            "{alias}"
        );
        let canonical_body = canonical_response.bytes().await.expect("本前缀正文");
        let alias_body = alias_response.bytes().await.expect("别名正文");
        assert_eq!(canonical_body, alias_body, "{alias}");
    }
}

#[tokio::test]
async fn global_playlist_is_gone() {
    let fixture = fixture().await;
    for path in ["/playlist.m3u", "/pg/playlist.m3u"] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        let body = response.text().await.expect("读正文");
        assert!(body.contains("/sub/"), "应指路到用户订阅：{body}");
    }
}

#[tokio::test]
async fn sub_playlist_filters_by_user_scope() {
    let fixture = fixture().await;

    let body = fetch(&fixture, &fixture.sub(&fixture.user_token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(body.contains(&format!(
        "/api/play/token/{}/pg/c1.m3u8",
        fixture.user_token
    )));
    assert!(!body.contains("/pm/"), "未授权的分组不出现");
    assert!(!body.contains("/op/"));
    assert!(!body.contains("/ar/"));

    let admin_body = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(admin_body.contains("/pm/"), "管理员看全部");
    assert!(admin_body.len() > body.len());
}

#[tokio::test]
async fn group_playlist_is_scoped() {
    let fixture = fixture().await;

    // 分组订阅只含该分组，响应头与文件名跟随分组。
    let response = fetch(&fixture, &fixture.sub(&fixture.token, "pg/playlist.m3u")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "application/vnd.apple.mpegurl; charset=utf-8"
    );
    assert_eq!(
        header(&response, "content-disposition"),
        "inline; filename=\"pg.m3u\""
    );
    let body = response.text().await.expect("读正文");
    assert!(body.contains(&format!("/api/play/token/{}/pg/c1.m3u8", fixture.token)));
    assert!(!body.contains("/pm/"));
    assert!(!body.contains("/ar/"));

    // 未授权的分组不暴露存在性。
    let response = fetch(
        &fixture,
        &fixture.sub(&fixture.user_token, "pm/playlist.m3u"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 归档组停播；未知分组与坏令牌同返回 404。
    for path in [
        fixture.sub(&fixture.token, "ar/playlist.m3u"),
        fixture.sub(&fixture.token, "nope/playlist.m3u"),
        fixture.sub("nope", "pg/playlist.m3u"),
    ] {
        assert_eq!(
            fetch(&fixture, &path).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

/// 切片签名：路径令牌入口、签名切片、篡改与无签名拒绝。
#[tokio::test]
async fn slice_signature_path_token_and_rejections() {
    let fixture = fixture_with_extra_and_auth("", r#"{"slice_sign_enabled": true}"#).await;

    // 订阅条目不再带查询参数。
    let body = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(body.contains(&format!("/api/play/token/{}/pg/c1.m3u8", fixture.token)));
    assert!(!body.contains("?token="));

    // 主清单 → 变体清单 → 切片都带 `l/<exp>/<sig>`。
    let master = fetch(
        &fixture,
        &format!("/api/play/token/{}/pm/c1.m3u8", fixture.token),
    )
    .await
    .text()
    .await
    .expect("主清单");
    let variant = master
        .lines()
        .find(|line| line.contains("/video/index.txt"))
        .expect("变体地址")
        .to_string();
    assert!(variant.contains("/l/"), "{variant}");

    let media = fixture
        .client
        .get(&variant)
        .send()
        .await
        .expect("变体请求")
        .text()
        .await
        .expect("媒体清单");
    let segment = media
        .lines()
        .find(|line| line.starts_with(&format!("{}/", fixture.base)))
        .expect("切片地址")
        .to_string();
    assert!(segment.contains("/l/"), "{segment}");

    // 合法切片 → 200。
    let ok = fixture.client.get(&segment).send().await.expect("切片请求");
    assert_eq!(ok.status(), StatusCode::OK, "{segment}");

    // 形如 `http://host/media/pm/c1/l/<exp>/<sig>/<name>`。
    let parts: Vec<&str> = segment.split('/').collect();
    assert_eq!(parts.len(), 10, "{segment}");

    // 篡改签名 → 302 失败视频。
    let mut bad_sig = parts[8].to_string();
    let first = if bad_sig.starts_with('0') { "1" } else { "0" };
    bad_sig.replace_range(0..1, first);
    let tampered = format!(
        "{}/{}/{}/{}/{}/{}/{}/{}/{}/{}",
        parts[0],
        parts[1],
        parts[2],
        parts[3],
        parts[4],
        parts[5],
        parts[6],
        parts[7],
        bad_sig,
        parts[9]
    );
    let bad = fixture
        .client
        .get(&tampered)
        .send()
        .await
        .expect("篡改请求");
    assert_eq!(bad.status(), StatusCode::FOUND, "{tampered}");

    // 去掉签名段 → 302 失败视频。
    let unsigned = format!("{}/media/pm/c1/unsigned.png", fixture.base);
    let rejected = fixture
        .client
        .get(&unsigned)
        .send()
        .await
        .expect("无签名请求");
    assert_eq!(rejected.status(), StatusCode::FOUND, "{unsigned}");
}

#[tokio::test]
async fn sub_routes_404_on_bad_token() {
    let fixture = fixture().await;
    for path in [
        "/sub/nope/playlist.m3u",
        "/sub/nope/epg.xml",
        "/sub/nope/epg.xml.gz",
    ] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn device_token_can_be_customized() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let admin = fixture
        .state
        .users
        .find_by_username("admin")
        .expect("管理员");

    let create = |body: &'static str| {
        fixture
            .client
            .post(format!(
                "{}/api/panel/users/{}/tokens",
                fixture.base, admin.id
            ))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(body)
    };

    let response = create(r#"{"label":"客厅","ttl_secs":3600,"token":"living-room"}"#)
        .send()
        .await
        .expect("建自定义凭证");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["token"]["token"], "living-room");
    assert_eq!(
        body["token"]["playlist_url"],
        "/sub/living-room/playlist.m3u"
    );
    let expires = body["token"]["expires_at_ms"].as_i64().expect("应有有效期");

    let old = fixture
        .client
        .get(format!("{}/sub/living-room/playlist.m3u", fixture.base))
        .send()
        .await
        .expect("旧凭证订阅");
    assert_eq!(old.status(), StatusCode::OK);

    let rejected = fixture
        .client
        .put(format!(
            "{}/api/panel/users/{}/tokens/living-room",
            fixture.base, admin.id
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"token":"bedroom1"}"#)
        .send()
        .await
        .expect("改凭证");
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

    let rejected_null = fixture
        .client
        .put(format!(
            "{}/api/panel/users/{}/tokens/living-room",
            fixture.base, admin.id
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"token":null}"#)
        .send()
        .await
        .expect("改凭证 null");
    assert_eq!(rejected_null.status(), StatusCode::BAD_REQUEST);

    let old = fixture
        .client
        .get(format!("{}/sub/living-room/playlist.m3u", fixture.base))
        .send()
        .await
        .expect("原凭证订阅");
    assert_eq!(old.status(), StatusCode::OK);

    let relabeled = fixture
        .client
        .put(format!(
            "{}/api/panel/users/{}/tokens/living-room",
            fixture.base, admin.id
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"label":"卧室"}"#)
        .send()
        .await
        .expect("改名称");
    assert_eq!(relabeled.status(), StatusCode::OK);
    let relabeled_body: serde_json::Value =
        serde_json::from_str(&relabeled.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(relabeled_body["token"]["token"], "living-room");
    assert_eq!(relabeled_body["token"]["label"], "卧室");
    assert_eq!(relabeled_body["token"]["expires_at_ms"], expires);

    let duplicate = create(r#"{"token":"living-room"}"#)
        .send()
        .await
        .expect("重复凭证");
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);

    let invalid = create(r#"{"token":"short"}"#)
        .send()
        .await
        .expect("非法凭证");
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn non_admin_is_forbidden_on_admin_api() {
    let fixture = fixture().await;
    let login = fixture
        .client
        .post(format!("{}/api/panel/login", fixture.base))
        .header("content-type", "application/json")
        .body(r#"{"username":"viewer","password":"viewer"}"#)
        .send()
        .await
        .expect("登录");
    assert_eq!(login.status(), StatusCode::OK);
    let session =
        serde_json::from_str::<serde_json::Value>(&login.text().await.expect("读登录结果"))
            .expect("解析登录结果")["token"]
            .as_str()
            .expect("取会话")
            .to_string();

    let call = |method: &'static str, path: &'static str| {
        let client = fixture.client.clone();
        let base = fixture.base.clone();
        let session = session.clone();
        async move {
            client
                .request(
                    reqwest::Method::from_bytes(method.as_bytes()).expect("方法"),
                    format!("{base}{path}"),
                )
                .bearer_auth(session)
                .send()
                .await
                .expect("请求")
        }
    };

    assert_eq!(
        call("GET", "/api/panel/config").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call("GET", "/api/panel/users").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call("GET", "/api/panel/groups/export").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(call("GET", "/api/panel/me").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn media_upstream_entry_is_rewritten_media_playlist() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        header(&response, "cache-control"),
        "public, max-age=4, s-maxage=4"
    );
    let body = response.text().await.expect("读正文");
    assert!(body.contains("#EXT-X-TARGETDURATION:4"));
    assert!(!body.contains("#EXT-X-STREAM-INF"));
    let segments = media_lines(&body);
    assert_eq!(segments.len(), 2);
    for url in segments {
        assert_disguised(&fixture, url);
    }
}

#[tokio::test]
async fn prefetch_caches_media_playlist_segments_except_tail() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let dir = fixture.dir.join("cache/seg_bytes");
    let mut count = 0;
    for _ in 0..40 {
        count = std::fs::read_dir(&dir)
            .map(|read| {
                read.filter_map(Result::ok)
                    .filter(|item| item.file_type().map(|kind| kind.is_file()).unwrap_or(false))
                    .count()
            })
            .unwrap_or(0);
        if count >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(count, 1, "默认 skip_tail=1，应只预取第一条切片");
}

#[tokio::test]
async fn upstream_playlist_failure_redirects_to_error_url() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/badlist/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/mistake.mp4"
    );
}

#[tokio::test]
async fn html_upstream_redirects_to_error_url() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"html","name":"HTML 组","mode":"proxy","access":"public","channels":[
            {"id":"c1","name":"HTML 频道","url":"{upstream}/html-page"}
        ]}]}"#,
    )
    .await;
    let response = fetch(
        &fixture,
        &format!("/api/play/html/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/mistake.mp4"
    );
}

#[tokio::test]
async fn sync_source_rejects_html_error_page() {
    let extra = r#"{"playlist":{"sources":[{"id":"html","name":"HTML 源","mode":"sync","enabled":true,"url":"{upstream}/html-page"}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let error = tv_buddy::subscription::sync_source(&fixture.state, "html", false)
        .await
        .expect_err("HTML 页面应按抓取失败处理");
    assert!(format!("{error:#}").contains("HTML"), "{error:#}");
    let statuses = fixture.state.sources.statuses();
    let row = statuses.get("html").expect("源状态");
    assert!(
        row.error
            .as_deref()
            .is_some_and(|message| message.contains("HTML")),
        "{row:?}"
    );
    assert!(!row.syncing);
}

#[tokio::test]
async fn sync_source_rejects_text_and_xml_error_pages() {
    let extra = r#"{"playlist":{"sources":[
        {"id":"text","name":"文本源","mode":"sync","enabled":true,"url":"{upstream}/text-error"},
        {"id":"xml","name":"XML 源","mode":"sync","enabled":true,"url":"{upstream}/xml-error"}
    ]}}"#;
    let fixture = fixture_with_extra(extra).await;
    for id in ["text", "xml"] {
        let error = tv_buddy::subscription::sync_source(&fixture.state, id, false)
            .await
            .expect_err("文本或 XML 错误页应按抓取失败处理");
        assert!(format!("{error:#}").contains("HTML"), "{error:#}");
        let statuses = fixture.state.sources.statuses();
        let row = statuses.get(id).expect("源状态");
        assert!(
            row.error
                .as_deref()
                .is_some_and(|message| message.contains("HTML")),
            "{row:?}"
        );
    }
}

#[tokio::test]
async fn sync_source_accepts_tvlist_with_html_content_type() {
    let extra = r#"{"playlist":{"sources":[
        {"id":"tv1","name":"TVLIST 源","mode":"sync","enabled":true,"url":"{upstream}/tvlist-html"},
        {"id":"tv2","name":"TVLIST 直接源","mode":"sync","enabled":true,"url":"{upstream}/tvlist-direct-html"}
    ]}}"#;
    let fixture = fixture_with_extra(extra).await;
    for id in ["tv1", "tv2"] {
        tv_buddy::subscription::sync_source(&fixture.state, id, false)
            .await
            .unwrap_or_else(|error| panic!("{id} 应接受 TVLIST：{error:#}"));
    }
}

#[tokio::test]
async fn redirect_best_rejects_text_error_page() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"rdx","name":"跳转错误","mode":"redirect","redirect_mode":"best","access":"open","channels":[{"id":"c1","name":"跳转错误频道","url":"{upstream}/text-sign-error.m3u8"}]}]}"#,
    )
    .await;
    let client = Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("客户端");
    let response = client
        .get(format!(
            "{}/api/play/rdx/c1.m3u8?token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/mistake.mp4"
    );
}

#[tokio::test]
async fn text_error_segment_is_not_cached_or_forwarded() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"tx","name":"文本切片","mode":"proxy","access":"open","prefetch":{"enabled":false},"channels":[{"id":"c1","name":"文本切片频道","url":"{upstream}/bad-seg.m3u8"}]}]}"#,
    )
    .await;
    let response = fetch(
        &fixture,
        &format!("/api/play/tx/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读正文");
    let segments = media_lines(&body);
    assert_eq!(segments.len(), 1, "{body}");
    let path = segments[0]
        .strip_prefix(&fixture.base)
        .unwrap_or(segments[0]);
    let response = fetch(&fixture, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.bytes().await.expect("读字节").is_empty(),
        "文本错误页不得转发给客户端"
    );
    let cache_dir = fixture.dir.join("cache/seg_bytes");
    let cached: Vec<String> = std::fs::read_dir(&cache_dir)
        .map(|read| {
            read.filter_map(Result::ok)
                .filter(|item| item.file_name().to_string_lossy().starts_with("tx_"))
                .map(|item| item.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    assert!(cached.is_empty(), "文本错误页不得写入切片缓存：{cached:?}");
}

/// 跳转地址留空时返回 `404`，不发空 `Location`。
///
/// 面板不提供默认占位。空值表示「不要占位视频」，
/// 服务端不回退到外部默认地址。
#[tokio::test]
async fn empty_placeholder_urls_return_404() {
    let fixture =
        fixture_with_all(false, r#"{"server":{"not_found_url":"","error_url":""}}"#).await;

    // 未知频道（合法 Token）→ `not_found_url` 为空。
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/ghost.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(
        header(&response, "location").is_empty(),
        "不应发送空 Location"
    );

    // 上游清单失败 → `error_url` 为空。
    let response = fetch(
        &fixture,
        &format!("/api/play/badlist/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(
        header(&response, "location").is_empty(),
        "不应发送空 Location"
    );
}

#[tokio::test]
async fn missing_upstream_segment_returns_empty_200() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/badseg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), "no-cache, no-store");
    let body = response.text().await.expect("读正文");
    let url = media_lines(&body)[0].to_string();
    let path = url.strip_prefix(&fixture.base).expect("切片应为绝对地址");
    let response = fetch(&fixture, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), "public, max-age=300");
    assert!(response.bytes().await.expect("读字节").is_empty());
}

#[tokio::test]
async fn media_upstream_variant_path_redirects_to_error_url() {
    let fixture = fixture().await;
    let response = fetch(&fixture, "/api/play/pg/c1/video/index.txt").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/mistake.mp4"
    );
}

#[tokio::test]
async fn master_upstream_entry_is_synthetic_master_playlist() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pm/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "application/vnd.apple.mpegurl"
    );
    assert_eq!(header(&response, "cache-control"), "no-cache, no-store");
    let body = response.text().await.expect("读正文");
    assert!(body.contains("#EXT-X-VERSION:6"));
    assert!(body.contains("#EXT-X-INDEPENDENT-SEGMENTS"));
    assert!(body.contains("#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1920x1080"));
    assert!(body.contains(&format!("{}/api/play/pm/c1/video/index.txt", fixture.base)));
}

#[tokio::test]
async fn master_upstream_variant_playlist_and_index_alias() {
    let fixture = fixture().await;
    let response = fetch(&fixture, "/api/play/pm/c1/video/index.txt").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        header(&response, "cache-control"),
        "public, max-age=6, s-maxage=6"
    );
    let body = response.text().await.expect("读正文");
    let segments = media_lines(&body);
    assert_eq!(segments.len(), 1);
    assert_disguised(&fixture, segments[0]);

    // `index.m3u8` 是入口别名。
    let response = fetch(
        &fixture,
        &format!("/api/play/pm/c1/index.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "application/vnd.apple.mpegurl"
    );
}

/// 缓存命中头：首包 `public`，二次命中 `private`。
///
/// 取尾片（`index = 1`）。默认 `skip_tail = 1` 不预取最后一片，所以首包一定走上游。
/// 取首片会被预取抢先落盘，首包就变成命中，CI 上偶发失败。
/// 必须把正文读完：写盘在流结束之后，丢掉响应就不会落盘。
#[tokio::test]
async fn segment_served_from_cache_with_hit_headers() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 1);

    let response = fetch(&fixture, &path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), "public, max-age=300");
    assert!(header(&response, "content-type").starts_with("image/"));
    assert_eq!(response.bytes().await.expect("读字节").as_ref(), SEGMENT);

    let response = fetch(&fixture, &path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), "private, max-age=300");
}

#[tokio::test]
async fn token_and_unknown_path_semantics() {
    let fixture = fixture().await;

    // 未知频道：无 Token → failure；合法 Token → not_found。
    let response = fetch(&fixture, "/api/play/pg/ghost.m3u8").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/Failure.mp4"
    );
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/ghost.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/404.mp4"
    );

    // 未知分组同理。
    let response = fetch(
        &fixture,
        &format!("/api/play/ghost/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/404.mp4"
    );

    // 其它未知路径不看 Token。
    let response = fetch(&fixture, "/media/nope/nope/nope").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/404.mp4"
    );

    // 错 Token。
    let response = fetch(&fixture, "/api/play/pg/c1.m3u8?token=deadbeef").await;
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/Failure.mp4"
    );

    // 旧 `open` 组不再免 Token：缺令牌与错令牌都跳失败视频。
    let response = fetch(&fixture, "/api/play/op/c1.m3u8").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/Failure.mp4"
    );
    let response = fetch(
        &fixture,
        &format!("/api/play/op/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn archived_entry_redirects_to_not_found() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/ar/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/404.mp4"
    );

    let response = fetch(&fixture, &fixture.sub(&fixture.token, "ar/playlist.m3u")).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "归档分组不提供订阅"
    );
}

#[tokio::test]
async fn passthrough_requires_token() {
    let fixture = fixture().await;
    let response = fetch(&fixture, "/api/play/pt/c1.m3u8").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/Failure.mp4"
    );

    let response = fetch(
        &fixture,
        &format!("/api/play/pt/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        format!("{}/live.m3u8", fixture.upstream)
    );
}

#[tokio::test]
async fn mixed_group_routes_each_channel_by_its_mode() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let token = &fixture.token;
    let body = serde_json::json!([{
        "id": "mix",
        "name": "混合组",
        "mode": "redirect",
        "access": "open",
        "channels": [
            { "id": "inherit", "name": "继承", "url": format!("{}/live.m3u8", fixture.upstream) },
            { "id": "direct", "name": "直通", "url": format!("{}/live2.m3u8", fixture.upstream), "mode": "passthrough" },
            { "id": "proxied", "name": "代理", "url": format!("{}/live.m3u8", fixture.upstream), "mode": "proxy" }
        ]
    }]);
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups/import", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("导入分组");
    assert_eq!(response.status(), StatusCode::OK);

    let inherit = fetch(
        &fixture,
        &format!("/api/play/mix/inherit.m3u8?token={token}"),
    )
    .await;
    assert_eq!(inherit.status(), StatusCode::FOUND);
    assert_eq!(
        header(&inherit, "location"),
        format!("{}/live.m3u8", fixture.upstream)
    );

    let direct = fetch(
        &fixture,
        &format!("/api/play/mix/direct.m3u8?token={token}"),
    )
    .await;
    assert_eq!(direct.status(), StatusCode::FOUND);
    assert_eq!(
        header(&direct, "location"),
        format!("{}/live2.m3u8", fixture.upstream)
    );

    let proxied = fetch(
        &fixture,
        &format!("/api/play/mix/proxied.m3u8?token={token}"),
    )
    .await;
    assert_eq!(proxied.status(), StatusCode::OK);
    assert!(proxied.text().await.expect("读正文").contains("#EXTM3U"));
}

#[tokio::test]
async fn backfill_mode_endpoint_stamps_unset_sync_channels() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let source = serde_json::json!({
        "id": "s1",
        "name": "源",
        "url": "http://up/a.m3u",
        "mode": "sync",
        "playback_mode": "redirect"
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/playlist/sources", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(source.to_string())
        .send()
        .await
        .expect("创建源");
    assert_eq!(response.status(), StatusCode::OK);

    let groups = serde_json::json!([{
        "id": "g",
        "name": "组",
        "mode": "rewrite",
        "access": "public",
        "channels": [{
            "id": "c1",
            "name": "频道",
            "url": "http://up/c1.m3u8",
            "source_id": "s1",
            "sync_follow": true
        }]
    }]);
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups/import", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(groups.to_string())
        .send()
        .await
        .expect("导入分组");
    assert_eq!(response.status(), StatusCode::OK);

    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/s1/backfill-mode", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("回填");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["updated"], 1);
    assert_eq!(body["modes"]["redirect"], 1);

    let groups = fixture
        .client
        .get(format!("{}/api/panel/groups/export", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("导出");
    let body: serde_json::Value =
        serde_json::from_str(&groups.text().await.expect("读正文")).expect("解析 JSON");
    let group = body
        .as_array()
        .expect("分组数组")
        .iter()
        .find(|group| group["id"] == "g")
        .expect("应有导入组");
    assert_eq!(group["channels"][0]["mode"], "redirect");
    assert_eq!(group["channels"][0]["mode_source"], "sync:redirect");
}

#[tokio::test]
async fn channel_mode_override_and_clear() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let put = |body: serde_json::Value| {
        fixture
            .client
            .put(format!("{}/api/panel/groups/pg/channels/c1", fixture.base))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let response = put(json!({ "mode": "redirect" })).await.expect("设置模式");
    assert_eq!(response.status(), StatusCode::OK);

    let groups: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/groups/export", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("导出")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let pg = groups
        .as_array()
        .expect("分组数组")
        .iter()
        .find(|group| group["id"] == "pg")
        .expect("应有 pg");
    assert_eq!(pg["channels"][0]["mode"], "redirect");
    assert_eq!(pg["channels"][0]["mode_source"], "manual");

    let response = put(json!({ "mode": null })).await.expect("清空模式");
    assert_eq!(response.status(), StatusCode::OK);
    let groups: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/groups/export", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("导出")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let pg = groups
        .as_array()
        .expect("分组数组")
        .iter()
        .find(|group| group["id"] == "pg")
        .expect("应有 pg");
    assert!(pg["channels"][0].get("mode").is_none());
    assert_eq!(pg["channels"][0]["mode_source"], "manual");
}

#[tokio::test]
async fn invalid_channel_mode_is_rejected_and_sync_passthrough_is_allowed() {
    let fixture = fixture_with_extra(
        r#"{
            "playlist": {"sources": [{"id":"s1","name":"源","url":"http://up/a.m3u","mode":"sync","playback_mode":"redirect"}]},
            "groups": [{"id":"sg","name":"同步组","mode":"proxy","access":"public","channels":[
                {"id":"c1","name":"同步频道","url":"http://up/c1.m3u8","source_id":"s1","sync_follow":true}
            ]}]
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let put = |path: &str, body: serde_json::Value| {
        fixture
            .client
            .put(format!("{}{path}", fixture.base))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let response = put(
        "/api/panel/groups/sg/channels/c1",
        json!({ "mode": "magic" }),
    )
    .await
    .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = put(
        "/api/panel/groups/sg/channels/c1",
        json!({ "mode": "passthrough" }),
    )
    .await
    .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let response = put("/api/panel/groups/sg", json!({ "mode": "passthrough" }))
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let response = put("/api/panel/groups/sg/channels/c1", json!({ "mode": null }))
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK, "允许继承直通分组");
}

#[tokio::test]
async fn sync_source_accepts_passthrough_playback_mode() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let source = json!({
        "id": "s-pass",
        "name": "直通源",
        "url": "http://up/a.m3u",
        "mode": "sync",
        "playback_mode": "passthrough"
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/playlist/sources", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(source.to_string())
        .send()
        .await
        .expect("创建源");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn put_config_rejects_invalid_mode_with_400() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"g","name":"G","mode":"proxy","access":"public","channels":[
            {"id":"c","name":"C","url":"http://up/c.m3u8"}
        ]}]}"#,
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let mut config: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    config["groups"][0]["channels"][0]["mode"] = json!("magic");
    let response = fixture
        .client
        .put(format!("{}/api/panel/config", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(config.to_string())
        .send()
        .await
        .expect("保存配置");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn status_counts_channels_by_effective_mode() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"mix","name":"混合","mode":"rewrite","access":"public","channels":[
            {"id":"a","name":"A","url":"http://up/a.m3u8"},
            {"id":"b","name":"B","url":"http://up/b.m3u8","mode":"redirect"}
        ]}]}"#,
    )
    .await;
    let session = login(&fixture).await;
    let status: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("状态")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(status["channel_modes"]["redirect"], 1);
    assert!(status["channel_modes"]["rewrite"].as_u64().unwrap_or(0) >= 1);
}

#[tokio::test]
async fn unknown_panel_api_is_404() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let response = fixture
        .client
        .get(format!("{}/api/panel/nope", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn panel_api_is_available_under_new_prefix() {
    let fx = fixture().await;
    let session = login(&fx).await;
    let response = fx
        .client
        .get(format!("{}/api/panel/status", fx.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn panel_api_unknown_path_returns_json() {
    let fx = fixture().await;
    let session = login(&fx).await;
    for path in ["/api/panel/not-a-route", "/api/panel/"] {
        let response = fx
            .client
            .get(format!("{}{path}", fx.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert!(
            response.text().await.unwrap().contains("接口不存在"),
            "{path}"
        );
    }
}

/// 旧路径由改写层映射，响应与当前路径一致。
///
/// `/playlist.m3u` 与 `/<gid>/playlist.m3u` 是故意保留的指路路由，不在此列。
#[tokio::test]
async fn legacy_paths_match_new_paths() {
    let fixture = fixture().await;
    let session = login(&fixture).await;

    // 公开路径：无会话。
    assert_legacy_matches_new(&fixture, "/health", "/api/health", None).await;
    assert_legacy_matches_new(&fixture, "/panel", "/page/panel", None).await;

    // HEAD 与 GET 使用同一套改写规则。
    let old_head = fixture
        .client
        .head(format!("{}/health", fixture.base))
        .send()
        .await
        .expect("旧 HEAD");
    let new_head = fixture
        .client
        .head(format!("{}/api/health", fixture.base))
        .send()
        .await
        .expect("新 HEAD");
    assert_eq!(old_head.status(), new_head.status(), "HEAD /health");
    assert_eq!(
        header(&old_head, "content-type"),
        header(&new_head, "content-type"),
        "HEAD /health"
    );

    // 订阅入口：v2026.60 别名与本前缀一致。
    let sub_canonical = fixture.sub(&fixture.token, "playlist.m3u");
    let sub_alias = format!("/api/sub/{}/playlist.m3u", fixture.token);
    assert_legacy_matches_new(&fixture, &sub_alias, &sub_canonical, None).await;

    // `/l/<token>/...` 是订阅条目的旧路径令牌入口。
    let token_entry_old = format!("/l/{}/pm/c1.m3u8?token={}", fixture.token, fixture.token);
    let token_entry_new = format!(
        "/api/play/token/{}/pm/c1.m3u8?token={}",
        fixture.token, fixture.token
    );
    assert_legacy_matches_new(&fixture, &token_entry_old, &token_entry_new, None).await;

    let entry_old = format!("/pm/c1.m3u8?token={}", fixture.token);
    let entry_new = format!("/api/play/pm/c1.m3u8?token={}", fixture.token);
    assert_legacy_matches_new(&fixture, &entry_old, &entry_new, None).await;

    // 非入口扩展名的旧入口形状也由改写层提供，仍返回旧的占位 302。
    let bad_entry_old = format!("/pt/c1.mp4?token={}", fixture.token);
    let bad_entry_new = format!("/api/play/pt/c1.mp4?token={}", fixture.token);
    assert_legacy_matches_new(&fixture, &bad_entry_old, &bad_entry_new, None).await;

    // 面板状态：带会话。正文含运行时数值，两次请求之间会变化；
    // 归零这些字段后再比较其余正文，避免秒级边界与后台统计造成抖动。
    let old_status = get_with_session(&fixture, "/panel/api/status", Some(&session)).await;
    let new_status = get_with_session(&fixture, "/api/panel/status", Some(&session)).await;
    assert_eq!(old_status.status(), new_status.status());
    assert_eq!(
        header(&old_status, "cache-control"),
        header(&new_status, "cache-control")
    );
    let mut old_body: serde_json::Value =
        serde_json::from_str(&old_status.text().await.expect("旧正文")).expect("旧 JSON");
    let mut new_body: serde_json::Value =
        serde_json::from_str(&new_status.text().await.expect("新正文")).expect("新 JSON");
    for key in [
        "uptime_secs",
        "mem_rss_mb",
        "cpu_seconds",
        "host_cpu_percent",
        "load_avg",
        "disk_free_mb",
        "host_net_rx_bytes",
        "host_net_tx_bytes",
        "traffic_out_bytes",
    ] {
        if let Some(value) = old_body.get_mut(key) {
            *value = json!(0);
        }
        if let Some(value) = new_body.get_mut(key) {
            *value = json!(0);
        }
    }
    assert_eq!(old_body, new_body, "/panel/api/status vs /api/panel/status");

    // 从主清单沿变体取第一个 `/media/` 切片。
    let master = get_with_session(
        &fixture,
        &format!("/pm/c1.m3u8?token={}", fixture.token),
        None,
    )
    .await
    .text()
    .await
    .expect("主清单");
    let variant = master
        .lines()
        .find(|line| line.contains("/api/play/pm/c1/video/index.txt"))
        .expect("变体地址");
    let media_list = fixture
        .client
        .get(variant)
        .send()
        .await
        .expect("变体请求")
        .text()
        .await
        .expect("媒体清单");
    let media_url = media_list
        .lines()
        .find(|line| line.contains("/media/"))
        .expect("切片地址")
        .to_string();
    let old_media_url = media_url.replacen("/media/", "/", 1);

    // 预热：首包 `public`，命中包 `private`。命中后两条路径的头才一致。
    let warm = fixture
        .client
        .get(&media_url)
        .send()
        .await
        .expect("预热切片");
    assert_eq!(warm.status(), StatusCode::OK);
    let _ = warm.bytes().await.expect("预热正文");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let probe = fixture
            .client
            .get(&media_url)
            .send()
            .await
            .expect("探测切片");
        assert_eq!(probe.status(), StatusCode::OK);
        let hit = header(&probe, "cache-control").starts_with("private");
        let _ = probe.bytes().await.expect("探测正文");
        if hit {
            break;
        }
        assert!(Instant::now() < deadline, "切片未在限期内写入缓存");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_legacy_matches_new(&fixture, &old_media_url, &media_url, None).await;
}

#[tokio::test]
async fn epg_disabled_returns_404() {
    let fixture = fixture().await;
    for path in ["/epg.xml", "/epg.xml.gz", "/epg"] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn clearing_epg_output_resets_last_success() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");
    assert!(fixture.state.epg.last_success.lock().expect("锁").is_some());

    epg::clear_generated(&fixture.state).expect("清理");
    assert!(
        fixture.state.epg.last_success.lock().expect("锁").is_none(),
        "清空后不能保留旧的最近成功时间"
    );

    let session = login(&fixture).await;
    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/epg/status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert!(body["last_success"].is_null());
}

#[tokio::test]
async fn epg_enabled_serves_xmltv_and_filters() {
    let fixture = fixture_with(true).await;

    let summary = epg::refresh(&fixture.state).await.expect("采集应成功");
    assert_eq!(summary.channels, 1, "只保留匹配到的频道");
    assert_eq!(summary.kept, 1, "只保留时间窗内的节目");

    let response = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "application/xml; charset=utf-8"
    );
    let body = response.text().await.expect("读正文");
    assert!(body.contains("generator-info-name=\"tv-buddy\""));
    assert!(body.contains("<channel id=\"c1\">"));
    assert!(body.contains("<programme start="));
    assert!(body.contains("channel=\"c1\""));
    assert!(body.contains("<title lang=\"zh\">新闻</title>"));
    assert!(!body.contains("老节目"));
    assert!(!body.contains("未匹配节目"));

    let response = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml.gz")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), "application/gzip");
    let bytes = response.bytes().await.expect("读字节");
    assert_eq!(&bytes[..2], &[0x1f, 0x8b], "应为 gzip 魔数");

    // 公开节目单页已删除。
    let response = fetch(&fixture, "/epg").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // EPG 开启时，订阅首行注入该用户自己的节目单地址。
    let response = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let playlist = response.text().await.expect("读订阅");
    let expected = format!(
        "#EXTM3U x-tvg-url=\"{}/sub/{}/epg.xml.gz\"",
        fixture.base, fixture.token
    );
    assert_eq!(playlist.lines().next(), Some(expected.as_str()));

    // 面板接口需要会话。
    let response = fetch(&fixture, "/api/panel/epg/status").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn epg_shared_source_programmes_for_same_name_channels() {
    let fixture = fixture_with(true).await;
    let mut config = (*fixture.state.snapshot()).clone();
    {
        let group = config.group_mut("pg").expect("分组");
        let base = group.channels[0].clone();
        group.channels = (1..=5)
            .map(|index| {
                let mut channel = base.clone();
                channel.id = format!("c{index}");
                channel.name = "无线新闻台".into();
                channel.source_name = "无线新闻台".into();
                channel.extra.remove("tvg_name");
                channel
            })
            .collect();
    }
    config
        .epg
        .aliases
        .insert("无线新闻台".into(), "媒体清单频道".into());
    fixture.state.config.store(Arc::new(config));

    let summary = epg::refresh(&fixture.state).await.expect("采集应成功");
    assert_eq!(summary.channels, 5, "5 个同名频道都写入节目单");
    assert_eq!(summary.programmes, 5, "每个本地频道各获得一份节目");

    let body = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml"))
        .await
        .text()
        .await
        .expect("读取 EPG");
    for id in ["c1", "c2", "c3", "c4", "c5"] {
        assert!(
            body.contains(&format!("<channel id=\"{id}\">")),
            "{id} 频道存在"
        );
        assert!(body.contains(&format!("channel=\"{id}\"")), "{id} 有节目");
    }
}

#[tokio::test]
async fn sub_epg_is_scoped_to_user() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");

    // 管理员：全量。
    let response = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "application/xml; charset=utf-8"
    );
    let body = response.text().await.expect("读正文");
    assert!(body.contains("<channel id=\"c1\">"));
    assert!(body.contains("<programme start="));

    // gzip 版本可解压。
    let response = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml.gz")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), "application/gzip");
    let bytes = response.bytes().await.expect("读字节");
    assert_eq!(&bytes[..2], &[0x1f, 0x8b], "应为 gzip 魔数");

    // 频道过滤把所有频道挡掉 → 空节目单，而不是报错。
    let user = fixture
        .state
        .users
        .find_by_username("viewer")
        .expect("普通用户");
    let mut narrowed = user.clone();
    narrowed.channel_filter_enabled = true;
    narrowed.allowed_channel_ids = vec!["pg/nothing".into()];
    fixture
        .state
        .users
        .update_user(narrowed)
        .expect("收紧可见频道");

    let response = fetch(&fixture, &fixture.sub(&fixture.user_token, "epg.xml")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读正文");
    assert!(body.contains("<tv generator-info-name=\"tv-buddy\">"));
    assert!(!body.contains("<channel id="), "不该下发不可见频道：{body}");
    assert!(!body.contains("<programme"), "不该下发不可见频道节目");
}

#[tokio::test]
async fn epg_panel_helpers_scripts_programmes_and_sources() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    // 脚本列表、上传、删除。
    let response = fixture
        .client
        .get(format!("{}/api/panel/epg/scripts", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("脚本列表");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert!(body.get("python").is_some());
    assert!(body["scripts"].as_array().is_some());

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/script", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"name":"demo.py","content":"print('demo')"}"#)
        .send()
        .await
        .expect("上传脚本");
    assert_eq!(response.status(), StatusCode::OK);

    let response = fixture
        .client
        .get(format!("{}/api/panel/epg/scripts", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("脚本列表");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert!(body["scripts"]
        .as_array()
        .expect("scripts")
        .iter()
        .any(|item| item["name"] == "demo.py"));

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/script-delete", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"name":"demo.py"}"#)
        .send()
        .await
        .expect("删除脚本");
    assert_eq!(response.status(), StatusCode::OK);

    // Cron 预览：合法与非法。
    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/cron-preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"expr":"*/30 * * * *"}"#)
        .send()
        .await
        .expect("Cron 预览");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["ok"], true);
    let next = body["next"].as_array().expect("next");
    assert_eq!(next.len(), 3);
    for item in next {
        let text = item.as_str().expect("预览应为格式化时间");
        assert_eq!(text.len(), 19, "{text}");
        assert_eq!(&text[4..5], "-");
        assert_eq!(&text[10..11], " ");
    }

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/cron-preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"expr":"bad"}"#)
        .send()
        .await
        .expect("Cron 预览");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["ok"], false);

    // 频道节目表包含录制缓冲。
    let response = fixture
        .client
        .get(format!("{}/api/panel/epg/programmes/c1", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("节目表");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["pad_before"], 60);
    assert_eq!(body["pad_after"], 180);
    let programmes = body["programmes"].as_array().expect("programmes");
    assert!(programmes.iter().any(|item| item["title"] == "新闻"));
    assert!(programmes
        .iter()
        .all(|item| item.get("rec_start").is_some() && item.get("stop_epoch").is_some()));

    // 源频道搜索、建议与时区预览。
    let response = fixture
        .client
        .get(format!(
            "{}/api/panel/epg/source-channels/s1?q=未匹配&offset=0&limit=60",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("源频道");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["id"], "unused");

    let response = fixture
        .client
        .get(format!("{}/api/panel/epg/suggest/pg/c1", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("建议");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert!(body["suggestions"]
        .as_array()
        .expect("suggestions")
        .iter()
        .any(|item| item["source_channel_id"] == "cctv1"));

    let response = fixture
        .client
        .get(format!(
            "{}/api/panel/epg/tz-preview/s1?shift=60",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("时区预览");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["ok"], true);
    assert!(body["items"][0]["current"] != body["items"][0]["shifted"]);

    // raw 缓存可重新生成，不重新下载。
    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/regenerate", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("重新生成");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn epg_extra_channels_and_public_viewer_toggle() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/extra", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"action":"add","source_id":"s1","source_channel_id":"unused","out_id":"extra1","out_name":"额外频道"}"#)
        .send()
        .await
        .expect("添加额外频道");
    assert_eq!(response.status(), StatusCode::OK);

    // 等后台重新生成。
    tokio::time::sleep(Duration::from_millis(200)).await;

    let response = fixture
        .client
        .get(format!("{}/api/panel/epg/mappings", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("映射表");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["extra"].as_array().expect("extra").len(), 1);

    // 额外频道出现在面板节目表里。用户订阅只下发授权频道，不含额外频道。
    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/epg/programmes/extra1", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("额外频道节目表")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert!(body["programmes"]
        .as_array()
        .expect("programmes")
        .iter()
        .any(|item| item["title"] == "未匹配节目"));

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/extra", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"action":"remove","source_id":"s1","source_channel_id":"unused"}"#)
        .send()
        .await
        .expect("移除额外频道");
    assert_eq!(response.status(), StatusCode::OK);

    // 公开浏览页已删除。旧开关不再产生页面。
    let mut config = (*fixture.state.snapshot()).clone();
    config.epg.public_viewer_enabled = false;
    fixture.state.config.store(Arc::new(config));
    let response = fetch(&fixture, "/epg").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn playseek_is_forwarded_to_upstream() {
    let fixture = fixture().await;
    let seek = "20261020080000-20261020090000";

    // 代理：上游收到 playseek，响应带注释行。
    let response = fetch(
        &fixture,
        &format!(
            "/api/play/pg/c1.m3u8?token={}&playseek={seek}",
            fixture.token
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读正文");
    assert!(body.contains(&format!("# playseek={seek}")), "{body}");

    // 透传：跳转地址带 playseek。
    let response = fetch(
        &fixture,
        &format!(
            "/api/play/pt/c1.m3u8?token={}&playseek={seek}",
            fixture.token
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        format!("{}/live.m3u8?playseek={seek}", fixture.upstream)
    );
}

#[tokio::test]
async fn single_segment_unknown_path_is_404() {
    let fixture = fixture().await;
    for path in ["/status", "/foo"] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

/// `/media` 只给媒体数据。清单形状必须 404，签名路径也不例外。
#[tokio::test]
async fn media_route_rejects_manifest_paths() {
    let fixture = fixture().await;
    for path in [
        "/media/g/c/l/1/sig/index.m3u8",
        "/media/pg/c1/index.m3u8",
        "/media/pg/c1/video/index.txt",
        "/media/pg/c1/dash-timeshift/video_720p/playlist.m3u8",
    ] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

/// 伪装切片的校验口径（2026-10-25 对目标 v0.8.2 逐条实测）。
///
/// 目标对切片面的错误一律 `302 error_url`，只有分组/频道不存在才 `not_found_url`。
#[tokio::test]
async fn disguised_segment_validation_matches_target() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let url = media_lines(&body)[0].to_string();
    let tail = url.rsplit('/').next().expect("取文件名").to_string();
    let (prefix, rest) = tail.split_once('_').expect("应含下划线");
    let suffix = rest.split_once('.').expect("应含扩展名").0;
    let path = format!("/media/pg/c1/{tail}");
    let error_url = "http://placeholder.test/mistake.mp4";

    // 基线可播。
    assert_eq!(fetch(&fixture, &path).await.status(), StatusCode::OK);

    let cases: [(&str, String); 9] = [
        ("缺 <P>", format!("/media/pg/c1/{suffix}.jpg")),
        ("截短 <P>", format!("/media/pg/c1/ea86_{suffix}.jpg")),
        (
            "错 <P>",
            format!("/media/pg/c1/0000000000000000_{suffix}.jpg"),
        ),
        (
            "大写 <P>",
            format!("/media/pg/c1/{}_{suffix}.jpg", prefix.to_uppercase()),
        ),
        (
            "错 <S>",
            format!("/media/pg/c1/{prefix}_00000000000000000000000000000000.jpg"),
        ),
        ("扩展名两点", format!("/media/pg/c1/{prefix}_{suffix}.a.b")),
        ("双下划线", format!("/media/pg/c1/{prefix}__{suffix}.jpg")),
        (
            "前缀前多一段",
            format!("/media/pg/c1/x_{prefix}_{suffix}.jpg"),
        ),
        (
            "前缀后多一段",
            format!("/media/pg/c1/{prefix}_{suffix}_x.jpg"),
        ),
    ];
    for (label, path) in cases {
        let response = fetch(&fixture, &path).await;
        assert_eq!(response.status(), StatusCode::FOUND, "{label} 应 302");
        assert_eq!(header(&response, "location"), error_url, "{label}");
    }

    // 扩展名不参与校验（S-DIS-05）；整段扩展名可省略。
    for ext in ["", ".", ".png", ".ts", ".txt"] {
        let response = fetch(&fixture, &format!("/media/pg/c1/{prefix}_{suffix}{ext}")).await;
        assert_eq!(response.status(), StatusCode::OK, "ext={ext} 应可播");
    }
}

/// 非 `proxy` 模式的切片子路径一律 `302 not_found_url`（2026-10-25 实测）。
#[tokio::test]
async fn non_proxy_modes_have_no_disguised_segment_surface() {
    let fixture = fixture().await;
    // `pt` 是 passthrough，`badlist` 是 proxy 但上游坏；先确认 `ar`（归档）之外的
    // passthrough 组在子路径上都是 not_found。
    for path in [
        "/api/play/pt/c1/video/index.txt",
        "/media/pt/c1/foo.jpg",
        "/media/pt/c1/a/b",
    ] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::FOUND, "{path}");
        assert_eq!(
            header(&response, "location"),
            "http://placeholder.test/404.mp4",
            "{path}"
        );
    }
}

/// 入口扩展名白名单：`.m3u8` / `.mpd` / `.txt` 与不带扩展名等价，其余 302。
#[tokio::test]
async fn entry_extension_allowlist() {
    let fixture = fixture().await;
    for ext in ["", ".m3u8", ".mpd", ".txt"] {
        let response = fetch(
            &fixture,
            &format!("/api/play/pt/c1{ext}?token={}", fixture.token),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FOUND, "pt/c1{ext}");
        assert_eq!(
            header(&response, "location"),
            format!("{}/live.m3u8", fixture.upstream),
            "pt/c1{ext} 应跳到上游"
        );
    }
    for ext in [".mp4", ".ts", ".M3U8", ".", ".m3u8.txt"] {
        let response = fetch(
            &fixture,
            &format!("/api/play/pt/c1{ext}?token={}", fixture.token),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FOUND, "pt/c1{ext} 应 302");
        assert_eq!(
            header(&response, "location"),
            "http://placeholder.test/404.mp4",
            "pt/c1{ext}"
        );
    }
}

#[tokio::test]
async fn epg_manual_mapping_and_match_report() {
    let fixture = fixture_with(true).await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let post = |path: &str, body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("authorization", auth.clone())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let response = post(
        "/api/panel/epg/mapping",
        serde_json::json!({
            "gid": "pg", "cid": "c1", "source_id": "s1", "source_channel_id": "unused"
        }),
    )
    .await
    .expect("设置映射");
    assert_eq!(response.status(), StatusCode::OK);

    let mappings: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/epg/mappings", fixture.base))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("映射表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(mappings["mappings"]["pg/c1"]["source_id"], "s1");
    assert_eq!(mappings["mappings"]["pg/c1"]["source_channel_id"], "unused");

    assert_eq!(
        post("/api/panel/epg/refresh", serde_json::json!({}))
            .await
            .expect("刷新")
            .status(),
        StatusCode::OK
    );
    let body = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml"))
        .await
        .text()
        .await
        .expect("EPG");
    assert!(body.contains("<channel id=\"c1\">"));
    assert!(body.contains("未匹配节目"));
    assert!(!body.contains("早间新闻"));

    let mappings: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/epg/mappings", fixture.base))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("映射表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(
        mappings["mappings"]["pg/c1"]["source_display_name"],
        "未匹配频道"
    );

    let report = fixture
        .client
        .get(format!("{}/api/panel/epg/match-report", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("报告");
    assert_eq!(report.status(), StatusCode::OK);
    assert!(
        header(&report, "content-type").starts_with("text/plain"),
        "报告应为纯文本"
    );
    let report = report.text().await.expect("正文");
    assert!(report.contains("pg     c1"), "{report}");
    assert!(report.contains("manual"), "{report}");
    assert!(report.contains("s1"), "{report}");

    let report: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!(
                "{}/api/panel/epg/match-report?format=json",
                fixture.base
            ))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("JSON 报告")
            .text()
            .await
            .expect("报告正文"),
    )
    .expect("JSON");
    assert_eq!(report["summary"]["matched"], 1);
    assert_eq!(report["summary"]["empty"], 0);
    assert_eq!(report["summary"]["extra"], 0);
    let item = report["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["gid"] == "pg" && item["cid"] == "c1")
        .expect("pg/c1 行");
    assert_eq!(item["via"], "manual");
    assert_eq!(item["source_id"], "s1");
    assert_eq!(item["name"], "媒体清单频道");
    assert!(item["programmes"].is_number());

    // 清空映射后回到自动匹配。
    assert_eq!(
        post(
            "/api/panel/epg/mapping",
            serde_json::json!({"gid":"pg","cid":"c1","source_id":"","source_channel_id":""})
        )
        .await
        .expect("清除")
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        post("/api/panel/epg/refresh", serde_json::json!({}))
            .await
            .expect("刷新")
            .status(),
        StatusCode::OK
    );
    let body = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml"))
        .await
        .text()
        .await
        .expect("EPG");
    assert!(body.contains("早间新闻"));
    assert!(!body.contains("未匹配节目"));
}

#[tokio::test]
async fn epg_panel_api_and_public_removal() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let get = |path: &str| {
        fixture
            .client
            .get(format!("{}{path}", fixture.base))
            .header("authorization", auth.clone())
            .send()
    };

    // 公开 EPG 路由全部删除。单段路径落 404。
    for path in ["/epg.xml", "/epg.xml.gz"] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    // `/epg/api/*` 公开接口已删除。改写层按播放形状处理，返回占位跳转。
    for path in [
        "/epg/api/channels",
        "/epg/api/programmes/c1",
        "/epg/api/search?q=新闻",
    ] {
        let response = fetch(&fixture, path).await;
        assert_ne!(response.status(), StatusCode::OK, "{path}");
    }

    // 面板频道列表。
    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/epg/viewer-channels")
            .await
            .expect("频道")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["channels"].as_array().map(Vec::len), Some(1));
    let channel = &body["channels"][0];
    assert_eq!(channel["id"], "c1");
    assert_eq!(channel["name"], "媒体清单频道");
    assert_eq!(channel["kind"], "local");
    assert_eq!(channel["source_id"], "s1");
    assert_eq!(channel["source_name"], "本地源");
    assert_eq!(channel["programme_count"], 1);
    assert!(channel["last_stop"].as_i64().unwrap_or(0) > 0);
    assert!(channel["icon"].is_null());

    // 面板节目表。
    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/epg/programmes/c1")
            .await
            .expect("节目表")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["channel"], "c1");
    assert_eq!(body["programmes"][0]["title"], "新闻");
    assert_eq!(body["programmes"][0]["desc"], "早间新闻");
    assert!(
        body["programmes"][0]["start_epoch"].as_i64().unwrap_or(0)
            < body["programmes"][0]["stop_epoch"].as_i64().unwrap_or(0)
    );

    // 频道 ID 大小写敏感。
    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/epg/programmes/C1")
            .await
            .expect("节目表")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["programmes"].as_array().map(Vec::len), Some(0));

    // 面板搜索只匹配节目标题。
    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/epg/search?q=新闻")
            .await
            .expect("搜索")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["channels"].as_array().map(Vec::len), Some(0));
    assert_eq!(body["programmes"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["programmes"][0]["channel"], "c1");
    assert_eq!(body["programmes"][0]["channel_name"], "媒体清单频道");
    assert_eq!(body["tz_offset_hours"], 8);

    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/epg/search?q=媒体")
            .await
            .expect("搜索")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["channels"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["programmes"].as_array().map(Vec::len), Some(0));

    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/epg/search?q=早间")
            .await
            .expect("搜索")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["programmes"].as_array().map(Vec::len), Some(0));

    // 未登录 → 401。
    let response = fetch(&fixture, "/api/panel/epg/viewer-channels").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // EPG 关闭时面板接口返回 404。
    let disabled = fixture_with(false).await;
    let session = login(&disabled).await;
    let response = disabled
        .client
        .get(format!("{}/api/panel/epg/viewer-channels", disabled.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["error"], "EPG 功能已关闭");
}

/// 用默认口令登录，返回会话 Token。
async fn login(fixture: &Fixture) -> String {
    let response = fixture
        .client
        .post(format!("{}/api/panel/login", fixture.base))
        .header("content-type", "application/json")
        .body(r#"{"username":"admin","password":"admin"}"#)
        .send()
        .await
        .expect("登录请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    body["token"].as_str().expect("应返回 token").to_string()
}

/// 带会话调用面板 JSON 接口。
async fn panel_call(
    fixture: &Fixture,
    session: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut request = fixture
        .client
        .request(method, format!("{}{}", fixture.base, path))
        .header("authorization", format!("Bearer {session}"));
    if let Some(body) = body {
        request = request
            .header("content-type", "application/json")
            .body(body.to_string());
    }
    let response = request.send().await.expect("请求面板接口");
    let status = response.status();
    let text = response.text().await.expect("读正文");
    let value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    (status, value)
}

fn channel_positions(body: &str, ids: &[&str], gid: &str) -> Vec<usize> {
    ids.iter()
        .map(|id| {
            body.find(&format!("/{gid}/{id}."))
                .unwrap_or_else(|| panic!("订阅缺少 {gid}/{id}"))
        })
        .collect()
}

async fn config_revision(fixture: &Fixture, session: &str) -> serde_json::Value {
    let (_, config) = panel_call(
        fixture,
        session,
        reqwest::Method::GET,
        "/api/panel/config",
        None,
    )
    .await;
    config["revision"].clone()
}

async fn exported_group(fixture: &Fixture, session: &str, gid: &str) -> serde_json::Value {
    let (status, groups) = panel_call(
        fixture,
        session,
        reqwest::Method::GET,
        "/api/panel/groups/export",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    groups
        .as_array()
        .expect("分组数组")
        .iter()
        .find(|group| group["id"] == gid)
        .cloned()
        .unwrap_or_else(|| panic!("应有 {gid}"))
}

/// 读取质量状态。
async fn quality_status(fixture: &Fixture, auth: &str) -> serde_json::Value {
    let text = fixture
        .client
        .get(format!("{}/api/panel/quality/status", fixture.base))
        .header("authorization", auth)
        .send()
        .await
        .expect("状态")
        .text()
        .await
        .expect("读正文");
    serde_json::from_str(&text).expect("解析状态")
}

/// 读取全量配置。
async fn panel_config(fixture: &Fixture, auth: &str) -> serde_json::Value {
    let text = fixture
        .client
        .get(format!("{}/api/panel/config", fixture.base))
        .header("authorization", auth)
        .send()
        .await
        .expect("取配置")
        .text()
        .await
        .expect("读正文");
    serde_json::from_str(&text).expect("解析配置")
}

/// 保存全量配置。
async fn save_panel_config(fixture: &Fixture, auth: &str, config: &serde_json::Value) {
    let response = fixture
        .client
        .put(format!("{}/api/panel/config", fixture.base))
        .header("authorization", auth)
        .header("content-type", "application/json")
        .body(config.to_string())
        .send()
        .await
        .expect("保存配置");
    let status = response.status();
    assert_eq!(
        status,
        StatusCode::OK,
        "保存配置失败: {}",
        response.text().await.unwrap_or_default()
    );
}

/// 写入一次周期校验的安全阀触发记录。
fn seed_quality_guard_trip(fixture: &Fixture, at: i64) {
    fixture
        .state
        .quality_store
        .meta_set("last_run_at", &at.to_string())
        .expect("写 last_run_at");
    fixture
        .state
        .quality_store
        .meta_set("last_run_summary", r#"{"paused":true}"#)
        .expect("写 last_run_summary");
    fixture
        .state
        .quality_store
        .meta_set("guard_tripped_at", &at.to_string())
        .expect("写触发记录");
    fixture
        .state
        .quality_store
        .meta_set(
            tv_buddy::quality::GUARD_TRIPPED_KIND,
            tv_buddy::quality::GUARD_TRIPPED_QUALITY,
        )
        .expect("写触发来源");
}

/// 同步门控安全阀测试配置。
const SYNC_GUARD_EXTRA: &str = r#"{
    "quality": {
        "enabled": true,
        "queue_enabled": false,
        "probe_mode": "playlist",
        "max_channels_per_run": 10,
        "guard_enabled": true,
        "min_remove_count": 1,
        "max_remove_ratio": 0.5
    },
    "playlist": { "sources": [{
        "id": "gate", "name": "门控源", "mode": "sync", "enabled": true,
        "url": "{upstream}/sync.m3u8"
    }] }
}"#;

/// 让同步门控触发安全阀。返回原源地址。
async fn trip_sync_guard(fixture: &Fixture) -> String {
    let original = format!("{}/sync.m3u8", fixture.upstream);
    let _ = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("首次同步");
    let changed = format!("{}/sync-changed.m3u8", fixture.upstream);
    fixture
        .state
        .mutate(|config| {
            let source = config
                .playlist
                .sources
                .iter_mut()
                .find(|source| source.id == "gate")
                .expect("门控源");
            source.url = changed;
            Ok(())
        })
        .await
        .expect("改源");
    let report = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("第二次同步");
    assert!(report.gate_paused, "{report:?}");
    original
}

#[tokio::test]
async fn whoami_reports_last_forwarded_ip() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let response = fixture
        .client
        .get(format!("{}/whoami", fixture.base))
        .header("x-forwarded-for", "1.2.3.4, 5.6.7.8")
        .send()
        .await
        .expect("请求 whoami");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 未登录 → 401。
    let response = fixture
        .client
        .get(format!("{}/api/unban/whoami", fixture.base))
        .header("x-forwarded-for", "1.2.3.4, 5.6.7.8")
        .send()
        .await
        .expect("请求 unban whoami");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = fixture
        .client
        .get(format!("{}/api/unban/whoami", fixture.base))
        .header("x-forwarded-for", "1.2.3.4, 5.6.7.8")
        .header("authorization", &auth)
        .send()
        .await
        .expect("请求 unban whoami");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["ip"], "5.6.7.8");
    assert_eq!(body["enabled"], false);
    assert!(body.get("banned").is_none());

    let response = fixture
        .client
        .post(format!("{}/api/unban", fixture.base))
        .header("x-forwarded-for", "5.6.7.8")
        .header("authorization", &auth)
        .send()
        .await
        .expect("请求 unban");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["ok"], false);
    assert_eq!(body["msg"], "IP 管控未启用");
}

#[tokio::test]
async fn group_import_adds_skips_and_overwrites() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let body = serde_json::json!([{
        "id": "imp",
        "name": "导入组",
        "mode": "proxy",
        "access": "public",
        "channels": [{
            "id": "c1",
            "name": "导入频道",
            "url": format!("{}/live.m3u8", fixture.upstream)
        }]
    }]);

    let post = |path: &str, body: &serde_json::Value| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
    };

    // 未登录 → 401。
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups/import", fixture.base))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // 首次导入。
    let response = post("/api/panel/groups/import", &body).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["imported"], 1);
    assert_eq!(result["skipped"], 0);

    let playlist = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(playlist.contains("/imp/c1.m3u8"));
    // 用户订阅给的是该用户自己的令牌，不再是匿名地址。
    assert!(playlist.contains(&format!("/api/play/token/{}/imp/c1.m3u8", fixture.token)));

    // 重复导入 → 跳过。
    let response = post("/api/panel/groups/import", &body).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["imported"], 0);
    assert_eq!(result["skipped"], 1);

    // 强制导入 → 覆盖。
    let mut renamed = body.clone();
    renamed[0]["name"] = serde_json::json!("覆盖组");
    let response = post("/api/panel/groups/import/force", &renamed)
        .await
        .expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["imported"], 1);
    let playlist = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(playlist.contains("覆盖组"));

    // 非数组 → 400。
    let response = post("/api/panel/groups/import", &serde_json::json!({}))
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn group_import_skips_synced_before_validation() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let body = serde_json::json!([{
        "id": "old-sync",
        "name": "旧同步组",
        "mode": "proxy",
        "access": "public",
        "source_id": "s1",
        "channels": [{
            "id": "c1",
            "name": "同步频道",
            "url": "http://up/c1.m3u8",
            "source_id": "s1",
            "sync_follow": true,
            "mode": "passthrough"
        }]
    }]);
    let post = |path: &str| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
    };

    // 默认跳过同步分组，不校验其频道。整批导入成功。
    let response = post("/api/panel/groups/import").await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["imported"], 0);
    assert_eq!(result["skipped"], 1);

    // 显式包含同步分组时导入，同步频道可以使用直通。
    let response = post("/api/panel/groups/import?include_synced=1")
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["imported"], 1);
}

#[tokio::test]
async fn group_interface_validates_embedded_channels() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let auth = format!("Bearer {token}");
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "id": "bad-embed",
                "name": "坏频道",
                "mode": "proxy",
                "access": "public",
                "channels": [{ "id": "c1", "name": "C", "url": "http://up/c.m3u8", "mode": "magic" }]
            })
            .to_string(),
        )
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = fixture
        .client
        .put(format!("{}/api/panel/groups/pg", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "channels": [{ "id": "c1", "name": "C", "url": "http://up/c.m3u8", "mode": "magic" }]
            })
            .to_string(),
        )
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn groups_mode_summary_only_reports_explicit_count() {
    let fixture = fixture_with_extra(
        r#"{
            "groups": [{
                "id": "g",
                "name": "G",
                "mode": "proxy",
                "access": "public",
                "channels": [
                    {"id": "c1", "name": "C1", "url": "http://up/1.m3u8"},
                    {"id": "c2", "name": "C2", "url": "http://up/2.m3u8", "mode": "redirect"}
                ]
            }]
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/groups", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("JSON");
    let group = body["items"]
        .as_array()
        .expect("分组列表")
        .iter()
        .find(|item| item["id"] == "g")
        .expect("分组 g");
    let summary = &group["mode_summary"];
    assert_eq!(summary["explicit"], 1);
    assert!(summary.get("unsafe_channels").is_none());
    assert!(summary.get("unsafe_manual").is_none());
    assert!(summary.get("unsafe_backfill").is_none());
}

#[tokio::test]
async fn put_config_accepts_sync_channel_in_passthrough_group() {
    let fixture = fixture_with_extra(
        r#"{
            "playlist": {"sources": [{"id":"s1","name":"源","url":"http://up/a.m3u","mode":"sync","playback_mode":"redirect"}]},
            "groups": [{"id":"sg","name":"同步组","mode":"proxy","access":"public","channels":[
                {"id":"c1","name":"同步频道","url":"http://up/c1.m3u8","source_id":"s1","sync_follow":true}
            ]}]
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let mut config: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let groups = config["groups"].as_array_mut().expect("分组数组");
    let group = groups
        .iter_mut()
        .find(|group| group["id"] == "sg")
        .expect("应有 sg");
    group["mode"] = json!("passthrough");

    let response = fixture
        .client
        .put(format!("{}/api/panel/config", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(config.to_string())
        .send()
        .await
        .expect("保存配置");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn put_config_marks_changed_mode_manual() {
    let fixture = fixture_with_extra(
        r#"{
            "playlist": {"sources": [{"id":"s1","name":"源","url":"http://up/a.m3u","mode":"sync","playback_mode":"proxy"}]},
            "groups": [{"id":"sg","name":"同步组","mode":"proxy","access":"public","channels":[
                {"id":"c1","name":"同步频道","url":"http://up/c1.m3u8","source_id":"s1","sync_follow":true,"mode":"proxy","mode_source":"sync:proxy"}
            ]}]
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let mut config: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let groups = config["groups"].as_array_mut().expect("分组数组");
    let group = groups
        .iter_mut()
        .find(|group| group["id"] == "sg")
        .expect("应有 sg");
    group["channels"][0]["mode"] = json!("redirect");

    let response = fixture
        .client
        .put(format!("{}/api/panel/config", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(config.to_string())
        .send()
        .await
        .expect("保存配置");
    assert_eq!(response.status(), StatusCode::OK);

    let saved: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let saved_group = saved["groups"]
        .as_array()
        .expect("分组")
        .iter()
        .find(|group| group["id"] == "sg")
        .expect("应有 sg");
    assert_eq!(saved_group["channels"][0]["mode"], "redirect");
    assert_eq!(saved_group["channels"][0]["mode_source"], "manual");
}

#[tokio::test]
async fn channel_writes_ignore_client_mode_source() {
    let fixture = fixture_with_extra(
        r#"{
            "playlist": {"sources": [{"id":"s1","name":"源","url":"http://up/a.m3u","mode":"sync","playback_mode":"proxy"}]},
            "groups": [{"id":"sg","name":"同步组","mode":"proxy","access":"public","channels":[
                {"id":"c1","name":"同步频道","url":"http://up/c1.m3u8","source_id":"s1","sync_follow":true,"mode":"proxy","mode_source":"sync:proxy"}
            ]}]
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    // 局部更新：只伪造来源标记，不带 mode。服务端必须保留旧标记。
    let response = fixture
        .client
        .put(format!("{}/api/panel/groups/sg/channels/c1", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(json!({ "mode_source": "sync:auto" }).to_string())
        .send()
        .await
        .expect("更新频道");
    assert_eq!(response.status(), StatusCode::OK);
    let saved: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let sg = saved["groups"]
        .as_array()
        .expect("分组")
        .iter()
        .find(|group| group["id"] == "sg")
        .expect("应有 sg");
    assert_eq!(sg["channels"][0]["mode_source"], "sync:proxy");

    // 新建分组内嵌频道：伪造标记被丢弃，显式模式记为手工。
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            json!({
                "id":"ng",
                "name":"新组",
                "mode":"proxy",
                "channels":[{"id":"c2","name":"新频道","url":"http://up/c2.m3u8","mode":"proxy","mode_source":"sync:auto"}]
            })
            .to_string(),
        )
        .send()
        .await
        .expect("新建分组");
    assert_eq!(response.status(), StatusCode::OK);
    let saved: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let ng = saved["groups"]
        .as_array()
        .expect("分组")
        .iter()
        .find(|group| group["id"] == "ng")
        .expect("应有 ng");
    assert_eq!(ng["channels"][0]["mode_source"], "manual");
}

#[tokio::test]
async fn m3u_auto_sets_channel_modes_for_mixed_group() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let text = "#EXTM3U\n\
        #EXTINF:-1 group-title=\"混合\",HLS\n\
        http://up/a.m3u8\n\
        #EXTINF:-1 group-title=\"混合\",DASH\n\
        http://up/b.mpd\n";
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups/import/m3u", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "text": text,
                "mode": "append",
                "group_mode": "auto"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let config: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let group = config["groups"]
        .as_array()
        .expect("分组")
        .iter()
        .find(|group| group["name"] == "混合")
        .expect("混合分组");
    assert_eq!(group["mode"], "rewrite");
    assert_eq!(group["format"], "hls");
    let modes: Vec<&str> = group["channels"]
        .as_array()
        .expect("频道")
        .iter()
        .map(|channel| channel["mode"].as_str().expect("频道模式"))
        .collect();
    assert_eq!(modes, vec!["rewrite", "dash"]);
}

#[tokio::test]
async fn archived_dash_group_rejects_subpaths() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"ad","name":"归档 DASH","mode":"dash","access":"archived","format":"mpd","channels":[
            {"id":"c1","name":"C","url":"http://up/live.mpd"}
        ]}]}"#,
    )
    .await;
    // 归档组在入口前就返回占位，不会触达上游。
    for path in ["/api/play/ad/c1/video/index.txt", "/media/ad/c1/0.png"] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::FOUND, "{path}");
        assert_eq!(
            header(&response, "location"),
            "http://placeholder.test/404.mp4",
            "{path}"
        );
    }
}

#[tokio::test]
async fn m3u_import_creates_groups_and_channels() {
    let fixture = fixture().await;
    let token = login(&fixture).await;

    let post = |path: &str, body: &serde_json::Value| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
    };

    let text = "#EXTM3U\n\
        #EXTINF:-1 tvg-id=\"m1\" tvg-name=\"频道一\" group-title=\"导入A\",频道一\n\
        #EXTVLCOPT:http-user-agent=ImportUA/1.0\n\
        http://up/1.m3u8\n\
        #EXTINF:-1 group-title=\"导入A\",频道二\n\
        http://up/2.m3u8\n\
        #EXTINF:-1 tvg-id=\"d1\" group-title=\"导入D\",DASH\n\
        http://up/3.mpd\n";

    let body = serde_json::json!({ "text": text, "mode": "append", "group_mode": "auto" });
    let response = post("/api/panel/groups/import/m3u", &body)
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["parsed_groups"], 2);
    assert_eq!(result["parsed_channels"], 3);
    assert_eq!(result["added_groups"], 2);
    assert_eq!(result["skipped_groups"], 0);

    // 落库检查：auto 按扩展名判定模式，tvg-id 作为频道 id。
    let response = fixture
        .client
        .get(format!("{}/api/panel/config", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("取配置");
    let config: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let groups = config["groups"].as_array().expect("分组数组");
    let group_a = groups
        .iter()
        .find(|group| group["id"] == "A")
        .expect("应有分组 A");
    assert_eq!(group_a["mode"], "rewrite");
    assert_eq!(group_a["format"], "hls");
    assert_eq!(group_a["channels"].as_array().expect("频道").len(), 2);
    assert_eq!(group_a["channels"][0]["id"], "m1");
    assert_eq!(group_a["channels"][0]["name"], "频道一");
    assert_eq!(
        group_a["channels"][0]["headers"][0],
        serde_json::json!({ "name": "User-Agent", "value": "ImportUA/1.0" })
    );
    let group_d = groups
        .iter()
        .find(|group| group["id"] == "D")
        .expect("应有分组 D");
    assert_eq!(group_d["mode"], "dash");
    assert_eq!(group_d["format"], "mpd");

    // append 再导入 → 全部跳过。
    let response = post("/api/panel/groups/import/m3u", &body)
        .await
        .expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["skipped_groups"], 2);

    // merge 补一个新频道。
    let merge = serde_json::json!({
        "text": "#EXTM3U\n#EXTINF:-1 tvg-id=\"m3\" group-title=\"导入A\",频道三\nhttp://up/4.m3u8\n",
        "mode": "merge",
        "group_mode": "auto"
    });
    let response = post("/api/panel/groups/import/m3u", &merge)
        .await
        .expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["merged_channels"], 1);

    // replace 整体替换。
    let response = post("/api/panel/groups/import/m3u", &merge)
        .await
        .expect("请求");
    let _ = response;
    let replace = serde_json::json!({
        "text": "#EXTM3U\n#EXTINF:-1 tvg-id=\"m9\" group-title=\"导入A\",新频道\nhttp://up/9.m3u8\n",
        "mode": "replace",
        "group_mode": "auto"
    });
    let response = post("/api/panel/groups/import/m3u", &replace)
        .await
        .expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["replaced_groups"], 1);

    // 非法 mode → 400。
    let bad = serde_json::json!({ "text": text, "mode": "upsert" });
    let response = post("/api/panel/groups/import/m3u", &bad)
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn m3u_import_matches_existing_group_by_name() {
    let fixture = fixture_with_extra(
        r#"{"groups":[
            {"id":"mycn","name":"央视","mode":"proxy","access":"open","channels":[
                {"id":"old","name":"旧频道","url":"http://up/old.m3u8"}
            ]},
            {"id":"A","name":"其他组","mode":"proxy","access":"open","channels":[]}
        ]}"#,
    )
    .await;
    let token = login(&fixture).await;
    let post = |body: &serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/groups/import/m3u", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
    };
    let fetch_groups = || async {
        let response = fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("取配置");
        let config: serde_json::Value =
            serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
        config["groups"].as_array().expect("分组数组").clone()
    };

    // append：同名分组跳过，不新建同名分组。
    let text = "#EXTM3U\n#EXTINF:-1 tvg-id=\"c1\" group-title=\"央视\",频道一\nhttp://up/1.m3u8\n";
    let body = serde_json::json!({ "text": text, "mode": "append", "group_mode": "auto" });
    let response = post(&body).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["added_groups"], 0);
    assert_eq!(result["skipped_groups"], 1);
    let groups = fetch_groups().await;
    let matched: Vec<&serde_json::Value> = groups.iter().filter(|g| g["name"] == "央视").collect();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["id"], "mycn");
    assert_eq!(matched[0]["channels"].as_array().expect("频道").len(), 1);

    // merge：并入已有分组，保留原频道与分组 id。
    let text = "#EXTM3U\n#EXTINF:-1 tvg-id=\"c2\" group-title=\"央视\",频道二\nhttp://up/2.m3u8\n";
    let body = serde_json::json!({ "text": text, "mode": "merge", "group_mode": "auto" });
    let response = post(&body).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["merged_channels"], 1);
    assert_eq!(result["added_groups"], 0);
    let groups = fetch_groups().await;
    let group = groups
        .iter()
        .find(|g| g["name"] == "央视")
        .expect("央视分组");
    assert_eq!(group["id"], "mycn");
    let ids: Vec<&str> = group["channels"]
        .as_array()
        .expect("频道")
        .iter()
        .map(|channel| channel["id"].as_str().expect("频道 id"))
        .collect();
    assert_eq!(ids, vec!["old", "c2"]);

    // replace：整体替换频道，保留分组 id。
    let text = "#EXTM3U\n#EXTINF:-1 tvg-id=\"c3\" group-title=\"央视\",频道三\nhttp://up/3.m3u8\n";
    let body = serde_json::json!({ "text": text, "mode": "replace", "group_mode": "auto" });
    let response = post(&body).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["replaced_groups"], 1);
    assert_eq!(result["added_groups"], 0);
    let groups = fetch_groups().await;
    let group = groups
        .iter()
        .find(|g| g["name"] == "央视")
        .expect("央视分组");
    assert_eq!(group["id"], "mycn");
    let channels = group["channels"].as_array().expect("频道");
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0]["id"], "c3");

    // 新分组 id 与不同名分组冲突时追加后缀，不误判为同名。
    let text = "#EXTM3U\n#EXTINF:-1 tvg-id=\"x1\" group-title=\"导入A\",频道 X\nhttp://up/x.m3u8\n";
    let body = serde_json::json!({ "text": text, "mode": "append", "group_mode": "auto" });
    let response = post(&body).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["added_groups"], 1);
    let groups = fetch_groups().await;
    let other = groups.iter().find(|g| g["id"] == "A").expect("其他组");
    assert_eq!(other["name"], "其他组");
    let imported = groups
        .iter()
        .find(|g| g["name"] == "导入A")
        .expect("导入A 分组");
    assert_eq!(imported["id"], "A-2");
}

#[tokio::test]
async fn m3u_import_reimports_chinese_group_without_duplicate() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let post = |body: &serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/groups/import/m3u", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
    };
    let fetch_cn_groups = || async {
        let response = fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("取配置");
        let config: serde_json::Value =
            serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
        config["groups"]
            .as_array()
            .expect("分组数组")
            .iter()
            .filter(|g| g["name"] == "电视剧")
            .cloned()
            .collect::<Vec<_>>()
    };

    // 纯中文分组标题首导生成随机 id；再次导入仍按名称命中同一分组。
    let text = "#EXTM3U\n#EXTINF:-1 tvg-id=\"tv1\" group-title=\"电视剧\",剧一\nhttp://up/1.m3u8\n";
    let body = serde_json::json!({ "text": text, "mode": "append", "group_mode": "auto" });
    let response = post(&body).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["added_groups"], 1);
    let groups = fetch_cn_groups().await;
    assert_eq!(groups.len(), 1);
    let group_id = groups[0]["id"].as_str().expect("分组 id").to_string();
    assert!(group_id.starts_with("g-"), "{group_id}");

    let text = "#EXTM3U\n#EXTINF:-1 tvg-id=\"tv2\" group-title=\"电视剧\",剧二\nhttp://up/2.m3u8\n";
    let body = serde_json::json!({ "text": text, "mode": "append", "group_mode": "auto" });
    let response = post(&body).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["skipped_groups"], 1);
    assert_eq!(result["added_groups"], 0);
    let groups = fetch_cn_groups().await;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["id"], group_id);

    let body = serde_json::json!({ "text": text, "mode": "merge", "group_mode": "auto" });
    let response = post(&body).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["merged_channels"], 1);
    assert_eq!(result["added_groups"], 0);
    let groups = fetch_cn_groups().await;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["id"], group_id);
    assert_eq!(groups[0]["channels"].as_array().expect("频道").len(), 2);
}

#[tokio::test]
async fn m3u_import_targets_specified_group() {
    let fixture = fixture_with_extra(
        r#"{"groups":[
            {"id":"dest","name":"目标组","mode":"proxy","access":"open","channels":[
                {"id":"old","name":"旧频道","url":"http://up/old.m3u8"}
            ]},
            {"id":"synced","name":"同步目标","mode":"proxy","access":"open",
             "source_id":"s1","channels":[]}
        ]}"#,
    )
    .await;
    let token = login(&fixture).await;
    let post = |body: &serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/groups/import/m3u", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
    };
    let fetch_groups = || async {
        let response = fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("取配置");
        let config: serde_json::Value =
            serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
        config["groups"].as_array().expect("分组数组").clone()
    };

    // 指定目标分组：不同 group-title 的频道都进目标组；已有频道 id 跳过。
    let text = "#EXTM3U\n\
        #EXTINF:-1 tvg-id=\"old\" group-title=\"源组 A\",重复频道\n\
        http://up/dup.m3u8\n\
        #EXTINF:-1 tvg-id=\"new\" group-title=\"源组 B\",新频道\n\
        http://up/new.m3u8\n";
    let body = serde_json::json!({
        "text": text,
        "mode": "merge",
        "group_mode": "auto",
        "target_group": "dest"
    });
    let response = post(&body).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["parsed_groups"], 1);
    assert_eq!(result["parsed_channels"], 2);
    assert_eq!(result["added_groups"], 0);
    assert_eq!(result["merged_channels"], 1);
    let groups = fetch_groups().await;
    assert!(!groups
        .iter()
        .any(|g| g["name"] == "源组 A" || g["name"] == "源组 B"));
    let dest = groups.iter().find(|g| g["id"] == "dest").expect("目标组");
    assert_eq!(dest["name"], "目标组");
    assert_eq!(dest["mode"], "proxy");
    let ids: Vec<&str> = dest["channels"]
        .as_array()
        .expect("频道")
        .iter()
        .map(|channel| channel["id"].as_str().expect("频道 id"))
        .collect();
    assert_eq!(ids, vec!["old", "new"]);

    // 指定目标分组时 append 也只补入缺少的频道。
    let append = serde_json::json!({
        "text": "#EXTM3U\n#EXTINF:-1 tvg-id=\"new2\" group-title=\"源组 C\",三号\nhttp://up/new2.m3u8\n",
        "mode": "append",
        "group_mode": "auto",
        "target_group": "dest"
    });
    let response = post(&append).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["merged_channels"], 1);
    assert_eq!(result["added_groups"], 0);
    let groups = fetch_groups().await;
    assert_eq!(groups.iter().filter(|g| g["id"] == "dest").count(), 1);
    let dest = groups.iter().find(|g| g["id"] == "dest").expect("目标组");
    assert_eq!(dest["channels"].as_array().expect("频道").len(), 3);

    // replace 保留目标组 id 与名称，整体替换频道并应用所选模式。
    let replace = serde_json::json!({
        "text": "#EXTM3U\n#EXTINF:-1 tvg-id=\"r1\" group-title=\"别组\",替换频道\nhttp://up/r1.m3u8\n",
        "mode": "replace",
        "group_mode": "rewrite",
        "target_group": "dest"
    });
    let response = post(&replace).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["replaced_groups"], 1);
    assert_eq!(result["parsed_groups"], 1);
    let groups = fetch_groups().await;
    let dest = groups.iter().find(|g| g["id"] == "dest").expect("目标组");
    assert_eq!(dest["name"], "目标组");
    assert_eq!(dest["mode"], "rewrite");
    let channels = dest["channels"].as_array().expect("频道");
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0]["id"], "r1");

    // 同步分组默认不覆盖：replace 跳过。
    let synced_replace = serde_json::json!({
        "text": "#EXTM3U\n#EXTINF:-1 tvg-id=\"s2\" group-title=\"别组\",同步频道\nhttp://up/s2.m3u8\n",
        "mode": "replace",
        "group_mode": "auto",
        "target_group": "synced"
    });
    let response = post(&synced_replace).await.expect("请求");
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["skipped_groups"], 1);
    assert_eq!(result["replaced_groups"], 0);

    // 目标分组不存在 → 404。
    let missing = serde_json::json!({
        "text": "#EXTM3U\n#EXTINF:-1 group-title=\"别组\",频道\nhttp://up/x.m3u8\n",
        "mode": "merge",
        "target_group": "missing"
    });
    let response = post(&missing).await.expect("请求");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn m3u_import_merges_case_variant_group_titles() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let text = "#EXTM3U\n\
        #EXTINF:-1 tvg-id=\"c1\" group-title=\"News\",频道一\n\
        http://up/1.m3u8\n\
        #EXTINF:-1 tvg-id=\"c2\" group-title=\"news\",频道二\n\
        http://up/2.m3u8\n";
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups/import/m3u", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(
            serde_json::json!({
                "text": text,
                "mode": "append",
                "group_mode": "auto"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["parsed_groups"], 1);
    assert_eq!(result["parsed_channels"], 2);
    assert_eq!(result["added_groups"], 1);
    assert_eq!(result["skipped_groups"], 0);

    let response = fixture
        .client
        .get(format!("{}/api/panel/config", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("取配置");
    let config: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let groups = config["groups"].as_array().expect("分组数组");
    let matched: Vec<&serde_json::Value> = groups.iter().filter(|g| g["name"] == "News").collect();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["channels"].as_array().expect("频道").len(), 2);
}

#[tokio::test]
async fn offline_switch_round_trips_through_group_api() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    // 分组开关。
    let response = fixture
        .client
        .put(format!("{}/api/panel/groups/pg", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(json!({ "offline_on_fail": true }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    // 频道显式关闭。
    let response = fixture
        .client
        .put(format!("{}/api/panel/groups/pg/channels/c1", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(json!({ "offline_on_fail": false }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let export = |fixture: &Fixture, auth: &str| {
        fixture
            .client
            .get(format!("{}/api/panel/groups/export", fixture.base))
            .header("authorization", auth)
            .send()
    };
    let groups: serde_json::Value = serde_json::from_str(
        &export(&fixture, &auth)
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let pg = groups
        .as_array()
        .expect("分组数组")
        .iter()
        .find(|group| group["id"] == "pg")
        .expect("应有 pg");
    assert_eq!(pg["offline_on_fail"], true);
    assert_eq!(pg["channels"][0]["offline_on_fail"], false);

    // `null` 清空频道覆盖，回到继承分组。
    let response = fixture
        .client
        .put(format!("{}/api/panel/groups/pg/channels/c1", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(json!({ "offline_on_fail": null }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let groups: serde_json::Value = serde_json::from_str(
        &export(&fixture, &auth)
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let pg = groups
        .as_array()
        .expect("分组数组")
        .iter()
        .find(|group| group["id"] == "pg")
        .expect("应有 pg");
    assert!(
        pg["channels"][0].get("offline_on_fail").is_none(),
        "清空后应省略该键"
    );
}

#[tokio::test]
async fn logo_library_upload_serve_and_delete() {
    let fixture = fixture().await;
    let token = login(&fixture).await;

    // PNG 魔数的 base64。
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let body = serde_json::json!({
        "items": [{ "name": "cctv1.png", "data": format!("data:image/png;base64,{png}") }]
    });
    let upload = |body: &serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/logo/upload", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
    };

    // 未登录 → 401。
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/upload", fixture.base))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = upload(&body).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["added"][0]["file"], "cctv1.png");
    assert_eq!(result["failed"].as_array().expect("失败列表").len(), 0);

    // 公开列表已删除；面板列表需要会话。
    let response = fetch(&fixture, "/logo/api/list").await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "公开台标列表应已删除"
    );
    let response = fixture
        .client
        .get(format!("{}/api/panel/logo/list", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("列表");
    assert_eq!(response.status(), StatusCode::OK);
    let list: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(list["count"], 1);
    assert_eq!(list["logos"][0]["url"], "/static/logo/cctv1.png");

    // 公开取图只走 `/static/logo` 前缀。
    let response = fetch(&fixture, "/static/logo/cctv1.png").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), "image/png");
    assert_eq!(header(&response, "cache-control"), "public, max-age=3600");
    let bytes = response.bytes().await.expect("读字节");
    assert_eq!(&bytes[..4], &[0x89, 0x50, 0x4e, 0x47], "应为 PNG 魔数");

    // 缺文件与越界名 → 404。
    for path in [
        "/static/logo/missing.png",
        "/static/logo/..%2F..%2Ftv-buddy.db",
        "/static/logo/evil.exe",
    ] {
        let response = fetch(&fixture, path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // 动效请求校验：quality 必须是字符串。
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/animate", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(
            serde_json::json!({
                "file": "cctv1.png",
                "effect": "spot",
                "quality": 80
            })
            .to_string(),
        )
        .send()
        .await
        .expect("动效请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // 原图还原。
    let original = fixture.dir.join("cache/logos/.orig/cctv1.png");
    std::fs::create_dir_all(original.parent().expect("父目录")).expect("建原图目录");
    std::fs::write(&original, b"static-original").expect("写原图");
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/restore", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(serde_json::json!({ "file": "cctv1.png" }).to_string())
        .send()
        .await
        .expect("还原请求");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read(fixture.dir.join("cache/logos/cctv1.png")).expect("读还原文件"),
        b"static-original"
    );
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/restore", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(serde_json::json!({ "file": "missing.png" }).to_string())
        .send()
        .await
        .expect("还原请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // 删除。
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/delete", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(serde_json::json!({ "file": "cctv1.png" }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fetch(&fixture, "/static/logo/cctv1.png").await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn static_panel_html_is_not_long_cached() {
    let fixture = fixture().await;
    let response = fetch(&fixture, "/static/panel/panel.html").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "cache-control"),
        "no-cache",
        "HTML 入口不带内容哈希，不能长缓存"
    );
}

#[tokio::test]
async fn assets_map_lists_serves_and_removes_local_hls() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let dir = fixture.dir.join("cache/assets/convert/demo");
    std::fs::create_dir_all(&dir).expect("建 HLS 目录");
    std::fs::write(dir.join("index.m3u8"), "#EXTM3U\n#EXT-X-ENDLIST\n").expect("写清单");
    fixture
        .state
        .mutate(|config| {
            let assets = config
                .extra
                .entry("assets".to_string())
                .or_insert_with(|| serde_json::Value::Object(Default::default()));
            let table = assets.as_object_mut().expect("assets 表");
            let map = table
                .entry("map".to_string())
                .or_insert_with(|| serde_json::Value::Object(Default::default()));
            map.as_object_mut().expect("map 表").insert(
                "http://placeholder.test/404.mp4".to_string(),
                serde_json::Value::String("/assets/convert/demo/index.m3u8".to_string()),
            );
            config.server.not_found_url = "http://placeholder.test/404.mp4".to_string();
            Ok(())
        })
        .await
        .expect("写配置");

    let response = fixture
        .client
        .get(format!("{}/api/panel/assets/list", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("素材列表");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("JSON");
    assert!(body["ffmpeg_installed"].is_boolean());
    let item = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["url"] == "http://placeholder.test/404.mp4")
        .expect("应检测到占位 URL");
    assert_eq!(item["converted"], true);
    assert_eq!(
        item["local_path"], "/static/assets/convert/demo/index.m3u8",
        "旧持久化值必须归一化"
    );

    // 候选列表读取同一份 map，也必须归一化。
    let response = fixture
        .client
        .get(format!("{}/api/panel/assets/candidates", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("候选列表");
    assert_eq!(response.status(), StatusCode::OK);
    let candidates: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("JSON");
    let candidate = candidates["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["key"] == "server.not_found_url")
        .expect("应有 404 跳转候选");
    assert_eq!(candidate["converted"], true);
    assert_eq!(
        candidate["local_path"],
        "/static/assets/convert/demo/index.m3u8"
    );

    let response = fixture
        .client
        .post(format!("{}/api/panel/assets/convert", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(serde_json::json!({ "url": "ftp://example/x.mp4" }).to_string())
        .send()
        .await
        .expect("转换请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = fetch(&fixture, "/static/assets/convert/demo/index.m3u8").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        "application/vnd.apple.mpegurl"
    );
    assert_eq!(header(&response, "cache-control"), "public, max-age=86400");

    let response = fixture
        .client
        .post(format!("{}/api/panel/assets/remove", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(serde_json::json!({ "url": "http://placeholder.test/404.mp4" }).to_string())
        .send()
        .await
        .expect("移除资源");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fetch(&fixture, "/static/assets/convert/demo/index.m3u8")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn backup_and_restore_roundtrip() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let auth = format!("Bearer {token}");

    // 备份。
    let response = fixture
        .client
        .get(format!("{}/api/panel/backup?include=all", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("备份请求");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), "application/gzip");
    assert!(header(&response, "content-disposition").contains("tv-buddy-backup-"));
    let data = response.bytes().await.expect("读字节");
    assert_eq!(&data[..2], &[0x1f, 0x8b], "应为 gzip 魔数");

    // 改动配置：导入一个分组。
    let import = serde_json::json!([{ "id": "tmp", "name": "临时组", "mode": "proxy" }]);
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups/import", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", &auth)
        .body(import.to_string())
        .send()
        .await
        .expect("导入请求");
    assert_eq!(response.status(), StatusCode::OK);
    let groups = |fixture: &Fixture| {
        let request = fixture
            .client
            .get(format!("{}/api/panel/config", fixture.base))
            .header("authorization", &auth);
        request.send()
    };
    let config: serde_json::Value = serde_json::from_str(
        &groups(&fixture)
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert!(
        config["groups"]
            .as_array()
            .expect("分组")
            .iter()
            .any(|group| group["id"] == "tmp"),
        "导入后应有临时组"
    );

    // 恢复。
    let response = fixture
        .client
        .post(format!("{}/api/panel/restore", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/gzip")
        .body(data)
        .send()
        .await
        .expect("恢复请求");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["ok"], true);
    assert_eq!(result["config_reloaded"], true);

    // 恢复后临时组消失，原分组仍在。
    let config: serde_json::Value = serde_json::from_str(
        &groups(&fixture)
            .await
            .expect("取配置")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let ids: Vec<&str> = config["groups"]
        .as_array()
        .expect("分组")
        .iter()
        .filter_map(|group| group["id"].as_str())
        .collect();
    assert!(!ids.contains(&"tmp"), "恢复后不应有临时组：{ids:?}");
    assert!(ids.contains(&"pg"), "恢复后应保留原分组：{ids:?}");

    // 非法内容 → 400。
    let response = fixture
        .client
        .post(format!("{}/api/panel/restore", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/gzip")
        .body("not gzip")
        .send()
        .await
        .expect("恢复请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn channel_headers_are_sent_upstream() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读正文");
    assert!(body.contains("# x-token=abc123"), "{body}");
    assert!(body.contains("# x-group=group"), "{body}");
    assert!(body.contains("# x-both=channel"), "{body}");
    assert!(body.contains("Chrome/124.0.0.0"), "{body}");
}

#[tokio::test]
async fn legacy_unban_page_alias_is_gone() {
    let fixture = fixture().await;
    // 页面只从 `/page/unban` 打开。裸 `/unban` 不再返回页面。
    let response = fixture
        .client
        .get(format!("{}/unban", fixture.base))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = fixture
        .client
        .get(format!("{}/page/unban", fixture.base))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn my_devices_are_readable_but_not_editable() {
    let fixture = fixture().await;
    let login = fixture
        .client
        .post(format!("{}/api/panel/login", fixture.base))
        .header("content-type", "application/json")
        .body(r#"{"username":"viewer","password":"viewer"}"#)
        .send()
        .await
        .expect("登录");
    assert_eq!(login.status(), StatusCode::OK);
    let session =
        serde_json::from_str::<serde_json::Value>(&login.text().await.expect("读登录结果"))
            .expect("解析登录结果")["token"]
            .as_str()
            .expect("取会话")
            .to_string();

    let response = fixture
        .client
        .get(format!("{}/api/panel/me", fixture.base))
        .bearer_auth(&session)
        .send()
        .await
        .expect("读取我的订阅");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let devices = body["devices"].as_array().expect("应返回设备数组");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["token"], fixture.user_token);
    assert_eq!(devices[0]["purpose"], "device");
    assert!(devices[0]["playlist_url"]
        .as_str()
        .expect("订阅地址")
        .starts_with("/sub/"));

    // 普通用户不能改设备。管理接口仍只允许管理员。
    let user_id = body["user"]["id"].as_str().expect("用户 id");
    let response = fixture
        .client
        .post(format!("{}/api/panel/users/{user_id}/tokens", fixture.base))
        .bearer_auth(&session)
        .header("content-type", "application/json")
        .body(r#"{"label":"新设备"}"#)
        .send()
        .await
        .expect("尝试创建设备");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ip_ban_matches_ipv4_and_mapped_forms() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let ban = |ip: &str| {
        fixture
            .client
            .post(format!("{}/api/panel/security/ip/ban", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", &auth)
            .body(format!(r#"{{"ip":"{ip}","seconds":60}}"#))
    };
    let sub = |xff: &str| {
        fixture
            .client
            .get(fixture.sub_url(&fixture.token, "playlist.m3u"))
            .header("x-forwarded-for", xff)
            .send()
    };

    // 封禁映射写法，纯 IPv4 请求也被拦。
    assert_eq!(
        ban("::ffff:7.7.7.7").send().await.expect("封禁").status(),
        StatusCode::OK
    );
    assert_eq!(
        sub("7.7.7.7").await.expect("请求").status(),
        StatusCode::FORBIDDEN
    );

    // 封禁纯 IPv4，映射写法请求也被拦。
    assert_eq!(
        ban("8.8.8.8").send().await.expect("封禁").status(),
        StatusCode::OK
    );
    assert_eq!(
        sub("::ffff:8.8.8.8").await.expect("请求").status(),
        StatusCode::FORBIDDEN
    );

    // IPv6 的非压缩写法与压缩写法等价。
    assert_eq!(
        ban("2001:0db8:0:0::1").send().await.expect("封禁").status(),
        StatusCode::OK
    );
    assert_eq!(
        sub("2001:db8::1").await.expect("请求").status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn whitelist_ipv6_forms_exempt_bans() {
    let fixture = fixture().await;
    let mut config = (*fixture.state.snapshot()).clone();
    config.auth.ip_guard_enabled = true;
    config.auth.whitelist = vec!["2001:0db8:0:0::1".to_string()];
    fixture.state.config.store(Arc::new(config));
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let response = fixture
        .client
        .post(format!("{}/api/panel/security/ip/ban", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", &auth)
        .body(r#"{"ips":["2001:db8::1","2001:db8::2"],"seconds":60}"#)
        .send()
        .await
        .expect("封禁");
    assert_eq!(response.status(), StatusCode::OK);

    // 两个地址都已封禁。白名单写法不同，但归一化后命中，封禁不生效。
    let response = fixture
        .client
        .get(fixture.sub_url(&fixture.token, "playlist.m3u"))
        .header("x-forwarded-for", "2001:0db8:0:0::1")
        .send()
        .await
        .expect("白名单请求");
    assert_eq!(response.status(), StatusCode::OK);

    // 不在白名单的 IPv6 地址仍被拦。
    let response = fixture
        .client
        .get(fixture.sub_url(&fixture.token, "playlist.m3u"))
        .header("x-forwarded-for", "2001:db8::2")
        .send()
        .await
        .expect("非白名单请求");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ip_stats_paginates_and_puts_bans_first() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    // 产生三个来源地址的记录。
    for ip in ["1.1.1.1", "2.2.2.2", "3.3.3.3"] {
        let response = fixture
            .client
            .get(format!("{}/api/health", fixture.base))
            .header("x-forwarded-for", ip)
            .send()
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::OK);
    }
    // 封禁其中一个。
    let response = fixture
        .client
        .post(format!("{}/api/panel/security/ip/ban", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", &auth)
        .body(r#"{"ip":"2.2.2.2","seconds":60}"#)
        .send()
        .await
        .expect("封禁");
    assert_eq!(response.status(), StatusCode::OK);

    let page = |query: &'static str| {
        fixture
            .client
            .get(format!(
                "{}/api/panel/security/ip/stats{query}",
                fixture.base
            ))
            .header("authorization", &auth)
            .send()
    };

    // 第一页：封禁的地址在最前。
    let body: serde_json::Value = serde_json::from_str(
        &page("?limit=2&offset=0")
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert!(body["count"].as_u64().expect("count") >= 4);
    assert_eq!(body["limit"], 2);
    assert_eq!(body["offset"], 0);
    let entries = body["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["ip"], "2.2.2.2");
    assert_eq!(entries[0]["banned"], true);
    assert!(entries[0]["idle_secs"].as_u64().is_some());

    // 第二页仍有剩余条目。
    let body: serde_json::Value = serde_json::from_str(
        &page("?limit=2&offset=2")
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert!(!body["entries"].as_array().expect("entries").is_empty());

    // 每页条数收敛到上限。
    let body: serde_json::Value = serde_json::from_str(
        &page("?limit=9999")
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["limit"], 500);
}

#[tokio::test]
async fn self_service_unban_respects_quota() {
    let fixture = fixture().await;
    let mut config = (*fixture.state.snapshot()).clone();
    config.auth.ip_guard_enabled = true;
    fixture.state.config.store(Arc::new(config));
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let ban = |ip: &str| {
        fixture
            .client
            .post(format!("{}/api/panel/security/ip/ban", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", &auth)
            .body(format!(r#"{{"ip":"{ip}","seconds":60}}"#))
    };
    let whoami = || {
        fixture
            .client
            .get(format!("{}/api/unban/whoami", fixture.base))
            .header("x-forwarded-for", "8.8.8.8")
            .header("authorization", &auth)
            .send()
    };

    // 未登录不能解封。
    let response = fixture
        .client
        .post(format!("{}/api/unban", fixture.base))
        .header("x-forwarded-for", "8.8.8.8")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // 未封禁时只报告状态，不消耗配额。
    let response = fixture
        .client
        .post(format!("{}/api/unban", fixture.base))
        .header("x-forwarded-for", "8.8.8.8")
        .header("authorization", &auth)
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["ok"], false);
    assert_eq!(body["msg"], "你的 IP 当前未被封禁");
    assert_eq!(body["remaining"], 3);
    let body: serde_json::Value =
        serde_json::from_str(&whoami().await.expect("请求").text().await.expect("读正文"))
            .expect("解析 JSON");
    assert_eq!(body["used"], 0);
    assert_eq!(body["remaining"], 3);

    for round in 0..3 {
        assert_eq!(
            ban("8.8.8.8").send().await.expect("请求").status(),
            StatusCode::OK
        );

        // 封禁期内仍可打开解封页。
        let response = fixture
            .client
            .get(format!("{}/page/unban", fixture.base))
            .header("x-forwarded-for", "8.8.8.8")
            .send()
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::OK);

        let response = fixture
            .client
            .post(format!("{}/api/unban", fixture.base))
            .header("x-forwarded-for", "8.8.8.8")
            .header("authorization", &auth)
            .send()
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
        assert_eq!(body["ok"], true);
        assert_eq!(body["msg"], "解封成功");
        assert_eq!(body["remaining"], 2 - round);
        let body: serde_json::Value =
            serde_json::from_str(&whoami().await.expect("请求").text().await.expect("读正文"))
                .expect("解析 JSON");
        assert_eq!(body["used"], round + 1);
        assert_eq!(body["remaining"], 2 - round);
        assert_eq!(body["banned"], false);
    }

    assert_eq!(
        ban("8.8.8.8").send().await.expect("请求").status(),
        StatusCode::OK
    );
    let response = fixture
        .client
        .post(format!("{}/api/unban", fixture.base))
        .header("x-forwarded-for", "8.8.8.8")
        .header("authorization", &auth)
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["ok"], false);
    assert_eq!(body["msg"], "本月自助解封次数已用完（每月最多3次）");
    assert_eq!(body["remaining"], 0);
    let response = fixture
        .client
        .get(fixture.sub_url(&fixture.token, "playlist.m3u"))
        .header("x-forwarded-for", "8.8.8.8")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn login_locks_after_repeated_failures() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    // 默认阈值 3 + 2 = 5 次。第 6 次请求会被锁。
    for _ in 0..5 {
        let response = fixture
            .client
            .post(format!("{}/api/panel/login", fixture.base))
            .header("content-type", "application/json")
            .body(r#"{"username":"admin","password":"wrong"}"#)
            .send()
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = fixture
        .client
        .post(format!("{}/api/panel/login", fixture.base))
        .header("content-type", "application/json")
        .body(r#"{"username":"admin","password":"admin"}"#)
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let locked = body["locked_for_secs"].as_u64().expect("locked_for_secs");
    assert!((1..=600).contains(&locked), "{body}");

    // 既有会话不受登录锁影响。
    let response = fixture
        .client
        .get(format!("{}/api/panel/status", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
}

/// 管理 CLI 只写库。登录必须重读用户，才能看到刚写入的新口令。
#[tokio::test]
async fn login_uses_password_written_by_external_cli() {
    let fixture = fixture().await;
    let admin = fixture
        .state
        .users
        .find_by_username("admin")
        .expect("管理员");
    let changed = tv_buddy::users::User {
        password_hash: tv_buddy::users::password::hash("outside-pass").expect("散列"),
        ..admin.clone()
    };
    // 第二个连接模拟独立的管理 CLI 进程。
    let conn = tv_buddy::db::connect(&fixture.dir.join("tv-buddy.db")).expect("第二个连接");
    conn.lock()
        .unwrap()
        .execute(
            "UPDATE users SET config_json = ?1 WHERE id = ?2",
            rusqlite::params![
                serde_json::to_string(&changed).expect("序列化"),
                admin.id.as_str()
            ],
        )
        .expect("写库");

    let old = fixture
        .client
        .post(format!("{}/api/panel/login", fixture.base))
        .header("content-type", "application/json")
        .body(r#"{"username":"admin","password":"admin"}"#)
        .send()
        .await
        .expect("请求");
    assert_eq!(old.status(), StatusCode::UNAUTHORIZED);

    let new = fixture
        .client
        .post(format!("{}/api/panel/login", fixture.base))
        .header("content-type", "application/json")
        .body(r#"{"username":"admin","password":"outside-pass"}"#)
        .send()
        .await
        .expect("请求");
    assert_eq!(new.status(), StatusCode::OK);
}

#[tokio::test]
async fn link_info_matches_target_shape() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let response = fixture
        .client
        .get(format!("{}/api/panel/link-info", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert!(body["aliases"].is_object(), "{body}");
    assert_eq!(body["random_id_enabled"], false);
    assert_eq!(body["token_enabled"], true);
    assert_eq!(body["use_alias"], false);
    // 全局播放令牌已废弃：字段保留，值恒为空（docs/design/09-users-and-devices.md §9.2）。
    assert_eq!(body["token"], "");

    let response = fetch(&fixture, "/api/panel/link-info").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn security_token_rotation_and_ip_ban() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let panel = |path: &str| {
        fixture
            .client
            .get(format!("{}{path}", fixture.base))
            .header("authorization", &auth)
            .send()
    };

    // 全局播放令牌已废弃：两个端点都不存在。
    let response = panel("/api/panel/security/token").await.expect("请求");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = fixture
        .client
        .post(format!("{}/api/panel/security/token/rotate", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 统计：带转发头的公开请求会被记账。
    let response = fixture
        .client
        .get(fixture.sub_url(&fixture.token, "playlist.m3u"))
        .header("x-forwarded-for", "7.7.7.7")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    // 封禁后用同一地址请求 → 403。
    let response = fixture
        .client
        .post(format!("{}/api/panel/security/ip/ban", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", &auth)
        .body(r#"{"ip":"7.7.7.7","seconds":60}"#)
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let response = fixture
        .client
        .get(fixture.sub_url(&fixture.token, "playlist.m3u"))
        .header("x-forwarded-for", "7.7.7.7")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // 面板面不受封禁影响（未登录仍是 401）。
    let response = fixture
        .client
        .get(format!("{}/api/panel/status", fixture.base))
        .header("x-forwarded-for", "7.7.7.7")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // 新前缀同样不受封禁影响（未登录仍是 401）。
    let response = fixture
        .client
        .get(format!("{}/api/panel/status", fixture.base))
        .header("x-forwarded-for", "7.7.7.7")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // 统计反映封禁状态。
    let response = panel("/api/panel/security/ip/stats").await.expect("请求");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert!(body["banned"].as_u64().expect("banned") >= 1);
    let entry = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| entry["ip"] == "7.7.7.7")
        .expect("应有 7.7.7.7 记录");
    assert_eq!(entry["banned"], true);
    assert!(entry["requests"].as_u64().expect("requests") >= 1);

    // 解封后恢复。
    let response = fixture
        .client
        .post(format!("{}/api/panel/security/ip/unban", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", &auth)
        .body(r#"{"ip":"7.7.7.7"}"#)
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let response = fixture
        .client
        .get(fixture.sub_url(&fixture.token, "playlist.m3u"))
        .header("x-forwarded-for", "7.7.7.7")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn playlist_aggregates_sources_with_filters() {
    let extra = r#"{"playlist":{"merge_ttl_secs":60,"merge_position":"top","global_exclude":["id:excluded"],"sources":[{"id":"s1","name":"远端源","url":"{upstream}/extra.m3u8","enabled":true,"ttl_secs":60,"group_mode":"map","group_map":{"远端组":"映射组"},"unlisted_groups":"keep","exclude":["id:skip"]}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let body = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(body.contains("远端频道"), "{body}");
    assert!(
        body.contains("group-title=\"映射组\",远端频道"),
        "group_map 应改写分组名: {body}"
    );
    assert!(!body.contains("跳过频道"), "exclude 应生效");
    assert!(!body.contains("全局排除"), "global_exclude 应生效");
    assert!(body.contains("媒体清单频道"), "本地频道仍应存在");
    // merge_position = "top"：聚合条目在本地条目之前。
    let remote = body.find("远端频道").expect("远端");
    let local = body.find("媒体清单频道").expect("本地");
    assert!(remote < local, "聚合应位于顶部");
}

#[tokio::test]
async fn aggregate_filters_support_wildcards() {
    let extra = r#"{"playlist":{"sources":[{"id":"s1","name":"远端源","url":"{upstream}/extra.m3u8","enabled":true,"unlisted_groups":"keep","include":["*频道"],"exclude":["*跳过*","*全局*"]}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let body = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(body.contains("远端频道"), "{body}");
    assert!(!body.contains("跳过频道"), "{body}");
    assert!(!body.contains("全局排除"), "{body}");
}

#[tokio::test]
async fn subs_preview_supports_wildcards() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let request = serde_json::json!({
        "source": {
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "include": ["*频道"],
            "exclude": ["*跳过*"]
        }
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["kept"], 1, "{body}");
    assert_eq!(body["trace"]["after_include"], 2, "{body}");
    assert_eq!(body["trace"]["after_exclude"], 1, "{body}");
}

#[tokio::test]
async fn subs_preview_group_include_narrows_with_source_filter() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let request = serde_json::json!({
        "source": {
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "unlisted_groups": "keep",
            "group_include": {"远端组": ["id:keep"]}
        },
        "want_channels": true
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["kept"], 1, "{body}");
    assert_eq!(body["trace"]["after_exclude"], 3, "{body}");
    assert_eq!(body["trace"]["after_group_include"], 1, "{body}");
    assert_eq!(body["counts"]["group_not_in_include"], 2, "{body}");
    let rows = body["channels"].as_array().expect("频道行");
    let skip = rows
        .iter()
        .find(|row| row["raw_name"] == "跳过频道")
        .expect("跳过行");
    assert_eq!(skip["base_state"], "group_not_in_include");
}

#[tokio::test]
async fn subs_preview_applies_global_name_rules_and_reports_scope() {
    let extra = r#"{"playlist":{"name_rules":[{"kind":"literal","pattern":"远端频道","replacement":"远端改名"}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let request = serde_json::json!({
        "source": {
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "unlisted_groups": "keep"
        },
        "want_channels": true
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["counts"]["global_rule_name_changed"], 1, "{body}");
    assert_eq!(body["counts"]["rule_name_changed"], 0, "{body}");
    let rows = body["channels"].as_array().expect("频道行");
    let row = rows
        .iter()
        .find(|row| row["raw_name"] == "远端频道")
        .expect("远端行");
    assert_eq!(row["final_name"], "远端改名");
    assert_eq!(row["rule_scope"], "global");
}

#[tokio::test]
async fn subs_preview_reports_multi_value_rule_stats() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let request = serde_json::json!({
        "source": {
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "unlisted_groups": "keep",
            "name_rules": [{
                "values": [
                    { "kind": "literal", "pattern": "远端频道" },
                    { "kind": "regex", "pattern": "^跳过(.+)$" }
                ],
                "replacement": "改名$1"
            }]
        },
        "want_channels": true
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["counts"]["rule_hits"][0], 2, "{body}");
    let stat = &body["rule_stats"][0];
    assert_eq!(stat["hits"], 2, "{body}");
    assert_eq!(stat["changed"], 2, "{body}");
    assert_eq!(stat["value_stats"][0]["hits"], 1, "{body}");
    assert_eq!(stat["value_stats"][0]["changed"], 1, "{body}");
    assert_eq!(stat["value_stats"][1]["hits"], 1, "{body}");
    assert_eq!(stat["value_stats"][1]["changed"], 1, "{body}");
    assert_eq!(stat["samples"][0]["value_index"], 0, "{body}");
    assert_eq!(stat["samples"][1]["value_index"], 1, "{body}");

    let rows = body["channels"].as_array().expect("频道行");
    let remote = rows
        .iter()
        .find(|row| row["raw_name"] == "远端频道")
        .expect("远端行");
    assert_eq!(remote["final_name"], "改名$1");
    assert_eq!(remote["rule"], 0);
    assert_eq!(remote["value_index"], 0);
    let skip = rows
        .iter()
        .find(|row| row["raw_name"] == "跳过频道")
        .expect("跳过行");
    assert_eq!(skip["final_name"], "改名频道");
    assert_eq!(skip["rule"], 0);
    assert_eq!(skip["value_index"], 1);

    let name_sample = body["name_sample"].as_array().expect("名称样例");
    let skip_sample = name_sample
        .iter()
        .find(|item| item["name"] == "跳过频道")
        .expect("跳过样例");
    assert_eq!(skip_sample["value_index"], 1);
}

#[tokio::test]
async fn subs_preview_applies_channel_target_and_reports_groups() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let entry = tv_buddy::m3u::Entry {
        name: "远端频道".into(),
        tvg_id: Some("keep".into()),
        group_title: Some("远端组".into()),
        url: "http://placeholder.test/remote.m3u8".into(),
        ..Default::default()
    };
    let key = tv_buddy::naming::rule_key(&entry, "远端组");
    let url_hash = tv_buddy::naming::url_hash(&entry.url);
    let request = serde_json::json!({
        "source": {
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "unlisted_groups": "keep",
            "channel_overrides": {
                key.clone(): {
                    "tvg_id": "keep",
                    "name": "远端频道",
                    "group": "远端组",
                    "url_hash": url_hash,
                    "target_group": { "mode": "map", "value": "专题" }
                }
            }
        },
        "want_channels": true
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let row = body["channels"]
        .as_array()
        .expect("频道行")
        .iter()
        .find(|row| row["raw_name"] == "远端频道")
        .expect("远端行");
    assert_eq!(row["group"], "专题", "{body}");
    assert_eq!(row["channel_target"]["mode"], "map");
    assert_eq!(row["channel_target"]["value"], "专题");
    let group = body["groups"]
        .as_array()
        .expect("分组汇总")
        .iter()
        .find(|item| item["original"] == "远端组")
        .expect("远端组汇总");
    assert_eq!(group["channel_targets"], 1, "{body}");
    assert_eq!(group["channel_target_groups"][0]["name"], "专题");
    assert_eq!(group["channel_target_groups"][0]["count"], 1);

    let aggregate_existing = serde_json::json!({
        "source": {
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "mode": "aggregate",
            "channel_overrides": {
                key: {
                    "tvg_id": "keep",
                    "name": "远端频道",
                    "group": "远端组",
                    "url_hash": url_hash,
                    "target_group": { "mode": "existing", "value": "g1" }
                }
            }
        }
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(aggregate_existing.to_string())
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn source_save_roundtrips_channel_target_only_override() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let key = format!("id:keep#{}", "0123abcd");
    let request = serde_json::json!({
        "name": "新源",
        "url": format!("{}/extra.m3u8", fixture.upstream),
        "enabled": false,
        "mode": "sync",
        "unlisted_groups": "keep",
        "channel_overrides": {
            key.clone(): {
                "tvg_id": "keep",
                "name": "远端频道",
                "group": "远端组",
                "url_hash": "a".repeat(64),
                "target_group": { "mode": "new", "value": "新组" }
            }
        }
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/playlist/sources", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("保存源");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(
        body["source"]["channel_overrides"][key.as_str()]["target_group"],
        serde_json::json!({ "mode": "new", "value": "新组" })
    );
    assert!(
        body["source"]["channel_overrides"][key.as_str()]
            .get("action")
            .is_none(),
        "只有目标的覆盖项不写空动作"
    );

    let bad = serde_json::json!({
        "name": "聚合源",
        "url": format!("{}/extra.m3u8", fixture.upstream),
        "enabled": false,
        "mode": "aggregate",
        "channel_overrides": {
            key: {
                "tvg_id": "keep",
                "name": "远端频道",
                "group": "远端组",
                "url_hash": "a".repeat(64),
                "target_group": { "mode": "existing", "value": "g1" }
            }
        }
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/playlist/sources", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(bad.to_string())
        .send()
        .await
        .expect("保存源");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn source_save_roundtrips_group_include_and_daily_times() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let request = serde_json::json!({
        "name": "新源",
        "url": format!("{}/extra.m3u8", fixture.upstream),
        "enabled": false,
        "mode": "sync",
        "schedule": "daily",
        "sync_daily_times": ["15:00", "03:30"],
        "group_include": {"远端组": ["id:keep"]},
        "unlisted_groups": "keep"
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/playlist/sources", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("保存源");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(
        body["source"]["sync_daily_times"],
        serde_json::json!(["03:30", "15:00"])
    );
    assert_eq!(
        body["source"]["group_include"],
        serde_json::json!({"远端组": ["id:keep"]})
    );
}

#[tokio::test]
async fn source_profile_export_inspect_and_import() {
    let fixture = fixture_with_extra(
        r#"{
          "playlist": {
            "name_rules": [{ "kind": "literal", "pattern": "A", "replacement": "B" }],
            "group_matches": [{
              "id": "r1",
              "enabled": true,
              "source_scope": "all",
              "target_group": "pg",
              "include": ["*"]
            }],
            "sources": [
              {
                "id": "s1",
                "name": "源一",
                "url": "{upstream}/extra.m3u8",
                "enabled": false,
                "mode": "sync",
                "merge_into": { "远端组": "pg" }
              },
              {
                "id": "s2",
                "name": "源二",
                "url": "{upstream}/extra.m3u8",
                "enabled": false,
                "mode": "aggregate"
              }
            ]
          }
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    // 导出所选源：包含全局配置档案与引用分组名。
    let response = fixture
        .client
        .get(format!(
            "{}/api/panel/playlist/profile/export?ids=s1",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("导出档案");
    assert_eq!(response.status(), StatusCode::OK);
    let exported: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(exported["format"], "tv-buddy-source-profile");
    assert_eq!(exported["version"], 1);
    assert_eq!(exported["sources"].as_array().expect("源数组").len(), 1);
    assert_eq!(exported["sources"][0]["id"], "s1");
    assert!(exported["playlist"].get("sources").is_none());
    assert_eq!(
        exported["playlist"]["name_rules"]
            .as_array()
            .expect("全局规则")
            .len(),
        1
    );
    assert_eq!(exported["group_refs"]["pg"]["name"], "代理组");

    let response = fixture
        .client
        .get(format!(
            "{}/api/panel/playlist/profile/export?ids=missing",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("导出缺失源");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 重复 ids 参数导出多个源。
    let response = fixture
        .client
        .get(format!(
            "{}/api/panel/playlist/profile/export?ids=s1&ids=s2",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("导出多个源");
    assert_eq!(response.status(), StatusCode::OK);
    let many: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(many["sources"].as_array().expect("源数组").len(), 2);

    // 不带 ids 时导出全部源。
    let response = fixture
        .client
        .get(format!(
            "{}/api/panel/playlist/profile/export",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("导出全部");
    let mut archive: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(archive["sources"].as_array().expect("源数组").len(), 2);

    // 追加一个新源与缺失的分组引用。s1 改成聚合，覆盖时会离开托管。
    archive["sources"][0]["mode"] = serde_json::json!("aggregate");
    archive["sources"]
        .as_array_mut()
        .expect("源数组")
        .push(serde_json::json!({
            "id": "s3",
            "name": "源三",
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "enabled": false,
            "mode": "sync",
            "merge_into": { "远端组": "old-group" }
        }));
    archive["playlist"]["name_rules"] =
        serde_json::json!([{ "kind": "literal", "pattern": "X", "replacement": "Y" }]);
    archive["playlist"]["group_matches"] = serde_json::json!([{
        "id": "r1",
        "enabled": true,
        "source_scope": "selected",
        "sources": ["s2"],
        "target_group": "old-group",
        "include": ["*"]
    }]);
    archive["group_refs"] = serde_json::json!({
        "old-group": { "name": "远端旧组", "origin": "manual" }
    });

    // 预检：列出冲突、引用与全局摘要。
    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/playlist/profile/inspect",
            fixture.base
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(archive.to_string())
        .send()
        .await
        .expect("预检档案");
    assert_eq!(response.status(), StatusCode::OK);
    let report: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let inspected_sources = report["sources"].as_array().expect("源列表");
    assert_eq!(inspected_sources.len(), 3);
    assert_eq!(inspected_sources[0]["conflict"], true);
    assert_eq!(inspected_sources[1]["conflict"], true);
    assert_eq!(inspected_sources[2]["conflict"], false);
    assert_eq!(
        inspected_sources[0]["existing"]["leaves_sync"], true,
        "源一覆盖后会离开托管"
    );
    assert!(report["group_refs"]
        .as_array()
        .expect("引用列表")
        .iter()
        .any(|item| item["group_id"] == "old-group"
            && item["local"].is_null()
            && item["bundle"]["name"] == "远端旧组"));
    assert!(report["group_refs"]
        .as_array()
        .expect("引用列表")
        .iter()
        .any(|item| item["group_id"] == "pg" && !item["local"].is_null()));
    assert_eq!(report["profile"]["group_matches"], 1);

    // 导入：跳过 s1、s2 新建 ID、s3 新增；应用全局设置并映射缺失分组。
    let request = serde_json::json!({
        "profile": archive,
        "decisions": [
            { "action": "skip" },
            { "action": "new_id" },
            { "action": "create" }
        ],
        "apply_profile": true,
        "group_map": { "old-group": "pg" }
    });
    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/playlist/profile/import",
            fixture.base
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("导入档案");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["imported"], 2);
    assert_eq!(result["skipped"], 1);
    assert_eq!(result["overwritten"], 0);
    assert_eq!(result["applied_profile"], true);
    assert_eq!(result["mapped_groups"], 1);
    assert_eq!(result["new_ids"][0]["old_id"], "s2");
    let new_s2 = result["new_ids"][0]["new_id"]
        .as_str()
        .expect("新 ID")
        .to_string();

    let config = fixture.state.snapshot();
    assert_eq!(
        config.playlist.sources.len(),
        4,
        "原 s1、原 s2、新 s3 与新 ID 源"
    );
    assert_eq!(
        config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == "s1")
            .expect("s1")
            .name,
        "源一",
        "跳过的源不变"
    );
    assert!(config
        .playlist
        .sources
        .iter()
        .any(|source| source.id == new_s2 && source.name == "源二"));
    let s3 = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == "s3")
        .expect("s3");
    assert_eq!(s3.merge_into.get("远端组").map(String::as_str), Some("pg"));
    assert_eq!(config.playlist.name_rules.len(), 1);
    assert_eq!(config.playlist.name_rules[0].replacement, "Y");
    let rule = &config.playlist.group_matches[0];
    assert_eq!(rule.target_group, "pg");
    assert_eq!(rule.sources, vec![new_s2], "规则源范围按新 ID 重映射");
    assert!(rule.enabled);

    // 覆盖导入：apply_profile=false 时不改全局设置。
    let mut overwrite = exported;
    overwrite["sources"][0]["name"] = serde_json::json!("源一改");
    let request = serde_json::json!({
        "profile": overwrite,
        "decisions": [{ "action": "overwrite" }],
        "apply_profile": false
    });
    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/playlist/profile/import",
            fixture.base
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .expect("覆盖导入");
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(result["overwritten"], 1);
    assert_eq!(result["applied_profile"], false);
    let config = fixture.state.snapshot();
    assert_eq!(
        config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == "s1")
            .expect("s1")
            .name,
        "源一改"
    );
    assert_eq!(
        config.playlist.name_rules[0].replacement, "Y",
        "未应用档案全局设置"
    );

    // 不支持的版本在预检时拒绝。
    let bad = serde_json::json!({
        "format": "tv-buddy-source-profile",
        "version": 99,
        "sources": []
    });
    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/playlist/profile/inspect",
            fixture.base
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(bad.to_string())
        .send()
        .await
        .expect("预检坏版本");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn global_settings_save_name_rules_and_daily_times() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let playlist: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/playlist", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("读取播放列表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析");
    let mut next = playlist;
    next["sync_schedule"] = serde_json::json!("daily");
    next["sync_daily_times"] = serde_json::json!(["15:00", "03:30"]);
    next["name_rules"] = serde_json::json!([{
        "kind": "literal",
        "pattern": "远端频道",
        "replacement": "远端改名"
    }]);
    let response = fixture
        .client
        .put(format!("{}/api/panel/playlist/settings", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(next.to_string())
        .send()
        .await
        .expect("保存全局设置");
    assert_eq!(response.status(), StatusCode::OK);
    let saved: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/playlist", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("再读")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析");
    assert_eq!(
        saved["sync_daily_times"],
        serde_json::json!(["03:30", "15:00"])
    );
    assert_eq!(saved["name_rules"][0]["pattern"], "远端频道");
    let status: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/subs/status", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("状态")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析");
    assert_eq!(
        status["sync"]["daily_times"],
        serde_json::json!(["03:30", "15:00"])
    );
}

#[tokio::test]
async fn global_settings_save_multi_value_name_rules() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let mut next: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/playlist", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("读取播放列表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析");
    next["name_rules"] = serde_json::json!([{
        "values": [
            { "kind": "literal", "pattern": "远端频道" },
            { "kind": "regex", "pattern": "^中央(\\d+)$" }
        ],
        "replacement": "改名$1"
    }]);
    let response = fixture
        .client
        .put(format!("{}/api/panel/playlist/settings", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(next.to_string())
        .send()
        .await
        .expect("保存全局设置");
    assert_eq!(response.status(), StatusCode::OK);
    let saved: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/playlist", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("再读")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析");
    assert!(saved["name_rules"][0].get("pattern").is_none(), "{saved}");
    assert!(saved["name_rules"][0].get("kind").is_none(), "{saved}");
    assert_eq!(saved["name_rules"][0]["values"][1]["kind"], "regex");
    assert_eq!(
        saved["name_rules"][0]["values"][1]["pattern"],
        "^中央(\\d+)$"
    );
    assert_eq!(saved["name_rules"][0]["replacement"], "改名$1");
}

#[tokio::test]
async fn global_settings_reject_invalid_multi_value_rule() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let mut next: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/playlist", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("读取播放列表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析");
    next["name_rules"] = serde_json::json!([{
        "values": [
            { "kind": "literal", "pattern": "好" },
            { "kind": "regex", "pattern": "(" }
        ],
        "replacement": "新名"
    }]);
    let response = fixture
        .client
        .put(format!("{}/api/panel/playlist/settings", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(next.to_string())
        .send()
        .await
        .expect("保存全局设置");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(error.contains("第 1 条"), "{body}");
    assert!(error.contains("第 2 个匹配值"), "{body}");
}

/// 计数型伪上游。每次请求 `/source.m3u8` 增加一次。
async fn serve_counted_playlist(body: String) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let body = Arc::new(body);
    let app = Router::new().route(
        "/source.m3u8",
        get(move || {
            let body = body.clone();
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                (
                    [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                    body.to_string(),
                )
                    .into_response()
            }
        }),
    );
    (serve(app).await, hits)
}

#[tokio::test]
async fn subs_preview_reuses_snapshot_without_upstream_fetch() {
    let body = "#EXTM3U\n\
        #EXTINF:-1 tvg-id=\"a\" group-title=\"A\",A1\nhttp://up/a1.m3u8\n\
        #EXTINF:-1 tvg-id=\"b\" group-title=\"A\",A2\nhttp://up/a2.m3u8\n\
        #EXTINF:-1 tvg-id=\"c\" group-title=\"B\",B1\nhttp://up/b1.m3u8\n";
    let (upstream, hits) = serve_counted_playlist(body.into()).await;
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let url = format!("{upstream}/source.m3u8");
    let preview = |body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/subs/preview", fixture.base))
            .header("authorization", auth.clone())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let first: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": {
                "id": "s1",
                "url": url,
                "mode": "proxy",
                "unlisted_groups": "keep"
            },
            "want_channels": true
        }))
        .await
        .expect("第一次预检")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    let snapshot = first["snapshot"]["id"]
        .as_str()
        .expect("应返回快照")
        .to_string();
    assert_eq!(hits.load(Ordering::SeqCst), 1, "{first}");
    assert_eq!(
        first["channels"].as_array().expect("行").len(),
        3,
        "{first}"
    );
    assert_eq!(first["channels_scope_total"], 3, "{first}");
    assert_eq!(first["channels_scope_truncated"], false, "{first}");
    let groups = first["groups"].as_array().expect("分组汇总");
    assert_eq!(groups.len(), 2, "{first}");
    let group_a = groups
        .iter()
        .find(|group| group["original"] == "A")
        .expect("A");
    assert_eq!(group_a["total"], 2, "{first}");
    assert_eq!(group_a["target"], "A", "{first}");
    assert_eq!(group_a["target_kind"], "keep", "{first}");
    let group_b = groups
        .iter()
        .find(|group| group["original"] == "B")
        .expect("B");
    assert_eq!(group_b["total"], 1, "{first}");

    let second: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": {
                "id": "s1",
                "url": url,
                "mode": "proxy",
                "unlisted_groups": "keep",
                "name_rules": [
                    { "kind": "literal", "pattern": "A1", "replacement": "A-one" }
                ]
            },
            "snapshot_id": snapshot,
            "want_channels": false
        }))
        .await
        .expect("重算")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "重算不应回源：{second}");
    assert_eq!(second["snapshot"]["id"], snapshot, "{second}");
    assert!(second.get("channels").is_none(), "{second}");
    assert_eq!(second["channels_scope_total"], 3, "{second}");
    assert_eq!(second["counts"]["rule_name_changed"], 1, "{second}");
    assert_eq!(second["rule_stats"][0]["hits"], 1, "{second}");
    assert_eq!(
        second["rule_stats"][0]["samples"][0]["final_name"], "A-one",
        "{second}"
    );

    let unknown = preview(serde_json::json!({
        "source": { "id": "s1", "url": url, "mode": "proxy" },
        "snapshot_id": "00000000-0000-4000-8000-000000000000",
        "want_channels": false
    }))
    .await
    .expect("未知快照");
    assert_eq!(unknown.status(), StatusCode::CONFLICT);
    let unknown: serde_json::Value =
        serde_json::from_str(&unknown.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(unknown["code"], "snapshot_expired", "{unknown}");

    let stale = preview(serde_json::json!({
        "source": { "id": "s1", "url": format!("{upstream}/other.m3u8"), "mode": "proxy" },
        "snapshot_id": snapshot,
        "want_channels": false
    }))
    .await
    .expect("参数变化");
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let stale: serde_json::Value =
        serde_json::from_str(&stale.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(stale["code"], "snapshot_stale", "{stale}");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "stale 不应回源");

    let wrong_source = preview(serde_json::json!({
        "source": { "id": "s2", "url": url, "mode": "proxy" },
        "snapshot_id": snapshot,
        "want_channels": false
    }))
    .await
    .expect("源 id 不符");
    assert_eq!(wrong_source.status(), StatusCode::CONFLICT);
    let wrong_source: serde_json::Value =
        serde_json::from_str(&wrong_source.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(wrong_source["code"], "snapshot_stale", "{wrong_source}");
}

#[tokio::test]
async fn subs_preview_keeps_snapshot_after_source_saved_with_new_url() {
    let body = "#EXTM3U\n\
        #EXTINF:-1 tvg-id=\"a\" group-title=\"A\",A1\nhttp://up/a1.m3u8\n";
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let body = Arc::new(body);
    let app = Router::new().route(
        "/new.m3u8",
        get(move || {
            let body = body.clone();
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                (
                    [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                    body.to_string(),
                )
                    .into_response()
            }
        }),
    );
    let upstream = serve(app).await;
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let old_url = format!("{upstream}/old.m3u8");
    let new_url = format!("{upstream}/new.m3u8");
    let source = serde_json::json!({
        "id": "s1",
        "name": "源",
        "url": old_url,
        "mode": "aggregate",
        "unlisted_groups": "keep"
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/playlist/sources", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(source.to_string())
        .send()
        .await
        .expect("创建源");
    assert_eq!(response.status(), StatusCode::OK);

    // 用户先把地址改成 new_url，再读取频道；此时源尚未保存。
    let preview = |body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/subs/preview", fixture.base))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };
    let first: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": {
                "id": "s1",
                "url": new_url,
                "mode": "aggregate",
                "unlisted_groups": "keep"
            },
            "want_channels": true
        }))
        .await
        .expect("读取新地址")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    let snapshot = first["snapshot"]["id"]
        .as_str()
        .expect("应返回快照")
        .to_string();
    assert_eq!(hits.load(Ordering::SeqCst), 1, "{first}");

    // 保存源。抓取参数从 old_url 变为 new_url。
    let response = fixture
        .client
        .put(format!(
            "{}/api/panel/playlist/sources/s1?keep_content=0",
            fixture.base
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "id": "s1",
                "name": "源",
                "url": new_url,
                "mode": "aggregate",
                "unlisted_groups": "keep"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("保存源");
    assert_eq!(response.status(), StatusCode::OK);

    // 与新参数一致的快照必须保留。
    let second: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": {
                "id": "s1",
                "url": new_url,
                "mode": "aggregate",
                "unlisted_groups": "keep"
            },
            "snapshot_id": snapshot,
            "want_channels": false
        }))
        .await
        .expect("保存后重算")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "重算不应回源：{second}");
    assert_eq!(second["snapshot"]["id"], snapshot, "{second}");
    assert_eq!(second["channel_total"], 1, "{second}");

    // 再改地址到第三个值，保存后旧快照必须失效。
    let response = fixture
        .client
        .put(format!(
            "{}/api/panel/playlist/sources/s1?keep_content=0",
            fixture.base
        ))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "id": "s1",
                "name": "源",
                "url": format!("{upstream}/other.m3u8"),
                "mode": "aggregate",
                "unlisted_groups": "keep"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("再次保存");
    assert_eq!(response.status(), StatusCode::OK);
    let stale = preview(serde_json::json!({
        "source": {
            "id": "s1",
            "url": new_url,
            "mode": "aggregate",
            "unlisted_groups": "keep"
        },
        "snapshot_id": snapshot,
        "want_channels": false
    }))
    .await
    .expect("旧快照");
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let stale: serde_json::Value =
        serde_json::from_str(&stale.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(stale["code"], "snapshot_expired", "{stale}");
}

#[tokio::test]
async fn subs_preview_group_scope_reads_rows_after_global_limit() {
    let mut body = String::from("#EXTM3U\n");
    for index in 0..5001 {
        body.push_str(&format!(
            "#EXTINF:-1 tvg-id=\"a{index}\" group-title=\"A\",A{index}\nhttp://up/a{index}.m3u8\n"
        ));
    }
    body.push_str("#EXTINF:-1 tvg-id=\"b0\" group-title=\"B\",B0\nhttp://up/b0.m3u8\n");
    let (upstream, hits) = serve_counted_playlist(body).await;
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let url = format!("{upstream}/source.m3u8");
    let preview = |body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/subs/preview", fixture.base))
            .header("authorization", auth.clone())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let first: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": { "url": url, "mode": "proxy", "unlisted_groups": "keep" },
            "want_channels": true
        }))
        .await
        .expect("第一次预检")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    let snapshot = first["snapshot"]["id"].as_str().expect("快照").to_string();
    assert_eq!(hits.load(Ordering::SeqCst), 1, "{first}");
    assert_eq!(
        first["channels"].as_array().expect("行").len(),
        5000,
        "{first}"
    );
    assert_eq!(first["channels_truncated"], true, "{first}");
    assert_eq!(first["channels_scope_total"], 5002, "{first}");
    assert_eq!(first["channels_scope_truncated"], true, "{first}");
    let groups = first["groups"].as_array().expect("分组汇总");
    assert_eq!(
        groups
            .iter()
            .find(|group| group["original"] == "A")
            .expect("A")["total"],
        5001,
        "{first}"
    );
    assert_eq!(
        groups
            .iter()
            .find(|group| group["original"] == "B")
            .expect("B")["total"],
        1,
        "{first}"
    );
    let warnings = first["warnings"].as_array().expect("警告");
    assert!(
        warnings.iter().any(|item| item
            .as_str()
            .is_some_and(|text| text.contains("共 5002 条"))),
        "{first}"
    );

    // 只重算汇总时，截断警告不能丢。
    let summary: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": { "url": url, "mode": "proxy", "unlisted_groups": "keep" },
            "snapshot_id": snapshot,
            "want_channels": false
        }))
        .await
        .expect("汇总重算")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    assert!(summary.get("channels").is_none(), "{summary}");
    assert_eq!(summary["channel_total"], 5002, "{summary}");
    let warnings = summary["warnings"].as_array().expect("警告");
    assert!(
        warnings.iter().any(|item| item
            .as_str()
            .is_some_and(|text| text.contains("共 5002 条"))),
        "{summary}"
    );

    let scoped: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": { "url": url, "mode": "proxy", "unlisted_groups": "keep" },
            "snapshot_id": snapshot,
            "original_group": "B",
            "want_channels": true
        }))
        .await
        .expect("按组读取")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "按组读取不应回源");
    let channels = scoped["channels"].as_array().expect("组行");
    assert_eq!(channels.len(), 1, "{scoped}");
    assert_eq!(channels[0]["raw_name"], "B0", "{scoped}");
    assert_eq!(scoped["channels_scope_total"], 1, "{scoped}");
    assert_eq!(scoped["channels_scope_truncated"], false, "{scoped}");
    assert_eq!(scoped["channels_truncated"], true, "{scoped}");

    // 组内超过上限时，警告必须用组内总数，不能写全源总数。
    let big: serde_json::Value = serde_json::from_str(
        &preview(serde_json::json!({
            "source": { "url": url, "mode": "proxy", "unlisted_groups": "keep" },
            "snapshot_id": snapshot,
            "original_group": "A",
            "want_channels": true
        }))
        .await
        .expect("按大组读取")
        .text()
        .await
        .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(big["channels_scope_total"], 5001, "{big}");
    assert_eq!(big["channels_scope_truncated"], true, "{big}");
    let warnings = big["warnings"].as_array().expect("警告");
    assert!(
        warnings.iter().any(|item| item
            .as_str()
            .is_some_and(|text| text.contains("当前分组共 5001 条"))),
        "{big}"
    );
}

#[tokio::test]
async fn subs_preview_snapshot_is_cleared_by_cache_flush() {
    let body = "#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"A\",A1\nhttp://up/a1.m3u8\n";
    let (upstream, hits) = serve_counted_playlist(body.into()).await;
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let url = format!("{upstream}/source.m3u8");
    let first: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .post(format!("{}/api/panel/subs/preview", fixture.base))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(
                serde_json::json!({
                    "source": { "url": url, "mode": "proxy", "unlisted_groups": "keep" },
                    "want_channels": true
                })
                .to_string(),
            )
            .send()
            .await
            .expect("预检")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let snapshot = first["snapshot"]["id"].as_str().expect("快照").to_string();

    let flush = fixture
        .client
        .post(format!("{}/api/panel/cache/flush", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("清缓存");
    assert_eq!(flush.status(), StatusCode::OK);

    let after = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "source": { "url": url, "mode": "proxy" },
                "snapshot_id": snapshot,
                "want_channels": false
            })
            .to_string(),
        )
        .send()
        .await
        .expect("重算");
    assert_eq!(after.status(), StatusCode::CONFLICT);
    let after: serde_json::Value =
        serde_json::from_str(&after.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(after["code"], "snapshot_expired", "{after}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn playlist_dedups_urls_across_sources() {
    let extra = r#"{"playlist":{"sources":[{"id":"s1","name":"源一","url":"{upstream}/extra.m3u8","enabled":true,"unlisted_groups":"keep"},{"id":"s2","name":"源二","url":"{upstream}/extra.m3u8","enabled":true,"unlisted_groups":"keep"}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let body = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert_eq!(body.matches("远端频道").count(), 1, "{body}");
    let status: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/subs/status", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    let channels: Vec<u64> = status["sources"]
        .as_array()
        .expect("sources")
        .iter()
        .map(|source| source["channels"].as_u64().unwrap_or(0))
        .collect();
    assert_eq!(channels, vec![3, 0], "{status}");
    assert_eq!(status["sources"][0]["gate_phase"], "", "{status}");
    assert_eq!(status["sources"][0]["gate_tested"], 0, "{status}");
}

#[tokio::test]
async fn playlist_source_failure_does_not_break_subscription() {
    let extra = r#"{"playlist":{"sources":[{"id":"bad","name":"坏源","url":"http://127.0.0.1:9/none.m3u8","enabled":true}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let response = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读正文");
    assert!(body.contains("媒体清单频道"));
}

/// 伪 HTTP 转发代理：记录次数，并按绝对 URI 取上游。
async fn proxy_forward(
    axum::extract::State((client, count)): axum::extract::State<(Client, Arc<AtomicUsize>)>,
    request: axum::extract::Request,
) -> Response {
    count.fetch_add(1, Ordering::SeqCst);
    let uri = request.uri().to_string();
    match client.get(uri).send().await {
        Ok(response) => {
            let status = response.status();
            let bytes = response.bytes().await.unwrap_or_default();
            (status, bytes.to_vec()).into_response()
        }
        Err(error) => (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
    }
}

#[tokio::test]
async fn channel_proxy_is_used_for_upstream() {
    let counter = Arc::new(AtomicUsize::new(0));
    let proxy = serve(
        Router::new()
            .fallback(proxy_forward)
            .with_state((Client::new(), counter.clone())),
    )
    .await;
    let extra = format!(
        r#"{{"groups":[{{"id":"px","name":"代理组","mode":"proxy","access":"open","proxy":{{"kind":"http","addr":"{proxy}"}},"channels":[{{"id":"c1","name":"代理频道","url":"{{upstream}}/live.m3u8"}}]}}]}}"#
    );
    let fixture = fixture_with_extra(&extra).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/px/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(counter.load(Ordering::SeqCst) > 0, "上游请求应经过频道代理");
}

#[tokio::test]
async fn subs_status_lists_configured_sources() {
    let extra = r#"{"playlist":{"sources":[{"id":"s1","name":"远端源","url":"{upstream}/extra.m3u8","enabled":true,"unlisted_groups":"keep","include":["group:远端组"]}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let status = |fixture: &Fixture, auth: &str| {
        fixture
            .client
            .get(format!("{}/api/panel/subs/status", fixture.base))
            .header("authorization", auth)
            .send()
    };

    // 未登录 → 401。
    assert_eq!(
        fetch(&fixture, "/api/panel/subs/status").await.status(),
        StatusCode::UNAUTHORIZED
    );

    let response = status(&fixture, &auth).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let sources = body["sources"].as_array().expect("sources");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["id"], "s1");
    assert_eq!(sources[0]["enabled"], true);
    assert_eq!(sources[0]["ttl"], 3600);
    assert_eq!(sources[0]["channels"], 3);
    assert!(sources[0]["last_ok"].as_u64().unwrap_or(0) > 0);
    assert!(sources[0]["last_try"].as_u64().unwrap_or(0) > 0);
    assert!(sources[0]["error"].is_null());
    assert_eq!(sources[0]["queued"], false);

    fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u")).await;
    let body: serde_json::Value = serde_json::from_str(
        &status(&fixture, &auth)
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["sources"][0]["channels"], 3);
    assert!(body["sources"][0]["last_ok"].as_u64().unwrap_or(0) > 0);
    assert!(body["sources"][0]["last_try"].as_u64().unwrap_or(0) > 0);
}

#[tokio::test]
async fn stats_ignore_unknown_channels_and_deleted_groups() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);

    // 路径统计只认配置里的分组与频道。未知 cid 不登记。
    fetch(&fixture, "/pg").await;
    fetch(&fixture, "/api/play/pg/c1").await;
    fetch(&fixture, "/api/play/pg/unknown").await;
    assert!(fixture.state.channel_configured("pg/c1"));
    assert!(!fixture.state.channel_configured("pg/unknown"));

    let stats = |fixture: &Fixture, auth: &str| {
        fixture
            .client
            .get(format!("{}/api/panel/stats", fixture.base))
            .header("authorization", auth)
            .send()
    };
    let body: serde_json::Value = serde_json::from_str(
        &stats(&fixture, &auth)
            .await
            .expect("请求")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析 JSON");
    assert!(body["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .any(|item| item["id"] == "pg"));

    // 删除分组后，统计响应和频道校验集都不再包含旧键。
    let response = fixture
        .client
        .delete(format!("{}/api/panel/groups/pg", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("删除分组");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!fixture.state.channel_configured("pg/c1"));

    let body: serde_json::Value = serde_json::from_str(
        &stats(&fixture, &auth)
            .await
            .expect("请求")
            .text()
            .await
            .expect("正文"),
    )
    .expect("解析 JSON");
    assert!(!body["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .any(|item| item["id"] == "pg"));
}

#[tokio::test]
async fn panel_subs_aliases_require_session_and_share_logic() {
    let fixture = fixture().await;
    let path = format!("{}/api/panel/subs/preview", fixture.base);
    let body = serde_json::json!({
        "source": {
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "group_map": {},
            "unlisted_groups": "keep"
        }
    });
    let response = fixture
        .client
        .post(&path)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let session = login(&fixture).await;
    let response = fixture
        .client
        .post(&path)
        .header("authorization", format!("Bearer {session}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let parsed: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(parsed["kept"], 3);
    assert_eq!(parsed["trace"]["after_group"], 3);
}

#[tokio::test]
async fn subs_groups_lists_upstream_groups() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/groups", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "url": format!("{}/extra.m3u8", fixture.upstream) }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["total"], 3);
    assert_eq!(body["groups"][0]["name"], "远端组");
    assert_eq!(body["groups"][0]["count"], 3);
}

#[tokio::test]
async fn subs_preview_applies_group_map_and_filters() {
    let extra = r#"{"playlist":{"global_exclude":["id:excluded"],"sources":[{"id":"s1","name":"远端源","url":"{upstream}/extra.m3u8","enabled":true,"exclude":["id:skip"]}]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "source": {
                    "id": "s1",
                    "group_mode": "map",
                    "group_map": { "远端组": "映射组" }
                }
            })
            .to_string(),
        )
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["trace"]["total"], 3);
    assert_eq!(body["trace"]["after_group"], 3);
    assert_eq!(body["trace"]["after_global_exclude"], 2);
    assert_eq!(body["trace"]["after_include"], 2);
    assert_eq!(body["trace"]["after_exclude"], 1);
    assert_eq!(body["kept"], 1);
    assert_eq!(body["trace"]["out_groups"][0]["name"], "映射组");
    assert_eq!(body["trace"]["out_groups"][0]["count"], 1);
    assert_eq!(body["sample"][0]["name"], "远端频道");
    assert!(body["sample"][0].get("url").is_none());
}

#[tokio::test]
async fn subs_preview_drops_mapped_group_and_rejects_bad_url() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "source": {
                    "url": format!("{}/extra.m3u8", fixture.upstream),
                    "group_mode": "map",
                    "group_map": {},
                    "unlisted_groups": "drop"
                }
            })
            .to_string(),
        )
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["kept"], 0);
    assert_eq!(body["trace"]["after_group"], 0);
    assert_eq!(body["trace"]["dropped_groups"][0], "远端组");

    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "source": {
                    "url": format!("{}/extra.m3u8", fixture.upstream),
                    "group_map": { "远端组": null }
                }
            })
            .to_string(),
        )
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "source": { "url": "file:///etc/passwd" } }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn subs_preview_reports_name_rules_and_channel_overrides() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let preview = |body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}/api/panel/subs/preview", fixture.base))
            .header("authorization", auth.clone())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };
    let url = format!("{}/extra.m3u8", fixture.upstream);
    let rules = serde_json::json!([
        { "kind": "wildcard", "pattern": "远端*", "replacement": "远-$1" }
    ]);

    let response = preview(serde_json::json!({
        "source": { "url": url, "unlisted_groups": "keep", "name_rules": rules },
        "want_channels": true
    }))
    .await
    .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["members"], 3, "{body}");
    assert_eq!(body["visible"], 3, "{body}");
    assert_eq!(body["channel_total"], 3, "{body}");
    assert_eq!(body["channels_truncated"], false, "{body}");
    assert_eq!(body["counts"]["rule_hits"][0], 1, "{body}");
    assert_eq!(body["counts"]["name_changed"], 1, "{body}");
    let channels = body["channels"].as_array().expect("频道行");
    assert_eq!(channels.len(), 3, "{body}");
    let keep_row = channels
        .iter()
        .find(|row| row["tvg_id"] == "keep")
        .expect("远端频道行");
    assert_eq!(keep_row["raw_name"], "远端频道");
    assert_eq!(keep_row["base_name"], "远-频道");
    assert_eq!(keep_row["final_name"], "远-频道");
    assert_eq!(keep_row["rule"], 0);
    assert_eq!(keep_row["state"], "visible");
    let name_sample = body["name_sample"].as_array().expect("名称样例");
    assert_eq!(name_sample.len(), 1, "{body}");
    assert_eq!(name_sample[0]["name"], "远端频道");
    assert_eq!(name_sample[0]["final_name"], "远-频道");
    assert_eq!(name_sample[0]["rule"], 0);

    // 用预检行生成频道级排除覆盖，并加入一条孤立覆盖。
    let key = keep_row["key"].as_str().expect("规则键").to_string();
    let url_hash = keep_row["url_hash"].as_str().expect("地址摘要").to_string();
    let mut overrides = serde_json::Map::new();
    overrides.insert(
        key,
        serde_json::json!({
            "tvg_id": "keep",
            "name": "远端频道",
            "group": "远端组",
            "url_hash": url_hash,
            "action": "exclude"
        }),
    );
    overrides.insert(
        "id:ghost#deadbeef".to_string(),
        serde_json::json!({
            "tvg_id": "ghost",
            "name": "幽灵频道",
            "group": "远端组",
            "url_hash": "ab".repeat(32),
            "action": "keep"
        }),
    );

    let response = preview(serde_json::json!({
        "source": {
            "url": url,
            "unlisted_groups": "keep",
            "name_rules": rules,
            "channel_overrides": overrides
        },
        "want_channels": true
    }))
    .await
    .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["members"], 3, "{body}");
    assert_eq!(body["visible"], 2, "{body}");
    assert_eq!(body["output_excluded"], 1, "{body}");
    assert_eq!(body["counts"]["orphan"], 1, "{body}");
    assert!(
        body["warnings"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item
                .as_str()
                .is_some_and(|text| text.contains("未匹配当前源")))),
        "{body}"
    );
    let channels = body["channels"].as_array().expect("频道行");
    let hidden = channels
        .iter()
        .find(|row| row["tvg_id"] == "keep")
        .expect("远端频道行");
    assert_eq!(hidden["state"], "excluded");
    assert_eq!(hidden["action"], "exclude");
    assert!(
        body["sample"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item["name"] != "远端频道")),
        "输出排除的频道不应出现在样例: {body}"
    );

    // 两条覆盖争用同一地址：歧义，不应用；也不能重复计入孤立。
    let mut conflicting = serde_json::Map::new();
    for (suffix, action) in [("aaaaaaaa", "keep"), ("bbbbbbbb", "exclude")] {
        conflicting.insert(
            format!("id:keep#{suffix}"),
            serde_json::json!({
                "tvg_id": "keep",
                "name": "远端频道",
                "group": "远端组",
                "url_hash": url_hash,
                "action": action
            }),
        );
    }
    let response = preview(serde_json::json!({
        "source": {
            "url": url,
            "unlisted_groups": "keep",
            "channel_overrides": conflicting
        },
        "want_channels": true
    }))
    .await
    .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["counts"]["ambiguous"], 1, "{body}");
    assert_eq!(body["counts"]["orphan"], 0, "{body}");
    let warnings = body["warnings"].as_array().expect("警告");
    assert!(
        warnings.iter().any(|item| item
            .as_str()
            .is_some_and(|text| text.contains("多条匹配设置"))),
        "{body}"
    );
    assert!(
        warnings.iter().all(|item| !item
            .as_str()
            .is_some_and(|text| text.contains("未匹配当前源"))),
        "{body}"
    );
    let channel = body["channels"]
        .as_array()
        .expect("频道行")
        .iter()
        .find(|row| row["tvg_id"] == "keep")
        .expect("远端频道行");
    assert_eq!(channel["action"], "default", "{body}");
}

#[tokio::test]
async fn aggregate_output_applies_name_rules_and_channel_exclude() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let url = format!("{}/extra.m3u8", fixture.upstream);

    // 先预检，取「跳过频道」的规则键与地址摘要。
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "source": { "url": url, "unlisted_groups": "keep" },
                "want_channels": true
            })
            .to_string(),
        )
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let preview: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let channels = preview["channels"].as_array().expect("频道行");
    let skip = channels
        .iter()
        .find(|row| row["tvg_id"] == "skip")
        .expect("跳过频道行");
    let key = skip["key"].as_str().expect("规则键").to_string();
    let url_hash = skip["url_hash"].as_str().expect("地址摘要").to_string();

    let mut overrides = serde_json::Map::new();
    overrides.insert(
        key.clone(),
        serde_json::json!({
            "tvg_id": "skip",
            "name": "跳过频道",
            "group": "远端组",
            "url_hash": url_hash,
            "action": "exclude"
        }),
    );
    let config = serde_json::json!({
        "merge_ttl_secs": 60,
        "merge_position": "bottom",
        "global_exclude": [],
        "sources": [{
            "id": "s1",
            "name": "远端源",
            "url": url,
            "enabled": true,
            "ttl_secs": 60,
            "group_mode": "keep",
            "group_map": {},
            "unlisted_groups": "keep",
            "include": [],
            "exclude": [],
            "name_rules": [
                { "kind": "literal", "pattern": "远端频道", "replacement": "远端新名" }
            ],
            "channel_overrides": overrides
        }]
    });
    let response = fixture
        .client
        .put(format!("{}/api/panel/playlist", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(config.to_string())
        .send()
        .await
        .expect("保存");
    assert_eq!(response.status(), StatusCode::OK);

    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/playlist", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("复核")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["sources"][0]["name_rules"][0]["kind"], "literal");
    assert_eq!(body["sources"][0]["name_rules"][0]["pattern"], "远端频道");
    assert_eq!(
        body["sources"][0]["name_rules"][0]["replacement"],
        "远端新名"
    );
    let saved = &body["sources"][0]["channel_overrides"][&key];
    assert_eq!(saved["action"], "exclude", "{body}");
    assert_eq!(saved["url_hash"], url_hash, "{body}");

    let playlist = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(playlist.contains("远端新名"), "{playlist}");
    assert!(!playlist.contains("远端频道"), "{playlist}");
    assert!(!playlist.contains("跳过频道"), "{playlist}");
    assert!(playlist.contains("全局排除"), "{playlist}");
    assert!(playlist.contains("tvg-id=\"keep\""), "{playlist}");
    assert!(!playlist.contains("tvg-id=\"skip\""), "{playlist}");
}

#[tokio::test]
async fn sync_output_exclude_keeps_membership_and_quality_scope() {
    let extra = r#"{
        "quality": { "enabled": true, "queue_enabled": false, "probe_mode": "playlist", "max_channels_per_run": 10 },
        "playlist": { "sources": [{
            "id": "gate",
            "name": "门控源",
            "mode": "sync",
            "enabled": true,
            "url": "{upstream}/sync.m3u8"
        }] }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let url = format!("{}/sync.m3u8", fixture.upstream);

    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "source": { "id": "gate", "url": url },
                "want_channels": true
            })
            .to_string(),
        )
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let preview: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let channels = preview["channels"].as_array().expect("频道行");
    let row = channels
        .iter()
        .find(|row| row["raw_name"] == "正常频道")
        .expect("正常频道行");
    let key = row["key"].as_str().expect("规则键").to_string();
    let url_hash = row["url_hash"].as_str().expect("地址摘要").to_string();

    let mut config = panel_config(&fixture, &auth).await;
    let sources = config["playlist"]["sources"]
        .as_array_mut()
        .expect("源列表");
    let source = sources
        .iter_mut()
        .find(|source| source["id"] == "gate")
        .expect("门控源");
    let mut overrides = serde_json::Map::new();
    overrides.insert(
        key,
        serde_json::json!({
            "tvg_id": "",
            "name": "正常频道",
            "group": "门控",
            "url_hash": url_hash,
            "action": "exclude"
        }),
    );
    source["channel_overrides"] = serde_json::Value::Object(overrides);
    save_panel_config(&fixture, &auth, &config).await;

    let report = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("同步");
    assert!(!report.gate_paused);

    // 质量检测仍覆盖该频道，成员资格保留。
    let snapshot = fixture.state.snapshot();
    let group = snapshot
        .groups
        .iter()
        .find(|group| group.source_id == "gate")
        .expect("门控分组");
    assert_eq!(group.channels.len(), 1);
    assert_eq!(group.channels[0].name, "正常频道");
    let filter = tv_buddy::quality::store::QualityFilter::default();
    let (_, results) = fixture.state.quality_store.list(&filter).expect("质量结果");
    assert!(
        results
            .iter()
            .any(|item| item.name == "正常频道" && item.action == "admitted"),
        "{results:?}"
    );

    // 输出播放列表与用户 EPG 都不含该频道。
    let playlist = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(!playlist.contains("正常频道"), "{playlist}");
    let epg = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(!epg.contains("正常频道"), "{epg}");
}

#[tokio::test]
async fn deleting_renamed_channel_does_not_revive_it() {
    let extra = r#"{"playlist":{"sources":[{
        "id": "rename",
        "name": "改名源",
        "mode": "sync",
        "enabled": true,
        "url": "{upstream}/rename.m3u8",
        "name_rules": [
            { "kind": "literal", "pattern": "原名频道", "replacement": "新名频道" }
        ]
    }]}}"#;
    let fixture = fixture_with_extra(extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);

    tv_buddy::subscription::sync_source(&fixture.state, "rename", false)
        .await
        .expect("同步");
    let snapshot = fixture.state.snapshot();
    let group = snapshot
        .groups
        .iter()
        .find(|group| group.source_id == "rename")
        .expect("改名分组");
    assert_eq!(group.channels.len(), 1);
    let channel = group.channels[0].clone();
    assert_eq!(channel.name, "新名频道");
    assert_eq!(channel.source_name, "原名频道");
    let gid = group.id.clone();

    // 取规则键，保存一条保留设置。
    let response = fixture
        .client
        .post(format!("{}/api/panel/subs/preview", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "source": {
                    "id": "rename",
                    "url": format!("{}/rename.m3u8", fixture.upstream)
                },
                "want_channels": true
            })
            .to_string(),
        )
        .send()
        .await
        .expect("预检");
    assert_eq!(response.status(), StatusCode::OK);
    let preview: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let row = &preview["channels"][0];
    assert_eq!(row["raw_name"], "原名频道");
    let key = row["key"].as_str().expect("规则键").to_string();
    let url_hash = row["url_hash"].as_str().expect("地址摘要").to_string();

    let mut config = panel_config(&fixture, &auth).await;
    let sources = config["playlist"]["sources"]
        .as_array_mut()
        .expect("源列表");
    let source = sources
        .iter_mut()
        .find(|source| source["id"] == "rename")
        .expect("改名源");
    let mut overrides = serde_json::Map::new();
    overrides.insert(
        key,
        serde_json::json!({
            "tvg_id": "rename1",
            "name": "原名频道",
            "group": "改名组",
            "url_hash": url_hash,
            "action": "keep"
        }),
    );
    source["channel_overrides"] = serde_json::Value::Object(overrides);
    save_panel_config(&fixture, &auth, &config).await;

    // 删除频道：清除覆盖，并用上游原名写入排除键。
    let response = fixture
        .client
        .delete(format!(
            "{}/api/panel/groups/{gid}/channels/{}",
            fixture.base, channel.id
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("删除");
    assert_eq!(response.status(), StatusCode::OK);
    let snapshot = fixture.state.snapshot();
    let source = snapshot
        .playlist
        .sources
        .iter()
        .find(|source| source.id == "rename")
        .expect("改名源");
    assert!(
        source.channel_overrides.is_empty(),
        "{:?}",
        source.channel_overrides
    );
    assert!(
        source.exclude.iter().any(|pattern| pattern == "id:rename1"),
        "{:?}",
        source.exclude
    );

    // 再次同步：频道不回流。
    tv_buddy::subscription::sync_source(&fixture.state, "rename", false)
        .await
        .expect("再次同步");
    let snapshot = fixture.state.snapshot();
    assert!(
        snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.name != "新名频道"),
        "删除的频道不应回流"
    );
    let playlist = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(!playlist.contains("新名频道"), "{playlist}");
}

#[test]
fn placeholder() {}

#[tokio::test]
async fn logo_rename_apply_and_match_report() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let post = |path: &str, body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", auth.clone())
            .body(body.to_string())
            .send()
    };

    for name in ["cctv1.png", "hunan.png"] {
        let body = serde_json::json!({
            "items": [{ "name": name, "data": format!("data:image/png;base64,{png}") }]
        });
        assert_eq!(
            post("/api/panel/logo/upload", body)
                .await
                .expect("上传")
                .status(),
            StatusCode::OK
        );
    }

    // 应用到频道。
    let response = post(
        "/api/panel/logo/apply",
        serde_json::json!({ "gid": "pg", "cid": "c1", "file": "cctv1.png" }),
    )
    .await
    .expect("应用");
    assert_eq!(response.status(), StatusCode::OK);
    let playlist = fetch(&fixture, &fixture.sub(&fixture.token, "playlist.m3u"))
        .await
        .text()
        .await
        .expect("读正文");
    assert!(
        playlist.contains("tvg-logo=\"/static/logo/cctv1.png\""),
        "{playlist}"
    );

    // 缺文件 → 404。
    let response = post(
        "/api/panel/logo/apply",
        serde_json::json!({ "gid": "pg", "cid": "c1", "file": "missing.png" }),
    )
    .await
    .expect("应用");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 匹配报告：hunan.png 未使用；其余频道缺台标。
    let report: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/logo/match-report", fixture.base))
            .header("authorization", &auth)
            .send()
            .await
            .expect("报告")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(report["unused"], 1);
    assert_eq!(report["unused_logos"][0], "hunan.png");
    assert!(report["missing"].as_u64().expect("missing") >= 1);

    // 重命名（保留扩展名，支持中文）。
    let response = post(
        "/api/panel/logo/rename",
        serde_json::json!({ "file": "cctv1.png", "name": "央视一套" }),
    )
    .await
    .expect("重命名");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["logo"]["file"], "央视一套.png");
    assert_eq!(
        fetch(&fixture, "/static/logo/央视一套.png").await.status(),
        StatusCode::OK
    );

    // 推荐：无台标频道返回数组。
    let response = post(
        "/api/panel/logo/suggest",
        serde_json::json!({ "threshold": 0.1 }),
    )
    .await
    .expect("推荐");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert!(body["channels"].is_array());
}

#[tokio::test]
async fn media_assets_subtitles_and_resolver_scripts() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let post = |path: &str, body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("content-type", "application/json")
            .header("authorization", auth.clone())
            .body(body.to_string())
            .send()
    };
    let get = |path: &str| {
        fixture
            .client
            .get(format!("{}{path}", fixture.base))
            .header("authorization", auth.clone())
            .send()
    };

    // ffmpeg 检测：只要求字段存在。
    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/assets/ffmpeg-status")
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert!(body["installed"].is_boolean());

    // 视频素材：上传、列表、下载、删除。
    let payload = serde_json::json!({
        "items": [{ "name": "花絮.mp4", "data": "data:video/mp4;base64,AAAA" }]
    });
    assert_eq!(
        post("/api/panel/assets/upload", payload)
            .await
            .expect("上传")
            .status(),
        StatusCode::OK
    );
    let list: serde_json::Value = serde_json::from_str(
        &get("/api/panel/assets/list")
            .await
            .expect("列表")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(list["count"], 1);
    assert_eq!(list["files"][0]["file"], "花絮.mp4");

    let response = get("/api/panel/assets/raw/花絮.mp4").await.expect("下载");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.expect("字节").as_ref(), b"\0\0\0");

    let removed = post(
        "/api/panel/assets/remove",
        serde_json::json!({ "file": "花絮.mp4" }),
    )
    .await
    .expect("删除");
    assert_eq!(removed.status(), StatusCode::OK);
    assert_eq!(
        get("/api/panel/assets/raw/花絮.mp4")
            .await
            .expect("再取")
            .status(),
        StatusCode::NOT_FOUND
    );

    // 字幕素材：扩展名白名单。
    let srt = serde_json::json!({
        "items": [{ "name": "第1集.srt", "data": "data:application/x-subrip;base64,MSAwOjAwOjAw" }]
    });
    assert_eq!(
        post("/api/panel/subtitle/upload", srt)
            .await
            .expect("上传")
            .status(),
        StatusCode::OK
    );
    let list: serde_json::Value = serde_json::from_str(
        &get("/api/panel/subtitle/list")
            .await
            .expect("列表")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(list["count"], 1);

    // 解析脚本：保存、列出、删除。
    let saved = post(
        "/api/panel/resolver/script",
        serde_json::json!({ "name": "demo", "content": "print(1)" }),
    )
    .await
    .expect("保存");
    assert_eq!(saved.status(), StatusCode::OK);
    let scripts: serde_json::Value = serde_json::from_str(
        &get("/api/panel/resolver/scripts")
            .await
            .expect("列表")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(scripts["count"], 1);
    assert_eq!(scripts["scripts"][0]["name"], "demo.py");
    let removed = post(
        "/api/panel/resolver/remove",
        serde_json::json!({ "name": "demo.py" }),
    )
    .await
    .expect("删除");
    assert_eq!(removed.status(), StatusCode::OK);

    // 未知素材类型 → 404。
    assert_eq!(
        get("/api/panel/unknown/list").await.expect("请求").status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn share_pull_checks_key_and_source_ip() {
    let fixture = fixture_with_extra(
        r#"{"share":{"enabled":true,"role":"master","key":"REAKEY","trust_ips":["127.0.0.1"],"poll_secs":5}}"#
    )
    .await;

    let pull = |query: &str, ip: Option<&str>| {
        let mut request = fixture
            .client
            .get(format!("{}/api/share/pull{query}", fixture.base));
        if let Some(ip) = ip {
            request = request.header("x-real-ip", ip);
        }
        request.send()
    };

    // 缺 key / 错 key → 403。
    assert_eq!(
        pull("", Some("127.0.0.1")).await.expect("请求").status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        pull("?key=WRONG", Some("127.0.0.1"))
            .await
            .expect("请求")
            .status(),
        StatusCode::FORBIDDEN
    );

    // key 正确但源 IP 不在白名单 → 403。
    assert_eq!(
        pull("?key=REAKEY", Some("10.1.1.1"))
            .await
            .expect("请求")
            .status(),
        StatusCode::FORBIDDEN
    );

    // 双重门禁通过 → 200 且载荷字段齐全。
    let response = pull("?key=REAKEY", Some("127.0.0.1")).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let payload: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    // 令牌不再跨实例同步。
    assert!(payload["token"].is_null());
    assert!(payload["bans"].is_array());
    assert!(payload["unbans"].is_array());

    // 只允许 GET/HEAD。
    let response = fixture
        .client
        .post(format!("{}/api/share/pull?key=REAKEY", fixture.base))
        .header("x-real-ip", "127.0.0.1")
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn share_disabled_returns_404_and_follower_cannot_rotate() {
    // 默认配置未启用分享 → 404。
    let fixture = fixture().await;
    let response = fixture
        .client
        .get(format!("{}/api/share/pull?key=x", fixture.base))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // follower 角色禁止本地轮换 → 409。
    let follower = fixture_with_extra(
        r#"{"share":{"enabled":true,"role":"follower","key":"REAKEY","master_url":"http://placeholder.test","trust_ips":["127.0.0.1"],"poll_secs":5}}"#
    )
    .await;
    let session = login(&follower).await;
    let response = follower
        .client
        .post(format!("{}/api/panel/security/token/rotate", follower.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    // 端点已随全局令牌一起移除。
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dash_tracks_scan_url_health_and_timeshift_status() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"dg","name":"DASH 组","mode":"proxy","access":"public","channels":[{"id":"c1","name":"DASH 频道","url":"{upstream}/manifest.mpd"}]}]}"#
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let get = |path: &str| {
        fixture
            .client
            .get(format!("{}{path}", fixture.base))
            .header("authorization", auth.clone())
            .send()
    };

    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/dash/tracks/dg/c1")
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["count"], 2);
    assert_eq!(body["tracks"][0]["kind"], "video");
    assert_eq!(body["tracks"][0]["width"], 1280);
    assert_eq!(body["tracks"][1]["lang"], "zh");

    assert_eq!(
        get("/api/panel/dash/tracks/none/c1")
            .await
            .expect("请求")
            .status(),
        StatusCode::NOT_FOUND
    );

    let scan = serde_json::json!({ "url": format!("{}/manifest.mpd", fixture.upstream) });
    let response = fixture
        .client
        .post(format!("{}/api/panel/dash/scan-url", fixture.base))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(scan.to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["kind"], "static");
    assert_eq!(body["count"], 2);

    let response = fixture
        .client
        .post(format!("{}/api/panel/dash/scan-url", fixture.base))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(serde_json::json!({ "url": "file:///etc/passwd" }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/health")
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["ok"], true);
    assert!(body["channels"].as_u64().unwrap_or(0) >= 1);

    let body: serde_json::Value = serde_json::from_str(
        &get("/api/panel/dash-timeshift/status")
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析 JSON");
    assert_eq!(body["enabled"], false);
}

#[tokio::test]
async fn dash_mode_converts_mpd_to_hls_and_proxies_segments() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"dg2","name":"DASH 转封装","mode":"dash","access":"open","mpd_keep_seconds":4,"channels":[{"id":"c1","name":"DASH 频道","url":"{upstream}/dash/live.mpd"}]}]}"#
    )
    .await;

    let master = fetch(
        &fixture,
        &format!("/api/play/dg2/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(master.status(), StatusCode::OK);
    assert_eq!(
        master
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/vnd.apple.mpegurl")
    );
    let body = master.text().await.expect("读主清单");
    assert!(body.contains("#EXT-X-STREAM-INF"), "{body}");
    assert!(
        body.contains("/api/play/dg2/c1/video_720p/index.txt"),
        "{body}"
    );

    let media = fetch(&fixture, "/api/play/dg2/c1/video_720p/index.txt").await;
    assert_eq!(media.status(), StatusCode::OK);
    let body = media.text().await.expect("读媒体清单");
    assert!(body.contains("#EXT-X-MAP:URI="), "{body}");
    assert!(body.contains("#EXT-X-ENDLIST"), "{body}");
    // keep_seconds = 4，仅保留最后两段。
    assert_eq!(body.matches("#EXTINF:").count(), 2, "{body}");

    let session = login(&fixture).await;
    let status: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/dash/status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("读正文"),
    )
    .expect("解析状态");
    assert!(status.as_array().is_some(), "{status}");
    assert_eq!(status[0]["stream_key"], "dg2_c1");
    assert_eq!(status[0]["phase"], "ready");
    assert_eq!(status[0]["segment_count"], 2);
    assert!(status[0]["active_tracks"]
        .as_array()
        .expect("轨道数组")
        .iter()
        .any(|track| track["name"] == "video_720p" && track["kind"] == "video"));

    let segment_url = body
        .lines()
        .find(|line| {
            line.contains("/media/dg2/c1/video_720p/") && line.ends_with(".jpg")
                || line.ends_with(".png")
        })
        .expect("切片地址")
        .to_string();
    let segment = fixture
        .client
        .get(&segment_url)
        .send()
        .await
        .expect("请求切片");
    assert_eq!(segment.status(), StatusCode::OK);
    assert_eq!(
        header(&segment, "cache-control"),
        "public, max-age=600",
        "DASH 切片与主动切片共用 TTL；无实测时用 600 秒回退"
    );
    assert_eq!(
        segment.bytes().await.expect("读切片").as_ref(),
        b"dash-segment"
    );

    let init_url = body
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-MAP:URI=\""))
        .and_then(|rest| rest.strip_suffix("\""))
        .expect("init 地址")
        .to_string();
    let init = fixture
        .client
        .get(&init_url)
        .send()
        .await
        .expect("请求 init");
    assert_eq!(init.status(), StatusCode::OK);
    assert_eq!(init.bytes().await.expect("读 init").as_ref(), b"dash-init");
}

/// DASH URL 池：多个 `<BaseURL>` 时按序回退，并记住成功的地址。
///
/// 夹具里 `a/` 固定 404，`b/` 返回字节。`retry_max=2` 让两种模式的差异可观测：
/// 池启用时 A 只被试 1 次；池关闭时 A 用满 3 次。
#[tokio::test]
async fn dash_pool_falls_back_and_remembers_success() {
    POOL_A_HITS.store(0, Ordering::SeqCst);
    POOL_B_HITS.store(0, Ordering::SeqCst);

    let pooled = fixture_with_extra(
        r#"{"cache":{"dash":{"retry_max":2,"retry_initial_ms":1}},"groups":[{"id":"pool","name":"池组","mode":"dash","access":"open","channels":[{"id":"c1","name":"池频道","url":"{upstream}/dash/pool/live.mpd","url_pool_size":2}]}]}"#
    )
    .await;

    let media = fetch(&pooled, "/api/play/pool/c1/video_720p/index.txt").await;
    assert_eq!(media.status(), StatusCode::OK);
    let body = media.text().await.expect("读媒体清单");
    let segments: Vec<String> = body
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect();
    assert_eq!(segments.len(), 2, "{body}");

    // 第一片：A 失败一次后立即换到 B。
    let first = pooled
        .client
        .get(&segments[0])
        .send()
        .await
        .expect("请求首片");
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        first.bytes().await.expect("读首片").as_ref(),
        b"pool-segment"
    );
    assert_eq!(POOL_A_HITS.load(Ordering::SeqCst), 1, "首轮只应试 A 一次");
    assert_eq!(POOL_B_HITS.load(Ordering::SeqCst), 1);

    // 第二片：粘性把 B 提到首位，A 不再被请求。
    let second = pooled
        .client
        .get(&segments[1])
        .send()
        .await
        .expect("请求次片");
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(POOL_A_HITS.load(Ordering::SeqCst), 1, "应记住 B");
    assert_eq!(POOL_B_HITS.load(Ordering::SeqCst), 2);

    // 池关闭：每个地址用满 retry_max+1 次再换下一个。
    POOL_A_HITS.store(0, Ordering::SeqCst);
    POOL_B_HITS.store(0, Ordering::SeqCst);
    let single = fixture_with_extra(
        r#"{"cache":{"dash":{"retry_max":2,"retry_initial_ms":1}},"groups":[{"id":"pool","name":"池组","mode":"dash","access":"open","channels":[{"id":"c1","name":"池频道","url":"{upstream}/dash/pool/live.mpd"}]}]}"#
    )
    .await;
    let media = fetch(&single, "/api/play/pool/c1/video_720p/index.txt").await;
    assert_eq!(media.status(), StatusCode::OK);
    let body = media.text().await.expect("读媒体清单");
    let first = body
        .lines()
        .find(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .expect("切片地址")
        .to_string();
    let response = single.client.get(&first).send().await.expect("请求切片");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        POOL_A_HITS.load(Ordering::SeqCst),
        3,
        "池关闭时每个地址用满 retry_max+1 次"
    );
    assert_eq!(POOL_B_HITS.load(Ordering::SeqCst), 1);
}

/// 播放会话上限：只在 `[auth].ip_guard_enabled = true` 时生效。
///
/// 语义自定（F-010 未观测到目标行为）：会话 = `(IP, 频道)`。
/// 超过 `max_sessions_per_ip` 时踢掉最久未用的那个；被踢的频道在
/// `session_ttl_secs` 内回来会拿到 `limit_url`。
#[tokio::test]
async fn play_session_limit_only_when_guard_enabled() {
    let groups = r#"{"groups":[{"id":"sl","name":"会话组","mode":"proxy","access":"open","channels":[{"id":"a","name":"A","url":"{upstream}/live.m3u8"},{"id":"b","name":"B","url":"{upstream}/live.m3u8"}]}]}"#;
    let limit = "https://material.yang-1989.eu.org/v/limit.mp4";

    // 夹具显式关闭：两个频道都能播，没有踢人。
    let off = fixture_with_extra_and_auth(groups, "").await;
    let a = format!("/api/play/sl/a.m3u8?token={}", off.token);
    let b = format!("/api/play/sl/b.m3u8?token={}", off.token);
    assert_eq!(fetch(&off, &a).await.status(), StatusCode::OK);
    assert_eq!(fetch(&off, &b).await.status(), StatusCode::OK);
    assert_eq!(fetch(&off, &a).await.status(), StatusCode::OK);

    // 打开守卫：第二个频道入，第一个频道被踢。
    let on = fixture_with_extra_and_auth(groups, r#"{"ip_guard_enabled":true}"#).await;
    let a = format!("/api/play/sl/a.m3u8?token={}", on.token);
    let b = format!("/api/play/sl/b.m3u8?token={}", on.token);
    assert_eq!(fetch(&on, &a).await.status(), StatusCode::OK);
    assert_eq!(fetch(&on, &b).await.status(), StatusCode::OK);
    let kicked = fetch(&on, &a).await;
    assert_eq!(kicked.status(), StatusCode::FOUND);
    assert_eq!(header(&kicked, "location"), limit);
    // 当前频道继续放行。
    assert_eq!(fetch(&on, &b).await.status(), StatusCode::OK);

    // 白名单豁免：同一地址看两个频道都放行。
    let exempt = fixture_with_extra_and_auth(
        groups,
        r#"{"ip_guard_enabled":true,"whitelist":["127.0.0.1"]}"#,
    )
    .await;
    let a = format!("/api/play/sl/a.m3u8?token={}", exempt.token);
    let b = format!("/api/play/sl/b.m3u8?token={}", exempt.token);
    assert_eq!(fetch(&exempt, &a).await.status(), StatusCode::OK);
    assert_eq!(fetch(&exempt, &b).await.status(), StatusCode::OK);
    assert_eq!(fetch(&exempt, &a).await.status(), StatusCode::OK);
}

/// 播放入口限流：只在 `[auth].ip_guard_enabled = true` 时生效。
///
/// L2 是突发上限，L1 是持续上限；只计入口请求，不计切片。
#[tokio::test]
async fn play_rate_limit_only_when_guard_enabled() {
    let groups = r#"{"groups":[{"id":"rl","name":"限流组","mode":"proxy","access":"open","channels":[{"id":"a","name":"A","url":"{upstream}/live.m3u8"}]}]}"#;
    let off = fixture_with_extra_and_auth(groups, "").await;
    let path = format!("/api/play/rl/a.m3u8?token={}", off.token);
    for _ in 0..5 {
        assert_eq!(fetch(&off, &path).await.status(), StatusCode::OK);
    }

    let on = fixture_with_extra_and_auth(
        groups,
        r#"{"ip_guard_enabled":true,"l2_window_secs":30,"l2_limit":1,"l1_limit":100,"cooldown_secs":5}"#,
    )
    .await;
    let path = format!("/api/play/rl/a.m3u8?token={}", on.token);
    assert_eq!(fetch(&on, &path).await.status(), StatusCode::OK);
    let throttled = fetch(&on, &path).await;
    assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&throttled, "retry-after"), "5");
}

/// 导入一段 M3U（面板接口）。
async fn import_m3u(fixture: &Fixture, text: &str) {
    let session = login(fixture).await;
    let response = fixture
        .client
        .post(format!("{}/api/panel/groups/import/m3u", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .header("content-type", "application/json")
        .body(serde_json::json!({ "text": text, "mode": "append" }).to_string())
        .send()
        .await
        .expect("请求导入");
    assert_eq!(response.status(), StatusCode::OK);
}

/// 当前配置里的全部频道 id。
async fn channel_ids(fixture: &Fixture) -> Vec<String> {
    let session = login(fixture).await;
    let text = fixture
        .client
        .get(format!("{}/api/panel/config", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求配置")
        .text()
        .await
        .expect("读配置");
    let body: serde_json::Value = serde_json::from_str(&text).expect("解析配置");
    body["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["channels"].as_array().cloned().unwrap_or_default())
        .filter_map(|channel| channel["id"].as_str().map(str::to_string))
        .collect()
}

/// `[auth].random_id_enabled`：导入 M3U 时忽略 `tvg-id`，新频道拿随机 id。
///
/// 目标开启该键后已有频道与切片前缀不变（F-010 §4），所以只影响新导入的频道。
#[tokio::test]
async fn random_id_enabled_generates_random_channel_ids() {
    let text = "#EXTM3U\n\
#EXTINF:-1 tvg-id=\"cctv1\" group-title=\"随机组\",CCTV1\nhttp://up.example/1.m3u8\n\
#EXTINF:-1 tvg-id=\"cctv2\" group-title=\"随机组\",CCTV2\nhttp://up.example/2.m3u8\n";

    let plain = fixture_with_extra_and_auth("", "").await;
    import_m3u(&plain, text).await;
    let ids = channel_ids(&plain).await;
    assert!(ids.iter().any(|id| id == "cctv1"), "{ids:?}");

    let random = fixture_with_extra_and_auth("", r#"{"random_id_enabled":true}"#).await;
    import_m3u(&random, text).await;
    let ids = channel_ids(&random).await;
    assert!(
        !ids.iter().any(|id| id == "cctv1" || id == "cctv2"),
        "{ids:?}"
    );
    let generated: Vec<&String> = ids.iter().filter(|id| id.starts_with("r-")).collect();
    assert_eq!(generated.len(), 2, "{ids:?}");
    assert!(generated.iter().all(|id| id.len() == 10), "{ids:?}");
}

/// DASH 时移：清单要 `playseek`，切片按轨道录制序号命名。
#[tokio::test]
async fn dash_timeshift_serves_recorded_playlist_and_segments() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"dts","name":"DASH 时移","mode":"dash","access":"open","channels":[{"id":"c1","name":"DASH 回看频道","url":"{upstream}/dash/live.mpd","dash_timeshift":true,"dash_timeshift_hours":4}]}]}"#
    )
    .await;

    // 缺 playseek → 400。
    let response = fetch(
        &fixture,
        "/api/play/dts/c1/dash-timeshift/video_720p/playlist.txt",
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response
        .text()
        .await
        .expect("正文")
        .contains("missing playseek"));

    // 区间不重叠 → 404。
    let response = fetch(
        &fixture,
        "/api/play/dts/c1/dash-timeshift/video_720p/playlist.txt?playseek=20200101000000-20200101000100",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response
        .text()
        .await
        .expect("正文")
        .contains("no segments in range"));

    // 当前区间 → 200 VOD 清单。
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟")
        .as_secs() as i64;
    let seek = format!("{}-{}", compact(now - 600), compact(now + 600));
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut body = String::new();
    loop {
        let response = fetch(
            &fixture,
            &format!("/api/play/dts/c1/dash-timeshift/video_720p/playlist.txt?playseek={seek}"),
        )
        .await;
        if response.status() == StatusCode::OK {
            body = response.text().await.expect("正文");
            if body.contains("#EXT-X-ENDLIST") {
                break;
            }
        }
        if Instant::now() > deadline {
            panic!("未在时限内产出清单：{body}");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(body.starts_with("#EXTM3U\n"), "{body}");
    assert!(body.contains("#EXT-X-PLAYLIST-TYPE:VOD"), "{body}");
    // 目标实测：`MEDIA-SEQUENCE` 取上游 MPD 段号，不是本机计数器。
    assert!(body.contains("#EXT-X-MEDIA-SEQUENCE:1"), "{body}");
    assert!(body.contains("#EXT-X-PROGRAM-DATE-TIME:"), "{body}");
    assert!(
        body.contains("#EXT-X-MAP:URI=\"/media/dts/c1/dash-timeshift/video_720p/init."),
        "{body}"
    );
    assert!(
        body.contains("/media/dts/c1/dash-timeshift/video_720p/1."),
        "{body}"
    );

    // 清单里的切片可取。
    let segment = body
        .lines()
        .find(|line| line.starts_with("/media/dts/c1/dash-timeshift/video_720p/1."))
        .expect("切片路径")
        .to_string();
    let response = fetch(&fixture, &segment).await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = header(&response, "content-type");
    assert_eq!(
        response.bytes().await.expect("读切片").as_ref(),
        b"dash-segment"
    );
    assert!(content_type.starts_with("image/"), "{content_type}");

    // 未知轨道 → 404。
    let response = fetch(
        &fixture,
        &format!("/api/play/dts/c1/dash-timeshift/nosuch/playlist.txt?playseek={seek}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// 未点亮 `dash_timeshift` 时，该路径不提供时移面。
#[tokio::test]
async fn dash_timeshift_requires_channel_flag() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"dnt","name":"无时移","mode":"dash","access":"open","channels":[{"id":"c1","name":"DASH","url":"{upstream}/dash/live.mpd"}]}]}"#
    )
    .await;
    let response = fetch(
        &fixture,
        "/api/play/dnt/c1/dash-timeshift/video_720p/playlist.txt?playseek=20200101000000-20200101000100",
    )
    .await;
    // 未点亮时落回通用子路径分流：`dash` 模式 → 404。
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dash_timeshift_uses_channel_mode() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"mix","name":"混合","mode":"proxy","access":"open","channels":[{"id":"d","name":"DASH","url":"{upstream}/dash/live.mpd","mode":"dash","dash_timeshift":true}]}]}"#
    )
    .await;
    let session = login(&fixture).await;
    let response = fixture
        .client
        .get(format!("{}/api/panel/dash-timeshift/status", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    let item = body["channels"]
        .as_array()
        .expect("频道数组")
        .iter()
        .find(|item| item["group_id"] == "mix" && item["channel_id"] == "d")
        .expect("应有 DASH 频道");
    assert_eq!(item["mode"], "dash");
}

#[tokio::test]
async fn proxy_mode_rewrites_mpd_base_url_and_proxies_segments() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"mpg","name":"代理 MPD","mode":"proxy","access":"open","mpd_keep_seconds":4,"channels":[{"id":"c1","name":"无 BaseURL","url":"{upstream}/dash/live.mpd"},{"id":"c2","name":"相对 BaseURL","url":"{upstream}/dash/base.mpd"}]}]}"#
    )
    .await;

    assert_eq!(
        fixture
            .state
            .snapshot()
            .group("mpg")
            .map(|group| group.mpd_keep_seconds),
        Some(4)
    );
    let manifest = fetch(
        &fixture,
        &format!("/api/play/mpg/c1.mpd?token={}", fixture.token),
    )
    .await;
    assert_eq!(manifest.status(), StatusCode::OK);
    assert_eq!(
        manifest
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/dash+xml; charset=utf-8")
    );
    let body = manifest.text().await.expect("读 MPD");
    assert!(
        body.contains(&format!("<BaseURL>{}/media/mpg/c1/mpd/", fixture.base)),
        "{body}"
    );
    assert!(
        body.contains("chunk-$RepresentationID$-$Number$.m4s"),
        "{body}"
    );
    // mpd_keep_seconds = 4：保留最后两段，并把编号从 1 推到 3。
    assert!(body.contains("startNumber=\"3\""), "{body}");
    assert!(body.contains("t=\"4000\""), "{body}");
    assert!(body.contains("r=\"1\""), "{body}");
    assert!(!body.contains("<S d=\"2000\" r=\"3\"/>"), "{body}");
    let local_base = local_base_path(&body, &fixture.base);

    let init = fetch(&fixture, &format!("{local_base}init-v0.mp4")).await;
    assert_eq!(init.status(), StatusCode::OK);
    assert_eq!(init.bytes().await.expect("读 init").as_ref(), b"dash-init");
    let segment = fetch(&fixture, &format!("{local_base}chunk-v0-1.m4s")).await;
    assert_eq!(segment.status(), StatusCode::OK);
    assert_eq!(
        segment.bytes().await.expect("读切片").as_ref(),
        b"dash-segment"
    );
    // BaseURL 的查询串会随切片请求转发。
    let segment = fetch(&fixture, &format!("{local_base}chunk-v0-1.m4s?token=abc")).await;
    assert_eq!(segment.status(), StatusCode::OK);
    // 本地令牌错误：目标返回 302 占位，不是 404。
    let wrong_token = local_base
        .split('/')
        .nth(5)
        .expect("本地 BaseURL 应含令牌")
        .to_string();
    let wrong_base = local_base.replacen(&wrong_token, "00000000000000000000000000000000", 1);
    let wrong = fetch(&fixture, &format!("{wrong_base}chunk-v0-1.m4s")).await;
    assert_eq!(wrong.status(), StatusCode::FOUND);
    assert_eq!(
        header(&wrong, "location"),
        "http://placeholder.test/mistake.mp4"
    );

    // 已有的相对 BaseURL 改写后仍指向本服务，切片继续经本服务代理。
    let body = fetch(
        &fixture,
        &format!("/api/play/mpg/c2.mpd?token={}", fixture.token),
    )
    .await
    .text()
    .await
    .expect("读 MPD");
    assert!(
        body.contains(&format!("<BaseURL>{}/media/mpg/c2/mpd/", fixture.base)),
        "{body}"
    );
    let local_base = local_base_path(&body, &fixture.base);
    let segment = fetch(&fixture, &format!("{local_base}chunk-1.m4s")).await;
    assert_eq!(segment.status(), StatusCode::OK);
    assert_eq!(
        segment.bytes().await.expect("读切片").as_ref(),
        b"dash-base-segment"
    );
}

#[tokio::test]
async fn preview_dash_master_keeps_static_segments_and_forwards_headers() {
    let fixture = fixture().await;
    let config = tv_buddy::dash_hls::PreviewDashConfig {
        upstream: format!("{}/dash/header.mpd", fixture.upstream),
        headers: vec![("X-Token".to_string(), "preview-token".to_string())],
        proxy: None,
        keep_seconds: 2,
        pool: 1,
    };
    let master = fixture
        .state
        .dash_hls
        .preview_master(&fixture.state, "sid1", config, &fixture.base)
        .await
        .expect("主清单");
    assert!(
        master.contains("/api/preview/sid1/media/video_720p/index.txt"),
        "{master}"
    );
    let response = fixture
        .state
        .dash_hls
        .preview_serve(
            &fixture.state,
            "sid1",
            "video_720p/index.txt",
            &fixture.base,
        )
        .await
        .expect("媒体清单");
    let media = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("正文");
    let media = String::from_utf8_lossy(&media);
    // 静态 MPD 不做直播窗口截断：keep_seconds=2 仍保留全部 4 段。
    assert_eq!(media.matches("#EXTINF:").count(), 4, "{media}");
    assert!(
        media.contains("/api/preview/sid1/media/video_720p/"),
        "{media}"
    );
    let segment = media
        .lines()
        .find(|line| !line.starts_with('#') && line.contains("/api/preview/sid1/media/video_720p/"))
        .expect("切片地址");
    let rest = segment
        .split("/api/preview/sid1/media/")
        .nth(1)
        .expect("切片路径");
    let response = fixture
        .state
        .dash_hls
        .preview_serve(&fixture.state, "sid1", rest, &fixture.base)
        .await
        .expect("切片响应");
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("切片正文");
    assert_eq!(bytes.as_ref(), b"dash-segment");
    // 预览会话不进入普通 DASH 会话表与状态视图。
    assert!(fixture.state.dash_hls.status().is_empty());
}

#[tokio::test]
async fn proxy_mode_mpd_base_resolves_against_redirected_url() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"rj","name":"重定向 MPD","mode":"proxy","access":"open","channels":[{"id":"c1","name":"重定向频道","url":"{upstream}/jump-mpd"}]}]}"#
    )
    .await;
    let body = fetch(
        &fixture,
        &format!("/api/play/rj/c1.mpd?token={}", fixture.token),
    )
    .await
    .text()
    .await
    .expect("读 MPD");
    let local_base = local_base_path(&body, &fixture.base);
    let segment = fetch(&fixture, &format!("{local_base}chunk-1.m4s")).await;
    assert_eq!(segment.status(), StatusCode::OK);
    assert_eq!(
        segment.bytes().await.expect("读切片").as_ref(),
        b"dash-jump-segment"
    );
}

#[tokio::test]
async fn rewrite_and_redirect_modes_resolve_relative_urls_after_redirect() {
    let fixture = fixture_with_extra(
        r#"{"groups":[
            {"id":"rw","name":"重写","mode":"rewrite","access":"open","channels":[{"id":"c1","name":"重写频道","url":"{upstream}/jump-hls"}]},
            {"id":"rd","name":"跳转","mode":"redirect","redirect_mode":"best","access":"open","channels":[{"id":"c1","name":"跳转频道","url":"{upstream}/jump-master"}]}
        ]}"#
    )
    .await;

    let body = fetch(
        &fixture,
        &format!("/api/play/rw/c1.m3u8?token={}", fixture.token),
    )
    .await
    .text()
    .await
    .expect("读清单");
    assert!(
        body.contains(&format!("{}/proxy/jump-hls/seg.ts", fixture.upstream)),
        "{body}"
    );

    let client = Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("客户端");
    let response = client
        .get(format!(
            "{}/api/play/rd/c1.m3u8?token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        format!("{}/proxy/jump-master/v0/index.m3u8", fixture.upstream)
    );
}

#[tokio::test]
async fn dash_mode_resolves_segments_against_redirected_mpd_url() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"dgj","name":"DASH 重定向","mode":"dash","access":"open","channels":[{"id":"c1","name":"DASH 重定向频道","url":"{upstream}/jump-mpd"}]}]}"#
    )
    .await;
    let master = fetch(
        &fixture,
        &format!("/api/play/dgj/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(master.status(), StatusCode::OK);
    let master = master.text().await.expect("主清单");
    assert!(
        master.contains("/api/play/dgj/c1/video_360p/index.txt"),
        "{master}"
    );
    let media = fetch(&fixture, "/api/play/dgj/c1/video_360p/index.txt").await;
    assert_eq!(media.status(), StatusCode::OK);
    let media = media.text().await.expect("媒体清单");
    let segment = media
        .lines()
        .find(|line| line.contains("/media/"))
        .expect("切片地址")
        .to_string();
    let response = fixture.client.get(&segment).send().await.expect("切片请求");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.bytes().await.expect("读切片").as_ref(),
        b"dash-jump-segment"
    );
}

#[tokio::test]
async fn dash_mode_resolver_url_is_used_for_media_playlist() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"dgr","name":"DASH 解析组","mode":"dash","access":"open","channels":[{"id":"c1","name":"DASH 解析频道","url":"http://127.0.0.1:9/never","resolver_script":"dash_probe.py","resolver_ttl":60}]}]}"#
    )
    .await;
    let resolvers = fixture.dir.join("cache/resolvers");
    std::fs::create_dir_all(&resolvers).expect("建脚本目录");
    std::fs::write(
        resolvers.join("dash_probe.py"),
        format!("print('{}/dash/live.mpd')\n", fixture.upstream),
    )
    .expect("写脚本");

    let master = fetch(
        &fixture,
        &format!("/api/play/dgr/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(master.status(), StatusCode::OK);
    assert!(master
        .text()
        .await
        .expect("主清单")
        .contains("/api/play/dgr/c1/video_720p/index.txt"));

    // 媒体清单必须沿用解析脚本算出的地址，而不是频道原始死地址。
    let media = fetch(&fixture, "/api/play/dgr/c1/video_720p/index.txt").await;
    assert_eq!(media.status(), StatusCode::OK);
    assert!(media.text().await.expect("媒体清单").contains("#EXTINF:"));
}

#[tokio::test]
async fn resolver_script_overrides_channel_url_with_ttl_cache() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"rg","name":"解析组","mode":"proxy","access":"open","channels":[{"id":"c1","name":"脚本频道","url":"http://127.0.0.1:9/never","resolver_script":"probe.py","resolver_arg":"MARKER_PATH","resolver_ttl":60},{"id":"c2","name":"坏脚本频道","url":"http://127.0.0.1:9/never","resolver_script":"bad.py"},{"id":"c3","name":"缺脚本频道","url":"http://127.0.0.1:9/never","resolver_script":"missing.py"}]}]}"#
    )
    .await;

    let resolvers = fixture.dir.join("cache/resolvers");
    std::fs::create_dir_all(&resolvers).expect("建脚本目录");
    let marker = fixture.dir.join("probe.count");
    let script = format!(
        "import sys\nopen(r'{}', 'a').write('x')\nprint('{}/live.m3u8')\n",
        marker.display(),
        fixture.upstream
    );
    std::fs::write(resolvers.join("probe.py"), script).expect("写脚本");
    std::fs::write(resolvers.join("bad.py"), "print('not-a-url')\n").expect("写脚本");

    // 首次请求：执行脚本，返回代理清单。
    let response = fixture
        .client
        .get(format!(
            "{}/api/play/rg/c1.m3u8?token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读正文");
    assert_eq!(media_lines(&body).len(), 2);

    // 第二次请求命中 TTL 缓存：脚本只执行一次。
    let response = fixture
        .client
        .get(format!(
            "{}/api/play/rg/c1.m3u8?token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(&marker)
            .expect("读计数")
            .lines()
            .count(),
        1
    );

    // 脚本输出非 URL → 302 error_url。
    let response = fixture
        .client
        .get(format!(
            "{}/api/play/rg/c2.m3u8?token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("http://placeholder.test/mistake.mp4")
    );

    // 脚本缺失 → 302 error_url。
    let response = fixture
        .client
        .get(format!(
            "{}/api/play/rg/c3.m3u8?token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FOUND);
}

/// 合成 TS 流：PAT/PMT + 每 5 秒一个 IDR 关键帧。
fn ts_stream(keyframes: u64) -> Vec<u8> {
    fn packet(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![
            0x47,
            if pusi { 0x40 } else { 0x00 } | ((pid >> 8) as u8 & 0x1f),
            pid as u8,
            0x10,
        ];
        out.extend_from_slice(payload);
        out.resize(188, 0xff);
        out
    }
    fn pts_bytes(pts: u64) -> [u8; 5] {
        [
            0x21 | (((pts >> 30) as u8 & 0x07) << 1),
            (pts >> 22) as u8,
            0x01 | ((pts >> 14) as u8 & 0xfe),
            (pts >> 7) as u8,
            0x01 | ((pts << 1) as u8 & 0xfe),
        ]
    }

    let mut out = Vec::new();
    let pat = [
        0x00, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00, 0, 0, 0, 0,
    ];
    out.extend(packet(0, true, &pat));
    let pmt = [
        0x00, 0x02, 0xB0, 0x12, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x01, 0xF0, 0x00, 0x1B, 0xE1,
        0x01, 0xF0, 0x00, 0, 0, 0, 0,
    ];
    out.extend(packet(0x100, true, &pmt));

    for index in 0..keyframes {
        let pts = index * 90_000 * 5;
        for frame in 0..5 {
            let key = frame == 0;
            let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
            pes.extend_from_slice(&pts_bytes(pts + frame * 18_000));
            pes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, if key { 0x65 } else { 0x41 }]);
            pes.extend(std::iter::repeat_n(0x88, 40));
            out.extend(packet(0x101, true, &pes));
        }
    }
    out
}

async fn wait_remux_playlist(client: &Client, url: &str) -> HttpResponse {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let response = client.get(url).send().await.expect("请求");
        if response.status() == StatusCode::OK || Instant::now() > deadline {
            return response;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn remux_segments_continuous_ts_and_serves_disguised_slices() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"rx","name":"Remux 组","mode":"remux","access":"open","channels":[{"id":"c1","name":"连续流","url":"{upstream}/live.ts"}]}]}"#
    )
    .await;

    // 首次请求一定在会话创建前 → 503 预热。
    let first = fixture
        .client
        .get(format!(
            "{}/api/play/rx/c1.m3u8?token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("请求");
    assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        first
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        Some("2")
    );
    assert_eq!(first.text().await.expect("正文"), "remux warming up");

    let response = wait_remux_playlist(
        &fixture.client,
        &format!(
            "{}/api/play/rx/c1.m3u8?token={}",
            fixture.base, fixture.token
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("正文");
    assert!(body.contains("#EXT-X-TARGETDURATION:5"));
    let segments = media_lines(&body);
    assert!(!segments.is_empty());
    assert!(segments[0].starts_with("/media/rx/c1/seg_"));

    let response = fixture
        .client
        .get(format!("{}{}", fixture.base, segments[0]))
        .send()
        .await
        .expect("请求切片");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "content-type").starts_with("image/"),
        "切片应伪装为图片"
    );
    assert_eq!(header(&response, "cache-control"), "public, max-age=30");
}

#[tokio::test]
async fn schedule_crud_and_livestream_toggle() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let post = |path: &str, body: serde_json::Value| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("authorization", auth.clone())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let task = serde_json::json!({
        "name": "测试录制",
        "group_id": "pg",
        "channel_id": "c1",
        "start_time": "2099-01-01T00:00:00",
        "end_time": "2099-01-01T00:10:00",
        "format": "mkv"
    });
    let response = post("/api/panel/schedule", task).await.expect("新增");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], true);
    let id = body["id"].as_str().expect("id").to_string();

    let list: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/schedule", fixture.base))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("列表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(list.as_array().map(Vec::len), Some(1));
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["status"], "pending");

    let response = fixture
        .client
        .put(format!("{}/api/panel/schedule/0", fixture.base))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(serde_json::json!({ "name": "改名任务" }).to_string())
        .send()
        .await
        .expect("更新");
    assert_eq!(response.status(), StatusCode::OK);

    let response = post("/api/panel/schedule/0/stop", serde_json::json!({}))
        .await
        .expect("停止");
    assert_eq!(response.status(), StatusCode::OK);

    // 未知频道 → 404。
    let bad = serde_json::json!({
        "name": "x", "group_id": "pg", "channel_id": "none",
        "start_time": "2099-01-01T00:00:00", "end_time": "2099-01-01T00:10:00"
    });
    assert_eq!(
        post("/api/panel/schedule", bad)
            .await
            .expect("新增")
            .status(),
        StatusCode::NOT_FOUND
    );

    let response = fixture
        .client
        .delete(format!("{}/api/panel/schedule/0", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("删除");
    assert_eq!(response.status(), StatusCode::OK);

    // 直播开关：改写频道 livestream。
    let response = post("/api/panel/livestream/pg/c1/start", serde_json::json!({}))
        .await
        .expect("点亮");
    assert_eq!(response.status(), StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/livestream", fixture.base))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("列表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(list["count"], 1);

    let response = post("/api/panel/livestream/pg/c1/stop", serde_json::json!({}))
        .await
        .expect("熄灭");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn epg_script_source_runs_python_and_merges_output() {
    let fixture = fixture_with(true).await;
    for source in fixture.state.epg_store.sources() {
        fixture
            .state
            .epg_store
            .delete_source(&source.id)
            .expect("删默认源");
    }
    fixture
        .state
        .epg_store
        .save_source(tv_buddy::epg_store::Source {
            name: "脚本源".into(),
            kind: "script".into(),
            enabled: true,
            script: "gen.py".into(),
            timeout_secs: 30,
            ..Default::default()
        })
        .expect("建脚本源");

    let scripts = fixture.dir.join("cache/epg/scripts");
    std::fs::create_dir_all(&scripts).expect("建脚本目录");
    std::fs::write(
        scripts.join("gen.py"),
        r#"import datetime
now = datetime.datetime.now(datetime.timezone.utc)
fmt = "%Y%m%d%H%M%S +0000"
start = (now - datetime.timedelta(minutes=5)).strftime(fmt)
end = (now + datetime.timedelta(minutes=30)).strftime(fmt)
print(f'''<?xml version="1.0" encoding="UTF-8"?>
<tv>
<channel id="s2"><display-name>媒体清单频道</display-name></channel>
<programme start="{start}" stop="{end}" channel="s2"><title>脚本节目</title></programme>
</tv>''')
"#,
    )
    .expect("写脚本");

    let summary = epg::refresh(&fixture.state).await.expect("采集应成功");
    assert!(summary.channels >= 1, "两个源都应匹配到本地频道");
    let response = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("正文");
    assert!(body.contains("脚本节目"), "脚本源输出应合并进节目单");
}

#[tokio::test]
async fn epg_script_source_reports_missing_script() {
    let fixture = fixture_with(true).await;
    for source in fixture.state.epg_store.sources() {
        fixture
            .state
            .epg_store
            .delete_source(&source.id)
            .expect("删默认源");
    }
    fixture
        .state
        .epg_store
        .save_source(tv_buddy::epg_store::Source {
            name: "缺失脚本".into(),
            kind: "script".into(),
            enabled: true,
            script: "missing.py".into(),
            ..Default::default()
        })
        .expect("建脚本源");

    let error = epg::refresh(&fixture.state).await.expect_err("应失败");
    assert!(
        format!("{error:#}").contains("脚本不存在"),
        "应报告脚本缺失：{error:#}"
    );
}

#[tokio::test]
async fn dash_schedule_rejects_static_mpd() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"rgd","name":"DASH 录制组","mode":"dash","access":"open","format":"mpd","channels":[{"id":"c1","name":"静态 DASH","url":"{upstream}/dash/base.mpd"}]}]}"#
    )
    .await;
    let session = login(&fixture).await;
    let now = tv_buddy::schedule::now_epoch();
    let task = serde_json::json!({
        "name": "静态 DASH",
        "group_id": "rgd",
        "channel_id": "c1",
        "start_time": tv_buddy::schedule::format_local(now - 2, 8),
        "end_time": tv_buddy::schedule::format_local(now + 8, 8),
        "format": "mkv"
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/schedule", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .header("content-type", "application/json")
        .body(task.to_string())
        .send()
        .await
        .expect("新增");
    assert_eq!(response.status(), StatusCode::OK);
    tv_buddy::schedule::spawn(fixture.state.clone());

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let list: serde_json::Value = serde_json::from_str(
            &fixture
                .client
                .get(format!("{}/api/panel/schedule", fixture.base))
                .header("authorization", format!("Bearer {session}"))
                .send()
                .await
                .expect("列表")
                .text()
                .await
                .expect("正文"),
        )
        .expect("JSON");
        let task = &list[0];
        if task["status"] == "failed" {
            assert_eq!(task["error"], "录制区间内无可用切片");
            return;
        }
        assert_ne!(task["status"], "finished", "静态 MPD 不应录制成功");
        assert!(Instant::now() < deadline, "等待录制失败超时: {task}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn schedule_from_epg_batch_creates_tasks_and_reports_failures() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let response = fixture
        .client
        .post(format!("{}/api/panel/schedule/from-epg", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "items": [
                    {
                        "name": "EPG 任务", "group_id": "pg", "channel_id": "c1",
                        "start_time": "2099-01-01T00:00:00", "end_time": "2099-01-01T00:30:00",
                        "format": "mkv"
                    },
                    {
                        "name": "坏任务", "group_id": "pg", "channel_id": "none",
                        "start_time": "2099-01-01T00:00:00", "end_time": "2099-01-01T00:30:00"
                    }
                ]
            })
            .to_string(),
        )
        .send()
        .await
        .expect("批量新增");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], false);
    assert_eq!(body["created"], 1);
    assert_eq!(body["failed"][0]["error"], "Channel not found");

    let response = fixture
        .client
        .delete(format!("{}/api/panel/schedule/0", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("清理");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn subtitle_translate_endpoints_report_missing_engine() {
    // EPG 翻译端点受 `epg.enabled` 控制，打开 EPG 再测。
    let fixture = fixture_with(true).await;
    let auth = format!("Bearer {}", login(&fixture).await);

    // 未登录 → 401。
    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/mtran/test", fixture.base))
        .header("content-type", "application/json")
        .body(serde_json::json!({ "text": "hello" }).to_string())
        .send()
        .await
        .expect("自检");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/mtran/test", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "text": "hello" }).to_string())
        .send()
        .await
        .expect("自检");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert!(body["error"]
        .as_str()
        .unwrap_or("")
        .contains("MTranServer 地址"));

    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/subtitle/translate/clear",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("清空");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], true);

    let response = fixture
        .client
        .get(format!("{}/api/panel/epg/translate/status", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("状态");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["enabled"], false);

    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/epg/translate/clear-engine",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("清空引擎");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn subtitle_mtran_reports_connection_failure_when_configured() {
    let fixture =
        fixture_with_extra(r#"{"subtitle":{"translate":{"url":"http://127.0.0.1:9"}}}"#).await;
    let auth = format!("Bearer {}", login(&fixture).await);

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/mtran/test", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "text": "hello" }).to_string())
        .send()
        .await
        .expect("自检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], false);
    assert_eq!(body["targets"][0]["code"], "zh-Hans");
    assert!(body["targets"][0]["error"]
        .as_str()
        .unwrap_or("")
        .starts_with("请求失败"));
}

#[tokio::test]
async fn timeshift_buffers_livestream_and_serves_vod_playlist() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"ts","name":"回看组","mode":"proxy","access":"open","channels":[{"id":"c1","name":"回看频道","url":"{upstream}/live.m3u8","livestream":true,"timeshift_hours":4}]}]}"#
    )
    .await;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟")
        .as_secs() as i64;
    let url = format!(
        "{}/api/play/ts/c1.m3u8?start={}&end={}&token={}",
        fixture.base,
        now - 60,
        now + 60,
        fixture.token
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut body;
    loop {
        let response = fixture.client.get(&url).send().await.expect("回看请求");
        assert_eq!(response.status(), StatusCode::OK);
        body = response.text().await.expect("正文");
        if body.contains("#EXT-X-PLAYLIST-TYPE:VOD") || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        body.contains("#EXT-X-PLAYLIST-TYPE:VOD"),
        "应产出 VOD 清单：{body}"
    );
    assert!(body.contains("#EXT-X-ENDLIST"));
    assert!(body.contains("#EXT-X-TARGETDURATION:4"));
    let segment = body
        .lines()
        .find(|line| line.starts_with("/media/ts/c1/timeshift/"))
        .expect("回看切片路径")
        .to_string();
    assert!(segment.len() > "/media/ts/c1/timeshift/".len());

    let response = fixture
        .client
        .get(format!("{}{}", fixture.base, segment))
        .send()
        .await
        .expect("回看切片");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), "private, max-age=3600");
    assert!(header(&response, "content-type").starts_with("image/"));

    // 越界 → 落回实时清单。
    let response = fixture
        .client
        .get(format!(
            "{}/api/play/ts/c1.m3u8?start=0&end=60&token={}",
            fixture.base, fixture.token
        ))
        .send()
        .await
        .expect("越界请求");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("正文");
    assert!(
        !body.contains("#EXT-X-PLAYLIST-TYPE:VOD"),
        "越界应落回实时：{body}"
    );
}

/// 频道级模式覆盖成 redirect 后，已预热的回看会话仍须校验签名。
#[tokio::test]
async fn signature_gates_local_timeshift_after_mode_override() {
    let fixture = fixture_with_extra_and_auth(
        r#"{"groups":[{"id":"tsr","name":"回看覆盖","mode":"proxy","access":"open","channels":[{"id":"c1","name":"回看频道","url":"{upstream}/live.m3u8","mode":"redirect","livestream":true,"timeshift_hours":4}]}]}"#,
        r#"{"slice_sign_enabled": true}"#,
    )
    .await;
    fixture
        .state
        .timeshift
        .ensure(&fixture.state, "tsr", "c1")
        .expect("回看会话");

    let deadline = Instant::now() + Duration::from_secs(15);
    while fixture.state.timeshift.count("tsr", "c1") == 0 {
        assert!(Instant::now() < deadline, "回看缓冲应有切片");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟")
        .as_secs() as i64;
    let body = fixture
        .state
        .timeshift
        .playlist(&fixture.state, "tsr", "c1", now - 60, now + 60)
        .expect("回看清单");
    let segment = body
        .lines()
        .find(|line| line.contains("/timeshift/"))
        .expect("回看切片");
    let name = segment.rsplit('/').next().expect("切片名");

    let response = fixture
        .client
        .get(format!("{}/media/tsr/c1/timeshift/{name}", fixture.base))
        .send()
        .await
        .expect("无签名回看切片");
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header(&response, "location"),
        "http://placeholder.test/Failure.mp4"
    );
}

#[tokio::test]
async fn playlist_config_roundtrip_and_validation() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let response = fixture
        .client
        .get(format!("{}/api/panel/playlist", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("读取");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["merge_position"], "bottom");

    let cfg = serde_json::json!({
        "merge_ttl_secs": 120,
        "merge_position": "top",
        "global_exclude": ["购物"],
        "sources": [{
            "id": "",
            "name": "上游",
            "url": format!("{}/extra.m3u8", fixture.upstream),
            "enabled": true,
            "ttl_secs": 30,
            "group_map": { "远端组": "映射组" },
            "group_mode": "map",
            "merge_group": "",
            "unlisted_groups": "keep",
            "include": [],
            "exclude": []
        }]
    });
    let response = fixture
        .client
        .put(format!("{}/api/panel/playlist", fixture.base))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(cfg.to_string())
        .send()
        .await
        .expect("保存");
    assert_eq!(response.status(), StatusCode::OK);

    let response = fixture
        .client
        .get(format!("{}/api/panel/playlist", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("复核");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["merge_position"], "top");
    assert_eq!(body["merge_ttl_secs"], 120);
    assert_eq!(body["sources"][0]["name"], "上游");
    assert!(!body["sources"][0]["id"].as_str().unwrap_or("").is_empty());
    assert_eq!(body["sources"][0]["ttl_secs"], 30);
    assert_eq!(body["sources"][0]["group_mode"], "map");
    assert_eq!(body["sources"][0]["group_map"]["远端组"], "映射组");
    assert_eq!(body["sources"][0]["unlisted_groups"], "keep");

    let bad = serde_json::json!({
        "merge_ttl_secs": 60, "merge_position": "bottom",
        "global_exclude": [],
        "sources": [{ "id": "x", "name": "坏", "url": "ftp://x", "enabled": true }]
    });
    let response = fixture
        .client
        .put(format!("{}/api/panel/playlist", fixture.base))
        .header("authorization", auth)
        .header("content-type", "application/json")
        .body(bad.to_string())
        .send()
        .await
        .expect("坏配置");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn subtitle_translation_engine_translates_and_caches() {
    let extra =
        r#"{"subtitle":{"translate":{"enabled":true,"url":"{upstream}","target":"zh-cn"}}}"#;
    let fixture = fixture_with_all(false, extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let directory = fixture.dir.join("cache/subtitles");
    std::fs::create_dir_all(&directory).expect("字幕目录");
    std::fs::write(
        directory.join("demo.srt"),
        "1\n00:00:01,000 --> 00:00:03,000\nHello\nWorld\n\n2\n00:00:04,000 --> 00:00:05,000\nHello\n",
    )
    .expect("写字幕");

    let response = fixture
        .client
        .get(format!(
            "{}/api/panel/subtitle/translate/status",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("状态");
    assert_eq!(response.status(), StatusCode::OK);
    let status: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(status["enabled"], true);
    assert_eq!(status["engine"], "mtran");
    assert_eq!(status["targets"][0], "zh-cn");

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/translate", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "file": "demo.srt" }).to_string())
        .send()
        .await
        .expect("翻译");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["cached"], false);
    assert_eq!(body["format"], "srt");
    assert_eq!(body["lines"], 2);
    let download = body["download"].as_str().expect("下载地址").to_string();

    let text = fixture
        .client
        .get(format!("{}{download}", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("下载")
        .text()
        .await
        .expect("正文");
    assert!(
        text.contains(
            "00:00:01,000 --> 00:00:03,000\n[zh-cn]译:Hello\nHello\n[zh-cn]译:World\nWorld\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("2\n00:00:04,000 --> 00:00:05,000\n[zh-cn]译:Hello\nHello\n"),
        "{text}"
    );

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/translate", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "file": "demo.srt" }).to_string())
        .send()
        .await
        .expect("再次翻译");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["cached"], true);
}

#[tokio::test]
async fn subtitle_translation_accepts_mtran_v5_and_token() {
    let extra = r#"{"subtitle":{"translate":{"enabled":true,"url":"{upstream}/v5","token":"demo-token","target":"zh-cn"}}}"#;
    let fixture = fixture_with_all(false, extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let directory = fixture.dir.join("cache/subtitles");
    std::fs::create_dir_all(&directory).expect("字幕目录");
    std::fs::write(
        directory.join("v5.srt"),
        "1\n00:00:01,000 --> 00:00:03,000\nHello\n",
    )
    .expect("写字幕");

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/translate", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "file": "v5.srt" }).to_string())
        .send()
        .await
        .expect("翻译");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    let download = body["download"].as_str().expect("下载地址").to_string();
    let text = fixture
        .client
        .get(format!("{}{download}", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("下载")
        .text()
        .await
        .expect("正文");
    assert!(text.contains("[zh-cn]译:Hello"), "{text}");

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/mtran/test", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "text": "Hello" }).to_string())
        .send()
        .await
        .expect("自检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], true);
    assert_eq!(body["result"], "[zh-cn]译:Hello");
}

#[tokio::test]
async fn subtitle_mtran_falls_back_to_single_endpoint() {
    let fixture =
        fixture_with_extra(r#"{"subtitle":{"translate":{"url":"{upstream}/single"}}}"#).await;
    let auth = format!("Bearer {}", login(&fixture).await);

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/mtran/test", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "text": "Hello" }).to_string())
        .send()
        .await
        .expect("自检");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], true);
    assert_eq!(body["result"], "[zh-cn]译:Hello");
}

#[tokio::test]
async fn subtitle_translation_converts_ass_to_vtt() {
    let extra =
        r#"{"subtitle":{"translate":{"enabled":true,"url":"{upstream}","target":"zh-cn"}}}"#;
    let fixture = fixture_with_all(false, extra).await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let directory = fixture.dir.join("cache/subtitles");
    std::fs::create_dir_all(&directory).expect("字幕目录");
    std::fs::write(
        directory.join("demo.ass"),
        "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\i1}Hello\\NWorld\n",
    )
    .expect("写字幕");

    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/translate", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "file": "demo.ass" }).to_string())
        .send()
        .await
        .expect("翻译");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["format"], "vtt");
    let download = body["download"].as_str().expect("下载地址").to_string();
    let text = fixture
        .client
        .get(format!("{}{download}", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("下载")
        .text()
        .await
        .expect("正文");
    assert!(text.starts_with("WEBVTT\n\n"), "{text}");
    assert!(
        text.contains(
            "00:00:01.000 --> 00:00:03.500\n[zh-cn]译:Hello\nHello\n[zh-cn]译:World\nWorld\n"
        ),
        "{text}"
    );
    assert!(!text.contains("{\\i1}"), "{text}");
}

#[tokio::test]
async fn subtitle_translation_requires_engine_config() {
    let fixture = fixture().await;
    let auth = format!("Bearer {}", login(&fixture).await);
    let response = fixture
        .client
        .post(format!("{}/api/panel/subtitle/translate", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "file": "demo.srt" }).to_string())
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn epg_translate_endpoints_report_unconfigured_engine() {
    // 翻译端点受 `epg.enabled` 控制。
    let fixture = fixture_with(true).await;
    let auth = login(&fixture).await;

    let response = fixture
        .client
        .get(format!("{}/api/panel/epg/translate/models", fixture.base))
        .header("authorization", format!("Bearer {auth}"))
        .send()
        .await
        .expect("模型");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["models"].as_array().map(Vec::len), Some(0));

    for path in [
        "/api/panel/epg/translate/run",
        "/api/panel/epg/translate/probe",
    ] {
        let response = fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("authorization", format!("Bearer {auth}"))
            .header("content-type", "application/json")
            .body(serde_json::json!({ "text": "hello" }).to_string())
            .send()
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }

    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/epg/translate/mtran/test",
            fixture.base
        ))
        .header("authorization", format!("Bearer {auth}"))
        .header("content-type", "application/json")
        .body(serde_json::json!({ "text": "hello" }).to_string())
        .send()
        .await
        .expect("自检");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/translate/clear", fixture.base))
        .header("authorization", format!("Bearer {auth}"))
        .send()
        .await
        .expect("清空");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], true);
}

#[tokio::test]
async fn epg_translation_engine_appends_target_texts_and_reuses_cache() {
    let extra = r#"{"epg":{"translate":{"enabled":true,"url":"{upstream}","target":"zh-cn","source":"auto"}}}"#;
    let fixture = fixture_with_all(true, extra).await;
    let auth = login(&fixture).await;

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/refresh", fixture.base))
        .header("authorization", format!("Bearer {auth}"))
        .send()
        .await
        .expect("采集");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert!(
        body["translated"].as_u64().unwrap_or(0) > 0,
        "应写入译文：{body}"
    );

    let xml = fixture
        .client
        .get(format!("{}/sub/{}/epg.xml", fixture.base, fixture.token))
        .send()
        .await
        .expect("取节目单")
        .text()
        .await
        .expect("正文");
    assert!(
        xml.contains(r#"<title lang="zh-cn">[zh-cn]译:新闻</title>"#),
        "{xml}"
    );
    assert!(
        xml.contains(r#"<desc lang="zh-cn">[zh-cn]译:早间新闻</desc>"#),
        "{xml}"
    );

    let cache = fixture.dir.join("cache/epg/.translate/cache.json");
    let entries: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cache).expect("缓存文件")).expect("JSON");
    assert_eq!(entries.as_object().map(|map| map.len()), Some(2));

    let response = fixture
        .client
        .post(format!("{}/api/panel/epg/translate/run", fixture.base))
        .header("authorization", format!("Bearer {auth}"))
        .send()
        .await
        .expect("翻译");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], true);
    assert!(body["translated"].as_u64().unwrap_or(0) > 0);
}

#[tokio::test]
async fn logo_animate_generates_animated_webp() {
    let fixture = fixture().await;
    let token = login(&fixture).await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/upload", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(
            serde_json::json!({
                "items": [{ "name": "anim.png", "data": format!("data:image/png;base64,{png}") }]
            })
            .to_string(),
        )
        .send()
        .await
        .expect("上传");
    assert_eq!(response.status(), StatusCode::OK);

    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/animate", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(
            serde_json::json!({
                "file": "anim.png",
                "effect": "spot",
                "quality": "80"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("动效");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    assert_eq!(body["ok"], true);
    assert_eq!(body["frames"], 10);
    assert_eq!(body["total_ms"], 2_220);
    assert!(body["bytes_after"].as_u64().unwrap_or(0) > 0);

    let bytes = std::fs::read(fixture.dir.join("cache/logos/anim.png")).expect("读动图");
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WEBP");
    assert!(bytes.windows(4).any(|window| window == b"VP8X"));
    assert!(bytes.windows(4).any(|window| window == b"ANIM"));
    assert_eq!(
        bytes.windows(4).filter(|window| *window == b"ANMF").count(),
        10
    );
    assert!(fixture.dir.join("cache/logos/.orig/anim.png").is_file());

    let response = fixture
        .client
        .get(format!("{}/api/panel/logo/list", fixture.base))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("列表");
    let list: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("正文")).expect("JSON");
    let item = list["logos"]
        .as_array()
        .expect("logos")
        .iter()
        .find(|item| item["file"] == "anim.png")
        .expect("应列出动图");
    assert_eq!(item["animated"], false);
    assert_eq!(item["has_original"], true);

    let response = fixture
        .client
        .get(format!("{}/static/logo/anim.png", fixture.base))
        .send()
        .await
        .expect("取动图");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/png")
    );
    let served = response.bytes().await.expect("动图字节");
    assert_eq!(&served[..4], b"RIFF");

    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/animate", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(
            serde_json::json!({
                "file": "anim.png",
                "effect": "spot",
                "quality": "80"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("再次动效");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let webp = "UklGRhwAAABXRUJQVlA4TA8AAAAvAUAAAAcQ/Y/+ByKi/wEA";
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/upload", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(
            serde_json::json!({
                "items": [{ "name": "anim.webp", "data": format!("data:image/webp;base64,{webp}") }]
            })
            .to_string(),
        )
        .send()
        .await
        .expect("上传 WebP");
    assert_eq!(response.status(), StatusCode::OK);
    let response = fixture
        .client
        .post(format!("{}/api/panel/logo/animate", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(
            serde_json::json!({
                "file": "anim.webp",
                "effect": "breathe",
                "quality": "80"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("WebP 动效");
    assert_eq!(response.status(), StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/logo/list", fixture.base))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("列表")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    let item = list["logos"]
        .as_array()
        .expect("logos")
        .iter()
        .find(|item| item["file"] == "anim.webp")
        .expect("应列出 WebP");
    assert_eq!(item["animated"], true);
    let response = fixture
        .client
        .get(format!("{}/static/logo/anim.webp", fixture.base))
        .send()
        .await
        .expect("取 WebP");
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/webp")
    );
}

// ---------------------------------------------------------------------------
// 低配置优化（`docs/design/06-low-spec-optimization.md`）
// ---------------------------------------------------------------------------

/// T2：分组级关闭预取、频道级重新打开。
const PREFETCH_SECTION: &str = r#"{"groups":[{"id":"npf","name":"关闭预取组","mode":"proxy","access":"open","prefetch":{"enabled":false},"channels":[{"id":"c1","name":"关闭预取频道","url":"{upstream}/live.m3u8"}]},{"id":"npfc","name":"频道重开组","mode":"proxy","access":"open","prefetch":{"enabled":false},"channels":[{"id":"c1","name":"频道重开频道","url":"{upstream}/live.m3u8","prefetch":{"enabled":true}}]}]}"#;

/// T4：`[cdn]` 打开（其余取默认值）。
const CDN_AUTO: &str = r#"{"cdn":{"enabled":true}}"#;

/// 数 `<cache>/seg_bytes` 下属于该分组的切片文件；最多等 1 秒。
///
/// 预取是后台任务，命中即早退；关闭预取的分组返回 0。
async fn cached_segment_files(fixture: &Fixture, gid: &str) -> usize {
    let dir = fixture.dir.join("cache/seg_bytes");
    let prefix = format!("{gid}_");
    for _ in 0..40 {
        let count = std::fs::read_dir(&dir)
            .map(|read| {
                read.filter_map(Result::ok)
                    .filter(|item| item.file_type().map(|kind| kind.is_file()).unwrap_or(false))
                    .filter(|item| item.file_name().to_string_lossy().starts_with(&prefix))
                    .count()
            })
            .unwrap_or(0);
        if count > 0 {
            return count;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    0
}

/// 取媒体清单里第 `index` 个切片的本地路径。
///
/// 用尾片（`index = 1`）避开预取：默认 `skip_tail = 1` 不预取最后一片，
/// 所以第一次请求一定走上游路径（`first = true`），第二次才走磁盘命中。
fn segment_path(body: &str, base: &str, index: usize) -> String {
    media_lines(body)[index]
        .strip_prefix(base)
        .unwrap_or(media_lines(body)[index])
        .to_string()
}

#[tokio::test]
async fn prefetch_disabled_group_skips_segments() {
    let fixture = fixture_with_extra(PREFETCH_SECTION).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/npf/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.expect("读正文");
    assert_eq!(
        cached_segment_files(&fixture, "npf").await,
        0,
        "分组关闭预取后不应落盘"
    );
}

#[tokio::test]
async fn prefetch_channel_reenables_disabled_group() {
    let fixture = fixture_with_extra(PREFETCH_SECTION).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/npfc/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.expect("读正文");
    assert!(
        cached_segment_files(&fixture, "npfc").await >= 1,
        "频道级开启后应覆盖分组的关闭"
    );
}

#[tokio::test]
async fn cdn_explicit_ttl_wins() {
    let fixture =
        fixture_with_extra(r#"{"cache":{"ttl":{"segment_secs":777}},"cdn":{"enabled":true}}"#)
            .await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 1);
    let response = fetch(&fixture, &path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), "public, max-age=777");
}

#[tokio::test]
async fn manual_ttl_applies_when_cdn_disabled() {
    let fixture = fixture_with_extra(r#"{"cache":{"ttl":{"segment_secs":777}}}"#).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 1);
    let response = fetch(&fixture, &path).await;
    assert_eq!(header(&response, "cache-control"), "public, max-age=777");
}

#[tokio::test]
async fn cdn_auto_ttl_uses_measurement() {
    let fixture = fixture_with_extra(CDN_AUTO).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    // 清单解析即完成一次被动实测：T=4、N=2、W=8 → ceil60(16) = 60 → 下限 300。
    assert_eq!(fixture.state.estimate.ttl_secs(), Some(300));
    let path = segment_path(&body, &fixture.base, 1);
    let response = fetch(&fixture, &path).await;
    assert_eq!(header(&response, "cache-control"), "public, max-age=300");
}

#[tokio::test]
async fn cdn_shared_cache_hits_makes_hit_public() {
    let fixture = fixture_with_extra(r#"{"cdn":{"enabled":true,"shared_cache_hits":true}}"#).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 1);
    let response = fetch(&fixture, &path).await;
    assert_eq!(header(&response, "cache-control"), "public, max-age=300");
    // 读完正文，确保切片已落盘，第二次才是真正的磁盘命中。
    assert_eq!(response.bytes().await.expect("读字节").as_ref(), SEGMENT);
    // 第二次是磁盘命中路径：默认 `private`，开了共享缓存后应为 `public`。
    let response = fetch(&fixture, &path).await;
    assert_eq!(header(&response, "cache-control"), "public, max-age=300");
}

#[tokio::test]
async fn cdn_public_base_overrides_host() {
    let fixture =
        fixture_with_extra(r#"{"cdn":{"enabled":true,"public_base":"https://cdn.example"}}"#).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    for url in media_lines(&body) {
        assert!(url.starts_with("https://cdn.example/media/pg/c1/"), "{url}");
    }
    let response = fetch(
        &fixture,
        &format!("/api/play/pm/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    assert!(
        body.contains("https://cdn.example/api/play/pm/c1/video/index.txt"),
        "{body}"
    );
}

#[tokio::test]
async fn cdn_empty_body_becomes_502() {
    let fixture = fixture_with_extra(CDN_AUTO).await;
    let response = fetch(
        &fixture,
        &format!("/api/play/badseg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 0);
    let response = fetch(&fixture, &path).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(header(&response, "cache-control"), "no-store");
    assert!(response.bytes().await.expect("读字节").is_empty());
}

#[tokio::test]
async fn cdn_dont_cache_empty_keeps_200() {
    // `empty_status = 0` 不是错误码 → 退回「200 空体 + no-store」。
    let fixture =
        fixture_with_extra(r#"{"cdn":{"enabled":true,"empty_status":0,"dont_cache_empty":true}}"#)
            .await;
    let response = fetch(
        &fixture,
        &format!("/api/play/badseg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 0);
    let response = fetch(&fixture, &path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), "no-store");
    assert!(response.bytes().await.expect("读字节").is_empty());
}

#[tokio::test]
async fn cdn_disabled_uses_default_headers() {
    let fixture = fixture().await;
    let response = fetch(
        &fixture,
        &format!("/api/play/pg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 1);
    let response = fetch(&fixture, &path).await;
    assert_eq!(header(&response, "cache-control"), "public, max-age=300");
    // 必须把正文读完：切片是边转发边写缓存，写盘在流结束之后。
    // 丢掉响应会取消流、不落盘，下一次请求就仍走上游（CI 上偶发）。
    assert_eq!(response.bytes().await.expect("读字节").as_ref(), SEGMENT);
    let response = fetch(&fixture, &path).await;
    assert_eq!(
        header(&response, "cache-control"),
        "private, max-age=300",
        "`[cdn]` 默认关闭时命中路径仍为 private"
    );
    // 空体仍是 200（默认行为）。
    let response = fetch(
        &fixture,
        &format!("/api/play/badseg/c1.m3u8?token={}", fixture.token),
    )
    .await;
    let body = response.text().await.expect("读正文");
    let path = segment_path(&body, &fixture.base, 0);
    let response = fetch(&fixture, &path).await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// 按给定 JSON 起夹具（`{dir}` 会被替换成临时目录）。
async fn fixture_from_json(body: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("tv-buddy-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let body = body.replace("{dir}", &dir.display().to_string());
    let cfg: config::Config = serde_json::from_str(&body).expect("解析配置");
    config::validate(&cfg).expect("校验配置");
    let db_path = dir.join("tv-buddy.db");
    let state =
        Arc::new(AppState::new(db_path, cfg, Arc::new(RingBuffer::default())).expect("建状态"));
    // 契约测试固定用 admin/admin 登录。
    tv_buddy::users::ensure_admin(&state.users, "admin").expect("初始管理员");
    let base = serve(http::router(state.clone())).await;
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("建客户端");
    wait_ready(&client, &base).await;
    Fixture {
        dir,
        base,
        upstream: String::new(),
        token: String::new(),
        user_token: String::new(),
        client,
        state,
    }
}

/// 伪上游：只有 `live.m3u8` 与 `seg1.ts` 存在，其余 404。
async fn serve_live() -> String {
    serve(
        Router::new()
            .route(
                "/live.m3u8",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        LIVE,
                    )
                }),
            )
            .route(
                "/seg1.ts",
                get(|| async { ([(header::CONTENT_TYPE, "video/mp2t")], SEGMENT) }),
            ),
    )
    .await
}

async fn estimate(session: &str, base: &str) -> HttpResponse {
    Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .expect("建客户端")
        .post(format!("{base}/api/panel/cdn/estimate"))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("估算请求")
}

/// 「立即估算」在服务端全进程串行（并发的第二个请求拿 409），
/// 所以这几个测试之间也要排队，否则会互相撞锁。
static ESTIMATE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn estimate_returns_recommendation() {
    let _serial = ESTIMATE_TESTS.lock().await;
    let upstream = serve_live().await;
    let fixture = fixture_from_json(&format!(
        r#"{{
    "server": {{
        "bind": "127.0.0.1:0",
        "log_level": "error"
    }},
    "cache": {{
        "disk_path": "{{dir}}/cache"
    }},
    "cdn": {{
        "enabled": true
    }},
    "groups": [
        {{
            "id": "e1",
            "name": "估算一",
            "mode": "proxy",
            "access": "public",
            "channels": [
                {{
                    "id": "c1",
                    "name": "估算频道一",
                    "url": "{upstream}/live.m3u8"
                }}
            ]
        }},
        {{
            "id": "e2",
            "name": "估算二",
            "mode": "proxy",
            "access": "public",
            "channels": [
                {{
                    "id": "c1",
                    "name": "估算频道二",
                    "url": "{upstream}/live.m3u8"
                }}
            ]
        }}
    ]
}}"#
    ))
    .await;
    let session = login(&fixture).await;
    let response = estimate(&session, &fixture.base).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["groups"], 2, "{body}");
    assert_eq!(body["failed"].as_array().map(Vec::len), Some(0), "{body}");
    assert_eq!(body["recommend"]["ttl_secs"], 300, "{body}");
    assert_eq!(body["recommend"]["ttl_source"], "measured", "{body}");
    assert!(body["recommend"]["disk_cap_mb"].is_u64(), "{body}");
}

#[tokio::test]
async fn estimate_all_failed_is_not_500() {
    let _serial = ESTIMATE_TESTS.lock().await;
    // 上游只有 `live.m3u8`；频道指向不存在的路径 → 全部失败，但仍返回 200。
    let upstream = serve_live().await;
    let fixture = fixture_from_json(&format!(
        r#"{{
    "server": {{
        "bind": "127.0.0.1:0",
        "log_level": "error"
    }},
    "cache": {{
        "disk_path": "{{dir}}/cache"
    }},
    "cdn": {{
        "enabled": true
    }},
    "groups": [
        {{
            "id": "e1",
            "name": "估算一",
            "mode": "proxy",
            "access": "public",
            "channels": [
                {{
                    "id": "c1",
                    "name": "估算频道一",
                    "url": "{upstream}/missing.m3u8"
                }}
            ]
        }},
        {{
            "id": "e2",
            "name": "估算二",
            "mode": "proxy",
            "access": "public",
            "channels": [
                {{
                    "id": "c1",
                    "name": "估算频道二",
                    "url": "{upstream}/missing.m3u8"
                }}
            ]
        }}
    ]
}}"#
    ))
    .await;
    let session = login(&fixture).await;
    let response = estimate(&session, &fixture.base).await;
    assert_eq!(response.status(), StatusCode::OK, "全失败不应报 5xx");
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["groups"], 0, "{body}");
    assert_eq!(body["failed"].as_array().map(Vec::len), Some(2), "{body}");
    assert_eq!(body["recommend"]["ttl_secs"], 600, "回退 TTL");
    assert_eq!(body["recommend"]["ttl_source"], "fallback", "{body}");
}

#[tokio::test]
async fn estimate_skips_archived_groups() {
    let _serial = ESTIMATE_TESTS.lock().await;
    // 归档组放最前且指向 404：若被探测，`failed` 里就会出现它。
    let upstream = serve_live().await;
    let fixture = fixture_from_json(&format!(
        r#"{{
    "server": {{
        "bind": "127.0.0.1:0",
        "log_level": "error"
    }},
    "cache": {{
        "disk_path": "{{dir}}/cache"
    }},
    "cdn": {{
        "enabled": true
    }},
    "groups": [
        {{
            "id": "arch",
            "name": "归档组",
            "mode": "proxy",
            "access": "archived",
            "channels": [
                {{
                    "id": "c1",
                    "name": "归档频道",
                    "url": "{upstream}/missing.m3u8"
                }}
            ]
        }},
        {{
            "id": "e1",
            "name": "估算一",
            "mode": "proxy",
            "access": "public",
            "channels": [
                {{
                    "id": "c1",
                    "name": "估算频道一",
                    "url": "{upstream}/live.m3u8"
                }}
            ]
        }},
        {{
            "id": "e2",
            "name": "估算二",
            "mode": "proxy",
            "access": "public",
            "channels": [
                {{
                    "id": "c1",
                    "name": "估算频道二",
                    "url": "{upstream}/live.m3u8"
                }}
            ]
        }},
        {{
            "id": "e3",
            "name": "估算三",
            "mode": "proxy",
            "access": "public",
            "channels": [
                {{
                    "id": "c1",
                    "name": "估算频道三",
                    "url": "{upstream}/live.m3u8"
                }}
            ]
        }}
    ]
}}"#
    ))
    .await;
    let session = login(&fixture).await;
    let response = estimate(&session, &fixture.base).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(body["groups"], 3, "归档组不占名额：{body}");
    assert_eq!(body["failed"].as_array().map(Vec::len), Some(0), "{body}");
}

#[tokio::test]
async fn cache_stats_includes_recommendation() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let response = fixture
        .client
        .get(format!("{}/api/panel/cache/stats", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("缓存统计");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    // 已有键不变。
    assert!(body.get("backend").is_none(), "单后端不再返回 backend");
    assert!(body["cdn_enabled"].is_boolean(), "{body}");
    assert!(body["entries"].is_object(), "{body}");
    assert!(body["bytes"].is_u64(), "{body}");
    assert!(body["playlist_cache_entries"].is_u64(), "{body}");
    // 新增占用字段：正文、索引与合计。
    assert!(body["segment_body_bytes"].is_u64(), "{body}");
    assert!(body["segment_index_bytes"].is_u64(), "{body}");
    assert_eq!(
        body["segment_cache_bytes"].as_u64(),
        Some(
            body["segment_body_bytes"].as_u64().unwrap()
                + body["segment_index_bytes"].as_u64().unwrap()
        )
    );
    // 新增推荐块：尚未播放 → 回退值。
    assert_eq!(body["recommend"]["ttl_secs"], 600, "{body}");
    assert_eq!(body["recommend"]["ttl_source"], "fallback", "{body}");
    assert!(body["recommend"]["disk_cap_mb"].is_u64(), "{body}");
    assert!(body["recommend"]["segment_body_bytes"].is_u64(), "{body}");
    assert_eq!(body["recommend"]["channels"], 0, "{body}");
    assert_eq!(body["recommend"]["working_channels"], 3, "{body}");
    assert!(body["recommend"]["limited_by"].is_string(), "{body}");
    assert!(
        body["recommend"]["segment_index_limit_bytes"].is_u64(),
        "{body}"
    );
    assert!(
        body["recommend"].get("seg_bytes").is_none(),
        "旧字段 seg_bytes 不再返回: {body}"
    );
}

#[tokio::test]
async fn unknown_channel_is_not_counted_as_active() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    // 未配置的频道与路径：服务照常答复，但不能进入活动频道表。
    fixture
        .client
        .get(format!("{}/media/unknown/unknown/x", fixture.base))
        .send()
        .await
        .expect("未知频道请求");

    let response = fixture
        .client
        .get(format!("{}/api/panel/cache/stats", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("缓存统计");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("读正文")).expect("解析 JSON");
    assert_eq!(
        body["recommend"]["channels"], 0,
        "未知路径不能增加活跃频道数: {body}"
    );
}

#[tokio::test]
async fn epg_config_sources_bindings_and_rules() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let client = &fixture.client;

    // 启动时已建好的源出现在列表里。
    let sources: serde_json::Value = client
        .get(format!("{}/api/panel/epg/sources", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("源列表")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析源"))
        .unwrap();
    assert_eq!(sources.as_array().map(Vec::len), Some(1));
    let source_id = sources[0]["id"].as_str().expect("源 ID").to_string();

    // 新源可写库并立即出现在列表里。
    let created: serde_json::Value = client
        .post(format!("{}/api/panel/epg/sources", fixture.base))
        .header("authorization", auth.clone())
        .body(
            serde_json::to_string(&serde_json::json!({
                "name": "第二源",
                "kind": "xml",
                "enabled": true,
                "urls": [{ "url": "http://example.invalid/epg.xml", "priority": 1 }]
            }))
            .expect("序列化源"),
        )
        .header("content-type", "application/json")
        .send()
        .await
        .expect("新增源")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析新增源"))
        .unwrap();
    assert_eq!(created["ok"], true);
    let second_id = created["source"]["id"]
        .as_str()
        .expect("新源 ID")
        .to_string();

    // 手工绑定覆盖自动匹配。
    let bound: serde_json::Value = client
        .put(format!("{}/api/panel/epg/bindings/pg/c1", fixture.base))
        .header("authorization", auth.clone())
        .body(
            serde_json::to_string(&serde_json::json!({
                "source_id": source_id,
                "raw_channel_id": "cctv1"
            }))
            .expect("序列化绑定"),
        )
        .header("content-type", "application/json")
        .send()
        .await
        .expect("绑定")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析绑定"))
        .unwrap();
    assert_eq!(bound["mapping"]["source_channel_id"], "cctv1");

    let bindings: serde_json::Value = client
        .get(format!("{}/api/panel/epg/bindings", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("绑定列表")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析绑定列表"))
        .unwrap();
    let item = &bindings["items"][0];
    assert_eq!(item["origin"], "manual");
    assert_eq!(item["raw_channel_id"], "cctv1");

    // 规则保存与预览。
    let rule_body = serde_json::json!({
        "name": "录制新闻",
        "gid": "pg",
        "cid": "c1",
        "condition": { "op": "all", "keywords": ["新闻"], "groups": [] },
        "action": "record",
        "enabled": true
    });
    let saved: serde_json::Value = client
        .post(format!("{}/api/panel/epg/rules", fixture.base))
        .header("authorization", auth.clone())
        .body(serde_json::to_string(&rule_body).expect("序列化规则"))
        .header("content-type", "application/json")
        .send()
        .await
        .expect("保存规则")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析规则"))
        .unwrap();
    assert_eq!(saved["ok"], true);
    let rule_id = saved["rule"]["id"].as_str().expect("规则 ID").to_string();

    let preview: serde_json::Value = client
        .post(format!("{}/api/panel/epg/rules/preview", fixture.base))
        .header("authorization", auth.clone())
        .body(serde_json::to_string(&rule_body).expect("序列化规则"))
        .header("content-type", "application/json")
        .send()
        .await
        .expect("预览")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析预览"))
        .unwrap();
    assert_eq!(preview["ok"], true);
    assert!(preview["total"].as_u64().unwrap_or(0) >= 1);

    let rules: serde_json::Value = client
        .get(format!("{}/api/panel/epg/rules", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("规则列表")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析规则列表"))
        .unwrap();
    assert_eq!(rules.as_array().map(Vec::len), Some(1));

    // 删除规则。
    let removed: serde_json::Value = client
        .delete(format!("{}/api/panel/epg/rules/{rule_id}", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("删除规则")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析删除"))
        .unwrap();
    assert_eq!(removed["ok"], true);

    // 删除源会清掉绑定。
    let deleted: serde_json::Value = client
        .delete(format!(
            "{}/api/panel/epg/sources/{second_id}",
            fixture.base
        ))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("删除源")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析删除源"))
        .unwrap();
    assert_eq!(deleted["ok"], true);
}

#[tokio::test]
async fn deleting_last_epg_source_clears_output() {
    let fixture = fixture_with(true).await;
    epg::refresh(&fixture.state).await.expect("采集应成功");
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let sources: serde_json::Value = fixture
        .client
        .get(format!("{}/api/panel/epg/sources", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("源列表")
        .text()
        .await
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).expect("解析源"))
        .unwrap();
    let id = sources[0]["id"].as_str().expect("源 ID").to_string();
    let response = fixture
        .client
        .delete(format!("{}/api/panel/epg/sources/{id}", fixture.base))
        .header("authorization", auth)
        .send()
        .await
        .expect("删除源");
    assert_eq!(response.status(), StatusCode::OK);

    // 没有源后旧节目单必须失效，不能继续下发。
    let response = fetch(&fixture, &fixture.sub(&fixture.token, "epg.xml")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// 删除频道或分组后，质量结果必须一起清掉。
///
/// 否则重建同 id 频道会命中旧结果，按旧失败时钟立即隐藏。
#[tokio::test]
async fn sync_aborts_when_config_changes_during_gate() {
    let extra = r#"{
        "quality": { "enabled": true, "queue_enabled": false, "probe_mode": "reachability" },
        "playlist": { "sources": [{
            "id": "slow", "name": "慢门控源", "mode": "sync", "enabled": true,
            "url": "{upstream}/slow-gate-source.m3u8"
        }] }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let state = fixture.state.clone();
    let task =
        tokio::spawn(
            async move { tv_buddy::subscription::sync_source(&state, "slow", false).await },
        );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        fixture.state.admission_lock.try_lock().is_ok(),
        "门控探测期间不得持有准入锁"
    );
    fixture
        .state
        .mutate(|config| {
            config.quality.enabled = false;
            Ok(())
        })
        .await
        .expect("改配置");
    let result = task.await.expect("同步任务");
    let error = result.expect_err("抓取后配置变化应让同步放弃本轮");
    assert!(
        format!("{error:#}").contains("配置已变更"),
        "错误应说明配置变化：{error:#}"
    );
    assert!(
        fixture.state.snapshot().groups.iter().all(|group| group
            .channels
            .iter()
            .all(|channel| channel.source_id != "slow")),
        "配置变化后不得写入成员"
    );
    let statuses = fixture.state.sources.statuses();
    let row = statuses.get("slow").expect("源状态");
    assert!(!row.syncing, "中止后必须复位同步中状态");
    assert!(row.error.is_some(), "中止原因要写入源状态");
}

#[tokio::test]
async fn sync_gate_admits_only_passing_channels() {
    let extra = r#"{
        "quality": { "enabled": true, "queue_enabled": false, "probe_mode": "playlist", "max_channels_per_run": 10 },
        "playlist": { "sources": [{
            "id": "gate",
            "name": "门控源",
            "mode": "sync",
            "enabled": true,
            "url": "{upstream}/sync.m3u8"
        }] }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let report = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("同步");
    assert!(!report.gate_paused);

    let filter = tv_buddy::quality::store::QualityFilter::default();
    let (_, results) = fixture.state.quality_store.list(&filter).expect("结果");

    let config = fixture.state.snapshot();
    let group = config
        .groups
        .iter()
        .find(|group| group.source_id == "gate")
        .expect("门控分组");
    assert_eq!(group.channels.len(), 1);
    assert_eq!(group.channels[0].name, "正常频道");

    let admitted = results
        .iter()
        .find(|item| item.action == "admitted" && item.name == "正常频道")
        .expect("准入结果");
    assert_eq!(admitted.gid, group.id, "准入结果必须回填分组 id");
    assert_eq!(
        admitted.cid, group.channels[0].id,
        "准入结果必须回填频道 id"
    );

    assert!(
        results
            .iter()
            .any(|item| item.action == "rejected" && item.reason == "unreachable"),
        "{results:?}"
    );

    let checked = results
        .iter()
        .find(|item| item.name == "正常频道")
        .map(|item| item.checked_at)
        .expect("正常频道结果");
    let _ = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("第二次同步");
    let (_, results) = fixture.state.quality_store.list(&filter).expect("结果");
    let again = results
        .iter()
        .find(|item| item.name == "正常频道")
        .map(|item| item.checked_at)
        .expect("正常频道结果");
    assert_eq!(checked, again, "未变化的已准入频道不重复探测");

    // 旧结果与新移出事件必须在不同秒。排序先比判定时间。
    while tv_buddy::schedule::now_epoch() <= checked {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let removed_url = format!("{}/sync-removed.m3u8", fixture.upstream);
    fixture
        .state
        .mutate(|config| {
            let source = config
                .playlist
                .sources
                .iter_mut()
                .find(|source| source.id == "gate")
                .expect("门控源");
            source.url = removed_url;
            Ok(())
        })
        .await
        .expect("改源");
    let _ = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("第三次同步");
    let (_, results) = fixture.state.quality_store.list(&filter).expect("结果");
    assert!(
        results
            .iter()
            .any(|item| item.action == "source_removed" && item.name == "正常频道"),
        "{results:?}"
    );
}

#[tokio::test]
async fn host_cache_still_checks_each_url_reachability() {
    let extra = r#"{
        "quality": {
            "enabled": true,
            "queue_enabled": false,
            "probe_mode": "speed",
            "max_channels_per_run": 10,
            "rules": { "host_cache": true }
        },
        "playlist": { "sources": [{
            "id": "cache", "name": "缓存源", "mode": "sync", "enabled": true,
            "url": "{upstream}/host-cache-source.m3u8"
        }] }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let report = tv_buddy::subscription::sync_source(&fixture.state, "cache", false)
        .await
        .expect("同步");
    assert!(!report.gate_paused, "{report:?}");
    let config = fixture.state.snapshot();
    let group = config
        .groups
        .iter()
        .find(|group| group.source_id == "cache")
        .expect("缓存分组");
    assert_eq!(group.channels.len(), 1, "失效频道不得复用 Host 成功测量");
    assert_eq!(group.channels[0].name, "A正常");
    let (_, results) = fixture
        .state
        .quality_store
        .list(&tv_buddy::quality::store::QualityFilter::default())
        .expect("结果");
    assert!(
        results
            .iter()
            .any(|item| item.name == "B失效" && item.reason == "unreachable"),
        "{results:?}"
    );
}

#[tokio::test]
async fn engine_runs_resolver_script_before_probe() {
    let extra = r#"{
        "quality": { "enabled": true, "probe_mode": "reachability", "max_channels_per_run": 10 },
        "groups": [{
            "id": "rg", "name": "解析组", "mode": "proxy", "access": "open",
            "channels": [{
                "id": "c1", "name": "脚本频道", "url": "http://127.0.0.1:9/never",
                "resolver_script": "probe.py", "resolver_ttl": 60,
                "offline_on_fail": true
            }]
        }]
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let resolvers = fixture.dir.join("cache/resolvers");
    std::fs::create_dir_all(&resolvers).expect("建脚本目录");
    std::fs::write(
        resolvers.join("probe.py"),
        format!("print('{}/live.m3u8')\n", fixture.upstream),
    )
    .expect("写脚本");

    let summary = tv_buddy::quality::engine::run(
        &fixture.state,
        tv_buddy::quality::engine::RunSpec {
            run_id: "q-resolver".into(),
            trigger: tv_buddy::quality::engine::RunTrigger::Manual,
            scope: tv_buddy::quality::state::RunScope::All,
            measure_only: false,
        },
    )
    .await
    .expect("运行");
    assert_eq!(summary.hidden, 0, "解析后的地址应判合格");
    let item = fixture
        .state
        .quality_store
        .get("channel:rg/c1")
        .expect("结果")
        .expect("存在");
    assert_eq!(item.reason, "pass");
    assert_eq!(item.action, "kept");
}

#[tokio::test]
async fn gate_url_change_keeps_removed_result_reason() {
    let extra = r#"{
        "quality": { "enabled": true, "queue_enabled": false, "probe_mode": "playlist", "max_channels_per_run": 10 },
        "playlist": { "sources": [{
            "id": "gate", "name": "门控源", "mode": "sync", "enabled": true,
            "url": "{upstream}/sync.m3u8"
        }] }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let _ = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("首次同步");
    let changed = format!("{}/sync-changed.m3u8", fixture.upstream);
    fixture
        .state
        .mutate(|config| {
            let source = config
                .playlist
                .sources
                .iter_mut()
                .find(|source| source.id == "gate")
                .expect("门控源");
            source.url = changed;
            Ok(())
        })
        .await
        .expect("改源");
    let _ = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("二次同步");
    let filter = tv_buddy::quality::store::QualityFilter {
        source_id: Some("gate".into()),
        ..Default::default()
    };
    let (_, results) = fixture.state.quality_store.list(&filter).expect("结果");
    let item = results
        .iter()
        .find(|item| item.name == "正常频道")
        .expect("正常频道结果");
    assert_eq!(
        item.action, "removed",
        "URL 变化失败应保留门控移出结果，不能被 source_removed 覆盖"
    );
    assert_eq!(item.reason, "unreachable");
}

#[tokio::test]
async fn admitted_failure_is_removed_by_engine() {
    let extra = r#"{
        "quality": { "enabled": true, "probe_mode": "playlist", "max_channels_per_run": 10 },
        "playlist": { "sources": [{
            "id": "src", "name": "源", "mode": "sync", "enabled": true,
            "url": "{upstream}/noop.m3u8"
        }] },
        "groups": [{
            "id": "removal", "name": "移除组", "mode": "proxy", "access": "public",
            "origin": "sync", "source_id": "src",
            "channels": [{
                "id": "bad", "name": "坏频道", "url": "{upstream}/missing.m3u8",
                "source_id": "src", "source_key": "bad"
            }]
        }]
    }"#;
    let fixture = fixture_with_extra(extra).await;
    fixture
        .state
        .quality_store
        .upsert(&tv_buddy::quality::store::QualityResult {
            key: "sync:src:bad".into(),
            scope: "sync".into(),
            source_id: "src".into(),
            source_key: "bad".into(),
            gid: "removal".into(),
            cid: "bad".into(),
            name: "坏频道".into(),
            target_group: "移除组".into(),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            checked_at: 1,
            ..Default::default()
        })
        .expect("写结果");
    let summary = tv_buddy::quality::engine::run(
        &fixture.state,
        tv_buddy::quality::engine::RunSpec {
            run_id: "q-removal".into(),
            trigger: tv_buddy::quality::engine::RunTrigger::Manual,
            scope: tv_buddy::quality::state::RunScope::All,
            measure_only: false,
        },
    )
    .await
    .expect("运行");
    assert_eq!(summary.removed, 1);
    assert!(fixture
        .state
        .snapshot()
        .group("removal")
        .is_some_and(|group| group.channels.is_empty()));
    let item = fixture
        .state
        .quality_store
        .get("sync:src:bad")
        .expect("结果")
        .expect("存在");
    assert_eq!(item.action, "removed");
}

#[tokio::test]
async fn non_hls_playlist_response_is_removed_by_engine() {
    let extra = r#"{
        "quality": { "enabled": true, "probe_mode": "playlist", "max_channels_per_run": 10 },
        "playlist": { "sources": [{
            "id": "src", "name": "源", "mode": "sync", "enabled": true,
            "url": "{upstream}/noop.m3u8"
        }] },
        "groups": [{
            "id": "sign", "name": "错误页组", "mode": "proxy", "access": "public",
            "origin": "sync", "source_id": "src",
            "channels": [{
                "id": "sign", "name": "错误页频道", "url": "{upstream}/sign-error.m3u8",
                "source_id": "src", "source_key": "sign"
            }]
        }]
    }"#;
    let fixture = fixture_with_extra(extra).await;
    fixture
        .state
        .quality_store
        .upsert(&tv_buddy::quality::store::QualityResult {
            key: "sync:src:sign".into(),
            scope: "sync".into(),
            source_id: "src".into(),
            source_key: "sign".into(),
            gid: "sign".into(),
            cid: "sign".into(),
            name: "错误页频道".into(),
            target_group: "错误页组".into(),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            ..Default::default()
        })
        .expect("写结果");
    let summary = tv_buddy::quality::engine::run(
        &fixture.state,
        tv_buddy::quality::engine::RunSpec {
            run_id: "q-non-hls".into(),
            trigger: tv_buddy::quality::engine::RunTrigger::Manual,
            scope: tv_buddy::quality::state::RunScope::All,
            measure_only: false,
        },
    )
    .await
    .expect("运行");
    assert_eq!(summary.removed, 1);
    assert_eq!(summary.skipped, 0);
    assert!(fixture
        .state
        .snapshot()
        .group("sign")
        .is_some_and(|group| group.channels.is_empty()));
    let item = fixture
        .state
        .quality_store
        .get("sync:src:sign")
        .expect("结果")
        .expect("存在");
    assert_eq!(item.action, "removed");
    assert_eq!(item.reason, "unreachable");
}

#[tokio::test]
async fn probe_error_is_not_removed_by_engine() {
    let extra = r#"{
        "quality": { "enabled": true, "probe_mode": "playlist", "max_channels_per_run": 10 },
        "playlist": { "sources": [{
            "id": "src", "name": "源", "mode": "sync", "enabled": true,
            "url": "{upstream}/noop.m3u8"
        }] },
        "groups": [{
            "id": "dash", "name": "DASH 组", "mode": "proxy", "access": "public",
            "origin": "sync", "source_id": "src",
            "channels": [{
                "id": "dash", "name": "DASH 频道", "url": "{upstream}/manifest.mpd",
                "source_id": "src", "source_key": "dash"
            }]
        }]
    }"#;
    let fixture = fixture_with_extra(extra).await;
    fixture
        .state
        .quality_store
        .upsert(&tv_buddy::quality::store::QualityResult {
            key: "sync:src:dash".into(),
            scope: "sync".into(),
            source_id: "src".into(),
            source_key: "dash".into(),
            gid: "dash".into(),
            cid: "dash".into(),
            name: "DASH 频道".into(),
            target_group: "DASH 组".into(),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            ..Default::default()
        })
        .expect("写结果");
    let summary = tv_buddy::quality::engine::run(
        &fixture.state,
        tv_buddy::quality::engine::RunSpec {
            run_id: "q-probe-error".into(),
            trigger: tv_buddy::quality::engine::RunTrigger::Manual,
            scope: tv_buddy::quality::state::RunScope::All,
            measure_only: false,
        },
    )
    .await
    .expect("运行");
    assert_eq!(summary.removed, 0);
    assert_eq!(
        fixture
            .state
            .snapshot()
            .group("dash")
            .expect("组")
            .channels
            .len(),
        1
    );
}

#[tokio::test]
async fn disabled_quality_run_is_measure_only() {
    let extra = r#"{
        "groups": [{
            "id": "manual", "name": "手工组", "mode": "proxy", "access": "public",
            "channels": [{ "id": "c", "name": "频道", "url": "{upstream}/live.m3u8" }]
        }]
    }"#;
    let fixture = fixture_with_extra(extra).await;
    assert!(fixture
        .state
        .quality
        .try_start_run("q-measure", "manual", 1, false));
    let summary = tv_buddy::quality::engine::run(
        &fixture.state,
        tv_buddy::quality::engine::RunSpec {
            run_id: "q-measure".into(),
            trigger: tv_buddy::quality::engine::RunTrigger::Manual,
            scope: tv_buddy::quality::state::RunScope::All,
            measure_only: false,
        },
    )
    .await
    .expect("运行");
    assert_eq!(summary.removed, 0);
    assert!(fixture
        .state
        .snapshot()
        .group("manual")
        .is_some_and(|group| group.channels.len() == 1));
    assert!(
        fixture
            .state
            .quality
            .run_status()
            .expect("运行状态")
            .measure_only
    );
}

#[tokio::test]
async fn disable_source_can_keep_or_remove_channels() {
    let extra = r#"{
        "playlist": { "sources": [{
            "id": "src-a", "name": "源", "mode": "sync", "enabled": true,
            "url": "{upstream}/sync.m3u8"
        }] },
        "groups": [{
            "id": "src-group", "name": "源组", "mode": "proxy", "access": "public",
            "origin": "sync", "source_id": "src-a",
            "channels": [{
                "id": "c", "name": "频道", "url": "{upstream}/gate-live.m3u8",
                "source_id": "src-a", "source_key": "c"
            }]
        }]
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let _ = tv_buddy::http::routes::playlist::disable_source(
        tv_buddy::http::ext::PanelAuth(String::new()),
        State(fixture.state.clone()),
        Path("src-a".into()),
        Json(json!({ "keep_channels": true })),
    )
    .await
    .expect("停用保留");
    assert_eq!(
        fixture
            .state
            .snapshot()
            .group("src-group")
            .expect("组")
            .channels
            .len(),
        1
    );

    let _ = tv_buddy::http::routes::playlist::disable_source(
        tv_buddy::http::ext::PanelAuth(String::new()),
        State(fixture.state.clone()),
        Path("src-a".into()),
        Json(json!({ "keep_channels": false })),
    )
    .await
    .expect("停用移出");
    assert!(fixture
        .state
        .snapshot()
        .group("src-group")
        .is_none_or(|group| group.channels.is_empty()));
}

#[tokio::test]
async fn detach_channel_clears_quality_result() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let key = "channel:pg/c1";
    fixture
        .state
        .quality_store
        .upsert(&tv_buddy::quality::store::QualityResult {
            key: key.into(),
            scope: "manual".into(),
            gid: "pg".into(),
            cid: "c1".into(),
            action: "hidden".into(),
            reason: "unreachable".into(),
            ..Default::default()
        })
        .expect("写结果");
    let response = fixture
        .client
        .post(format!(
            "{}/api/panel/groups/pg/channels/c1/detach",
            fixture.base
        ))
        .header("authorization", &auth)
        .send()
        .await
        .expect("detach");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        fixture
            .state
            .quality_store
            .get(key)
            .expect("读结果")
            .is_none(),
        "转手工后必须清理旧质量结果"
    );
}

#[tokio::test]
async fn quality_api_returns_status_results_sources_and_effective_rules() {
    let extra = r#"{
        "quality": { "enabled": true, "probe_mode": "playlist" },
        "playlist": { "sources": [{
            "id": "q-src", "name": "质量源", "mode": "sync", "enabled": true,
            "url": "{upstream}/sync.m3u8"
        }] }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let response = fixture
        .client
        .put(format!("{}/api/panel/groups/pg", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"offline_on_fail":true}"#)
        .send()
        .await
        .expect("启用失败下线");
    assert_eq!(response.status(), StatusCode::OK);
    fixture
        .state
        .quality_store
        .upsert(&tv_buddy::quality::store::QualityResult {
            key: "sync:q-src:keep".into(),
            scope: "sync".into(),
            source_id: "q-src".into(),
            source_key: "keep".into(),
            gid: "pg".into(),
            cid: "c1".into(),
            name: "通过频道".into(),
            target_group: "代理组".into(),
            url_hash: tv_buddy::quality::admission::url_hash_hex("http://up/a.m3u8"),
            url: "http://up/a.m3u8".into(),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            delay_ms: Some(120),
            speed_kib: Some(2048),
            width: Some(1920),
            height: Some(1080),
            http_status: Some(200),
            checked_at: 100,
            ..Default::default()
        })
        .expect("写结果");

    let status: serde_json::Value = fixture
        .client
        .get(format!("{}/api/panel/quality/status", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("状态")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析状态"))
        .unwrap();
    assert_eq!(status["enabled"], true);
    assert_eq!(status["schedule"]["mode"], "interval");
    assert_eq!(status["schedule"]["daily_times"], json!(["03:30"]));
    assert_eq!(status["counts"]["admitted"], 1);
    assert_eq!(status["counts"]["probe_errors_7d"], 0);
    assert_eq!(status["counts"]["sources"], 1);
    assert_eq!(status["source_errors"], json!([]));
    assert_eq!(status["guard"]["enabled"], true);
    assert_eq!(status["guard"]["max_remove_ratio"], 0.5);

    fixture.state.sources.update_status("q-src", |row| {
        row.error = Some("抓取失败".into());
    });
    let status: serde_json::Value = fixture
        .client
        .get(format!("{}/api/panel/quality/status", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("状态")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析状态"))
        .unwrap();
    assert_eq!(status["source_errors"][0]["error"], "抓取失败");

    let results: serde_json::Value = fixture
        .client
        .get(format!("{}/api/panel/quality/results", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("结果")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析结果"))
        .unwrap();
    assert_eq!(results["total"], 1);
    let item = &results["items"][0];
    assert_eq!(item["speed_mib"], 2.0);
    assert_eq!(item["resolution"], "1920x1080");
    assert_eq!(item["http_status"], 200);
    assert_eq!(item["source_id"], "q-src");
    // 结果保存地址。结果页需要复制地址。
    assert_eq!(item["url"], "http://up/a.m3u8");
    assert_eq!(
        item["url_hash"].as_str().map(str::len),
        Some(64),
        "地址哈希保持 64 位"
    );

    let sources: serde_json::Value = fixture
        .client
        .get(format!("{}/api/panel/quality/sources", fixture.base))
        .header("authorization", auth.clone())
        .send()
        .await
        .expect("来源")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析来源"))
        .unwrap();
    assert_eq!(sources["items"][0]["id"], "q-src");
    assert_eq!(sources["items"][0]["channels"], 0);
    assert_eq!(sources["items"][0]["gate_enabled"], true);
    assert_eq!(sources["items"][0]["error"], "抓取失败");
    assert!(sources["items"][0].get("phase").is_some());

    let effective: serde_json::Value = fixture
        .client
        .get(format!(
            "{}/api/panel/quality/effective?gid=pg&cid=c1",
            fixture.base
        ))
        .header("authorization", auth)
        .send()
        .await
        .expect("有效规则")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析有效规则"))
        .unwrap();
    assert_eq!(effective["rules"]["enabled"], true);
    assert_eq!(effective["source_layer"], "global");
}

/// 五级免检：effective 三态、exemptions 人群与空范围拦截。
#[tokio::test]
async fn quality_exemptions_contract() {
    async fn json_body(response: HttpResponse) -> serde_json::Value {
        let text = response.text().await.expect("读取响应");
        serde_json::from_str(&text).expect("解析 JSON")
    }

    let fixture = fixture_with_extra("{}").await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let mut config = panel_config(&fixture, &auth).await;
    config["quality"]["enabled"] = json!(true);
    config["playlist"]["sources"] = json!([{
        "id": "s1", "name": "免检源", "mode": "sync", "enabled": true,
        "url": "https://example.invalid/list.m3u8",
        "quality": { "enabled": true }
    }]);
    config["groups"] = json!([{
        "id": "g1", "name": "免检组", "mode": "proxy", "access": "public", "format": "hls",
        "offline_on_fail": false,
        "channels": [
            {
                "id": "c1", "name": "频道免检", "url": "http://up/c1.m3u8",
                "source_id": "s1", "source_key": "k1",
                "quality": { "enabled": false }
            },
            {
                "id": "c2", "name": "频道参与", "url": "http://up/c2.m3u8",
                "source_id": "s1", "source_key": "k2"
            }
        ]
    }]);
    save_panel_config(&fixture, &auth, &config).await;

    let effective = json_body(
        fixture
            .client
            .get(format!(
                "{}/api/panel/quality/effective?gid=g1&cid=c1",
                fixture.base
            ))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("频道免检 effective"),
    )
    .await;
    assert_eq!(effective["rules"]["enabled"], false);
    assert_eq!(effective["exempt"], true);
    assert_eq!(effective["exempt_layer"], "channel");

    let effective = json_body(
        fixture
            .client
            .get(format!(
                "{}/api/panel/quality/effective?gid=g1&cid=c2",
                fixture.base
            ))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("参与频道 effective"),
    )
    .await;
    assert_eq!(effective["rules"]["enabled"], true);
    assert_eq!(effective["exempt"], serde_json::Value::Null);

    // 只有 gid：不声称代表组内每个频道，exempt 必须为空。
    let group_only = json_body(
        fixture
            .client
            .get(format!(
                "{}/api/panel/quality/effective?gid=g1",
                fixture.base
            ))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("分组 effective"),
    )
    .await;
    assert_eq!(group_only["exempt"], serde_json::Value::Null);
    assert_eq!(group_only["exempt_layer"], serde_json::Value::Null);
    assert_eq!(group_only["rules"]["enabled"], true);
    assert_eq!(group_only["source_layer"], "global");

    let exemptions = json_body(
        fixture
            .client
            .get(format!("{}/api/panel/quality/exemptions", fixture.base))
            .header("authorization", auth.clone())
            .send()
            .await
            .expect("免检列表"),
    )
    .await;
    assert_eq!(
        exemptions["items"],
        json!([{ "gid": "g1", "cid": "c1", "layer": "channel" }])
    );

    let status = json_body(
        fixture
            .client
            .get(format!("{}/api/panel/quality/status", fixture.base))
            .header("authorization", auth)
            .send()
            .await
            .expect("状态"),
    )
    .await;
    assert_eq!(status["counts"]["exempt"], 1);

    let run = fixture
        .client
        .post(format!("{}/api/panel/quality/run", fixture.base))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {session}"))
        .body(json!({ "scope": "channel", "id": "g1/c1" }).to_string())
        .send()
        .await
        .expect("运行拦截");
    assert_eq!(run.status(), StatusCode::BAD_REQUEST);
    let body = json_body(run).await;
    assert_eq!(body["error"], "范围内频道已全部免检");
}

/// 关闭安全阀或调整阈值后，旧的触发记录必须清除。
#[tokio::test]
async fn quality_guard_warning_clears_after_guard_setting_change() {
    let extra = r#"{
        "quality": { "enabled": true, "guard_enabled": true },
        "playlist": { "sources": [{
            "id": "q-src", "name": "质量源", "mode": "sync", "enabled": true,
            "url": "{upstream}/sync.m3u8"
        }] }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    seed_quality_guard_trip(&fixture, 100);

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(status["guard"]["quality_tripped"], true);
    assert_eq!(status["guard"]["sync_tripped"], false);
    assert_eq!(status["guard"]["tripped"], true);

    let mut config = panel_config(&fixture, &auth).await;
    config["quality"]["guard_enabled"] = json!(false);
    save_panel_config(&fixture, &auth, &config).await;

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(status["guard"]["enabled"], false);
    assert_eq!(
        status["guard"]["tripped"], false,
        "关闭安全阀后旧触发记录不得保留"
    );

    // 只重新打开安全阀。旧触发记录若未清除，此处会重新出现。
    let mut config = panel_config(&fixture, &auth).await;
    config["quality"]["guard_enabled"] = json!(true);
    save_panel_config(&fixture, &auth, &config).await;

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(
        status["guard"]["quality_tripped"], false,
        "关闭安全阀时必须清除旧记录"
    );
    assert_eq!(status["guard"]["tripped"], false);

    // 调整阈值也必须清除旧触发记录。
    seed_quality_guard_trip(&fixture, 200);
    let status = quality_status(&fixture, &auth).await;
    assert_eq!(status["guard"]["quality_tripped"], true);

    let mut config = panel_config(&fixture, &auth).await;
    config["quality"]["max_remove_ratio"] = json!(0.8);
    save_panel_config(&fixture, &auth, &config).await;

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(
        status["guard"]["tripped"], false,
        "调整阈值后旧触发记录不得保留"
    );
}

/// 同步门控暂停后，下一次同步成功必须消除提示。
#[tokio::test]
async fn sync_guard_pause_clears_after_next_sync() {
    let fixture = fixture_with_extra(SYNC_GUARD_EXTRA).await;
    let original_url = trip_sync_guard(&fixture).await;

    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let status = quality_status(&fixture, &auth).await;
    assert_eq!(
        status["guard"]["tripped"], true,
        "安全阀暂停必须出现在状态中"
    );
    assert_eq!(status["guard"]["sync_tripped"], true);
    assert_eq!(status["guard"]["quality_tripped"], false);

    fixture
        .state
        .mutate(|config| {
            let source = config
                .playlist
                .sources
                .iter_mut()
                .find(|source| source.id == "gate")
                .expect("门控源");
            source.url = original_url;
            Ok(())
        })
        .await
        .expect("还原源");
    let report = tv_buddy::subscription::sync_source(&fixture.state, "gate", false)
        .await
        .expect("第三次同步");
    assert!(!report.gate_paused, "{report:?}");

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(
        status["guard"]["tripped"], false,
        "同步恢复后安全阀提示必须消失"
    );
    assert_eq!(status["guard"]["sync_tripped"], false);
}

/// 保存安全阀设置必须清除同步门控的暂停标记与阶段。
#[tokio::test]
async fn config_save_clears_sync_guard_pause() {
    let fixture = fixture_with_extra(SYNC_GUARD_EXTRA).await;
    let _ = trip_sync_guard(&fixture).await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let mut config = panel_config(&fixture, &auth).await;
    config["quality"]["max_remove_ratio"] = json!(0.8);
    save_panel_config(&fixture, &auth, &config).await;

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(status["guard"]["sync_tripped"], false);
    assert_eq!(status["guard"]["tripped"], false);

    let sources: serde_json::Value = fixture
        .client
        .get(format!("{}/api/panel/quality/sources", fixture.base))
        .header("authorization", &auth)
        .send()
        .await
        .expect("来源")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析来源"))
        .unwrap();
    assert_eq!(sources["items"][0]["paused"], false);
    assert_ne!(sources["items"][0]["phase"], "paused", "暂停阶段必须清除");
}

/// 小范围校验不得清除全量校验留下的安全阀告警。
#[tokio::test]
async fn scoped_quality_run_keeps_guard_warning() {
    let extra = r#"{
        "quality": {
            "enabled": true,
            "probe_mode": "playlist",
            "max_channels_per_run": 10,
            "guard_enabled": true,
            "min_remove_count": 1,
            "max_remove_ratio": 0.5
        },
        "playlist": { "sources": [{
            "id": "src", "name": "源", "mode": "sync", "enabled": true,
            "url": "{upstream}/sync.m3u8"
        }] },
        "groups": [{
            "id": "scoped-group", "name": "范围组", "mode": "proxy", "access": "public",
            "origin": "sync", "source_id": "src",
            "channels": [{
                "id": "scoped-ok", "name": "正常频道",
                "url": "{upstream}/gate-live.m3u8",
                "source_id": "src", "source_key": "scoped-ok"
            }]
        }]
    }"#;
    let fixture = fixture_with_extra(extra).await;
    seed_quality_guard_trip(&fixture, 100);
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");

    let scoped = tv_buddy::quality::engine::run(
        &fixture.state,
        tv_buddy::quality::engine::RunSpec {
            run_id: "q-scoped".into(),
            trigger: tv_buddy::quality::engine::RunTrigger::Manual,
            scope: tv_buddy::quality::state::RunScope::Channel(
                "scoped-group".into(),
                "scoped-ok".into(),
            ),
            measure_only: false,
        },
    )
    .await
    .expect("小范围运行");
    assert!(!scoped.paused_by_guard, "{scoped:?}");

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(
        status["guard"]["quality_tripped"], true,
        "小范围校验不得清除全量告警"
    );

    let full = tv_buddy::quality::engine::run(
        &fixture.state,
        tv_buddy::quality::engine::RunSpec {
            run_id: "q-full".into(),
            trigger: tv_buddy::quality::engine::RunTrigger::Manual,
            scope: tv_buddy::quality::state::RunScope::All,
            measure_only: false,
        },
    )
    .await
    .expect("全量运行");
    assert!(!full.paused_by_guard, "{full:?}");

    let status = quality_status(&fixture, &auth).await;
    assert_eq!(
        status["guard"]["quality_tripped"], false,
        "全量校验不触发安全阀时必须清除"
    );
}

#[tokio::test]
async fn quality_run_api_reports_measure_only_and_rejects_bad_input() {
    let extra = r#"{ "quality": { "enabled": false } }"#;
    let fixture = fixture_with_extra(extra).await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let response = fixture
        .client
        .put(format!("{}/api/panel/groups/pg", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(r#"{"offline_on_fail":true}"#)
        .send()
        .await
        .expect("启用失败下线");
    assert_eq!(response.status(), StatusCode::OK);

    let preview: serde_json::Value = fixture
        .client
        .post(format!(
            "{}/api/panel/quality/schedule/preview",
            fixture.base
        ))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(r#"{"mode":"cron","cron":"0 */6 * * *"}"#)
        .send()
        .await
        .expect("调度预览")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析调度预览"))
        .unwrap();
    let times = preview["times"].as_array().expect("未来时间");
    assert_eq!(times.len(), 3);
    assert!(times[0].as_i64() < times[1].as_i64());

    let bad_cron = fixture
        .client
        .post(format!(
            "{}/api/panel/quality/schedule/preview",
            fixture.base
        ))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(r#"{"mode":"cron","cron":"bad"}"#)
        .send()
        .await
        .expect("坏 cron");
    assert_eq!(bad_cron.status(), StatusCode::BAD_REQUEST);

    let daily_preview: serde_json::Value = fixture
        .client
        .post(format!(
            "{}/api/panel/quality/schedule/preview",
            fixture.base
        ))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(r#"{"mode":"daily","daily_times":["18:00","03:30"]}"#)
        .send()
        .await
        .expect("每天时间预览")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析每天时间预览"))
        .unwrap();
    let daily_times = daily_preview["times"].as_array().expect("未来时间");
    assert_eq!(daily_times.len(), 3);
    assert!(daily_times[0].as_i64() < daily_times[1].as_i64());
    assert!(daily_times[1].as_i64() < daily_times[2].as_i64());

    let bad_daily = fixture
        .client
        .post(format!(
            "{}/api/panel/quality/schedule/preview",
            fixture.base
        ))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(r#"{"mode":"daily","daily_times":[]}"#)
        .send()
        .await
        .expect("空每天时间");
    assert_eq!(bad_daily.status(), StatusCode::BAD_REQUEST);

    let started: serde_json::Value = fixture
        .client
        .post(format!("{}/api/panel/quality/run", fixture.base))
        .header("authorization", auth.clone())
        .header("content-type", "application/json")
        .body(r#"{"scope":"channel","id":"pg/c1"}"#)
        .send()
        .await
        .expect("手动校验")
        .text()
        .await
        .map(|text| serde_json::from_str(&text).expect("解析校验响应"))
        .unwrap();
    assert_eq!(started["measure_only"], true);
    assert!(started["run_id"].as_str().is_some_and(|id| !id.is_empty()));

    let empty = fixture
        .client
        .post(format!("{}/api/panel/quality/run", fixture.base))
        .header("authorization", auth)
        .header("content-type", "application/json")
        .body(r#"{"scope":"group","id":"missing"}"#)
        .send()
        .await
        .expect("空范围");
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn deleting_channel_and_group_clears_quality_results() {
    use tv_buddy::quality::state::Entry;
    use tv_buddy::quality::store::QualityResult;

    let fixture = fixture().await;
    fixture
        .state
        .mutate(|config| {
            let channel = config
                .group_mut("pg")
                .expect("组")
                .channels
                .iter_mut()
                .find(|channel| channel.id == "c1")
                .expect("频道");
            channel.source_id = "s1".into();
            channel.source_key = "k1".into();
            Ok(())
        })
        .await
        .expect("改频道");
    let entry = Entry {
        checked_at: 1,
        ..Entry::default()
    };
    fixture.state.quality.put("pg", "c1", entry.clone());
    fixture.state.quality.put("pm", "c1", entry);
    fixture
        .state
        .quality_store
        .upsert(&QualityResult {
            key: "channel:pg/c1".into(),
            scope: "manual".into(),
            gid: "pg".into(),
            cid: "c1".into(),
            ..QualityResult::default()
        })
        .expect("手工结果");
    fixture
        .state
        .quality_store
        .upsert(&QualityResult {
            key: "sync:s1:k1".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            ..QualityResult::default()
        })
        .expect("同步结果");

    let response = tv_buddy::http::routes::groups::delete_channel(
        tv_buddy::http::ext::PanelAuth(String::new()),
        State(fixture.state.clone()),
        Path(("pg".to_string(), "c1".to_string())),
    )
    .await
    .expect("删除频道");
    let _ = response;
    assert!(fixture.state.quality.get("pg", "c1").is_none());
    assert!(
        fixture.state.quality.get("pm", "c1").is_some(),
        "其他分组的结果不能误删"
    );
    assert!(fixture
        .state
        .quality_store
        .get("channel:pg/c1")
        .expect("查询")
        .is_none());
    assert!(fixture
        .state
        .quality_store
        .get("sync:s1:k1")
        .expect("查询")
        .is_none());

    fixture
        .state
        .quality_store
        .upsert(&QualityResult {
            key: "channel:pm/c1".into(),
            scope: "manual".into(),
            gid: "pm".into(),
            cid: "c1".into(),
            ..QualityResult::default()
        })
        .expect("分组结果");
    let response = tv_buddy::http::routes::groups::delete_group(
        tv_buddy::http::ext::PanelAuth(String::new()),
        State(fixture.state.clone()),
        Path("pm".to_string()),
    )
    .await
    .expect("删除分组");
    let _ = response;
    assert!(fixture.state.quality.get("pm", "c1").is_none());
    assert!(fixture
        .state
        .quality_store
        .get("channel:pm/c1")
        .expect("查询")
        .is_none());
}

#[tokio::test]
async fn ffmpeg_status_reports_source_and_job() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/assets/ffmpeg-status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert!(body["installed"].is_boolean());
    assert!(body["managed_installed"].is_boolean());
    assert!(body["system_installed"].is_boolean());
    assert!(body["source"].is_null() || body["source"].is_string());
    assert!(body["path"].is_null() || body["path"].is_string());
    assert!(body["job"].is_null() || body["job"].is_object());
    assert_eq!(body["remux_ready"], true);
}

#[tokio::test]
async fn ffmpeg_install_requires_admin() {
    let fixture = fixture().await;
    let login = |path: &'static str, body: &'static str| {
        fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("content-type", "application/json")
            .body(body)
            .send()
    };
    let session: String = serde_json::from_str::<serde_json::Value>(
        &login(
            "/api/panel/login",
            r#"{"username":"viewer","password":"viewer"}"#,
        )
        .await
        .expect("登录")
        .text()
        .await
        .expect("正文"),
    )
    .expect("JSON")["token"]
        .as_str()
        .expect("token")
        .to_string();
    let response = fixture
        .client
        .post(format!("{}/api/panel/tools/ffmpeg/install", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ffmpeg_remove_deletes_managed_binary() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let tools = fixture.dir.join("tools");
    std::fs::create_dir_all(&tools).expect("建 tools");
    std::fs::write(tools.join("ffmpeg"), b"#!/bin/sh\n").expect("写文件");
    std::fs::write(tools.join(".ffmpeg.part"), b"part").expect("写临时文件");
    std::fs::write(tools.join(".ffmpeg.unpack"), b"unpack").expect("写临时文件");

    let response = fixture
        .client
        .post(format!("{}/api/panel/tools/ffmpeg/remove", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!tools.join("ffmpeg").exists());
    assert!(!tools.join(".ffmpeg.part").exists());
    assert!(!tools.join(".ffmpeg.unpack").exists());
}

#[tokio::test]
async fn ffmpeg_install_job_fails_on_unreachable_source() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    fixture
        .state
        .ffmpeg_install
        .set_base_url("http://127.0.0.1:1");
    let response = fixture
        .client
        .post(format!("{}/api/panel/tools/ffmpeg/install", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let body: serde_json::Value = serde_json::from_str(
            &fixture
                .client
                .get(format!("{}/api/panel/assets/ffmpeg-status", fixture.base))
                .header("authorization", format!("Bearer {session}"))
                .send()
                .await
                .expect("请求")
                .text()
                .await
                .expect("正文"),
        )
        .expect("JSON");
        if body["job"]["phase"] == "failed" {
            assert!(!body["job"]["error"].as_str().unwrap_or("").is_empty());
            break;
        }
        assert!(Instant::now() < deadline, "任务未失败");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!fixture.dir.join("tools/ffmpeg").exists());
}

#[tokio::test]
async fn ffmpeg_install_rejects_second_job() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("取端口");
    tokio::spawn(async move {
        let app = axum::Router::new().fallback(|| async {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            b"not-gzip".to_vec()
        });
        let _ = axum::serve(listener, app).await;
    });
    fixture
        .state
        .ffmpeg_install
        .set_base_url(format!("http://{addr}"));

    let post = || {
        fixture
            .client
            .post(format!("{}/api/panel/tools/ffmpeg/install", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
    };
    assert_eq!(post().await.expect("第一次").status(), StatusCode::OK);
    assert_eq!(post().await.expect("第二次").status(), StatusCode::CONFLICT);

    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture.state.ffmpeg_install.running() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!fixture.state.ffmpeg_install.running());
}

#[tokio::test]
async fn ffmpeg_status_does_not_fall_back_from_broken_managed_binary() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture().await;
    let session = login(&fixture).await;
    let tools = fixture.dir.join("tools");
    std::fs::create_dir_all(&tools).expect("建 tools");
    let broken = tools.join("ffmpeg");
    std::fs::write(&broken, b"#!/bin/sh\nexit 1\n").expect("写文件");
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).expect("设权限");

    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/assets/ffmpeg-status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(body["managed_installed"], true);
    assert_eq!(body["installed"], false);
    assert_eq!(body["source"], "managed");
    assert!(body["path"].is_null());
}

#[tokio::test]
async fn ffmpeg_status_reports_non_executable_managed_file() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture().await;
    let session = login(&fixture).await;
    let tools = fixture.dir.join("tools");
    std::fs::create_dir_all(&tools).expect("建 tools");
    let path = tools.join("ffmpeg");
    std::fs::write(&path, b"#!/bin/sh\n").expect("写文件");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("设权限");

    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/assets/ffmpeg-status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(body["managed_installed"], false);
    assert_eq!(body["installed"], false);
    assert_eq!(body["source"], "managed");
    assert!(body["path"].is_null());
}

#[tokio::test]
async fn ffprobe_status_reports_managed_version() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture().await;
    let session = login(&fixture).await;
    let tools = fixture.dir.join("tools");
    std::fs::create_dir_all(&tools).expect("建 tools");
    let path = tools.join("ffprobe");
    std::fs::write(&path, b"#!/bin/sh\necho \"ffprobe version 6.1.1-test\"\n").expect("写文件");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("设权限");

    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/assets/ffmpeg-status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(body["ffprobe_installed"], true);
    assert_eq!(body["ffprobe_version"], "ffprobe version 6.1.1-test");
    assert_eq!(body["ffprobe_source"], "managed");
    assert!(body["ffprobe_path"]
        .as_str()
        .expect("路径")
        .ends_with("ffprobe"));
    assert_eq!(body["ffprobe_managed_installed"], true);
}

#[tokio::test]
async fn ffprobe_status_reports_non_executable_managed_file() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture().await;
    let session = login(&fixture).await;
    let tools = fixture.dir.join("tools");
    std::fs::create_dir_all(&tools).expect("建 tools");
    let path = tools.join("ffprobe");
    std::fs::write(&path, b"#!/bin/sh\n").expect("写文件");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("设权限");

    let body: serde_json::Value = serde_json::from_str(
        &fixture
            .client
            .get(format!("{}/api/panel/assets/ffmpeg-status", fixture.base))
            .header("authorization", format!("Bearer {session}"))
            .send()
            .await
            .expect("请求")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON");
    assert_eq!(body["ffprobe_installed"], false);
    assert!(body["ffprobe_version"].is_null());
    assert_eq!(body["ffprobe_source"], "managed");
    assert_eq!(body["ffprobe_managed_installed"], true);
}

#[tokio::test]
async fn ffmpeg_remove_requires_admin() {
    let fixture = fixture().await;
    let session: String = serde_json::from_str::<serde_json::Value>(
        &fixture
            .client
            .post(format!("{}/api/panel/login", fixture.base))
            .header("content-type", "application/json")
            .body(r#"{"username":"viewer","password":"viewer"}"#)
            .send()
            .await
            .expect("登录")
            .text()
            .await
            .expect("正文"),
    )
    .expect("JSON")["token"]
        .as_str()
        .expect("token")
        .to_string();
    let response = fixture
        .client
        .post(format!("{}/api/panel/tools/ffmpeg/remove", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ffmpeg_remove_rejects_during_install() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定端口");
    let addr = listener.local_addr().expect("取端口");
    tokio::spawn(async move {
        let app = axum::Router::new().fallback(|| async {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            b"not-gzip".to_vec()
        });
        let _ = axum::serve(listener, app).await;
    });
    fixture
        .state
        .ffmpeg_install
        .set_base_url(format!("http://{addr}"));

    let install = fixture
        .client
        .post(format!("{}/api/panel/tools/ffmpeg/install", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("安装");
    assert_eq!(install.status(), StatusCode::OK);
    let remove = fixture
        .client
        .post(format!("{}/api/panel/tools/ffmpeg/remove", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("删除");
    assert_eq!(remove.status(), StatusCode::CONFLICT);

    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture.state.ffmpeg_install.running() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!fixture.state.ffmpeg_install.running());
}

#[tokio::test]
async fn sort_view_persists_base_order_and_changes_only_playback_order() {
    let fixture = fixture().await;
    let session = login(&fixture).await;

    let created = json!({
        "id": "sv",
        "name": "排序视图组",
        "mode": "proxy",
        "access": "public",
        "channels": [
            { "id": "a", "name": "Alpha", "url": "http://upstream/a.m3u8" },
            { "id": "b", "name": "Beta", "url": "http://upstream/b.m3u8" },
            { "id": "g", "name": "Gamma", "url": "http://upstream/g.m3u8" }
        ]
    });
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups",
        Some(created),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let playlist = |rest: &'static str| {
        let fixture = &fixture;
        async move {
            let response = fetch(fixture, &fixture.sub(&fixture.token, rest)).await;
            assert_eq!(response.status(), StatusCode::OK);
            response.text().await.expect("读订阅")
        }
    };
    let assert_order = |body: &str, ids: &[&str], gid: &str| {
        let positions = channel_positions(body, ids, gid);
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "期望顺序 {:?}，正文:\n{body}",
            ids
        );
    };

    let base_body = playlist("playlist.m3u").await;
    assert_order(&base_body, &["a", "b", "g"], "sv");
    assert_order(&playlist("sv/playlist.m3u").await, &["a", "b", "g"], "sv");

    let before_invalid = config_revision(&fixture, &session).await;

    for bad in [
        json!({"items": [
            {"key": "gamma", "name": "Gamma", "zone": "top"},
            {"key": "gamma", "name": "Gamma", "zone": "bottom"}
        ]}),
        json!({"items": [{"key": "beta", "name": "Gamma", "zone": "top"}]}),
        json!({"items": [{"key": "gamma", "name": "Gamma", "zone": "middle"}]}),
    ] {
        let (status, _) = panel_call(
            &fixture,
            &session,
            reqwest::Method::PUT,
            "/api/panel/groups/sv/sort-view",
            Some(bad),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups",
        Some(json!({
            "id": "sv-bad",
            "name": "坏视图组",
            "mode": "proxy",
            "access": "public",
            "sort_view": {"items": [{"key": "wrong", "name": "A", "zone": "top"}]}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        config_revision(&fixture, &session).await,
        before_invalid,
        "非法视图不得改动配置版本"
    );

    let view = json!({"items": [
        {"key": "gamma", "name": "Gamma", "zone": "top"},
        {"key": "beta", "name": "Beta", "zone": "bottom"}
    ]});
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sv/sort-view",
        Some(view.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let group = exported_group(&fixture, &session, "sv").await;
    let channel_ids: Vec<&str> = group["channels"]
        .as_array()
        .expect("频道数组")
        .iter()
        .map(|channel| channel["id"].as_str().expect("频道 id"))
        .collect();
    assert_eq!(channel_ids, vec!["a", "b", "g"], "导出保留基础顺序");
    assert_eq!(group["sort_view"]["items"][0]["key"], "gamma");
    assert_eq!(group["sort_view"]["items"][1]["zone"], "bottom");

    assert_order(&playlist("playlist.m3u").await, &["g", "a", "b"], "sv");
    assert_order(&playlist("sv/playlist.m3u").await, &["g", "a", "b"], "sv");

    // 分组局部更新不带 sort_view 时保留视图；显式传 null 时清除。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sv",
        Some(json!({"name": "改名组"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let group = exported_group(&fixture, &session, "sv").await;
    assert_eq!(group["name"], "改名组");
    assert_eq!(
        group["sort_view"]["items"]
            .as_array()
            .expect("视图项")
            .len(),
        2
    );
    assert_eq!(
        group["channels"]
            .as_array()
            .expect("频道数组")
            .iter()
            .map(|channel| channel["id"].as_str().expect("频道 id"))
            .collect::<Vec<_>>(),
        vec!["a", "b", "g"]
    );

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sv",
        Some(json!({"sort_view": {"items": [{"key": "wrong", "name": "A"}]}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sv",
        Some(json!({"sort_view": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let group = exported_group(&fixture, &session, "sv").await;
    assert!(group.get("sort_view").is_none(), "null 清除视图");
    assert_order(&playlist("playlist.m3u").await, &["a", "b", "g"], "sv");

    // 空 items 等价于删除；DELETE 幂等清除；未知分组返回 404。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sv/sort-view",
        Some(view.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sv/sort-view",
        Some(json!({"items": []})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_order(&playlist("playlist.m3u").await, &["a", "b", "g"], "sv");

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sv/sort-view",
        Some(view.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::DELETE,
        "/api/panel/groups/sv/sort-view",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(exported_group(&fixture, &session, "sv")
        .await
        .get("sort_view")
        .is_none());
    assert_order(&playlist("playlist.m3u").await, &["a", "b", "g"], "sv");
    let before_missing = config_revision(&fixture, &session).await;
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/missing/sort-view",
        Some(json!({"items": [{"key": "wrong", "name": "A", "zone": "top"}]})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "缺组优先返回 404，先于请求体校验"
    );
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/missing/sort-view",
        Some(view.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::DELETE,
        "/api/panel/groups/missing/sort-view",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        config_revision(&fixture, &session).await,
        before_missing,
        "缺组请求不得写入配置或改动版本"
    );

    // 全量配置保存先校验原始输入，不静默修复坏视图。
    let (_, mut config) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/config",
        None,
    )
    .await;
    let group_slot = config["groups"]
        .as_array_mut()
        .expect("分组数组")
        .iter_mut()
        .find(|group| group["id"] == "sv")
        .expect("应有 sv");
    group_slot["sort_view"] = json!({"items": [{"key": "beta", "name": "Gamma"}]});
    let bad_revision = config["revision"].clone();
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/config",
        Some(config),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        config_revision(&fixture, &session).await,
        bad_revision,
        "非法配置保存不得改动版本"
    );

    let (_, mut config) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/config",
        None,
    )
    .await;
    let group_slot = config["groups"]
        .as_array_mut()
        .expect("分组数组")
        .iter_mut()
        .find(|group| group["id"] == "sv")
        .expect("应有 sv");
    group_slot["sort_view"] = view.clone();
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/config",
        Some(config),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let group = exported_group(&fixture, &session, "sv").await;
    assert_eq!(
        group["sort_view"]["items"]
            .as_array()
            .expect("视图项")
            .len(),
        2
    );
    assert_order(&playlist("playlist.m3u").await, &["g", "a", "b"], "sv");

    // JSON 导入保留视图；force 导入整体替换并按请求体刷新视图；非法视图拒绝。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/import",
        Some(json!([{
            "id": "svi",
            "name": "导入视图组",
            "mode": "proxy",
            "access": "public",
            "channels": [
                { "id": "i1", "name": "One", "url": "http://upstream/1.m3u8" },
                { "id": "i2", "name": "Two", "url": "http://upstream/2.m3u8" }
            ],
            "sort_view": {"items": [{"key": "two", "name": "Two", "zone": "top"}]}
        }])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let group = exported_group(&fixture, &session, "svi").await;
    assert_eq!(group["sort_view"]["items"][0]["key"], "two");
    let imported_body = playlist("playlist.m3u").await;
    assert_order(&imported_body, &["i2", "i1"], "svi");

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/import",
        Some(json!([{
            "id": "sv-bad-2",
            "name": "坏导入组",
            "mode": "proxy",
            "access": "public",
            "sort_view": {"items": [{"key": "wrong", "name": "A"}]}
        }])),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/import/force",
        Some(json!([{
            "id": "svi",
            "name": "覆盖视图组",
            "mode": "proxy",
            "access": "public",
            "channels": [
                { "id": "i1", "name": "One", "url": "http://upstream/1.m3u8" },
                { "id": "i2", "name": "Two", "url": "http://upstream/2.m3u8" }
            ]
        }])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let group = exported_group(&fixture, &session, "svi").await;
    assert!(
        group.get("sort_view").is_none(),
        "force 导入按请求体重置视图"
    );
    let imported_body = playlist("playlist.m3u").await;
    assert_order(&imported_body, &["i1", "i2"], "svi");
}

/// 分组页读模型：分组汇总不携带频道数组，频道列表只返回精简字段。
#[tokio::test]
async fn panel_group_read_model_separates_summary_channels_and_order() {
    let fixture = fixture_with_extra(r#"{"quality":{"enabled":true}}"#).await;
    let session = login(&fixture).await;
    // 夹具里的手工频道默认关闭失败隐藏（硬免检）；打开后参与质量检测。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/pg",
        Some(json!({ "offline_on_fail": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 分组头列表：不带 channels，带汇总字段。
    let (status, body) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let meta = &body["meta"];
    assert_eq!(meta["quality_enabled"], json!(true));
    assert!(
        meta["play_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "分组页读模型返回可复制订阅链接的播放凭证: {meta}"
    );
    assert!(meta["sources"].is_array(), "{meta}");
    let groups = body["items"].as_array().expect("分组数组");
    assert_eq!(groups.len(), 7);
    let pg = groups
        .iter()
        .find(|group| group["id"] == "pg")
        .expect("pg 分组");
    assert!(pg.get("channels").is_none(), "分组头不应携带频道数组: {pg}");
    assert_eq!(pg["channel_total"], json!(1));
    assert_eq!(pg["quality_summary"]["tested"], json!(0));
    assert_eq!(pg["quality_summary"]["valid"], json!(0));
    assert_eq!(pg["quality_summary"]["exempt"], json!(0));
    assert_eq!(pg["view_summary"]["has_view"], json!(false));

    // 频道列表：精简字段与展示状态。
    let (status, page) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?gid=pg",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], json!(1));
    assert_eq!(page["has_more"], json!(false));
    assert_eq!(page["facets"]["total_groups"], json!(1));
    let item = &page["items"][0];
    assert_eq!(item["cid"], json!("c1"));
    assert_eq!(item["gid"], json!("pg"));
    assert!(item.get("headers").is_none(), "列表不返回完整配置: {item}");
    assert!(
        item["play_url"]
            .as_str()
            .is_some_and(|url| url.contains("/api/play") && url.contains("/pg/c1.m3u8")),
        "列表返回可复制的播放地址: {item}"
    );
    assert_eq!(item["probe"]["source"], json!("quality"));
    assert_eq!(item["probe"]["state"], json!("none"));
    assert!(item["probe"]["quality"].is_null());

    // 关键字筛选在服务端完成，并返回命中分组计数。
    let (status, filtered) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?q=%E4%B8%BB%E6%B8%85%E5%8D%95",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["total"], json!(1));
    assert_eq!(filtered["items"][0]["gid"], json!("pm"));

    // 非法筛选与非法分页参数返回 400。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?probe=bad",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?access=private",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?limit=abc",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?gid=ghost",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 频道详情只在按需打开时读取完整配置与生效设置。
    let (status, detail) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups/pg/channels/c1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["channel"]["id"], json!("c1"));
    assert!(detail["channel"]["url"].is_string());
    assert!(detail["effective"]["exempt"].is_null());
    assert_eq!(detail["effective"]["source_layer"], json!("global"));
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups/pg/channels/ghost",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 大列表分页不会被候选失败记录挤占：新增两个频道后分页可翻完。
    let live = format!("{}/live.m3u8", fixture.upstream);
    for (cid, name) in [("c2", "第二个频道"), ("c3", "第三个频道")] {
        let (status, _) = panel_call(
            &fixture,
            &session,
            reqwest::Method::POST,
            "/api/panel/groups/pg/channels",
            Some(json!({ "id": cid, "name": name, "url": live })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, first) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?gid=pg&limit=2&offset=0",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["total"], json!(3));
    assert_eq!(first["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(first["has_more"], json!(true));
    let (status, second) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?gid=pg&limit=2&offset=2",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(second["has_more"], json!(false));

    // 专用排序接口只改顺序；不再读写整份配置。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/pg/order",
        Some(json!({ "action": "after", "anchor": "pm" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = body["items"]
        .as_array()
        .expect("分组数组")
        .iter()
        .filter_map(|group| group["id"].as_str())
        .collect();
    assert_eq!(ids[0], "pm");
    assert_eq!(ids[1], "pg");

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/pg/channels/c3/order",
        Some(json!({ "action": "top" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, ordered) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?gid=pg&order=base",
        None,
    )
    .await;
    let cids: Vec<&str> = ordered["items"]
        .as_array()
        .expect("频道数组")
        .iter()
        .filter_map(|item| item["cid"].as_str())
        .collect();
    assert_eq!(cids, vec!["c3", "c1", "c2"]);

    // 有排序视图时拒绝行内排序。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/pg/sort-view",
        Some(json!({ "items": [{ "key": "第二个频道", "name": "第二个频道" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/pg/channels/c3/order",
        Some(json!({ "action": "down" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/pg/channels/c3/order",
        Some(json!({ "action": "before" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups/pg/order",
        Some(json!({ "action": "before", "anchor": "ghost" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// 频道列表状态筛选与分组汇总使用同一份质量结果。
#[tokio::test]
async fn panel_channel_list_filters_by_probe_state() {
    let fixture = fixture_with_extra(r#"{"quality":{"enabled":true}}"#).await;
    let session = login(&fixture).await;
    for gid in ["pg", "pm", "op"] {
        let (status, _) = panel_call(
            &fixture,
            &session,
            reqwest::Method::PUT,
            &format!("/api/panel/groups/{gid}"),
            Some(json!({ "offline_on_fail": true })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    // 手工频道默认参与检测。显式免检才能命中免检筛选。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/pt",
        Some(json!({ "quality": { "enabled": false } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let seed = |gid: &str, cid: &str, name: &str, ok: bool, action: &str, reason: &str| {
        let item = tv_buddy::quality::store::QualityResult {
            key: format!("channel:{gid}/{cid}"),
            scope: "manual".into(),
            source_id: String::new(),
            source_key: String::new(),
            gid: gid.into(),
            cid: cid.into(),
            name: name.into(),
            target_group: String::new(),
            url_hash: "hash".into(),
            url: "http://upstream/x.m3u8".into(),
            action: action.into(),
            reason: reason.into(),
            ok,
            delay_ms: Some(35),
            speed_kib: Some(800),
            checked_at: 100,
            next_check_at: 200,
            measured_at: 100,
            updated_at_ms: 100,
            ..Default::default()
        };
        fixture
            .state
            .quality_store
            .upsert(&item)
            .expect("写质量结果");
    };
    seed("pg", "c1", "媒体清单频道", false, "removed", "unreachable");
    seed("pm", "c1", "主清单频道", true, "admitted", "pass");

    let (status, ok_only) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?probe=ok",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ok_only}");
    assert_eq!(ok_only["total"], json!(1));
    assert_eq!(ok_only["items"][0]["gid"], json!("pm"));
    assert_eq!(ok_only["items"][0]["probe"]["state"], json!("ok"));
    assert_eq!(
        ok_only["items"][0]["probe"]["quality"]["action"],
        json!("admitted")
    );

    let (status, error_only) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?probe=error",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{error_only}");
    assert_eq!(error_only["total"], json!(1));
    assert_eq!(error_only["items"][0]["gid"], json!("pg"));

    let (status, none_only) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?probe=none",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{none_only}");
    // 未检测的普通频道与归档频道归入“暂无结果”。
    assert_eq!(none_only["total"], json!(4));
    let none_gids: Vec<&str> = none_only["items"]
        .as_array()
        .expect("频道数组")
        .iter()
        .filter_map(|item| item["gid"].as_str())
        .collect();
    assert!(none_gids.contains(&"op"));
    assert!(none_gids.contains(&"ar"));
    assert!(none_gids.contains(&"badlist"));
    assert!(none_gids.contains(&"badseg"));

    let (status, exempt_only) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/channels?probe=exempt",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{exempt_only}");
    assert_eq!(exempt_only["total"], json!(1));
    assert_eq!(exempt_only["items"][0]["gid"], json!("pt"));
    assert!(
        exempt_only["items"]
            .as_array()
            .expect("频道数组")
            .iter()
            .all(|item| item["gid"] != "ar"),
        "归档组频道不得算作免检: {exempt_only}"
    );

    // 分组头汇总包含这些结果。
    let (status, groups) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = groups["items"].as_array().expect("分组数组");
    let pg = items.iter().find(|group| group["id"] == "pg").expect("pg");
    assert_eq!(pg["quality_summary"]["tested"], json!(1));
    assert_eq!(pg["quality_summary"]["valid"], json!(0));
    let pm = items.iter().find(|group| group["id"] == "pm").expect("pm");
    assert_eq!(pm["quality_summary"]["tested"], json!(1));
    assert_eq!(pm["quality_summary"]["valid"], json!(1));
    let ar = items.iter().find(|group| group["id"] == "ar").expect("ar");
    assert_eq!(
        ar["quality_summary"]["exempt"],
        json!(0),
        "归档组汇总不得计入免检: {ar}"
    );
}

async fn preview_login(fixture: &Fixture, username: &str, password: &str) -> String {
    let response = fixture
        .client
        .post(format!("{}/api/panel/login", fixture.base))
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::json!({"username": username, "password": password}).to_string())
        .send()
        .await
        .expect("面板登录");
    assert_eq!(response.status(), StatusCode::OK);
    let value: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("登录正文")).expect("登录 JSON");
    value["token"].as_str().expect("登录令牌").to_string()
}

async fn preview_post(
    fixture: &Fixture,
    token: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut request = fixture
        .client
        .post(format!("{}/api/panel/play/session", fixture.base))
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_string(&body).expect("请求 JSON"));
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = request.send().await.expect("创建预览会话");
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    (status, value)
}

async fn preview_delete(
    fixture: &Fixture,
    token: Option<&str>,
    id: &str,
) -> (StatusCode, serde_json::Value) {
    let mut request = fixture
        .client
        .delete(format!("{}/api/panel/play/session/{id}", fixture.base));
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = request.send().await.expect("删除预览会话");
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    (status, value)
}

fn first_preview_line(body: &str, marker: &str) -> String {
    body.lines()
        .find(|line| !line.starts_with('#') && line.contains(marker))
        .unwrap_or_else(|| panic!("缺少预览地址 {marker}：{body}"))
        .trim()
        .to_string()
}

#[tokio::test]
async fn preview_session_requires_admin() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let viewer = preview_login(&fixture, "viewer", "viewer").await;
    let target =
        json!({"target": {"type": "url", "url": format!("{}/live.m3u8", fixture.upstream)}});
    let (status, _) = preview_post(&fixture, None, target.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = preview_post(&fixture, Some(&viewer), target.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = preview_post(&fixture, Some(&admin), target).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().expect("会话 ID");
    assert_eq!(id.len(), 32);
    assert!(id
        .chars()
        .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
    assert_eq!(body["protocol"], json!("hls"));
    assert!(body["expires_at"].as_u64().unwrap_or(0) > 0);
    assert_eq!(body["note"], json!("临时预览，不修改配置"));
    assert_eq!(
        body["play_url"],
        json!(format!("{}/api/preview/{id}.m3u8", fixture.base))
    );
}

#[tokio::test]
async fn preview_hls_rewrites_playlist_and_proxies_segments() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {
            "type": "url",
            "url": format!("{}/live.m3u8", fixture.upstream),
            "headers": {"X-Token": "abc123"}
        }}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().expect("会话 ID").to_string();
    let play_url = body["play_url"].as_str().expect("播放地址").to_string();
    let response = fixture.client.get(&play_url).send().await.expect("根清单");
    assert_eq!(response.status(), StatusCode::OK);
    let root = response.text().await.expect("正文");
    assert!(root.contains("# x-token=abc123"), "{root}");
    assert!(root.contains(&format!("/api/preview/{id}/item/")), "{root}");
    assert!(!root.contains("seg1.ts"), "{root}");
    let item = first_preview_line(&root, "/api/preview/");
    let item_url = if item.starts_with("http") {
        item
    } else {
        format!("{}{}", fixture.base, item)
    };
    let response = fixture.client.get(&item_url).send().await.expect("切片");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.expect("切片正文").as_ref(), SEGMENT);

    // 主清单里的变体也走改写。
    let (status, master) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": format!("{}/master.m3u8", fixture.upstream)}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{master}");
    let master_url = master["play_url"].as_str().expect("主清单地址");
    let root = fixture
        .client
        .get(master_url)
        .send()
        .await
        .expect("主清单")
        .text()
        .await
        .expect("主清单正文");
    assert!(root.contains("/item/"), "{root}");
    let variant = first_preview_line(&root, "/api/preview/");
    let variant_url = if variant.starts_with("http") {
        variant
    } else {
        format!("{}{}", fixture.base, variant)
    };
    let variant_body = fixture
        .client
        .get(&variant_url)
        .send()
        .await
        .expect("变体")
        .text()
        .await
        .expect("变体正文");
    let segment = first_preview_line(&variant_body, "/api/preview/");
    let segment_url = if segment.starts_with("http") {
        segment
    } else {
        format!("{}{}", fixture.base, segment)
    };
    let response = fixture
        .client
        .get(&segment_url)
        .send()
        .await
        .expect("变体切片");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.expect("切片正文").as_ref(), SEGMENT);

    // 删除后播放地址失效，清单不再暴露上游地址。
    let (status, deleted) = preview_delete(&fixture, Some(&admin), &id).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted, json!({"ok": true}));
    let response = fixture
        .client
        .get(&play_url)
        .send()
        .await
        .expect("失效清单");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let text = response.text().await.expect("正文");
    assert!(!text.contains(&fixture.upstream), "{text}");
    let (status, missing) = preview_delete(&fixture, Some(&admin), &id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["error"], json!("会话不存在"));
    assert_eq!(missing["reason"], json!("not_found"));
}

#[tokio::test]
async fn preview_dash_playlist_and_segments_work() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": format!("{}/dash/live.mpd", fixture.upstream)}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["protocol"], json!("hls"));
    let id = body["id"].as_str().expect("会话 ID").to_string();
    let play_url = body["play_url"].as_str().expect("播放地址").to_string();
    let root = fixture
        .client
        .get(&play_url)
        .send()
        .await
        .expect("DASH 主清单")
        .text()
        .await
        .expect("主清单正文");
    assert!(
        root.contains(&format!("/api/preview/{id}/media/video_720p/index.txt")),
        "{root}"
    );
    let media_line = root
        .lines()
        .find(|line| line.contains(&format!("/api/preview/{id}/media/video_720p/index.txt")))
        .expect("媒体清单地址");
    let media_url = if media_line.starts_with("http") {
        media_line.to_string()
    } else {
        format!("{}{}", fixture.base, media_line)
    };
    let media = fixture
        .client
        .get(&media_url)
        .send()
        .await
        .expect("媒体清单")
        .text()
        .await
        .expect("媒体清单正文");
    assert_eq!(media.matches("#EXTINF:").count(), 4, "{media}");
    let segment = first_preview_line(&media, &format!("/api/preview/{id}/media/video_720p/"));
    let segment_url = if segment.starts_with("http") {
        segment
    } else {
        format!("{}{}", fixture.base, segment)
    };
    let response = fixture
        .client
        .get(&segment_url)
        .send()
        .await
        .expect("DASH 切片");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.bytes().await.expect("切片正文").as_ref(),
        b"dash-segment"
    );
}

#[tokio::test]
async fn preview_direct_streams_bytes_and_range() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": format!("{}/clip.mp4", fixture.upstream)}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["protocol"], json!("native"));
    let id = body["id"].as_str().expect("会话 ID");
    let play_url = body["play_url"].as_str().expect("播放地址");
    assert_eq!(
        play_url,
        format!("{}/api/preview/{id}/direct", fixture.base)
    );
    let response = fixture.client.get(play_url).send().await.expect("直链");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("video/mp4")
    );
    assert_eq!(
        response.bytes().await.expect("直链正文").as_ref(),
        b"mp4-bytes"
    );

    let response = fixture
        .client
        .get(play_url)
        .header(header::RANGE, "bytes=0-3")
        .send()
        .await
        .expect("Range 直链");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some("bytes 0-3/9")
    );
    assert_eq!(
        response.bytes().await.expect("Range 正文").as_ref(),
        b"mp4-"
    );
}

#[tokio::test]
async fn preview_rejects_html_upstream() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": format!("{}/html-page", fixture.upstream)}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
}

#[tokio::test]
async fn preview_flv_remuxes_to_hls_segments() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": format!("{}/live.flv", fixture.upstream)}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["protocol"], json!("hls"));
    let id = body["id"].as_str().expect("会话 ID").to_string();
    let play_url = body["play_url"].as_str().expect("播放地址").to_string();
    assert_eq!(play_url, format!("{}/api/preview/{id}.m3u8", fixture.base));
    let response = fixture
        .client
        .get(&play_url)
        .send()
        .await
        .expect("FLV 清单");
    assert_eq!(response.status(), StatusCode::OK);
    let root = response.text().await.expect("清单正文");
    assert!(root.starts_with("#EXTM3U"), "{root}");
    assert!(root.contains("#EXT-X-INDEPENDENT-SEGMENTS"), "{root}");
    assert!(
        root.contains(&format!("/api/preview/{id}/item/seg_")),
        "{root}"
    );
    assert!(!root.contains(&fixture.upstream), "{root}");
    let segment = first_preview_line(&root, &format!("/api/preview/{id}/item/"));
    let segment_url = if segment.starts_with("http") {
        segment
    } else {
        format!("{}{}", fixture.base, segment)
    };
    let response = fixture
        .client
        .get(&segment_url)
        .send()
        .await
        .expect("FLV 切片");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("video/mp2t")
    );
    let bytes = response.bytes().await.expect("切片正文");
    assert!(
        bytes.len() >= 188 && bytes.len() % 188 == 0,
        "{}",
        bytes.len()
    );
    assert!(bytes.chunks(188).all(|packet| packet[0] == 0x47));
    let (status, deleted) = preview_delete(&fixture, Some(&admin), &id).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let response = fixture
        .client
        .get(&play_url)
        .send()
        .await
        .expect("失效清单");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn preview_inherits_source_and_channel_headers() {
    let fixture = fixture_with_extra(
        r#"{"playlist":{"sources":[{"id":"ps1","name":"带请求头源","url":"http://placeholder.test/source.m3u","headers":["X-Token: abc123"]}]}}"#,
    )
    .await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let live = format!("{}/live.m3u8", fixture.upstream);
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": live, "source_id": "ps1"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let root = fixture
        .client
        .get(body["play_url"].as_str().expect("播放地址"))
        .send()
        .await
        .expect("源清单")
        .text()
        .await
        .expect("源清单正文");
    assert!(root.contains("# x-token=abc123"), "{root}");

    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "channel", "gid": "pg", "cid": "c1"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let root = fixture
        .client
        .get(body["play_url"].as_str().expect("播放地址"))
        .send()
        .await
        .expect("频道清单")
        .text()
        .await
        .expect("频道清单正文");
    assert!(root.contains("# x-token=abc123"), "{root}");
    assert!(root.contains("# x-group=group"), "{root}");
}

#[tokio::test]
async fn preview_validates_targets_and_session_limit() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    let live = format!("{}/live.m3u8", fixture.upstream);
    let cases = [
        (
            json!({"target": {"type": "url", "url": "ftp://example.com/a.m3u8"}}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"target": {"type": "channel", "gid": "ar", "cid": "c1"}}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"target": {"type": "channel", "gid": "pg", "cid": "nope"}}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"target": {"type": "url", "url": live, "source_id": "nope"}}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"target": {"type": "url", "url": format!("{}/missing.m3u8", fixture.upstream)}}),
            StatusCode::BAD_GATEWAY,
        ),
    ];
    for (target, expected) in cases {
        let (status, body) = preview_post(&fixture, Some(&admin), target.clone()).await;
        assert_eq!(status, expected, "{target} → {body}");
        assert!(body["error"].is_string(), "{body}");
        assert!(body["reason"].is_string(), "{body}");
    }
    let unknown = "0".repeat(64);
    let response = fixture
        .client
        .get(format!("{}/api/preview/{unknown}.m3u8", fixture.base))
        .send()
        .await
        .expect("未知会话");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let text = response.text().await.expect("正文");
    assert!(!text.contains(&fixture.upstream), "{text}");
    for _ in 0..tv_buddy::preview::MAX_SESSIONS {
        let (status, body) = preview_post(
            &fixture,
            Some(&admin),
            json!({"target": {"type": "url", "url": live}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": live}}),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body["error"].is_string(), "{body}");
    assert!(body["reason"].is_string(), "{body}");
}

#[tokio::test]
async fn group_id_preview_keeps_normal_playback() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"preview","name":"预览组","mode":"proxy","access":"open","channels":[{"id":"c1","name":"普通频道","url":"{upstream}/live.m3u8"}]}]}"#,
    )
    .await;
    let response = fetch(
        &fixture,
        &format!("/api/play/preview/c1.m3u8?token={}", fixture.token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("读清单");
    assert!(body.contains("#EXTM3U"), "{body}");
    assert!(
        body.contains("/media/preview/c1/"),
        "普通频道仍应生成本地切片地址：{body}"
    );
}

#[tokio::test]
async fn preview_channel_rejects_missing_or_non_http_url() {
    let fixture = fixture_with_extra(
        r#"{"groups":[{"id":"v","name":"校验组","mode":"proxy","access":"open","channels":[{"id":"empty","name":"空地址","url":""},{"id":"ftp","name":"FTP","url":"ftp://example.com/a.m3u8"}]}]}"#,
    )
    .await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    for (cid, reason) in [("empty", "missing_url"), ("ftp", "unsupported_scheme")] {
        let (status, body) = preview_post(
            &fixture,
            Some(&admin),
            json!({"target": {"type": "channel", "gid": "v", "cid": cid}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{cid} → {body}");
        assert_eq!(body["reason"], json!(reason), "{cid} → {body}");
    }
}

#[tokio::test]
async fn preview_dash_refetch_failure_returns_502() {
    let fixture =
        fixture_with_extra(r#"{"cache":{"dash":{"retry_max":0,"retry_initial_ms":1}}}"#).await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    PREVIEW_MPD_FAIL.store(false, Ordering::SeqCst);
    let (status, body) = preview_post(
        &fixture,
        Some(&admin),
        json!({"target": {"type": "url", "url": format!("{}/dash/flaky.mpd", fixture.upstream)}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().expect("会话 ID").to_string();

    PREVIEW_MPD_FAIL.store(true, Ordering::SeqCst);
    let response = fixture
        .client
        .get(format!(
            "{}/api/preview/{id}/media/video_720p/stale.m4s",
            fixture.base
        ))
        .send()
        .await
        .expect("媒体清单请求");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    PREVIEW_MPD_FAIL.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn preview_rejects_encrypted_dash_with_clear_reason() {
    let fixture = fixture().await;
    let admin = preview_login(&fixture, "admin", "admin").await;
    for path in ["dash/enc.mpd", "dash/enc-init.mpd"] {
        let target = json!({
            "target": {"type": "url", "url": format!("{}/{}", fixture.upstream, path)}
        });
        let (status, body) = preview_post(&fixture, Some(&admin), target).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(body["reason"], json!("encrypted"), "{path}: {body}");
        assert_eq!(
            body["error"],
            json!("上游使用 DRM 加密，预览不支持解密"),
            "{path}: {body}"
        );
    }
    assert_eq!(fixture.state.preview.count(), 0, "加密会话不得残留");
}

#[tokio::test]
async fn preview_dash_multitrack_keeps_both_track_entries() {
    let fixture = fixture().await;
    MULTI_MPD_HITS.store(0, Ordering::SeqCst);
    let config = tv_buddy::dash_hls::PreviewDashConfig {
        upstream: format!("{}/dash/multi.mpd", fixture.upstream),
        headers: Vec::new(),
        proxy: None,
        keep_seconds: 2,
        pool: 1,
    };
    let master = fixture
        .state
        .dash_hls
        .preview_master(&fixture.state, "multi", config, &fixture.base)
        .await
        .expect("主清单");
    assert!(
        master.contains("/api/preview/multi/media/video_720p/index.txt"),
        "{master}"
    );
    assert!(
        master.contains("/api/preview/multi/media/audio-zh/index.txt"),
        "{master}"
    );

    let response = fixture
        .state
        .dash_hls
        .preview_serve(
            &fixture.state,
            "multi",
            "video_720p/index.txt",
            &fixture.base,
        )
        .await
        .expect("视频清单");
    let video_playlist = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("视频清单正文");
    let video_playlist = String::from_utf8_lossy(&video_playlist);
    let video_segment = video_playlist
        .lines()
        .find(|line| {
            !line.starts_with('#') && line.contains("/api/preview/multi/media/video_720p/")
        })
        .expect("视频切片地址")
        .split("/api/preview/multi/media/")
        .nth(1)
        .expect("视频切片路径")
        .to_string();

    let response = fixture
        .state
        .dash_hls
        .preview_serve(&fixture.state, "multi", "audio-zh/index.txt", &fixture.base)
        .await
        .expect("音频清单");
    let audio_playlist = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("音频清单正文");
    let audio_playlist = String::from_utf8_lossy(&audio_playlist);
    let audio_segment = audio_playlist
        .lines()
        .find(|line| !line.starts_with('#') && line.contains("/api/preview/multi/media/audio-zh/"))
        .expect("音频切片地址")
        .split("/api/preview/multi/media/")
        .nth(1)
        .expect("音频切片路径")
        .to_string();

    let hits_before_segments = MULTI_MPD_HITS.load(Ordering::SeqCst);
    assert_eq!(hits_before_segments, 3, "主清单 + 两次媒体清单各抓一次");

    let response = fixture
        .state
        .dash_hls
        .preview_serve(&fixture.state, "multi", &video_segment, &fixture.base)
        .await
        .expect("视频切片响应");
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("视频切片正文");
    assert_eq!(bytes.as_ref(), b"multi-video");

    let response = fixture
        .state
        .dash_hls
        .preview_serve(&fixture.state, "multi", &audio_segment, &fixture.base)
        .await
        .expect("音频切片响应");
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("音频切片正文");
    assert_eq!(bytes.as_ref(), b"multi-audio");
    assert_eq!(
        MULTI_MPD_HITS.load(Ordering::SeqCst),
        hits_before_segments,
        "两轨条目应同时保留，切片不再重拉 MPD"
    );
}

#[tokio::test]
async fn preview_dash_falls_back_to_next_base_url() {
    POOL_A_HITS.store(0, Ordering::SeqCst);
    POOL_B_HITS.store(0, Ordering::SeqCst);
    let fixture =
        fixture_with_extra(r#"{"cache":{"dash":{"retry_max":2,"retry_initial_ms":1}}}"#).await;
    let config = tv_buddy::dash_hls::PreviewDashConfig {
        upstream: format!("{}/dash/pool/live.mpd", fixture.upstream),
        headers: Vec::new(),
        proxy: None,
        keep_seconds: 0,
        pool: 1,
    };
    let master = fixture
        .state
        .dash_hls
        .preview_master(&fixture.state, "pool", config, &fixture.base)
        .await
        .expect("主清单");
    assert!(
        master.contains("/api/preview/pool/media/video_720p/index.txt"),
        "{master}"
    );

    let response = fixture
        .state
        .dash_hls
        .preview_serve(
            &fixture.state,
            "pool",
            "video_720p/index.txt",
            &fixture.base,
        )
        .await
        .expect("媒体清单");
    let media = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("媒体清单正文");
    let media = String::from_utf8_lossy(&media);
    let segment = media
        .lines()
        .find(|line| !line.starts_with('#') && line.contains("/api/preview/pool/media/video_720p/"))
        .expect("切片地址")
        .split("/api/preview/pool/media/")
        .nth(1)
        .expect("切片路径")
        .to_string();

    let response = fixture
        .state
        .dash_hls
        .preview_serve(&fixture.state, "pool", &segment, &fixture.base)
        .await
        .expect("切片响应");
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("切片正文");
    assert_eq!(bytes.as_ref(), b"pool-segment");
    assert_eq!(
        POOL_A_HITS.load(Ordering::SeqCst),
        3,
        "首个地址应重试 retry_max + 1 次"
    );
    assert_eq!(POOL_B_HITS.load(Ordering::SeqCst), 1);
}

async fn response_json(response: reqwest::Response) -> serde_json::Value {
    let bytes = response.bytes().await.expect("读取响应体");
    serde_json::from_slice(&bytes).expect("解析响应 JSON")
}

#[tokio::test]
async fn group_match_settings_cascade_and_preview_contract() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let base = fixture.base.clone();

    let get_playlist = || {
        fixture
            .client
            .get(format!("{base}/api/panel/playlist"))
            .header("authorization", &auth)
            .send()
    };
    let put_settings = |body: serde_json::Value| {
        fixture
            .client
            .put(format!("{base}/api/panel/playlist/settings"))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let mut playlist: serde_json::Value =
        response_json(get_playlist().await.expect("读取 playlist")).await;
    assert_eq!(playlist["group_matches"], serde_json::json!([]));

    let rule = json!({
        "id": "gm-1",
        "enabled": true,
        "source_scope": "selected",
        "sources": ["s-missing"],
        "target_group": "pg",
        "include": ["卫生"],
        "exclude": []
    });
    playlist["group_matches"] = json!([rule]);
    let response = put_settings(playlist.clone()).await.expect("保存规则");
    assert_eq!(response.status(), StatusCode::OK);

    let saved: serde_json::Value =
        response_json(get_playlist().await.expect("再读 playlist")).await;
    assert_eq!(saved["group_matches"][0]["id"], "gm-1");
    assert_eq!(saved["group_matches"][0]["target_group"], "pg");

    // 缺少字段时保留现有规则。
    let mut without = playlist.clone();
    without
        .as_object_mut()
        .expect("对象")
        .remove("group_matches");
    let response = put_settings(without).await.expect("缺键保存");
    assert_eq!(response.status(), StatusCode::OK);
    let kept: serde_json::Value = response_json(get_playlist().await.expect("读取")).await;
    assert_eq!(kept["group_matches"].as_array().expect("数组").len(), 1);

    // 结构化 400。
    let mut invalid = playlist.clone();
    invalid["group_matches"] = json!([{
        "id": "gm-2",
        "target_group": "pg",
        "include": []
    }]);
    let response = put_settings(invalid.clone()).await.expect("非法规则");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response_json(response).await;
    assert_eq!(body["code"], "group_match_invalid");
    assert_eq!(body["rule_index"], 0);
    assert_eq!(body["field"], "include");

    // 预览校验与空源成功响应。
    let response = fixture
        .client
        .post(format!("{base}/api/panel/playlist/group-matches/preview"))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(json!({ "rules": invalid["group_matches"], "source_ids": [] }).to_string())
        .send()
        .await
        .expect("非法预览");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response_json(response).await;
    assert_eq!(body["rule_index"], 0);

    let response = fixture
        .client
        .post(format!("{base}/api/panel/playlist/group-matches/preview"))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(json!({ "rules": [rule], "source_ids": [] }).to_string())
        .send()
        .await
        .expect("空源预览");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response_json(response).await;
    assert_eq!(body["total"], 0);
    assert_eq!(body["sources"], serde_json::json!([]));

    // 分组引用计数与删除分组级联停用规则。
    let groups: serde_json::Value = response_json(
        fixture
            .client
            .get(format!("{base}/api/panel/groups"))
            .header("authorization", &auth)
            .send()
            .await
            .expect("读取分组"),
    )
    .await;
    let pg = groups["items"]
        .as_array()
        .expect("分组数组")
        .iter()
        .find(|item| item["id"] == "pg")
        .expect("应有 pg");
    assert_eq!(pg["match_rule_refs"], 1);
    let response = fixture
        .client
        .delete(format!("{base}/api/panel/groups/pg"))
        .header("authorization", &auth)
        .send()
        .await
        .expect("删除分组");
    assert_eq!(response.status(), StatusCode::OK);
    let after: serde_json::Value = response_json(get_playlist().await.expect("读取")).await;
    assert_eq!(after["group_matches"][0]["enabled"], false);

    // 显式空数组清空规则。
    playlist["group_matches"] = json!([]);
    let response = put_settings(playlist).await.expect("清空规则");
    assert_eq!(response.status(), StatusCode::OK);
    let cleared: serde_json::Value = response_json(get_playlist().await.expect("读取")).await;
    assert_eq!(cleared["group_matches"], serde_json::json!([]));
}

#[tokio::test]
async fn same_name_rules_limit_and_order_subscription_output() {
    let extra = r#"{
        "quality": { "enabled": true, "probe_mode": "speed", "max_channels_per_run": 10 }
    }"#;
    let fixture = fixture_with_extra(extra).await;
    let session = login(&fixture).await;

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups",
        Some(json!({
            "id": "sn",
            "name": "同名组",
            "mode": "proxy",
            "access": "public",
            "channels": [
                { "id": "a1", "name": "CCTV-1", "url": "http://upstream/sn-a1.m3u8" },
                { "id": "b", "name": "CCTV-2", "url": "http://upstream/sn-b.m3u8" },
                { "id": "a2", "name": "cctv-1 ", "url": "http://upstream/sn-a2.m3u8" }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let seed = |cid: &str, url: &str, speed: u32, width: u16, height: u16| {
        fixture
            .state
            .quality_store
            .upsert(&tv_buddy::quality::store::QualityResult {
                key: format!("channel:sn/{cid}"),
                scope: "manual".into(),
                gid: "sn".into(),
                cid: cid.into(),
                name: "CCTV-1".into(),
                url: url.into(),
                url_hash: tv_buddy::quality::admission::url_hash_hex(url),
                action: "kept".into(),
                reason: "pass".into(),
                ok: true,
                speed_kib: Some(speed),
                width: Some(width),
                height: Some(height),
                checked_at: 10,
                measured_at: 10,
                updated_at_ms: 10,
                ..Default::default()
            })
            .expect("写质量结果");
    };
    seed("a1", "http://upstream/sn-a1.m3u8", 1000, 1280, 720);
    seed("a2", "http://upstream/sn-a2.m3u8", 5000, 1920, 1080);

    let before = config_revision(&fixture, &session).await;
    for bad in [
        json!({"order": "fast", "limit": 1}),
        json!({"order": "base", "limit": 10001}),
        json!({"order": "base", "overrides": [
            {"key": "wrong", "name": "CCTV-1", "limit": 1}
        ]}),
        json!({"order": "base", "overrides": [
            {"key": "cctv-1", "name": "CCTV-1"}
        ]}),
        json!({"order": "base", "unknown_field": true}),
    ] {
        let (status, _) = panel_call(
            &fixture,
            &session,
            reqwest::Method::PUT,
            "/api/panel/groups/sn/same-name",
            Some(bad),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(config_revision(&fixture, &session).await, before);

    let policy = json!({
        "order": "speed",
        "limit": 1,
        "overrides": [
            { "key": "cctv-2", "name": "CCTV-2", "limit": 0 },
            { "key": "gone", "name": "Gone", "order": "speed" }
        ]
    });
    let (status, saved) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sn/same-name",
        Some(policy),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["same_name"]["order"], "speed");
    assert_eq!(saved["same_name"]["overrides"].as_array().unwrap().len(), 2);

    let (status, stored) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups/sn/same-name",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stored["same_name"]["limit"], 1);
    assert_eq!(stored["same_name"]["overrides"][0]["limit"], 0);

    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/groups",
        Some(json!({
            "id": "sn-bad",
            "name": "坏规则组",
            "same_name": {"order": "fast"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 分组局部更新校验失败仍返回 400。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sn",
        Some(json!({ "mode": "不存在的模式" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 分组局部更新未带同名规则时保留已有规则。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sn",
        Some(json!({ "name": "同名组改名" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, stored) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups/sn/same-name",
        None,
    )
    .await;
    assert_eq!(stored["same_name"]["order"], "speed");
    assert_eq!(
        stored["same_name"]["overrides"].as_array().unwrap().len(),
        2
    );
    let (status, exported) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups/sn/export",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(exported["same_name"]["limit"], 1);
    assert_eq!(
        exported["same_name"]["overrides"].as_array().unwrap().len(),
        2
    );

    let (_, groups) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups",
        None,
    )
    .await;
    let sn = groups["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "sn")
        .expect("分组摘要");
    assert!(sn.get("same_name").is_none(), "列表不内嵌完整规则");
    assert_eq!(sn["same_name_summary"]["configured"], true);
    assert_eq!(sn["same_name_summary"]["order"], "speed");
    assert_eq!(sn["same_name_summary"]["limit"], 1);
    assert_eq!(sn["same_name_summary"]["unmatched_overrides"], 1);

    let group_playlist = |suffix: &'static str| {
        let fixture = &fixture;
        async move {
            let response = fetch(fixture, &fixture.sub(&fixture.token, suffix)).await;
            assert_eq!(response.status(), StatusCode::OK);
            response.text().await.expect("读订阅")
        }
    };
    let body = group_playlist("sn/playlist.m3u").await;
    let a2 = body.find("/sn/a2.").expect("a2 输出");
    let b = body.find("/sn/b.").expect("b 输出");
    assert!(a2 < b, "测速快的副本排在前面：\n{body}");
    assert!(!body.contains("/sn/a1."), "超过上限的副本被裁掉：\n{body}");

    let full = group_playlist("playlist.m3u").await;
    let a2_full = full.find("/sn/a2.").expect("整份订阅包含 a2");
    let b_full = full.find("/sn/b.").expect("整份订阅包含 b");
    assert!(a2_full < b_full);
    assert!(!full.contains("/sn/a1."));

    let (status, output) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        "/api/panel/groups/sn/output",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(output["included_total"], 2);
    assert_eq!(output["excluded_total"], 1);
    assert_eq!(output["included"][0]["channel_id"], "a2");
    assert_eq!(output["included"][0]["position"], 1);
    assert_eq!(output["included"][0]["same_name"]["rank"], 1);
    assert_eq!(output["included"][1]["channel_id"], "b");
    assert_eq!(output["excluded"][0]["channel_id"], "a1");
    assert_eq!(output["excluded"][0]["reason"], "same_name_limit");
    assert_eq!(output["excluded"][0]["same_name"]["rank"], 2);
    assert_eq!(output["excluded"][0]["same_name"]["candidates"], 2);
    let text = output.to_string();
    assert!(!text.contains("http://upstream/sn-"), "预览不返回播放地址");
    assert!(!text.contains(fixture.token.as_str()), "预览不返回令牌");

    // 受限用户先按可见性过滤，再排名与计数；被更好的副本不可见不会占额度。
    let (status, created) = panel_call(
        &fixture,
        &session,
        reqwest::Method::POST,
        "/api/panel/users",
        Some(json!({
            "username": "sn-viewer",
            "password": "viewer-pass",
            "role": "user",
            "allowed_group_ids": ["sn"],
            "channel_filter_enabled": true,
            "allowed_channel_ids": ["sn/a1", "sn/b"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let viewer_id = created["user"]["id"].as_str().expect("用户 id").to_string();
    let (status, restricted) = panel_call(
        &fixture,
        &session,
        reqwest::Method::GET,
        &format!("/api/panel/groups/sn/output?user_id={viewer_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restricted["included_total"], 2);
    assert_eq!(restricted["included"][0]["channel_id"], "a1");
    assert_eq!(restricted["excluded_total"], 1);
    assert_eq!(restricted["excluded"][0]["channel_id"], "a2");
    assert_eq!(restricted["excluded"][0]["reason"], "channel_not_visible");

    // 覆盖项把上限改为不限：两个同名副本都输出。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::PUT,
        "/api/panel/groups/sn/same-name",
        Some(json!({
            "order": "resolution",
            "limit": 0,
            "overrides": [{ "key": "cctv-1", "name": "CCTV-1", "limit": 0 }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = group_playlist("sn/playlist.m3u").await;
    let a2 = body.find("/sn/a2.").expect("a2 输出");
    let a1 = body.find("/sn/a1.").expect("a1 输出");
    assert!(a2 < a1, "分辨率高的副本在前：\n{body}");

    // 清除规则：恢复原顺序与全部副本。
    let (status, _) = panel_call(
        &fixture,
        &session,
        reqwest::Method::DELETE,
        "/api/panel/groups/sn/same-name",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = group_playlist("sn/playlist.m3u").await;
    let a1 = body.find("/sn/a1.").expect("a1 输出");
    let b = body.find("/sn/b.").expect("b 输出");
    let a2 = body.find("/sn/a2.").expect("a2 输出");
    assert!(a1 < b && b < a2, "恢复基础顺序：\n{body}");
}
