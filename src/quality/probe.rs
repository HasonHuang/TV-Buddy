//! 质量探测：HTTP 读取、HLS 解析与测速。

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{
    header::{HeaderName, HeaderValue, CONTENT_TYPE},
    Client, RequestBuilder, Response,
};
use url::Url;

use crate::proxy::modes::SNIFF_BYTES;
use crate::quality::rules::Measurement;

/// 探测档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    Reachability,
    Playlist,
    Speed,
    Full,
}

/// 单次探测的上限。
#[derive(Debug, Clone)]
pub struct ProbeLimits {
    /// 单频道总时长。所有请求、读取、许可等待与 ffprobe 共用。
    pub timeout: Duration,
    /// 单次测速请求上限。实际取剩余时间与该值的较小值。
    pub speed_timeout: Duration,
    pub max_playlist_bytes: usize,
    pub max_sample_bytes: u64,
    /// 每个切片或连续流的采样时长上限。实际取剩余时间与该值的较小值。
    pub max_sample_secs: f64,
    pub sample_segments: usize,
    pub ffprobe: bool,
    pub ffprobe_ready: bool,
    pub ffprobe_path: std::path::PathBuf,
    pub ffprobe_timeout: Duration,
    pub ffprobe_sample_bytes: usize,
    pub ffprobe_min_speed_mib: f64,
}

/// 采集缓冲的内存预算。与设计文档的 8 MiB 承诺一致。
pub const CAPTURE_BUDGET_BYTES: usize = 8 * 1024 * 1024;

/// 单轮探测的并发与次数句柄。
///
/// 采集许可限制缓冲内存。进程许可限制 ffprobe 子进程。两者分开：
/// 采集可以按探测并发进行，进程按 CPU 能力排队。
#[derive(Debug, Clone)]
pub struct ProbeGates {
    pub capture_semaphore: Arc<tokio::sync::Semaphore>,
    pub ffprobe_semaphore: Arc<tokio::sync::Semaphore>,
    pub ffprobe_counter: Arc<std::sync::atomic::AtomicU64>,
    pub max_ffprobe_per_run: u64,
}

impl ProbeGates {
    pub fn unlimited() -> Self {
        Self {
            capture_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_ffprobe_per_run: 0,
        }
    }
}

/// 采集许可数。受限探测并发与内存预算。
pub fn capture_permits(concurrency: usize, sample_bytes: usize) -> usize {
    let by_memory = (CAPTURE_BUDGET_BYTES / sample_bytes.max(1)).max(1);
    concurrency.clamp(1, 32).min(by_memory).max(1)
}

/// 探测输出。
#[derive(Debug, Clone)]
pub struct ProbeOutput {
    pub measurement: Measurement,
    pub bytes: u64,
    pub duration_ms: u64,
    pub ffprobe_skipped: bool,
    /// 是否遇到 TLS 证书校验失败。调用方可据此放宽校验证书重试。
    pub tls_error: bool,
}

/// 错误链中是否包含 TLS 证书校验失败。
fn is_tls_cert_error(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(item) = current {
        let text = item.to_string().to_ascii_lowercase();
        if text.contains("invalid peer certificate")
            || text.contains("certificate not valid")
            || text.contains("certificate has expired")
            || text.contains("certificate is not yet valid")
            || text.contains("certificate verify failed")
            || text.contains("unknown issuer")
            || text.contains("hostname mismatch")
        {
            return true;
        }
        current = item.source();
    }
    false
}

/// 主清单中的一个变体。
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub url: String,
    pub bandwidth: u64,
    pub width: Option<u16>,
    pub height: Option<u16>,
}

/// 解析主清单。选择最高码率；有上限时优先选择不超上限的最高码率。
pub fn parse_master(body: &str, base: &str, max_resolution_px: Option<u32>) -> Option<Variant> {
    let base = Url::parse(base).ok()?;
    let mut variants = Vec::new();
    let mut pending: Option<(u64, Option<u16>, Option<u16>)> = None;

    for line in body.lines() {
        let line = line.trim();
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let (bandwidth, width, height) = parse_stream_inf(attrs);
            pending = Some((bandwidth, width, height));
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((bandwidth, width, height)) = pending.take() else {
            continue;
        };
        let Ok(url) = base.join(line) else {
            continue;
        };
        variants.push(Variant {
            url: url.to_string(),
            bandwidth,
            width,
            height,
        });
    }

    if variants.is_empty() {
        return None;
    }

    let within = max_resolution_px.map(|max| {
        variants
            .iter()
            .filter(|variant| match (variant.width, variant.height) {
                (Some(width), Some(height)) => u32::from(width) * u32::from(height) <= max,
                _ => true,
            })
            .cloned()
            .collect::<Vec<_>>()
    });

    let candidates = within.filter(|items| !items.is_empty()).unwrap_or(variants);
    candidates
        .into_iter()
        .max_by_key(|variant| variant.bandwidth)
}

fn parse_stream_inf(attrs: &str) -> (u64, Option<u16>, Option<u16>) {
    let mut bandwidth = 0;
    let mut width = None;
    let mut height = None;
    for item in attrs.split(',') {
        let Some((key, value)) = item.trim().split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        match key.trim() {
            "BANDWIDTH" => bandwidth = value.parse().unwrap_or(0),
            "RESOLUTION" => {
                if let Some((w, h)) = value.split_once('x') {
                    width = w.trim().parse().ok();
                    height = h.trim().parse().ok();
                }
            }
            _ => {}
        }
    }
    (bandwidth, width, height)
}

/// 解析媒体清单中的切片地址。保留最后 `limit` 个，包含最新切片。
///
/// 播放器会立即请求最新切片。测速采样也包含它，结果才贴近播放体验。
/// 只保留末尾 `limit` 个地址，避免长清单占用过多内存。
pub fn parse_media_segments(body: &str, base: &str, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(base) = Url::parse(base) else {
        return Vec::new();
    };
    let mut urls: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    for line in body.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Ok(url) = base.join(line) else {
            continue;
        };
        urls.push_back(url.to_string());
        if urls.len() > limit {
            urls.pop_front();
        }
    }
    urls.into_iter().collect()
}

fn with_headers(mut request: RequestBuilder, headers: &[(String, String)]) -> RequestBuilder {
    for (name, value) in headers {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(value) else {
            continue;
        };
        request = request.header(name, value);
    }
    request
}

fn wait_budget(started: Instant, max_secs: f64) -> Option<Duration> {
    if !max_secs.is_finite() || max_secs <= 0.0 {
        return None;
    }
    let remaining = max_secs - started.elapsed().as_secs_f64();
    if remaining <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(remaining))
}

async fn read_bounded(
    mut response: Response,
    max_bytes: usize,
    max_secs: f64,
) -> Result<(Vec<u8>, Duration), String> {
    let started = Instant::now();
    let mut body = Vec::new();
    loop {
        if body.len() >= max_bytes {
            break;
        }
        let Some(wait) = wait_budget(started, max_secs) else {
            break;
        };
        match tokio::time::timeout(wait, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let remaining = max_bytes.saturating_sub(body.len());
                if chunk.len() > remaining {
                    body.extend_from_slice(&chunk[..remaining]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => break,
        }
    }
    Ok((body, started.elapsed()))
}

/// 首块读出后的判定结果。连续流不保留正文，只计数。
enum ProbeBody {
    Hls(Vec<u8>),
    DashUnsupported,
    NotMedia,
    Stream { bytes: u64 },
}

fn strip_bom(text: &str) -> &str {
    text.trim_start_matches('\u{feff}')
}

fn is_hls_playlist(text: &str) -> bool {
    strip_bom(text).trim_start().starts_with("#EXTM3U")
}

fn starts_hls(chunk: &[u8]) -> bool {
    is_hls_playlist(&String::from_utf8_lossy(chunk))
}

enum SniffDecision {
    Hls,
    Dash,
    NotMedia,
    Stream,
}

/// 按开头字节判定正文类别。HLS 优先；DASH 按不支持处理；文本页面按非媒体处理。
fn classify_probe_head(hls_hint: bool, html_hint: bool, head: &[u8]) -> SniffDecision {
    if hls_hint || starts_hls(head) {
        return SniffDecision::Hls;
    }
    if head.is_empty() {
        return SniffDecision::Stream;
    }
    let text = String::from_utf8_lossy(head);
    if crate::proxy::modes::looks_like_mpd(&text) {
        return SniffDecision::Dash;
    }
    if html_hint || crate::proxy::modes::looks_like_text(head) {
        return SniffDecision::NotMedia;
    }
    SniffDecision::Stream
}

fn finish_sniff(
    decision: SniffDecision,
    mut head: Vec<u8>,
    total: u64,
    playlist_limit: usize,
    stream_limit: usize,
) -> ProbeBody {
    match decision {
        SniffDecision::Hls => {
            head.truncate(playlist_limit);
            ProbeBody::Hls(head)
        }
        SniffDecision::Dash => ProbeBody::DashUnsupported,
        SniffDecision::NotMedia => ProbeBody::NotMedia,
        SniffDecision::Stream => ProbeBody::Stream {
            bytes: total.min(stream_limit as u64),
        },
    }
}

/// 连通档只读开头少量字节，用于识别 200 文本错误页。
async fn read_reachability_head(response: &mut Response) -> Result<Vec<u8>, String> {
    let mut head = Vec::new();
    while head.len() < SNIFF_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(SNIFF_BYTES - head.len());
                head.extend_from_slice(&chunk[..take]);
                if starts_hls(&head)
                    || !crate::proxy::modes::looks_like_text(&head)
                    || take < chunk.len()
                {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(head)
}

/// 读首块判定 HLS。HLS 保留正文到清单上限；连续流只累计字节数。
/// 文本页面（HTML、JSON、错误提示）不按连续流处理，应判为不可达。
async fn read_probe_body(
    mut response: Response,
    hls_hint: bool,
    html_hint: bool,
    playlist_limit: usize,
    stream_limit: usize,
    max_secs: f64,
) -> Result<ProbeBody, String> {
    let started = Instant::now();
    let mut head = Vec::new();
    let mut total = 0u64;
    let mut is_hls = hls_hint;
    let mut decided = hls_hint;

    // 非 HLS 提示：先收齐少量开头字节再分类，避免网络分块切断标记。
    while !decided {
        let Some(wait) = wait_budget(started, max_secs) else {
            return Ok(finish_sniff(
                classify_probe_head(hls_hint, html_hint, &head),
                head,
                total,
                playlist_limit,
                stream_limit,
            ));
        };
        match tokio::time::timeout(wait, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let first = chunk.len().min(SNIFF_BYTES.saturating_sub(head.len()));
                head.extend_from_slice(&chunk[..first]);
                total = total.saturating_add(first as u64);
                if head.len() < SNIFF_BYTES && first == chunk.len() {
                    continue;
                }
                match classify_probe_head(hls_hint, html_hint, &head) {
                    SniffDecision::Hls => {
                        is_hls = true;
                        decided = true;
                        let rest = &chunk[first..];
                        let room = (playlist_limit as u64).saturating_sub(total) as usize;
                        let take = rest.len().min(room);
                        head.extend_from_slice(&rest[..take]);
                        total = total.saturating_add(take as u64).min(playlist_limit as u64);
                        head.truncate(playlist_limit);
                    }
                    SniffDecision::Dash => return Ok(ProbeBody::DashUnsupported),
                    SniffDecision::NotMedia => return Ok(ProbeBody::NotMedia),
                    SniffDecision::Stream => {
                        decided = true;
                        let rest = &chunk[first..];
                        let room = (stream_limit as u64).saturating_sub(total) as usize;
                        let take = rest.len().min(room);
                        total = total.saturating_add(take as u64).min(stream_limit as u64);
                        head.clear();
                    }
                }
            }
            Ok(Ok(None)) => {
                return Ok(finish_sniff(
                    classify_probe_head(hls_hint, html_hint, &head),
                    head,
                    total,
                    playlist_limit,
                    stream_limit,
                ));
            }
            Ok(Err(error)) => {
                if total > 0 {
                    return Ok(finish_sniff(
                        classify_probe_head(hls_hint, html_hint, &head),
                        head,
                        total,
                        playlist_limit,
                        stream_limit,
                    ));
                }
                return Err(error.to_string());
            }
            Err(_) => {
                return Ok(finish_sniff(
                    classify_probe_head(hls_hint, html_hint, &head),
                    head,
                    total,
                    playlist_limit,
                    stream_limit,
                ));
            }
        }
    }

    loop {
        let limit = if is_hls { playlist_limit } else { stream_limit } as u64;
        if total >= limit {
            break;
        }
        let Some(wait) = wait_budget(started, max_secs) else {
            break;
        };
        match tokio::time::timeout(wait, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let limit = if is_hls { playlist_limit } else { stream_limit } as u64;
                let remaining = limit.saturating_sub(total) as usize;
                let take = chunk.len().min(remaining);
                total = total.saturating_add(take as u64);
                if is_hls {
                    head.extend_from_slice(&chunk[..take]);
                }
                if take < chunk.len() {
                    break;
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => {
                // 连续流已读到字节时保留部分结果，按实际速率判定。
                if !is_hls && total > 0 {
                    break;
                }
                return Err(error.to_string());
            }
            Err(_) => break,
        }
    }
    if is_hls {
        Ok(ProbeBody::Hls(head))
    } else {
        Ok(ProbeBody::Stream { bytes: total })
    }
}

/// 只读不存。用于测速样本。可选采集切片开头，供 ffprobe 使用。
async fn read_counted(
    mut response: Response,
    max_bytes: usize,
    max_secs: f64,
    capture: Option<&mut Vec<u8>>,
    capture_limit: usize,
) -> Result<(u64, Duration), String> {
    let started = Instant::now();
    let mut total = 0u64;
    let mut head = Vec::new();
    let mut head_decided = false;
    let mut capture = capture;
    let is_text_page = |bytes: &[u8]| crate::proxy::modes::looks_like_text(bytes);
    loop {
        if total >= max_bytes as u64 {
            break;
        }
        let Some(wait) = wait_budget(started, max_secs) else {
            break;
        };
        match tokio::time::timeout(wait, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if !head_decided {
                    let room = SNIFF_BYTES.saturating_sub(head.len());
                    let take = chunk.len().min(room);
                    head.extend_from_slice(&chunk[..take]);
                    if head.len() >= SNIFF_BYTES {
                        head_decided = true;
                        if is_text_page(&head) {
                            return Err("上游切片返回文本错误页".to_string());
                        }
                    }
                }
                let remaining = max_bytes.saturating_sub(total as usize);
                let take = chunk.len().min(remaining);
                total = total.saturating_add(take as u64);
                if let Some(buffer) = capture.as_deref_mut() {
                    if capture_limit > 0 && buffer.len() < capture_limit {
                        let room = capture_limit.saturating_sub(buffer.len());
                        let copied = take.min(room);
                        buffer.extend_from_slice(&chunk[..copied]);
                    }
                }
                if take < chunk.len() {
                    break;
                }
            }
            Ok(Ok(None)) => {
                if !head_decided && is_text_page(&head) {
                    return Err("上游切片返回文本错误页".to_string());
                }
                break;
            }
            Ok(Err(error)) => {
                if !head_decided && is_text_page(&head) {
                    return Err("上游切片返回文本错误页".to_string());
                }
                // 已读到字节时保留部分结果，慢速流仍按实测速率判定。
                if total > 0 {
                    break;
                }
                return Err(error.to_string());
            }
            Err(_) => {
                if !head_decided && is_text_page(&head) {
                    return Err("上游切片返回文本错误页".to_string());
                }
                break;
            }
        }
    }
    Ok((total, started.elapsed()))
}

/// 单频道总时长还剩多少时间。
fn remaining_until(deadline: Instant) -> Duration {
    deadline
        .checked_duration_since(Instant::now())
        .unwrap_or(Duration::ZERO)
}

/// 把单项超时限制在单频道总时长之内。时间已用尽或上限为零时返回 None。
fn capped_timeout(deadline: Instant, cap: Duration) -> Option<Duration> {
    let remaining = remaining_until(deadline);
    if remaining.is_zero() || cap.is_zero() {
        return None;
    }
    Some(remaining.min(cap))
}

/// 把采样时长上限限制在单频道总时长之内。
fn capped_secs(deadline: Instant, cap_secs: f64) -> f64 {
    if cap_secs <= 0.0 {
        return 0.0;
    }
    remaining_until(deadline).as_secs_f64().min(cap_secs)
}

fn content_type(response: &Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// 去掉地址末尾的 `$描述` 段。上游只认基地址。
pub fn clean_url(url: &str) -> &str {
    url.split('$').next().unwrap_or(url).trim()
}

fn looks_like_hls(url: &str, content_type: &str) -> bool {
    url.to_ascii_lowercase().contains(".m3u8")
        || content_type.contains("mpegurl")
        || content_type.contains("x-mpegurl")
}

fn probe_error(message: impl Into<String>, reachable: bool) -> Measurement {
    Measurement {
        reachable,
        probe_error: true,
        http_status: None,
        delay_ms: None,
        speed_mib: None,
        width: None,
        height: None,
        error: Some(message.into()),
    }
}

/// 判断字节是否以 MPEG-TS 同步字节开头，并在每 188 字节处重复。
fn is_mpegts(bytes: &[u8]) -> bool {
    const PACKET: usize = 188;
    bytes.len() > PACKET * 2
        && [0, PACKET, PACKET * 2]
            .iter()
            .all(|offset| bytes[*offset] == 0x47)
}

/// 取第一个有效的视频流宽高。
fn parse_ffprobe_json(stdout: &[u8]) -> Option<(u16, u16)> {
    let value: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    value.get("streams")?.as_array()?.iter().find_map(|stream| {
        if stream.get("codec_type")?.as_str()? != "video" {
            return None;
        }
        let width = stream.get("width")?.as_u64()?;
        let height = stream.get("height")?.as_u64()?;
        (width > 0 && height > 0 && width <= u16::MAX as u64 && height <= u16::MAX as u64)
            .then_some((width as u16, height as u16))
    })
}

/// 预留一次 ffprobe 尝试。`max` 为 0 表示不限制。
fn reserve_ffprobe_attempt(counter: &std::sync::atomic::AtomicU64, max: u64) -> bool {
    use std::sync::atomic::Ordering;
    if max == 0 {
        return true;
    }
    let previous = counter.fetch_add(1, Ordering::SeqCst);
    if previous >= max {
        counter.fetch_sub(1, Ordering::SeqCst);
        return false;
    }
    true
}

/// 读取管道。只保留上限内的字节，其余继续读取并丢弃，避免子进程阻塞。
async fn drain_capped<R>(mut reader: R, cap: usize) -> Result<Vec<u8>, String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut retained = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => return Err(error.to_string()),
        };
        let room = cap.saturating_sub(retained.len());
        let take = read.min(room);
        retained.extend_from_slice(&chunk[..take]);
    }
    Ok(retained)
}

/// 用采集的切片字节运行 ffprobe，识别分辨率。字节只经标准输入传递。
async fn detect_resolution(
    path: &std::path::Path,
    bytes: &[u8],
    timeout: Duration,
) -> Result<(u16, u16), String> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    const STDOUT_CAP: usize = 64 * 1024;
    const STDERR_CAP: usize = 4 * 1024;

    let mut command = tokio::process::Command::new(path);
    command.arg("-v").arg("error");
    command.arg("-threads").arg("1");
    if is_mpegts(bytes) {
        command.arg("-f").arg("mpegts");
    }
    command
        .arg("-probesize")
        .arg("512K")
        .arg("-analyzeduration")
        .arg("1000000")
        .arg("-select_streams")
        .arg("v:0")
        .arg("-show_entries")
        .arg("stream=codec_type,width,height")
        .arg("-of")
        .arg("json")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffprobe 标准输入不可用".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffprobe 标准输出不可用".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ffprobe 标准错误不可用".to_string())?;

    // 超时覆盖写入、两条管道的读取与等待。子进程不读标准输入时，写入不会永久阻塞。
    let interaction = async move {
        let (stdout, stderr, _) = tokio::try_join!(
            drain_capped(stdout, STDOUT_CAP),
            drain_capped(stderr, STDERR_CAP),
            async {
                let _ = stdin.write_all(bytes).await;
                drop(stdin);
                Ok::<(), String>(())
            }
        )?;
        let status = child.wait().await.map_err(|error| error.to_string())?;
        Ok::<_, String>((status, stdout, stderr))
    };

    let (status, stdout, stderr) = tokio::time::timeout(timeout, interaction)
        .await
        .map_err(|_| "ffprobe 超时".to_string())??;

    if !status.success() {
        let summary = String::from_utf8_lossy(&stderr);
        return Err(format!("ffprobe 失败: {}", summary.trim()));
    }
    parse_ffprobe_json(&stdout).ok_or_else(|| "ffprobe 无视频流".to_string())
}

/// 探测一个地址。
pub async fn probe(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    mode: ProbeMode,
    max_resolution_px: Option<u32>,
    limits: &ProbeLimits,
    gates: &ProbeGates,
) -> ProbeOutput {
    let started = Instant::now();
    let deadline = started + limits.timeout;
    let url = clean_url(url);
    let mut total_bytes = 0u64;
    let mut ffprobe_skipped = false;
    let mut tls_error = false;
    let effective_mode = if mode == ProbeMode::Full && !limits.ffprobe {
        tracing::debug!(source = "unknown", "ffprobe 未启用，完整档按测速执行");
        ProbeMode::Speed
    } else {
        mode
    };
    let mut measurement = Measurement {
        reachable: false,
        probe_error: false,
        http_status: None,
        delay_ms: None,
        speed_mib: None,
        width: None,
        height: None,
        error: None,
    };

    // P1 不解析 DASH。连通档只检查 HTTP，仍可判定地址是否在线。
    if crate::config::model::is_dash_url(url) && mode != ProbeMode::Reachability {
        return ProbeOutput {
            measurement: probe_error("DASH 清单暂不支持", true),
            bytes: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            ffprobe_skipped: false,
            tls_error,
        };
    }

    let request = with_headers(client.get(url).timeout(limits.timeout), headers);
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            tls_error = is_tls_cert_error(&error);
            measurement.error = Some(error.to_string());
            return ProbeOutput {
                measurement,
                bytes: 0,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        }
    };

    measurement.http_status = Some(response.status().as_u16());
    if !response.status().is_success() {
        measurement.error = Some(format!("HTTP {}", response.status()));
        return ProbeOutput {
            measurement,
            bytes: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            ffprobe_skipped: false,
            tls_error,
        };
    }

    measurement.reachable = true;
    measurement.delay_ms = Some(started.elapsed().as_millis() as u32);
    let final_url = response.url().clone();
    let response_type = content_type(&response);
    let hls = looks_like_hls(url, &response_type);

    if mode == ProbeMode::Reachability {
        match read_reachability_head(&mut response).await {
            Ok(head) => {
                let is_hls = starts_hls(&head);
                let text = String::from_utf8_lossy(&head);
                let is_dash_body = crate::proxy::modes::looks_like_mpd(&text);
                let text_page = !head.is_empty()
                    && !is_dash_body
                    && (crate::proxy::modes::is_html_content_type(&response_type)
                        || crate::proxy::modes::looks_like_text(&head));
                if !is_hls && text_page {
                    measurement.reachable = false;
                    measurement.error = Some(if hls {
                        "响应不是有效 HLS 清单".to_string()
                    } else {
                        "响应不是有效流媒体".to_string()
                    });
                    return ProbeOutput {
                        measurement,
                        bytes: 0,
                        duration_ms: started.elapsed().as_millis() as u64,
                        ffprobe_skipped: false,
                        tls_error,
                    };
                }
            }
            Err(error) => {
                measurement.reachable = false;
                measurement.error = Some(error);
                return ProbeOutput {
                    measurement,
                    bytes: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ffprobe_skipped: false,
                    tls_error,
                };
            }
        }
        return ProbeOutput {
            measurement,
            bytes: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            ffprobe_skipped: false,
            tls_error,
        };
    }

    // DASH 探测未实现。内容类型声明为 DASH 时同样记 probe_error，避免误判文本页面。
    if response_type.contains("dash+xml") {
        measurement.probe_error = true;
        measurement.error = Some("DASH 清单暂不支持".to_string());
        return ProbeOutput {
            measurement,
            bytes: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            ffprobe_skipped: false,
            tls_error,
        };
    }

    let stream_limit = if mode == ProbeMode::Playlist {
        limits.max_playlist_bytes
    } else {
        limits.max_sample_bytes as usize
    };
    let remaining_secs = remaining_until(deadline).as_secs_f64();
    if remaining_secs <= 0.0 {
        measurement.reachable = false;
        measurement.error = Some("探测超时".to_string());
        return ProbeOutput {
            measurement,
            bytes: total_bytes,
            duration_ms: started.elapsed().as_millis() as u64,
            ffprobe_skipped: false,
            tls_error,
        };
    }
    let read_secs = if hls || mode == ProbeMode::Playlist {
        remaining_secs
    } else {
        remaining_secs.min(limits.max_sample_secs)
    };

    let body = match read_probe_body(
        response,
        hls,
        crate::proxy::modes::is_html_content_type(&response_type),
        limits.max_playlist_bytes,
        stream_limit,
        read_secs,
    )
    .await
    {
        Ok(ProbeBody::Hls(body)) => body,
        Ok(ProbeBody::DashUnsupported) => {
            measurement.probe_error = true;
            measurement.error = Some("DASH 清单暂不支持".to_string());
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        }
        Ok(ProbeBody::NotMedia) => {
            measurement.reachable = false;
            measurement.error = Some("响应不是有效流媒体".to_string());
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        }
        Ok(ProbeBody::Stream { bytes }) => {
            total_bytes = total_bytes.saturating_add(bytes);
            if mode == ProbeMode::Playlist {
                measurement.reachable = false;
                measurement.error = Some("响应不是有效 HLS 清单".to_string());
                return ProbeOutput {
                    measurement,
                    bytes: total_bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ffprobe_skipped: false,
                    tls_error,
                };
            }
            if bytes == 0 {
                measurement.reachable = false;
                measurement.error = Some("空响应".to_string());
                return ProbeOutput {
                    measurement,
                    bytes: total_bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ffprobe_skipped: false,
                    tls_error,
                };
            }
            // 连续流耗时从发起请求算起，包含连接与首包延迟，避免小正文被微秒级耗时放大。
            let elapsed = started.elapsed();
            measurement.speed_mib = Some(if elapsed > Duration::ZERO {
                bytes as f64 / elapsed.as_secs_f64() / 1024.0 / 1024.0
            } else {
                0.0
            });
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        }
        Err(error) => {
            measurement.reachable = false;
            measurement.error = Some(error);
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        }
    };
    total_bytes = total_bytes.saturating_add(body.len() as u64);

    let body_cow = String::from_utf8_lossy(&body);
    if !is_hls_playlist(&body_cow) {
        measurement.reachable = false;
        measurement.error = Some(if remaining_until(deadline).is_zero() {
            "探测超时".to_string()
        } else {
            "响应不是有效 HLS 清单".to_string()
        });
        return ProbeOutput {
            measurement,
            bytes: total_bytes,
            duration_ms: started.elapsed().as_millis() as u64,
            ffprobe_skipped: false,
            tls_error,
        };
    }
    let body_text = strip_bom(&body_cow).to_string();
    drop(body_cow);

    let (media_url, media_body, variant_width, variant_height) = if body_text
        .contains("#EXT-X-STREAM-INF")
    {
        let Some(variant) = parse_master(&body_text, final_url.as_str(), max_resolution_px) else {
            measurement.reachable = false;
            measurement.error = Some("主清单没有可用变体".to_string());
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        };
        let Some(variant_timeout) = capped_timeout(deadline, limits.speed_timeout) else {
            measurement.reachable = false;
            measurement.error = Some("探测超时".to_string());
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        };
        let request = with_headers(client.get(&variant.url).timeout(variant_timeout), headers);
        let response = match request.send().await {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                measurement.reachable = false;
                measurement.error = Some(format!("变体 HTTP {}", response.status()));
                return ProbeOutput {
                    measurement,
                    bytes: total_bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ffprobe_skipped: false,
                    tls_error,
                };
            }
            Err(error) => {
                tls_error = is_tls_cert_error(&error);
                measurement.reachable = false;
                measurement.error = Some(error.to_string());
                return ProbeOutput {
                    measurement,
                    bytes: total_bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ffprobe_skipped: false,
                    tls_error,
                };
            }
        };
        let variant_final_url = response.url().to_string();
        let variant_read_secs = remaining_until(deadline).as_secs_f64();
        if variant_read_secs <= 0.0 {
            measurement.reachable = false;
            measurement.error = Some("探测超时".to_string());
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        }
        let (media, _) =
            match read_bounded(response, limits.max_playlist_bytes, variant_read_secs).await {
                Ok(value) => value,
                Err(error) => {
                    measurement.reachable = false;
                    measurement.error = Some(error);
                    return ProbeOutput {
                        measurement,
                        bytes: total_bytes,
                        duration_ms: started.elapsed().as_millis() as u64,
                        ffprobe_skipped: false,
                        tls_error,
                    };
                }
            };
        total_bytes = total_bytes.saturating_add(media.len() as u64);
        let media_text = strip_bom(&String::from_utf8_lossy(&media)).to_string();
        if !is_hls_playlist(&media_text) {
            measurement.reachable = false;
            measurement.error = Some(if remaining_until(deadline).is_zero() {
                "探测超时".to_string()
            } else {
                "变体响应不是有效 HLS 清单".to_string()
            });
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        }
        (variant_final_url, media_text, variant.width, variant.height)
    } else {
        (final_url.to_string(), body_text.to_string(), None, None)
    };

    // 变体与切片地址已提取。释放清单正文，降低并发探测的峰值内存。
    drop(body_text);
    drop(body);
    measurement.width = variant_width;
    measurement.height = variant_height;
    let mut segments = parse_media_segments(&media_body, &media_url, limits.sample_segments);
    // 最新切片优先。播放器会立即请求最新切片，先测它能反映首播等待。
    segments.reverse();
    if segments.is_empty() {
        measurement.reachable = false;
        measurement.error = Some("媒体清单没有可用切片".to_string());
        return ProbeOutput {
            measurement,
            bytes: total_bytes,
            duration_ms: started.elapsed().as_millis() as u64,
            ffprobe_skipped: false,
            tls_error,
        };
    }

    if mode == ProbeMode::Playlist {
        let Some(segment_timeout) = capped_timeout(deadline, limits.speed_timeout) else {
            measurement.reachable = false;
            measurement.error = Some("探测超时".to_string());
            return ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            };
        };
        let request = with_headers(client.get(&segments[0]).timeout(segment_timeout), headers);
        return match request.send().await {
            Ok(response) if response.status().is_success() => ProbeOutput {
                measurement,
                bytes: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                ffprobe_skipped: false,
                tls_error,
            },
            Ok(response) => {
                measurement.reachable = false;
                measurement.error = Some(format!("切片 HTTP {}", response.status()));
                ProbeOutput {
                    measurement,
                    bytes: total_bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ffprobe_skipped: false,
                    tls_error,
                }
            }
            Err(error) => {
                tls_error = is_tls_cert_error(&error);
                measurement.reachable = false;
                measurement.error = Some(error.to_string());
                ProbeOutput {
                    measurement,
                    bytes: total_bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ffprobe_skipped: false,
                    tls_error,
                }
            }
        };
    }

    let mut sample_bytes = 0u64;
    let mut sample_time = Duration::ZERO;
    let mut delay_total_ms = 0u64;
    let mut delay_count = 0u64;
    let mut capture_permit = None;
    let mut capture: Option<Vec<u8>> = None;
    let mut captured: Option<Vec<u8>> = None;
    let geometry_unknown = measurement.width.is_none() || measurement.height.is_none();
    if effective_mode == ProbeMode::Full && limits.ffprobe && geometry_unknown {
        if !limits.ffprobe_ready {
            ffprobe_skipped = true;
            tracing::debug!(
                source = "unknown",
                reason = "ffprobe 未就绪",
                "跳过分辨率识别"
            );
        } else {
            // 采集许可限制并发缓冲的内存。许可数与探测并发一致时不会等待。
            match capped_timeout(deadline, limits.speed_timeout) {
                Some(wait) => {
                    match tokio::time::timeout(
                        wait,
                        gates.capture_semaphore.clone().acquire_owned(),
                    )
                    .await
                    {
                        Ok(Ok(permit)) => {
                            capture_permit = Some(permit);
                            capture = Some(Vec::with_capacity(limits.ffprobe_sample_bytes));
                        }
                        _ => {
                            ffprobe_skipped = true;
                            tracing::debug!(
                                source = "unknown",
                                reason = "等待采集许可超时",
                                "跳过分辨率识别"
                            );
                        }
                    }
                }
                None => {
                    ffprobe_skipped = true;
                    tracing::debug!(
                        source = "unknown",
                        reason = "单频道检测时长用尽",
                        "跳过分辨率识别"
                    );
                }
            }
        }
    }
    let mut deadline_hit = remaining_until(deadline).is_zero();
    for segment in segments {
        let Some(segment_timeout) = capped_timeout(deadline, limits.speed_timeout) else {
            deadline_hit = true;
            break;
        };
        let request = with_headers(client.get(&segment).timeout(segment_timeout), headers);
        let segment_started = Instant::now();
        let response = match request.send().await {
            Ok(response) if response.status().is_success() => response,
            Ok(_) => continue,
            Err(error) => {
                tls_error = tls_error || is_tls_cert_error(&error);
                continue;
            }
        };
        let segment_delay_ms = segment_started.elapsed().as_millis() as u64;
        let segment_type = content_type(&response);
        if crate::proxy::modes::is_html_content_type(&segment_type) || segment_type.contains("json")
        {
            continue;
        }
        let sample_secs = capped_secs(deadline, limits.max_sample_secs);
        if sample_secs <= 0.0 {
            deadline_hit = true;
            break;
        }
        let slot = if captured.is_none() {
            capture.as_mut()
        } else {
            None
        };
        let (bytes, _) = match read_counted(
            response,
            limits.max_sample_bytes as usize,
            sample_secs,
            slot,
            limits.ffprobe_sample_bytes,
        )
        .await
        {
            Ok(value) => value,
            Err(_) => continue,
        };
        if capture.as_ref().is_some_and(|buffer| !buffer.is_empty()) {
            captured = capture.take();
        }
        // HLS 切片耗时从发起请求算起，与连续流一致，包含连接与首包等待。
        let elapsed = segment_started.elapsed();
        if bytes > 0 {
            delay_total_ms = delay_total_ms.saturating_add(segment_delay_ms);
            delay_count = delay_count.saturating_add(1);
            sample_time = sample_time.saturating_add(elapsed);
        }
        sample_bytes = sample_bytes.saturating_add(bytes);
    }
    if sample_bytes == 0 && (deadline_hit || remaining_until(deadline).is_zero()) {
        deadline_hit = true;
    }
    // 先释放采样缓冲，再释放许可。否则缓冲可能比许可晚一个轮询释放。
    drop(capture);
    total_bytes = total_bytes.saturating_add(sample_bytes);
    if sample_bytes == 0 || sample_time.is_zero() {
        // 清单可读但没有有效样本切片：按不可达处理，不再归于探测错误。
        measurement.reachable = false;
        measurement.error = Some(if deadline_hit {
            "探测超时".to_string()
        } else {
            "切片全部失败".to_string()
        });
    } else {
        measurement.speed_mib =
            Some(sample_bytes as f64 / sample_time.as_secs_f64() / 1024.0 / 1024.0);
        if delay_count > 0 {
            measurement.delay_ms = Some((delay_total_ms / delay_count).min(u32::MAX as u64) as u32);
        }
    }

    if let Some(bytes) = captured {
        let speed_ok = measurement
            .speed_mib
            .is_some_and(|speed| speed >= limits.ffprobe_min_speed_mib);
        if !speed_ok || bytes.is_empty() {
            ffprobe_skipped = true;
        }
        if speed_ok && !bytes.is_empty() {
            // 进程许可限制 CPU 并发。排队有上限，超时只跳过识别，不判不可达。
            match capped_timeout(deadline, limits.speed_timeout) {
                Some(wait) => {
                    match tokio::time::timeout(
                        wait,
                        gates.ffprobe_semaphore.clone().acquire_owned(),
                    )
                    .await
                    {
                        Ok(Ok(process_permit)) => {
                            match capped_timeout(deadline, limits.ffprobe_timeout) {
                                Some(probe_timeout) => {
                                    if reserve_ffprobe_attempt(
                                        &gates.ffprobe_counter,
                                        gates.max_ffprobe_per_run,
                                    ) {
                                        match detect_resolution(
                                            &limits.ffprobe_path,
                                            &bytes,
                                            probe_timeout,
                                        )
                                        .await
                                        {
                                            Ok((width, height)) => {
                                                measurement.width =
                                                    measurement.width.or(Some(width));
                                                measurement.height =
                                                    measurement.height.or(Some(height));
                                                tracing::debug!(
                                                    source = "ffprobe",
                                                    width,
                                                    height,
                                                    "分辨率识别完成"
                                                );
                                            }
                                            Err(error) => {
                                                // 识别失败说明分辨率仍未知，测量不完整，不得入缓存或作为账本复用依据。
                                                ffprobe_skipped = true;
                                                tracing::debug!(
                                                    source = "unknown",
                                                    %error,
                                                    "分辨率识别失败"
                                                );
                                            }
                                        }
                                    } else {
                                        ffprobe_skipped = true;
                                        tracing::debug!(
                                            source = "unknown",
                                            reason = "单轮上限达到",
                                            "跳过分辨率识别"
                                        );
                                    }
                                }
                                None => {
                                    ffprobe_skipped = true;
                                    tracing::debug!(
                                        source = "unknown",
                                        reason = "单频道检测时长用尽",
                                        "跳过分辨率识别"
                                    );
                                }
                            }
                            drop(process_permit);
                        }
                        _ => {
                            ffprobe_skipped = true;
                            tracing::debug!(
                                source = "unknown",
                                reason = "等待 ffprobe 进程许可超时",
                                "跳过分辨率识别"
                            );
                        }
                    }
                }
                None => {
                    ffprobe_skipped = true;
                    tracing::debug!(
                        source = "unknown",
                        reason = "单频道检测时长用尽",
                        "跳过分辨率识别"
                    );
                }
            }
        }
    }
    drop(capture_permit);

    ProbeOutput {
        measurement,
        bytes: total_bytes,
        duration_ms: started.elapsed().as_millis() as u64,
        ffprobe_skipped,
        tls_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    impl ProbeLimits {
        pub(crate) fn for_test() -> Self {
            Self {
                timeout: Duration::from_secs(2),
                speed_timeout: Duration::from_secs(2),
                max_playlist_bytes: 64 * 1024,
                max_sample_bytes: 64 * 1024,
                max_sample_secs: 1.0,
                sample_segments: 2,
                ffprobe: false,
                ffprobe_ready: false,
                ffprobe_path: std::path::PathBuf::from("ffprobe"),
                ffprobe_timeout: Duration::from_secs(2),
                ffprobe_sample_bytes: 64 * 1024,
                ffprobe_min_speed_mib: 0.0,
            }
        }
    }

    #[test]
    fn master_picks_highest_bandwidth_and_reads_resolution() {
        let body = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=1280x720\n\
low/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1920x1080\n\
high/index.m3u8\n";
        let variant =
            parse_master(body, "http://example.com/live/master.m3u8", None).expect("variant");
        assert_eq!(variant.url, "http://example.com/live/high/index.m3u8");
        assert_eq!(variant.width, Some(1920));
        assert_eq!(variant.height, Some(1080));

        let variant = parse_master(
            body,
            "http://example.com/live/master.m3u8",
            Some(1280 * 720),
        )
        .expect("variant");
        assert_eq!(variant.url, "http://example.com/live/low/index.m3u8");
        assert_eq!(variant.width, Some(1280));
        assert_eq!(variant.height, Some(720));
    }

    #[test]
    fn media_segments_are_absolutized_and_keep_newest() {
        let body = "#EXTM3U\n#EXTINF:4,\nseg1.ts\n#EXTINF:4,\nseg2.ts\n#EXTINF:4,\nseg3.ts\n";
        let urls = parse_media_segments(body, "http://example.com/live/index.m3u8", 2);
        assert_eq!(
            urls,
            vec![
                "http://example.com/live/seg2.ts".to_string(),
                "http://example.com/live/seg3.ts".to_string(),
            ]
        );
        let urls = parse_media_segments(body, "http://example.com/live/index.m3u8", 4);
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[2], "http://example.com/live/seg3.ts");
    }

    #[tokio::test]
    async fn probe_samples_newest_segment_first() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = order.clone();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                if path == "/live.m3u8" {
                    let payload =
                        "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n#EXTINF:1,\nseg3.ts\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                } else {
                    seen.lock().unwrap().push(path);
                    let payload = binary_sample(4096);
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                }
            }
        });
        let limits = ProbeLimits {
            sample_segments: 2,
            ..ProbeLimits::for_test()
        };
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        let requested = order.lock().unwrap().clone();
        assert_eq!(
            requested,
            vec!["/seg3.ts".to_string(), "/seg2.ts".to_string()]
        );
    }

    async fn serve_once(
        path: &'static str,
        content_type: &'static str,
        body: impl Into<Vec<u8>>,
        status: &'static str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = body.into();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });
        format!("http://{addr}{path}")
    }

    #[tokio::test]
    async fn probe_marks_http_error_unreachable() {
        let url = serve_once(
            "/live.m3u8",
            "application/vnd.apple.mpegurl",
            String::new(),
            "404 Not Found",
        )
        .await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable);
        assert!(out.measurement.error.is_some());
    }

    #[tokio::test]
    async fn probe_marks_non_hls_playlist_response_unreachable() {
        for mode in [ProbeMode::Playlist, ProbeMode::Speed] {
            let url = serve_once(
                "/live.m3u8",
                "text/html; charset=UTF-8",
                "sign error".to_string(),
                "200 OK",
            )
            .await;
            let client = reqwest::Client::new();
            let out = probe(
                &client,
                &url,
                &[],
                mode,
                None,
                &ProbeLimits::for_test(),
                &ProbeGates::unlimited(),
            )
            .await;
            assert!(!out.measurement.reachable, "{mode:?} 应判不可达");
            assert!(!out.measurement.probe_error, "{mode:?} 不得判探测错误");
            assert_eq!(
                out.measurement.error.as_deref(),
                Some("响应不是有效 HLS 清单")
            );
        }
    }

    #[tokio::test]
    async fn probe_marks_text_stream_responses_unreachable() {
        let html =
            "<!DOCTYPE html>\n<html><head><title>welcome</title></head><body>Loading</body></html>";
        for (mime, body) in [
            ("text/html; charset=UTF-8", "sign error".to_string()),
            ("application/octet-stream", html.to_string()),
            ("text/plain", "sign error".to_string()),
            ("application/json", "{\"error\":\"sign error\"}".to_string()),
            (
                "application/octet-stream",
                "{\"error\":\"sign error\"}".to_string(),
            ),
            ("application/xml", "<error>sign error</error>".to_string()),
        ] {
            for mode in [ProbeMode::Playlist, ProbeMode::Speed, ProbeMode::Full] {
                let url = serve_once("/live", mime, body.clone(), "200 OK").await;
                let client = reqwest::Client::new();
                let out = probe(
                    &client,
                    &url,
                    &[],
                    mode,
                    None,
                    &ProbeLimits::for_test(),
                    &ProbeGates::unlimited(),
                )
                .await;
                assert!(!out.measurement.reachable, "{mime} {mode:?} 应判不可达");
                assert!(
                    !out.measurement.probe_error,
                    "{mime} {mode:?} 不得判探测错误"
                );
                assert_eq!(out.measurement.error.as_deref(), Some("响应不是有效流媒体"));
                assert!(out.measurement.speed_mib.is_none(), "不得给出测速结果");
            }
        }
    }

    #[test]
    fn detects_text_responses() {
        use crate::proxy::modes::{is_html_content_type, looks_like_text};
        assert!(looks_like_text(b"sign error"));
        assert!(looks_like_text(html_probe_sample().as_bytes()));
        assert!(looks_like_text("\u{feff}  <html lang=\"zh\">".as_bytes()));
        assert!(!looks_like_text(b""));
        assert!(!looks_like_text(&[0x47, 0x40, 0x00, 0x10]));
        assert!(!looks_like_text(b"FLV\x01\x05\x00\x00\x00\x09"));
        assert!(is_html_content_type("text/html; charset=utf-8"));
        assert!(is_html_content_type("application/xhtml+xml"));
        assert!(!is_html_content_type("application/vnd.apple.mpegurl"));
    }

    fn html_probe_sample() -> &'static str {
        "<!DOCTYPE html>\n<html><head><title>welcome</title></head></html>"
    }

    #[tokio::test]
    async fn probe_accepts_hls_body_marked_as_html() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (mime, payload): (&str, Vec<u8>) = if request.starts_with("GET /live ") {
                    (
                        "text/html",
                        b"#EXTM3U\n#EXTINF:1,\nseg1\n#EXTINF:1,\nseg2\n".to_vec(),
                    )
                } else {
                    let mut segment = vec![0u8; 512];
                    segment[0] = 0x47;
                    segment[188] = 0x47;
                    segment[376] = 0x47;
                    ("video/mp2t", segment)
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
            }
        });
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &format!("http://{addr}/live"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(!out.measurement.probe_error);
        assert!(out.measurement.speed_mib.is_some());
    }

    #[tokio::test]
    async fn probe_accepts_hls_split_across_chunks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let playlist =
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg1\n#EXTINF:1,\nseg2\n";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if request.starts_with("GET /live ") {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        playlist.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&playlist[..4]).await;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let _ = socket.write_all(&playlist[4..]).await;
                } else {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 512\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(header.as_bytes()).await;
                    let mut segment = vec![0u8; 512];
                    segment[0] = 0x47;
                    segment[188] = 0x47;
                    segment[376] = 0x47;
                    let _ = socket.write_all(&segment).await;
                }
            }
        });
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &format!("http://{addr}/live"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(!out.measurement.probe_error);
        assert!(out.measurement.speed_mib.is_some());
    }

    #[test]
    fn hls_playlist_check_allows_bom_and_leading_whitespace() {
        assert!(is_hls_playlist("#EXTM3U\n"));
        assert!(is_hls_playlist("\u{feff}#EXTM3U\n"));
        assert!(is_hls_playlist("  \n#EXTM3U\n"));
        assert!(!is_hls_playlist("sign error"));
        assert!(!is_hls_playlist(""));
    }

    #[tokio::test]
    async fn probe_accepts_playlist_with_bom() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (mime, payload): (&str, Vec<u8>) = if request.starts_with("GET /live.m3u8 ") {
                    (
                        "application/vnd.apple.mpegurl",
                        "\u{feff}#EXTM3U\n#EXTINF:1,\nseg1\n#EXTINF:1,\nseg2\n"
                            .as_bytes()
                            .to_vec(),
                    )
                } else {
                    let mut segment = vec![0u8; 512];
                    segment[0] = 0x47;
                    segment[188] = 0x47;
                    segment[376] = 0x47;
                    ("video/mp2t", segment)
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
            }
        });
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(!out.measurement.probe_error);
        assert!(out.measurement.speed_mib.is_some());
    }

    async fn serve_master_with_variant(
        variant_status: &'static str,
        variant_mime: &'static str,
        variant_body: &'static str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (status, mime, payload) = if request.starts_with("GET /master.m3u8 ") {
                    (
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nvariant.m3u8\n",
                    )
                } else {
                    (variant_status, variant_mime, variant_body)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{addr}/master.m3u8")
    }

    #[tokio::test]
    async fn probe_marks_variant_http_error_unreachable() {
        let url = serve_master_with_variant("404 Not Found", "text/plain", "").await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable);
        assert!(!out.measurement.probe_error);
        assert!(out
            .measurement
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("变体 HTTP 404")));
    }

    #[tokio::test]
    async fn probe_marks_variant_non_hls_response_unreachable() {
        let url = serve_master_with_variant("200 OK", "text/html", "sign error").await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable);
        assert!(!out.measurement.probe_error);
        assert_eq!(
            out.measurement.error.as_deref(),
            Some("变体响应不是有效 HLS 清单")
        );
    }

    fn binary_sample(len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        for offset in (0..len).step_by(188) {
            bytes[offset] = 0x47;
        }
        bytes
    }

    #[tokio::test]
    async fn probe_measures_continuous_stream() {
        let url = serve_once("/live.ts", "video/mp2t", binary_sample(64 * 1024), "200 OK").await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable);
        assert!(!out.measurement.probe_error);
        assert!(out.measurement.speed_mib.unwrap_or(0.0) > 0.0);
        assert!(out.bytes >= 64 * 1024);
    }

    #[tokio::test]
    async fn continuous_stream_speed_includes_request_delay() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = binary_sample(64 * 1024);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.ts"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        let speed = out.measurement.speed_mib.expect("速率");
        assert!(speed < 2.0, "耗时须包含请求延迟，实际 {speed} MiB/s");
    }

    #[tokio::test]
    async fn hls_speed_includes_request_delay() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if request.starts_with("GET /live.m3u8 ") {
                    let payload = "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                } else {
                    // 延迟首包，验证 HLS 切片速率包含请求延迟。
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let payload = binary_sample(8192);
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                }
            }
        });
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        let speed = out.measurement.speed_mib.expect("速率");
        assert!(speed > 0.0);
        assert!(
            speed < 0.25,
            "HLS 切片耗时须包含请求延迟，实际 {speed} MiB/s"
        );
    }

    #[tokio::test]
    async fn hls_sampling_stops_at_channel_deadline() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for index in 0..4 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if request.starts_with("GET /live.m3u8 ") {
                    let payload = "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n#EXTINF:1,\nseg3.ts\n#EXTINF:1,\nseg4.ts\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                } else if index == 1 {
                    let payload = binary_sample(8192);
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                } else {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&binary_sample(8192)).await;
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                }
            }
        });
        let limits = ProbeLimits {
            timeout: Duration::from_millis(250),
            speed_timeout: Duration::from_secs(2),
            max_sample_secs: 5.0,
            sample_segments: 3,
            ..ProbeLimits::for_test()
        };
        let started = Instant::now();
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(
            out.measurement.speed_mib.is_some(),
            "超时前的切片字节必须保留"
        );
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "全部采样必须受单频道总时长的约束，实际 {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn probe_keeps_partial_bytes_when_stream_times_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let body = binary_sample(8192);
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let limits = ProbeLimits {
            timeout: Duration::from_millis(200),
            max_sample_secs: 5.0,
            ..ProbeLimits::for_test()
        };
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.ts"),
            &[],
            ProbeMode::Speed,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(!out.measurement.probe_error, "超时不得判探测错误");
        assert!(
            out.measurement.speed_mib.is_some(),
            "超时前读到的字节必须计入速率"
        );
        assert!(out.bytes >= 8192);
    }

    #[tokio::test]
    async fn probe_resolves_variant_segments_after_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let (status, location, mime, payload): (&str, Option<String>, &str, Vec<u8>) =
                    match path.as_str() {
                        "/master.m3u8" => (
                            "200 OK",
                            None,
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nvariant.m3u8\n".to_vec(),
                        ),
                        "/variant.m3u8" => (
                            "302 Found",
                            Some(format!("http://{addr}/real/index.m3u8")),
                            "text/plain",
                            Vec::new(),
                        ),
                        "/real/index.m3u8" => (
                            "200 OK",
                            None,
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n".to_vec(),
                        ),
                        "/real/seg1.ts" | "/real/seg2.ts" => {
                            ("200 OK", None, "video/mp2t", binary_sample(512))
                        }
                        _ => ("404 Not Found", None, "text/plain", Vec::new()),
                    };
                let location = location
                    .map(|value| format!("Location: {value}\r\n"))
                    .unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
            }
        });
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/master.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(!out.measurement.probe_error);
        assert!(out.measurement.speed_mib.is_some(), "{:?}", out.measurement);
    }

    // 只接受指定路径；其他路径返回 404，用来验证请求地址已被规范化。
    async fn serve_path(expected: &'static str, body: impl Into<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = body.into();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let read = socket.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..read]);
            let ok = request.starts_with(&format!("GET {expected} "));
            let (status, payload): (&str, Vec<u8>) = if ok {
                ("200 OK", body)
            } else {
                ("404 Not Found", Vec::new())
            };
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&payload).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn probe_strips_dollar_description_before_request() {
        let base = serve_path("/live.ts", binary_sample(4096)).await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &format!("{base}/live.ts$CCTV"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
    }

    #[tokio::test]
    async fn probe_marks_dash_playlist_as_probe_error() {
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            "http://127.0.0.1:9/live.mpd",
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.probe_error);
        assert!(out.measurement.reachable, "解析能力缺失不算不可达");
    }

    #[tokio::test]
    async fn probe_marks_dash_by_content_type_or_body_as_probe_error() {
        let mpd = "<?xml version=\"1.0\"?>\n<MPD></MPD>";
        for (mime, body, mode) in [
            ("application/dash+xml", "mpd".to_string(), ProbeMode::Speed),
            ("text/plain", mpd.to_string(), ProbeMode::Speed),
            ("text/html", mpd.to_string(), ProbeMode::Speed),
            ("text/plain", mpd.to_string(), ProbeMode::Reachability),
            ("text/html", mpd.to_string(), ProbeMode::Reachability),
        ] {
            let url = serve_once("/dash", mime, body, "200 OK").await;
            let out = probe(
                &reqwest::Client::new(),
                &url,
                &[],
                mode,
                None,
                &ProbeLimits::for_test(),
                &ProbeGates::unlimited(),
            )
            .await;
            assert!(out.measurement.reachable, "{mime} {mode:?} 应可达");
            if mode == ProbeMode::Speed {
                assert!(out.measurement.probe_error, "{mime} 应判探测错误");
            } else {
                assert!(!out.measurement.probe_error, "连通档不判探测错误");
                assert!(out.measurement.error.is_none());
            }
        }
    }

    #[tokio::test]
    async fn probe_marks_all_failed_segments_unreachable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (status, mime, payload) = if request.starts_with("GET /live.m3u8 ") {
                    (
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n#EXTINF:1,\nseg3.ts\n",
                    )
                } else {
                    ("404 Not Found", "text/plain", "")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable, "切片全部失败按不可达处理");
        assert!(!out.measurement.probe_error, "切片全部失败不按探测错误处理");
        assert_eq!(out.measurement.error.as_deref(), Some("切片全部失败"));
    }

    #[tokio::test]
    async fn probe_marks_empty_playlist_structures_unreachable() {
        let url = serve_once(
            "/live.m3u8",
            "application/vnd.apple.mpegurl",
            "#EXTM3U\n".to_string(),
            "200 OK",
        )
        .await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable, "没有可用切片按不可达处理");
        assert!(!out.measurement.probe_error);
        assert_eq!(
            out.measurement.error.as_deref(),
            Some("媒体清单没有可用切片")
        );

        let url = serve_once(
            "/master.m3u8",
            "application/vnd.apple.mpegurl",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\n".to_string(),
            "200 OK",
        )
        .await;
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable, "没有可用变体按不可达处理");
        assert!(!out.measurement.probe_error);
        assert_eq!(out.measurement.error.as_deref(), Some("主清单没有可用变体"));
    }

    #[tokio::test]
    async fn probe_keeps_partial_bytes_when_segment_times_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if request.starts_with("GET /live.m3u8 ") {
                    let payload = "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                } else {
                    // 发送响应头与部分正文后停顿，触发读取超时。
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&binary_sample(8192)).await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        });
        let client = reqwest::Client::new();
        let limits = ProbeLimits {
            speed_timeout: Duration::from_millis(200),
            max_sample_secs: 5.0,
            ..ProbeLimits::for_test()
        };
        let out = probe(
            &client,
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(!out.measurement.probe_error, "慢速流不得判探测错误");
        assert!(
            out.measurement.speed_mib.is_some(),
            "超时前读到的字节必须计入速率"
        );
    }

    #[tokio::test]
    async fn hls_sampling_stops_at_sample_duration() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if request.starts_with("GET /live.m3u8 ") {
                    let payload = "#EXTM3U\n#EXTINF:1,\nseg1.ts\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                } else {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&binary_sample(8192)).await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        });
        let limits = ProbeLimits {
            timeout: Duration::from_secs(5),
            speed_timeout: Duration::from_secs(5),
            max_sample_secs: 0.2,
            ..ProbeLimits::for_test()
        };
        let started = Instant::now();
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(out.measurement.speed_mib.is_some());
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "采样时长必须是硬上限，实际 {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn continuous_stream_stops_at_sample_duration() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&binary_sample(8192)).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let limits = ProbeLimits {
            timeout: Duration::from_secs(5),
            speed_timeout: Duration::from_secs(5),
            max_sample_secs: 0.2,
            ..ProbeLimits::for_test()
        };
        let started = Instant::now();
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.ts"),
            &[],
            ProbeMode::Speed,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(out.measurement.speed_mib.is_some());
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "采样时长必须是硬上限，实际 {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn full_mode_skips_ffprobe_after_channel_deadline() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let marker = dir.join("ran");
        let script = write_script(
            &dir,
            format!(
                "#!/bin/sh\ncat > /dev/null\ntouch '{}'\nprintf '{{\"streams\":[{{\"codec_type\":\"video\",\"width\":1280,\"height\":720}}]}}'\n",
                marker.display()
            )
            .as_bytes(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if request.starts_with("GET /live.m3u8 ") {
                    let payload = "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                } else {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&binary_sample(8192)).await;
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                }
            }
        });
        let limits = ProbeLimits {
            timeout: Duration::from_millis(250),
            speed_timeout: Duration::from_secs(2),
            max_sample_secs: 5.0,
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(out.measurement.speed_mib.is_some(), "测速结果必须保留");
        assert!(out.measurement.width.is_none());
        assert!(out.measurement.height.is_none());
        assert!(out.ffprobe_skipped, "总时长用尽时必须跳过 ffprobe");
        assert!(!marker.exists(), "总时长用尽后不得启动 ffprobe");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn probe_marks_html_segments_unreachable() {
        let html = b"<!DOCTYPE html><html><body>Loading</body></html>".to_vec();
        let cases = [
            ("text/html; charset=UTF-8", html.clone()),
            ("application/octet-stream", html),
            ("text/plain; charset=UTF-8", b"sign error".to_vec()),
            ("application/octet-stream", b"sign error".to_vec()),
        ];
        for (mime, payload) in cases {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let mime = mime.to_string();
            let segment_mime = mime.clone();
            tokio::spawn(async move {
                for _ in 0..2 {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0u8; 1024];
                    let read = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let (content_type, payload): (&str, Vec<u8>) =
                        if request.starts_with("GET /live.m3u8 ") {
                            (
                                "application/vnd.apple.mpegurl",
                                b"#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n".to_vec(),
                            )
                        } else {
                            (segment_mime.as_str(), payload.clone())
                        };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                }
            });
            let out = probe(
                &reqwest::Client::new(),
                &format!("http://{addr}/live.m3u8"),
                &[],
                ProbeMode::Speed,
                None,
                &ProbeLimits::for_test(),
                &ProbeGates::unlimited(),
            )
            .await;
            assert!(!out.measurement.reachable, "{mime} 应判不可达");
            assert!(!out.measurement.probe_error);
            assert_eq!(out.measurement.error.as_deref(), Some("切片全部失败"));
        }
    }

    #[tokio::test]
    async fn probe_marks_split_html_segments_unreachable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                if request.starts_with("GET /live.m3u8 ") {
                    let payload = "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(payload.as_bytes()).await;
                } else {
                    let payload = b"<!DOCTYPE html><html><body>Loading</body></html>";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&payload[..10]).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = socket.write_all(&payload[10..]).await;
                }
            }
        });
        let out = probe(
            &reqwest::Client::new(),
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable, "跨分片 HTML 应判不可达");
        assert!(!out.measurement.probe_error);
        assert_eq!(out.measurement.error.as_deref(), Some("切片全部失败"));
    }

    #[tokio::test]
    async fn playlist_mode_checks_first_segment() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (status, mime, payload) = if request.starts_with("GET /live.m3u8 ") {
                    (
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        "#EXTM3U\n#EXTINF:1,\nseg1.ts\n#EXTINF:1,\nseg2.ts\n",
                    )
                } else {
                    ("404 Not Found", "text/plain", "")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &format!("http://{addr}/live.m3u8"),
            &[],
            ProbeMode::Playlist,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable, "首个切片不可访问应判不可达");
        assert!(!out.measurement.probe_error);
    }

    #[tokio::test]
    async fn playlist_mode_rejects_binary_non_hls_stream() {
        let url = serve_once("/live.ts", "video/mp2t", binary_sample(4096), "200 OK").await;
        let out = probe(
            &reqwest::Client::new(),
            &url,
            &[],
            ProbeMode::Playlist,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable, "非 HLS 二进制流不得判可达");
        assert!(!out.measurement.probe_error);
        assert_eq!(
            out.measurement.error.as_deref(),
            Some("响应不是有效 HLS 清单")
        );
    }

    #[tokio::test]
    async fn probe_reachability_rejects_text_error_pages() {
        for (path, mime, body, expected) in [
            (
                "/live",
                "text/html; charset=UTF-8",
                "<!DOCTYPE html><html><body>Loading</body></html>",
                "响应不是有效流媒体",
            ),
            (
                "/live",
                "application/octet-stream",
                "{\"error\":\"sign error\"}",
                "响应不是有效流媒体",
            ),
            (
                "/live.m3u8",
                "application/vnd.apple.mpegurl",
                "<!DOCTYPE html><html><body>Loading</body></html>",
                "响应不是有效 HLS 清单",
            ),
            (
                "/live.mpd",
                "text/html; charset=UTF-8",
                "<!DOCTYPE html><html><body>Loading</body></html>",
                "响应不是有效流媒体",
            ),
        ] {
            let url = serve_once(path, mime, body.to_string(), "200 OK").await;
            let client = reqwest::Client::new();
            let out = probe(
                &client,
                &url,
                &[],
                ProbeMode::Reachability,
                None,
                &ProbeLimits::for_test(),
                &ProbeGates::unlimited(),
            )
            .await;
            assert!(!out.measurement.reachable, "{mime} 应判不可达");
            assert!(!out.measurement.probe_error);
            assert_eq!(out.measurement.error.as_deref(), Some(expected));
        }

        let url = serve_once("/live", "video/mp2t", binary_sample(64 * 1024), "200 OK").await;
        let out = probe(
            &reqwest::Client::new(),
            &url,
            &[],
            ProbeMode::Reachability,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable, "{:?}", out.measurement.error);
        assert!(!out.measurement.probe_error);
    }

    #[tokio::test]
    async fn probe_reachability_checks_dash_http_status() {
        let url = serve_once(
            "/live.mpd",
            "application/dash+xml",
            "<MPD></MPD>".to_string(),
            "200 OK",
        )
        .await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Reachability,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable);
        assert!(!out.measurement.probe_error);
    }

    #[tokio::test]
    async fn probe_marks_empty_stream_unreachable() {
        let url = serve_once("/empty.ts", "video/mp2t", String::new(), "200 OK").await;
        let client = reqwest::Client::new();
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Speed,
            None,
            &ProbeLimits::for_test(),
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(!out.measurement.reachable);
        assert!(!out.measurement.probe_error);
    }

    #[test]
    fn is_mpegts_detects_sync_bytes() {
        let mut bytes = vec![0u8; 400];
        bytes[0] = 0x47;
        bytes[188] = 0x47;
        bytes[376] = 0x47;
        assert!(is_mpegts(&bytes));
        bytes[188] = 0;
        assert!(!is_mpegts(&bytes));
    }

    #[test]
    fn parse_ffprobe_json_picks_first_video() {
        let json = br#"{"streams":[{"codec_type":"audio"},{"codec_type":"video","width":1920,"height":1080}]}"#;
        assert_eq!(parse_ffprobe_json(json), Some((1920, 1080)));
        assert_eq!(parse_ffprobe_json(br#"{"streams":[]}"#), None);
        assert_eq!(parse_ffprobe_json(b"not json"), None);
    }

    #[test]
    fn ffprobe_cap_counts_attempts() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let counter = AtomicU64::new(0);
        assert!(reserve_ffprobe_attempt(&counter, 1));
        assert!(!reserve_ffprobe_attempt(&counter, 1));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert!(reserve_ffprobe_attempt(&counter, 0), "0 表示不限制");
    }

    #[test]
    fn capture_permits_follow_concurrency_and_memory_budget() {
        assert_eq!(capture_permits(5, 512 * 1024), 5, "预算内按并发");
        assert_eq!(capture_permits(32, 512 * 1024), 16, "上限 8 MiB");
        assert_eq!(capture_permits(5, 2 * 1024 * 1024), 4, "样本越大许可越少");
        assert_eq!(capture_permits(1, 2 * 1024 * 1024), 1);
    }

    #[tokio::test]
    async fn detect_resolution_reads_stdin() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let script = dir.join("ffprobe");
        std::fs::write(
            &script,
            b"#!/bin/sh\ncat > /dev/null\nprintf '{\"streams\":[{\"codec_type\":\"video\",\"width\":1280,\"height\":720}]}'\n",
        )
        .expect("写脚本");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("权限");

        let result = detect_resolution(&script, &[0x47; 400], Duration::from_secs(2)).await;
        assert_eq!(result, Ok((1280, 720)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn detect_resolution_discards_extra_stdout() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let script = write_script(
            &dir,
            b"#!/bin/sh\ncat > /dev/null\nprintf '{\"streams\":[{\"codec_type\":\"video\",\"width\":1280,\"height\":720}]}'\nprintf '%200000s' ''\n",
        );

        // 超过 64 KiB 的输出必须继续读取并丢弃。否则子进程会阻塞在满管道上。
        let result = detect_resolution(&script, &[0x47; 400], Duration::from_secs(2)).await;
        assert_eq!(result, Ok((1280, 720)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 提供媒体清单与一个 TS 切片。清单不含 RESOLUTION。
    async fn serve_hls_segment() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let read = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let (mime, payload): (&str, Vec<u8>) = if request.starts_with("GET /live.m3u8 ") {
                    (
                        "application/vnd.apple.mpegurl",
                        b"#EXTM3U\n#EXTINF:1,\nseg1\n#EXTINF:1,\nseg2\n".to_vec(),
                    )
                } else {
                    let mut segment = vec![0u8; 512];
                    segment[0] = 0x47;
                    segment[188] = 0x47;
                    segment[376] = 0x47;
                    ("video/mp2t", segment)
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
            }
        });
        format!("http://{addr}/live.m3u8")
    }

    fn write_script(dir: &std::path::Path, body: &[u8]) -> std::path::PathBuf {
        let script = dir.join("ffprobe");
        std::fs::write(&script, body).expect("写脚本");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("权限");
        script
    }

    #[tokio::test]
    async fn full_mode_runs_ffprobe_on_captured_segment() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let script = write_script(
            &dir,
            b"#!/bin/sh\ncat > /dev/null\nprintf '{\"streams\":[{\"codec_type\":\"video\",\"width\":1280,\"height\":720}]}'\n",
        );
        let client = reqwest::Client::new();
        let limits = ProbeLimits {
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let url = serve_hls_segment().await;
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert_eq!(out.measurement.width, Some(1280));
        assert_eq!(out.measurement.height, Some(720));
        assert!(!out.measurement.probe_error);

        // ffprobe 关闭时 Full 退化为 Speed：不运行进程，分辨率保持未知。
        let marker = dir.join("ran");
        let script = write_script(
            &dir,
            format!(
                "#!/bin/sh\ncat > /dev/null\ntouch '{}'\nprintf '{{\"streams\":[{{\"codec_type\":\"video\",\"width\":1280,\"height\":720}}]}}'\n",
                marker.display()
            )
            .as_bytes(),
        );
        let limits = ProbeLimits {
            ffprobe: false,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let url = serve_hls_segment().await;
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable);
        assert!(out.measurement.width.is_none());
        assert!(!marker.exists(), "ffprobe 关闭时不得运行进程");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn full_mode_keeps_speed_when_ffprobe_fails() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let script = write_script(
            &dir,
            b"#!/bin/sh\ncat > /dev/null\nprintf 'bad input' >&2\nexit 1\n",
        );
        let client = reqwest::Client::new();
        let limits = ProbeLimits {
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let url = serve_hls_segment().await;
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable);
        assert!(!out.measurement.probe_error, "ffprobe 失败不得判探测错误");
        assert!(
            out.ffprobe_skipped,
            "ffprobe 失败必须标记分辨率识别跳过，避免不完整测量入缓存"
        );
        assert!(
            out.measurement.speed_mib.is_some(),
            "ffprobe 失败不得丢失测速结果"
        );
        assert_eq!(out.measurement.width, None);
        assert_eq!(out.measurement.height, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn full_mode_marks_ffprobe_parse_failure_skipped() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let script = write_script(
            &dir,
            b"#!/bin/sh\ncat > /dev/null\nprintf 'not json'\nexit 0\n",
        );
        let client = reqwest::Client::new();
        let limits = ProbeLimits {
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let url = serve_hls_segment().await;
        let out = probe(
            &client,
            &url,
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &ProbeGates::unlimited(),
        )
        .await;
        assert!(out.measurement.reachable);
        assert!(!out.measurement.probe_error, "解析失败不得判探测错误");
        assert!(out.ffprobe_skipped, "ffprobe 解析失败必须标记跳过");
        assert_eq!(out.measurement.width, None);
        assert_eq!(out.measurement.height, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn probe_waits_for_capture_permit_then_captures() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let marker = dir.join("ran");
        let body = format!(
            "#!/bin/sh\necho x >> {}\ncat > /dev/null\nprintf '{{\"streams\":[{{\"codec_type\":\"video\",\"width\":1280,\"height\":720}}]}}'\n",
            marker.display()
        );
        let script = write_script(&dir, body.as_bytes());
        let limits = ProbeLimits {
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let gates = ProbeGates {
            capture_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_ffprobe_per_run: 0,
        };
        let held = gates
            .capture_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("许可");
        let url = serve_hls_segment().await;
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(held);
        });
        let out = probe(
            &reqwest::Client::new(),
            &url,
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &gates,
        )
        .await;
        release.await.expect("释放任务");
        assert_eq!(out.measurement.width, Some(1280), "等待后应识别分辨率");
        assert_eq!(out.measurement.height, Some(720));
        assert!(marker.exists(), "应运行 ffprobe");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn probe_skips_capture_when_capture_wait_times_out() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let marker = dir.join("ran");
        let body = format!(
            "#!/bin/sh\necho x >> {}\ncat > /dev/null\nprintf '{{\"streams\":[{{\"codec_type\":\"video\",\"width\":1280,\"height\":720}}]}}'\n",
            marker.display()
        );
        let script = write_script(&dir, body.as_bytes());
        let limits = ProbeLimits {
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            speed_timeout: Duration::from_millis(100),
            ..ProbeLimits::for_test()
        };
        let gates = ProbeGates {
            capture_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_ffprobe_per_run: 0,
        };
        let _held = gates
            .capture_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("许可");
        let url = serve_hls_segment().await;
        let out = probe(
            &reqwest::Client::new(),
            &url,
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &gates,
        )
        .await;
        assert!(out.measurement.width.is_none(), "超时后不采集");
        assert!(out.measurement.speed_mib.is_some(), "测速继续");
        assert!(!marker.exists(), "不得运行 ffprobe");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn concurrent_probes_all_detect_resolution() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let marker = dir.join("runs");
        let body = format!(
            "#!/bin/sh\necho x >> {}\ncat > /dev/null\nprintf '{{\"streams\":[{{\"codec_type\":\"video\",\"width\":1280,\"height\":720}}]}}'\n",
            marker.display()
        );
        let script = write_script(&dir, body.as_bytes());
        let limits = ProbeLimits {
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let gates = ProbeGates {
            capture_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(2)),
            ffprobe_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_ffprobe_per_run: 0,
        };
        let first = serve_hls_segment().await;
        let second = serve_hls_segment().await;
        let client = reqwest::Client::new();
        let (a, b) = tokio::join!(
            probe(&client, &first, &[], ProbeMode::Full, None, &limits, &gates),
            probe(
                &client,
                &second,
                &[],
                ProbeMode::Full,
                None,
                &limits,
                &gates
            ),
        );
        assert_eq!(a.measurement.width, Some(1280), "第一个候选应有分辨率");
        assert_eq!(b.measurement.width, Some(1280), "第二个候选应有分辨率");
        let runs = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(runs.lines().count(), 2, "两个候选都运行 ffprobe");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shared_gates_run_ffprobe_once_when_capped() {
        let dir = std::env::temp_dir().join(format!("tvb-ffprobe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let marker = dir.join("runs");
        let body = format!(
            "#!/bin/sh\necho x >> {}\ncat > /dev/null\nprintf '{{\"streams\":[{{\"codec_type\":\"video\",\"width\":1280,\"height\":720}}]}}'\n",
            marker.display()
        );
        let script = write_script(&dir, body.as_bytes());
        let limits = ProbeLimits {
            ffprobe: true,
            ffprobe_ready: true,
            ffprobe_path: script,
            ..ProbeLimits::for_test()
        };
        let gates = ProbeGates {
            capture_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ffprobe_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_ffprobe_per_run: 1,
        };
        let first = serve_hls_segment().await;
        let second = serve_hls_segment().await;
        let client = reqwest::Client::new();
        let _ = probe(&client, &first, &[], ProbeMode::Full, None, &limits, &gates).await;
        let _ = probe(
            &client,
            &second,
            &[],
            ProbeMode::Full,
            None,
            &limits,
            &gates,
        )
        .await;
        let runs = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(runs.lines().count(), 1, "共享计数器只允许一次 ffprobe");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tls_certificate_error_is_detected_in_source_chain() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("invalid peer certificate: certificate not valid for name")
            }
        }
        impl std::error::Error for Inner {}

        #[derive(Debug)]
        struct Outer(Inner);
        impl std::fmt::Display for Outer {
            fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("error sending request")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        assert!(is_tls_cert_error(&Outer(Inner)));
        let other = std::io::Error::other("connection refused");
        assert!(!is_tls_cert_error(&other));
    }
}
