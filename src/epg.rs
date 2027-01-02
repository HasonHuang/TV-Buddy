//! 节目单（EPG）：拉取 XMLTV、按时间窗裁剪、匹配本服务频道、生成 `/epg.xml`。
//!
//! 契约见 [`docs/design/03-http-contract.md`](../docs/design/03-http-contract.md) §6.5。
//! 证据：F-008（S-EP-05、S-EP-12）。
//!
//! 输出只保留能匹配到本服务频道的频道与节目。生成文件放在
//! `<cache>/epg/epg.xml` 与 `epg.xml.gz`，由公开路由直接下发。
//!
//! 采集用流式解析，只保留匹配频道与时间窗内的节目。上游可能有几十万条
//! 节目；全量建 DOM 会占用约 1 GiB 内存，足以拖垮小内存主机。

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use quick_xml::{
    events::{BytesRef, BytesStart, BytesText, Event},
    Reader, XmlVersion,
};
use roxmltree::Document;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{config::Config, cron::civil_from_days, state::AppState};

pub use crate::cron::{cron_prev, cron_preview};

/// 单次下载上限（网络字节，含压缩正文）。
const MAX_FETCH_BYTES: usize = 64 * 1024 * 1024;
/// 解压后的 XML 上限。超限视为异常源，避免 gzip 炸弹占满内存。
const MAX_XML_BYTES: usize = 128 * 1024 * 1024;
/// XML 源下载超时（秒）。源配置的 `timeout_secs` 优先。
const FETCH_TIMEOUT_SECS: u64 = 120;

/// EPG 运行状态（指标与最近一次结果）。
#[derive(Default)]
pub struct EpgState {
    /// 采集进行中。
    pub running: AtomicBool,
    /// 最近一次采集的频道数与节目数。
    pub channels: AtomicUsize,
    pub programmes: AtomicUsize,
    pub kept: AtomicUsize,
    /// 最近一次成功时间（Unix 秒）。
    pub last_success: Mutex<Option<u64>>,
    /// 最近一次错误。
    pub last_error: Mutex<Option<String>>,
    /// 额外频道：不进本地频道表，但写入节目单输出。
    pub extras: Mutex<Vec<Extra>>,
    /// 最近一次匹配报告。
    pub match_rows: Mutex<Vec<MatchRow>>,
    /// 每个源的采集状态。键是源 ID。
    pub source_status: Mutex<HashMap<String, SourceStatus>>,
    /// 已生成节目单的解析结果，按文件 mtime 与长度失效。
    pub generated: Mutex<Option<Generated>>,
}

/// 单个 URL 的采集状态。
#[derive(Debug, Clone, Default, Serialize)]
pub struct UrlStatus {
    pub url: String,
    pub priority: i64,
    pub last_fetch_started_at_ms: Option<i64>,
    pub last_fetch_finished_at_ms: Option<i64>,
    pub last_fetch_ok: bool,
    pub last_error: Option<String>,
    pub channels: usize,
    pub programmes: usize,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// 一个源的采集状态。
#[derive(Debug, Clone, Default, Serialize)]
pub struct SourceStatus {
    pub last_fetch_started_at_ms: Option<i64>,
    pub last_fetch_finished_at_ms: Option<i64>,
    pub last_fetch_ok: bool,
    pub last_error: Option<String>,
    pub channels: usize,
    pub programmes: usize,
    pub coverage_start_ms: Option<i64>,
    pub coverage_end_ms: Option<i64>,
    pub urls: Vec<UrlStatus>,
    /// 最近一次成功采集的 ETag / Last-Modified 快照，供条件请求复用。
    #[serde(skip)]
    pub cache_headers: HashMap<String, (Option<String>, Option<String>)>,
}

/// 缓存的解析结果。
pub struct Generated {
    modified: Option<SystemTime>,
    len: u64,
    data: Arc<DocumentData>,
}

/// 读已生成的节目单，带进程内缓存。
///
/// 每请求重新解析几 MB XML 太贵。文件没变就复用上次的解析结果。
/// 缓存键是 `(mtime, 长度)`：EPG 刷新是小时级，同秒同大小重写的概率可以忽略。
pub fn load_generated_cached(state: &AppState) -> Option<Arc<DocumentData>> {
    let config = state.snapshot();
    let path = output_file(&config);
    let meta = fs::metadata(&path).ok()?;
    let modified = meta.modified().ok();
    let len = meta.len();

    if let Some(cached) = state
        .epg
        .generated
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
    {
        if cached.modified == modified && cached.len == len {
            return Some(cached.data.clone());
        }
    }

    let body = fs::read_to_string(&path).ok()?;
    let data = Arc::new(parse(&body).ok()?);
    *state
        .epg
        .generated
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(Generated {
        modified,
        len,
        data: data.clone(),
    });
    Some(data)
}

/// 额外频道（`POST /api/panel/epg/extra`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Extra {
    pub source_id: String,
    pub source_channel_id: String,
    #[serde(default)]
    pub out_id: String,
    #[serde(default)]
    pub out_name: String,
}

impl Extra {
    /// 输出标识；空时回退源频道 ID。
    pub fn output_id(&self) -> String {
        if self.out_id.trim().is_empty() {
            self.source_channel_id.to_ascii_lowercase()
        } else {
            self.out_id.trim().to_ascii_lowercase()
        }
    }
}

/// 手工 EPG 映射。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Mapping {
    pub source_id: String,
    pub source_channel_id: String,
    pub source_name: String,
    pub source_display_name: String,
}

/// 预先取出的额外频道输出。
struct ExtraOutput {
    out_id: String,
    name: String,
    raw_children: Vec<String>,
    programmes: Vec<Programme>,
}

/// 一条匹配报告。
#[derive(Debug, Clone, Default)]
pub struct MatchRow {
    pub gid: String,
    pub cid: String,
    pub name: String,
    pub group_name: String,
    pub out_id: String,
    pub via: String,
    pub source_id: String,
    pub raw_channel_id: String,
    pub upstream_display_name: String,
    pub programmes: usize,
}

/// 公开频道表的一行。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewerChannel {
    pub icon: Option<String>,
    pub id: String,
    pub kind: String,
    pub last_stop: i64,
    pub name: String,
    pub programme_count: usize,
    pub source_id: String,
    pub source_name: String,
}

/// 公开频道表快照。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewerData {
    pub generated_at: u64,
    pub channels: Vec<ViewerChannel>,
}

/// 生成过程中的频道来源信息。
#[derive(Debug, Clone, Default)]
struct ViewerMeta {
    name: String,
    source_id: String,
    source_name: String,
}

/// 公开频道表快照文件。
pub fn viewer_file(cache_dir: &Path) -> PathBuf {
    output_dir(cache_dir).join("viewer.json")
}

/// 读取公开频道表；缺失时从生成的 XML 反推最小形状。
pub fn load_viewer(config: &Config) -> Option<ViewerData> {
    let path = viewer_file(Path::new(&config.cache.disk_path));
    if let Ok(bytes) = fs::read(&path) {
        if let Ok(viewer) = serde_json::from_slice::<ViewerData>(&bytes) {
            return Some(viewer);
        }
    }
    let document = load_generated(config).ok()?;
    let generated_at = fs::metadata(output_file(config))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    Some(viewer_from_document(&document, generated_at))
}

/// 从生成的 XMLTV 反推公开频道表。
fn viewer_from_document(document: &DocumentData, generated_at: u64) -> ViewerData {
    let mut channels = Vec::new();
    for channel in &document.channels {
        let mut count = 0usize;
        let mut last_stop = 0i64;
        for programme in document
            .programmes
            .iter()
            .filter(|programme| programme.channel == channel.id)
        {
            count += 1;
            last_stop = last_stop.max(parse_time(&programme.stop).unwrap_or(0));
        }
        channels.push(ViewerChannel {
            icon: channel_icon(channel),
            id: channel.id.to_ascii_lowercase(),
            kind: "local".to_string(),
            last_stop,
            name: channel
                .names
                .first()
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| channel.id.clone()),
            programme_count: count,
            source_id: String::new(),
            source_name: String::new(),
        });
    }
    ViewerData {
        generated_at,
        channels,
    }
}

/// 频道图标地址。
pub fn channel_icon(channel: &Channel) -> Option<String> {
    for raw in &channel.raw_children {
        let wrapper = format!("<x>{raw}</x>");
        let Ok(document) = Document::parse(&wrapper) else {
            continue;
        };
        let Some(node) = document
            .root_element()
            .children()
            .find(|node| node.is_element() && node.tag_name().name() == "icon")
        else {
            continue;
        };
        if let Some(src) = node
            .attribute("src")
            .map(str::trim)
            .filter(|src| !src.is_empty())
        {
            return Some(src.to_string());
        }
    }
    None
}

/// 构建公开频道表快照。
fn viewer_snapshot(
    channels: &[Channel],
    programmes: &[Programme],
    meta: &HashMap<String, ViewerMeta>,
    generated_at: u64,
) -> ViewerData {
    let mut out = Vec::new();
    for channel in channels {
        let Some(source) = meta.get(&channel.id) else {
            continue;
        };
        let mut count = 0usize;
        let mut last_stop = 0i64;
        for programme in programmes
            .iter()
            .filter(|programme| programme.channel == channel.id)
        {
            count += 1;
            last_stop = last_stop.max(parse_time(&programme.stop).unwrap_or(0));
        }
        out.push(ViewerChannel {
            icon: channel_icon(channel),
            id: channel.id.to_ascii_lowercase(),
            kind: "local".to_string(),
            last_stop,
            name: source.name.clone(),
            programme_count: count,
            source_id: source.source_id.clone(),
            source_name: source.source_name.clone(),
        });
    }
    ViewerData {
        generated_at,
        channels: out,
    }
}

impl EpgState {
    /// 载入缓存的额外频道。
    pub fn load(cache_dir: &Path) -> Self {
        let state = Self::default();
        if let Ok(text) = fs::read_to_string(extra_file(cache_dir)) {
            if let Ok(extras) = serde_json::from_str::<Vec<Extra>>(&text) {
                *state.extras.lock().unwrap_or_else(|e| e.into_inner()) = extras;
            }
        }
        state
    }
}

fn extra_file(cache_dir: &Path) -> PathBuf {
    output_dir(cache_dir).join("extra.json")
}

/// 额外频道快照。
pub fn extras(state: &AppState) -> Vec<Extra> {
    state
        .epg
        .extras
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 新增或覆盖一个额外频道。
pub fn add_extra(
    state: &AppState,
    source_id: &str,
    source_channel_id: &str,
    out_id: &str,
    out_name: &str,
) -> Result<Extra> {
    let source_id = source_id.trim();
    let source_channel_id = source_channel_id.trim();
    if source_id.is_empty() || source_channel_id.is_empty() {
        bail!("缺少 source_id/source_channel_id");
    }
    if !state
        .epg_store
        .sources()
        .iter()
        .any(|source| source.id == source_id)
    {
        bail!("EPG 源不存在");
    }
    let extra = Extra {
        source_id: source_id.to_string(),
        source_channel_id: source_channel_id.to_string(),
        out_id: out_id.trim().to_string(),
        out_name: out_name.trim().to_string(),
    };
    let mut list = state.epg.extras.lock().unwrap_or_else(|e| e.into_inner());
    match list.iter_mut().find(|item| {
        item.source_id == extra.source_id && item.source_channel_id == extra.source_channel_id
    }) {
        Some(existing) => *existing = extra.clone(),
        None => list.push(extra.clone()),
    }
    save_extras(state, &list)?;
    Ok(extra)
}

/// 删除额外频道；`items` 为空时按单个键删除。
pub fn remove_extras(state: &AppState, keys: &[(String, String)]) -> Result<usize> {
    let mut list = state.epg.extras.lock().unwrap_or_else(|e| e.into_inner());
    let before = list.len();
    list.retain(|item| {
        !keys.iter().any(|(source_id, source_channel_id)| {
            item.source_id == *source_id && item.source_channel_id == *source_channel_id
        })
    });
    let removed = before - list.len();
    if removed > 0 {
        save_extras(state, &list)?;
    }
    Ok(removed)
}

fn save_extras(state: &AppState, extras: &[Extra]) -> Result<()> {
    let path = extra_file(Path::new(&state.cache_dir));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(extras)?;
    fs::write(path, text)?;
    Ok(())
}

/// 读取手工映射快照。自动绑定不参与匹配，只用于面板展示。
pub fn mappings(state: &AppState) -> HashMap<String, Mapping> {
    let names = state.epg_store.source_names();
    state
        .epg_store
        .bindings()
        .into_iter()
        .filter(|binding| binding.manual())
        .map(|binding| {
            (
                binding.key(),
                Mapping {
                    source_id: binding.source_id.clone(),
                    source_channel_id: binding.raw_channel_id.clone(),
                    source_name: names.get(&binding.source_id).cloned().unwrap_or_default(),
                    source_display_name: binding.upstream_display_name.clone(),
                },
            )
        })
        .collect()
}

/// 设置或清除手工映射；`source_id`/`source_channel_id` 为空表示清除。
pub fn set_mapping(
    state: &AppState,
    gid: &str,
    cid: &str,
    source_id: &str,
    source_channel_id: &str,
) -> Result<Option<Mapping>> {
    let config = state.snapshot();
    let Some(group) = config.group(gid) else {
        bail!("分组不存在");
    };
    if !group.channels.iter().any(|channel| channel.id == cid) {
        bail!("频道不存在");
    }
    let source_id = source_id.trim();
    let source_channel_id = source_channel_id.trim();
    if source_id.is_empty() || source_channel_id.is_empty() {
        state.epg_store.remove_binding(gid, cid)?;
        return Ok(None);
    }
    let Some(source) = state.epg_store.source(source_id) else {
        bail!("EPG 源不存在");
    };
    let binding = state.epg_store.set_binding(crate::epg_store::Binding {
        gid: gid.to_string(),
        cid: cid.to_string(),
        source_id: source.id.clone(),
        raw_channel_id: source_channel_id.to_string(),
        origin: "manual".into(),
        upstream_display_name: String::new(),
        updated_at_ms: 0,
    })?;
    Ok(Some(Mapping {
        source_id: binding.source_id,
        source_channel_id: binding.raw_channel_id,
        source_name: source.name,
        source_display_name: binding.upstream_display_name,
    }))
}

/// 一次采集的摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub channels: usize,
    pub programmes: usize,
    pub kept: usize,
    /// 写入的翻译条目数。
    pub translated: usize,
}

/// 采集中标记：离开作用域自动清除。
struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 等待采集结束的上限（秒）。防止源改动后的重生成无限挂起。
const WAIT_IDLE_SECS: u64 = 1_800;

/// 节目单输出目录。
pub fn output_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("epg")
}

/// 读取已生成的节目单文件并解析。EPG 关闭或文件缺失时返回错误。
pub fn load_generated(config: &Config) -> Result<DocumentData> {
    let path = output_file(config);
    let body = fs::read_to_string(&path).with_context(|| format!("读 {}", path.display()))?;
    parse(&body)
}

/// 生成文件路径。
pub fn output_file(config: &Config) -> PathBuf {
    output_dir(Path::new(&config.cache.disk_path)).join("epg.xml")
}

/// 删除已生成的节目单与快照。没有可用源时调用。
///
/// 只删文件，不动 raw 缓存。重新添加源后可以再生成。
pub fn clear_generated(state: &AppState) -> Result<()> {
    let config = state.snapshot();
    let directory = output_dir(Path::new(&config.cache.disk_path));
    for name in ["epg.xml", "epg.xml.gz", "viewer.json"] {
        match fs::remove_file(directory.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("删 {name} 失败")),
        }
    }
    *state
        .epg
        .generated
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    state.epg.channels.store(0, Ordering::SeqCst);
    state.epg.programmes.store(0, Ordering::SeqCst);
    state.epg.kept.store(0, Ordering::SeqCst);
    *state
        .epg
        .match_rows
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Vec::new();
    *state
        .epg
        .last_error
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some("没有可用的 EPG 源".into());
    *state
        .epg
        .last_success
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    Ok(())
}

/// 采集源正文的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceMode {
    /// 重新下载或执行脚本，并把正文写入 raw 缓存。
    Fetch,
    /// 只读 raw 缓存，不碰网络与脚本。
    CacheOnly,
}

fn raw_dir(cache_dir: &Path) -> PathBuf {
    output_dir(cache_dir).join("raw")
}

fn raw_file(cache_dir: &Path, source_id: &str) -> Option<PathBuf> {
    let name = crate::logo::sanitize(source_id)?;
    Some(raw_dir(cache_dir).join(format!("{name}.xml")))
}

/// 同一源内某条 URL 的 raw 缓存。文件名带 URL 短哈希，改顺序不影响缓存。
fn raw_url_file(cache_dir: &Path, source_id: &str, url: &str) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let name = crate::logo::sanitize(source_id)?;
    let digest = Sha256::digest(url.as_bytes());
    let tag = hex::encode(&digest[..4]);
    Some(raw_dir(cache_dir).join(format!("{name}-{tag}.xml")))
}

/// 触发一次采集。未启用或已在采集时返回错误。
pub async fn refresh(state: &Arc<AppState>) -> Result<Summary> {
    run(state, SourceMode::Fetch).await
}

/// 只按 raw 缓存重新匹配并生成，不重新下载。
pub async fn regenerate(state: &Arc<AppState>) -> Result<Summary> {
    run(state, SourceMode::CacheOnly).await
}

/// 按全局 cron 采集。只抓使用全局节奏的源，其余源读 raw 缓存。
pub async fn refresh_managed(state: &Arc<AppState>) -> Result<Summary> {
    let ids: HashSet<String> = state
        .epg_store
        .sources()
        .into_iter()
        .filter(uses_global_schedule)
        .map(|source| source.id)
        .collect();
    if ids.is_empty() {
        bail!("没有使用全局节奏的 EPG 源");
    }
    run_with_ids(state, SourceMode::Fetch, Some(&ids), false).await
}

async fn run(state: &Arc<AppState>, mode: SourceMode) -> Result<Summary> {
    run_with_ids(state, mode, None, false).await
}

/// 等待正在进行的采集结束后再重新生成。
///
/// 源改动可能发生在采集途中。直接放弃会留下旧输出。
pub async fn regenerate_wait(state: &Arc<AppState>) -> Result<Summary> {
    run_with_ids(state, SourceMode::CacheOnly, None, true).await
}

async fn run_with_ids(
    state: &Arc<AppState>,
    mode: SourceMode,
    fetch_ids: Option<&HashSet<String>>,
    wait: bool,
) -> Result<Summary> {
    // 采集与清理由同一个标志互斥。`wait` 用于源改动后的自动重生成。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(WAIT_IDLE_SECS);
    while state.epg.running.swap(true, Ordering::SeqCst) {
        if !wait {
            bail!("EPG 采集进行中");
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("等待 EPG 采集空闲超时");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let _guard = RunningGuard(&state.epg.running);
    // 拿到标志后再读配置。等待期间配置可能变化。
    let config = state.snapshot();
    if !config.epg.enabled {
        bail!("EPG 未启用");
    }

    let result = collect(state, &config, mode, fetch_ids).await;
    record_result(state, &result);
    result
}

/// 等待采集结束后清理输出。
///
/// 等待期间出现启用的源时返回 `false`，调用方应改为重新生成。
pub async fn clear_generated_when_idle(state: &Arc<AppState>) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(WAIT_IDLE_SECS);
    while state.epg.running.swap(true, Ordering::SeqCst) {
        if tokio::time::Instant::now() >= deadline {
            bail!("等待 EPG 采集空闲超时");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let _guard = RunningGuard(&state.epg.running);
    if state
        .epg_store
        .sources()
        .iter()
        .any(|source| source.enabled)
    {
        return Ok(false);
    }
    clear_generated(state)?;
    Ok(true)
}

/// 只刷新一个源，再用全部 raw 缓存重新生成。
pub async fn refresh_source(state: &Arc<AppState>, source_id: &str) -> Result<Summary> {
    let config = state.snapshot();
    if !config.epg.enabled {
        bail!("EPG 未启用");
    }
    let Some(source) = state
        .epg_store
        .source(source_id)
        .filter(|source| source.enabled)
    else {
        bail!("EPG 源不存在或未启用");
    };
    if state.epg.running.swap(true, Ordering::SeqCst) {
        bail!("EPG 采集进行中");
    }
    let _guard = RunningGuard(&state.epg.running);

    let targets = channel_targets(&config);
    let mappings = mappings(state);
    let extra_list = extras(state);
    let now = now_secs() as i64;
    let filter = SourceFilter::new(
        &targets,
        &mappings,
        &extra_list,
        &source.id,
        &config,
        past_limit(&config, now),
        future_limit(&config, now),
    );
    let result = match source_document(state, &config, &source, SourceMode::Fetch, &filter).await {
        Ok(_) => collect(state, &config, SourceMode::CacheOnly, None).await,
        Err(error) => Err(error),
    };
    record_result(state, &result);
    result
}

fn record_result(state: &Arc<AppState>, result: &Result<Summary>) {
    match result {
        Ok(summary) => {
            state.epg.channels.store(summary.channels, Ordering::SeqCst);
            state
                .epg
                .programmes
                .store(summary.programmes, Ordering::SeqCst);
            state.epg.kept.store(summary.kept, Ordering::SeqCst);
            *state
                .epg
                .last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            *state
                .epg
                .last_success
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(now_secs());
        }
        Err(error) => {
            *state
                .epg
                .last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(format!("{error:#}"));
        }
    }
}

async fn collect(
    state: &Arc<AppState>,
    config: &Config,
    mode: SourceMode,
    fetch_ids: Option<&HashSet<String>>,
) -> Result<Summary> {
    let targets = channel_targets(config);
    let mappings = mappings(state);
    let mut rows: Vec<MatchRow> = targets
        .iter()
        .map(|target| MatchRow {
            gid: target.gid.clone(),
            cid: target.cid.clone(),
            name: target.name.clone(),
            group_name: target.group_name.clone(),
            out_id: target.out_id.clone(),
            via: if duplicate_out_ids(&targets, &target.out_id) {
                "duplicate".into()
            } else {
                "none".into()
            },
            ..MatchRow::default()
        })
        .collect();
    let now = now_secs() as i64;
    let past = past_limit(config, now);
    let future = future_limit(config, now);

    let mut channels: Vec<Channel> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut programmes: Vec<Programme> = Vec::new();
    let mut sources = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut documents: HashMap<String, DocumentData> = HashMap::new();
    let mut viewer_meta: HashMap<String, ViewerMeta> = HashMap::new();

    let extra_list = extras(state);
    // 先抓取全部源。手工绑定能否生效取决于源文档，所以不能边抓边定。
    let source_list = enabled_sources(state);
    for source in &source_list {
        let source_mode = if mode == SourceMode::Fetch
            && fetch_ids.is_some_and(|ids| !ids.contains(&source.id))
        {
            SourceMode::CacheOnly
        } else {
            mode
        };
        // 只解析可能命中的频道与时间窗内的节目。上游可能有几十万条节目。
        let filter = SourceFilter::new(
            &targets,
            &mappings,
            &extra_list,
            &source.id,
            config,
            past,
            future,
        );
        match source_document(state, config, source, source_mode, &filter).await {
            Ok(document) => {
                sources += 1;
                documents.insert(source.id.clone(), document);
            }
            Err(error) => errors.push(format!("{}：{error:#}", source.name)),
        }
    }
    // 只有源可用且目标频道存在时，手工绑定才阻止自动匹配。
    let manual_source = resolvable_manual_sources(&targets, &mappings, &documents);

    // 额外频道数量少，先克隆它们的节目。目标频道随后直接移动节目，
    // 避免整份源文档再复制一遍。
    let mut extra_outputs: Vec<ExtraOutput> = Vec::new();
    for extra in &extra_list {
        let Some(document) = documents.get(&extra.source_id) else {
            continue;
        };
        let Some(channel) = document
            .channels
            .iter()
            .find(|channel| channel.id == extra.source_channel_id)
        else {
            continue;
        };
        let out_id = extra.output_id();
        if out_id.is_empty() {
            continue;
        }
        let name = if extra.out_name.trim().is_empty() {
            channel
                .names
                .first()
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| out_id.clone())
        } else {
            extra.out_name.trim().to_string()
        };
        let extra_programmes = document
            .programmes
            .iter()
            .filter(|programme| programme.channel == extra.source_channel_id)
            .cloned()
            .map(|mut programme| {
                programme.channel = out_id.clone();
                programme
            })
            .collect();
        extra_outputs.push(ExtraOutput {
            out_id,
            name,
            raw_children: channel.raw_children.clone(),
            programmes: extra_programmes,
        });
    }

    for source in &source_list {
        let Some(document) = documents.remove(&source.id) else {
            continue;
        };
        let result = match_source(&targets, document, &mappings, &source.id, config);
        let upstream_channels = result.channels;
        let source_programmes = result.source_programmes;
        // 只保留实际会写入的候选。被跳过的候选不能占用输出 ID。
        let accepted = effective_candidates(
            &result.candidates,
            &targets,
            &manual_source,
            &source.id,
            &seen,
        );
        for candidate in accepted {
            let target = &targets[candidate.target];
            let upstream = upstream_channels
                .iter()
                .find(|channel| channel.id == candidate.channel_id);
            let display_name = upstream
                .and_then(|channel| channel.names.first())
                .map(|(_, name)| name.clone())
                .unwrap_or_default();
            let items = source_programmes.get(&candidate.channel_id);
            let row = &mut rows[candidate.target];
            row.via = candidate.via.clone();
            row.source_id = source.id.clone();
            row.raw_channel_id = candidate.channel_id.clone();
            row.upstream_display_name = display_name;
            row.programmes = items.map(Vec::len).unwrap_or(0);
            seen.insert(target.out_id.clone());
            viewer_meta.insert(
                target.out_id.clone(),
                ViewerMeta {
                    name: target.name.clone(),
                    source_id: source.id.clone(),
                    source_name: source.name.clone(),
                },
            );
            channels.push(Channel {
                id: target.out_id.clone(),
                names: vec![(None, target.name.clone())],
                raw_children: upstream
                    .map(|channel| channel.raw_children.clone())
                    .unwrap_or_default(),
            });
            if let Some(items) = items {
                programmes.extend(items.iter().cloned().map(|mut programme| {
                    programme.channel = target.out_id.clone();
                    programme
                }));
            }
        }
    }

    // 额外频道：只按配置写入输出，不参与本地频道匹配。
    for output in extra_outputs {
        if !seen.insert(output.out_id.clone()) {
            continue;
        }
        channels.push(Channel {
            id: output.out_id,
            names: vec![(None, output.name)],
            raw_children: output.raw_children,
        });
        programmes.extend(output.programmes);
    }

    // 源可能在采集途中被删除或停用。此时清掉旧输出，避免继续下发过期节目单。
    if !state
        .epg_store
        .sources()
        .iter()
        .any(|source| source.enabled)
    {
        clear_generated(state)?;
        bail!("没有可用的 EPG 源");
    }
    if sources == 0 {
        if errors.is_empty() {
            bail!("没有可用的 EPG 源");
        }
        bail!("{}", errors.join("；"));
    }
    if !errors.is_empty() && channels.is_empty() {
        bail!("{}", errors.join("；"));
    }

    let translate = translate_config(config);
    let mut translated = 0usize;
    if translate.enabled && !translate.url.is_empty() {
        match translate_programmes(state, config, &mut programmes, &translate).await {
            Ok(count) => translated = count,
            Err(error) => {
                tracing::warn!(%error, "EPG 翻译失败");
                errors.push(format!("翻译失败 {error:#}"));
            }
        }
    }
    for line in &errors {
        tracing::warn!(%line, "EPG 源告警");
    }

    // 翻译期间源可能被删除或停用。写盘前再确认，避免写回旧节目单。
    if !state
        .epg_store
        .sources()
        .iter()
        .any(|source| source.enabled)
    {
        clear_generated(state)?;
        bail!("没有可用的 EPG 源");
    }

    let directory = output_dir(Path::new(&config.cache.disk_path));
    fs::create_dir_all(&directory).with_context(|| format!("建目录 {}", directory.display()))?;
    let xml = render(&channels, &programmes);
    let file = directory.join("epg.xml");
    fs::write(&file, xml.as_bytes()).with_context(|| format!("写 {}", file.display()))?;
    let gz = directory.join("epg.xml.gz");
    write_gzip(&gz, xml.as_bytes()).with_context(|| format!("写 {}", gz.display()))?;
    let viewer = viewer_snapshot(&channels, &programmes, &viewer_meta, now_secs());
    let viewer_file = viewer_file(Path::new(&config.cache.disk_path));
    if let Err(error) = fs::write(
        &viewer_file,
        serde_json::to_vec(&viewer).context("序列化公开频道表")?,
    ) {
        tracing::warn!(path = %viewer_file.display(), %error, "写入公开频道表失败");
    }
    // 采集结果写回自动绑定。手工绑定保持不变。
    let manual_keys = state.epg_store.manual_keys();
    let auto: Vec<crate::epg_store::Binding> = rows
        .iter()
        .filter(|row| {
            !row.source_id.is_empty()
                && row.via != "none"
                && row.via != "duplicate"
                && !manual_keys.contains(&format!("{}/{}", row.gid, row.cid))
        })
        .map(|row| crate::epg_store::Binding {
            gid: row.gid.clone(),
            cid: row.cid.clone(),
            source_id: row.source_id.clone(),
            raw_channel_id: row.raw_channel_id.clone(),
            origin: "auto".into(),
            upstream_display_name: row.upstream_display_name.clone(),
            updated_at_ms: 0,
        })
        .collect();
    if let Err(error) = state.epg_store.replace_auto_bindings(auto) {
        tracing::warn!(%error, "写入自动 EPG 绑定失败");
    }
    let matched_names: HashMap<String, String> = rows
        .iter()
        .filter(|row| row.via == "manual" && !row.upstream_display_name.is_empty())
        .map(|row| {
            (
                format!("{}/{}", row.gid, row.cid),
                row.upstream_display_name.clone(),
            )
        })
        .collect();
    for mut binding in state
        .epg_store
        .bindings()
        .into_iter()
        .filter(|binding| binding.manual())
    {
        let Some(name) = matched_names.get(&binding.key()) else {
            continue;
        };
        if binding.upstream_display_name == *name {
            continue;
        }
        binding.upstream_display_name = name.clone();
        if let Err(error) = state.epg_store.set_binding(binding) {
            tracing::warn!(%error, "更新手工绑定显示名失败");
        }
    }
    *state
        .epg
        .match_rows
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = rows;

    Ok(Summary {
        channels: channels.len(),
        programmes: programmes.len(),
        kept: programmes.len(),
        translated,
    })
}

/// 本地频道及其 EPG 输出标识。
struct Target {
    gid: String,
    cid: String,
    /// 输出显示名。
    name: String,
    /// 匹配用名称：`tvg-name` → 上游原名 → 当前名。
    match_name: String,
    group_name: String,
    out_id: String,
    tvg_id: Option<String>,
    normalized: String,
}

struct Candidate {
    target: usize,
    channel_id: String,
    via: String,
    manual: bool,
}

fn channel_targets(config: &Config) -> Vec<Target> {
    // 别名按归一化后的本地名称匹配；值同样归一化，再用于 EPG 名称查询。
    let aliases: HashMap<String, String> = config
        .epg
        .aliases
        .iter()
        .filter_map(|(from, to)| {
            let from = normalize_name(from);
            let to = normalize_name(to);
            (!from.is_empty() && !to.is_empty()).then_some((from, to))
        })
        .collect();
    let mut targets = Vec::new();
    for group in &config.groups {
        for channel in &group.channels {
            let tvg_id = tvg_id_of(channel);
            let match_name = match_name_of(channel);
            let normalized = [
                match_name.as_str(),
                channel.name.as_str(),
                channel.source_name.as_str(),
            ]
            .iter()
            .map(|name| normalize_name(name))
            .find_map(|name| aliases.get(&name).cloned())
            .unwrap_or_else(|| normalize_name(&match_name));
            targets.push(Target {
                gid: group.id.clone(),
                cid: channel.id.clone(),
                name: channel.name.clone(),
                match_name: match_name.clone(),
                group_name: group.name.clone(),
                out_id: channel_out_id(channel),
                tvg_id: tvg_id.map(|value| value.to_lowercase()),
                normalized,
            });
        }
    }
    targets
}

/// 频道在节目单里的输出 id。
///
/// 有 `tvg_id`（或 `tvg-id` / `epg_id`）时用它，否则用频道 id。两者都转小写。
/// 面板「我的订阅」与 `/api/sub/:token/epg.xml` 都用这个规则对齐频道。
pub fn channel_out_id(channel: &crate::config::model::Channel) -> String {
    tvg_id_of(channel)
        .unwrap_or_else(|| channel.id.clone())
        .to_ascii_lowercase()
}

/// 频道上配置的 `tvg_id`，去空白；空串按未配置。
fn tvg_id_of(channel: &crate::config::model::Channel) -> Option<String> {
    ["tvg_id", "tvg-id", "epg_id"]
        .iter()
        .find_map(|key| {
            channel
                .extra
                .get(*key)
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .map(str::to_string)
}

/// EPG 名称匹配基线：改名后取显示名；否则 `tvg-name` → 上游原名 → 当前名。
fn match_name_of(channel: &crate::config::model::Channel) -> String {
    crate::naming::channel_epg_name(channel)
}

fn normalize_name(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

fn duplicate_out_ids(targets: &[Target], out_id: &str) -> bool {
    targets
        .iter()
        .filter(|target| target.out_id == out_id)
        .count()
        > 1
}

struct MatchResult {
    channels: Vec<Channel>,
    candidates: Vec<Candidate>,
    source_programmes: HashMap<String, Vec<Programme>>,
}

/// 匹配一个源。文档已经按 [`SourceFilter`] 裁剪，这里只做频道匹配与节目分组。
fn match_source(
    targets: &[Target],
    document: DocumentData,
    mappings: &HashMap<String, Mapping>,
    source_id: &str,
    config: &Config,
) -> MatchResult {
    let DocumentData {
        channels,
        programmes,
    } = document;
    let by_id: HashMap<String, &Channel> = channels
        .iter()
        .map(|channel| (channel.id.to_lowercase(), channel))
        .collect();
    let mut by_name: HashMap<String, &Channel> = HashMap::new();
    for channel in &channels {
        for (_, name) in &channel.names {
            by_name.entry(normalize_name(name)).or_insert(channel);
        }
    }
    let mut candidates = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        let key = format!("{}/{}", target.gid, target.cid);
        // 手工绑定优先。绑定失效时回退到自动匹配，避免频道完全没有节目。
        let manual = mappings
            .get(&key)
            .filter(|mapping| {
                mapping.source_id == source_id && !mapping.source_channel_id.trim().is_empty()
            })
            .and_then(|mapping| {
                by_id
                    .get(&mapping.source_channel_id.to_lowercase())
                    .copied()
            });
        let (channel, via, is_manual) = if let Some(channel) = manual {
            (Some(channel), "manual", true)
        } else {
            let by_tvg = target
                .tvg_id
                .as_ref()
                .and_then(|tvg_id| by_id.get(tvg_id).copied());
            let by_name_id = by_id.get(&target.match_name.trim().to_lowercase()).copied();
            if let Some(channel) = by_tvg {
                (Some(channel), "tvg-id", false)
            } else if let Some(channel) = by_name_id {
                // 源用频道 id 等于推流频道名时也能精确匹配。
                (Some(channel), "id", false)
            } else if config.epg.match_by_name {
                match by_name.get(&target.normalized) {
                    Some(channel) => (Some(*channel), "name", false),
                    None => (None, "none", false),
                }
            } else {
                (None, "none", false)
            }
        };
        if let Some(channel) = channel {
            candidates.push(Candidate {
                target: index,
                channel_id: channel.id.clone(),
                via: via.to_string(),
                manual: is_manual,
            });
        }
    }
    // 多个本地频道可以共用同一个源频道。是否重复输出由各频道的输出 ID 决定，
    // 在 `effective_candidates` 中按输出 ID 去重。
    let mut source_programmes: HashMap<String, Vec<Programme>> = HashMap::new();
    for programme in programmes {
        source_programmes
            .entry(programme.channel.clone())
            .or_default()
            .push(programme);
    }
    MatchResult {
        channels,
        candidates,
        source_programmes,
    }
}

/// 手工绑定是否可用。
///
/// 源停用、采集失败或上游频道不存在时，绑定不生效。自动匹配可以接管。
fn resolvable_manual_sources(
    targets: &[Target],
    mappings: &HashMap<String, Mapping>,
    documents: &HashMap<String, DocumentData>,
) -> HashMap<usize, String> {
    let mut manual = HashMap::new();
    for (index, target) in targets.iter().enumerate() {
        let key = format!("{}/{}", target.gid, target.cid);
        let Some(mapping) = mappings.get(&key) else {
            continue;
        };
        if mapping.source_id.trim().is_empty() || mapping.source_channel_id.trim().is_empty() {
            continue;
        }
        let Some(document) = documents.get(&mapping.source_id) else {
            continue;
        };
        if document.channels.iter().any(|channel| {
            channel.id.to_lowercase() == mapping.source_channel_id.trim().to_lowercase()
        }) {
            manual.insert(index, mapping.source_id.clone());
        }
    }
    manual
}

/// 过滤本源的候选。
///
/// 跳过两类候选：
/// - 目标频道的手工绑定指向另一个可用源；
/// - 输出 ID 已被前面的源或本源的另一个候选占用。
///
/// 同一个源频道可以供多个本地频道使用。只要本地频道的输出 ID 不同，就都保留。
/// 被跳过的候选不占用源频道节目。
fn effective_candidates<'a>(
    candidates: &'a [Candidate],
    targets: &[Target],
    manual_source: &HashMap<usize, String>,
    source_id: &str,
    seen: &HashSet<String>,
) -> Vec<&'a Candidate> {
    let mut accepted = Vec::new();
    let mut local_claimed: HashSet<String> = HashSet::new();
    for candidate in candidates {
        let target = &targets[candidate.target];
        if !candidate.manual {
            if let Some(manual_source_id) = manual_source.get(&candidate.target) {
                if manual_source_id != source_id {
                    continue;
                }
            }
        }
        if seen.contains(&target.out_id) || !local_claimed.insert(target.out_id.clone()) {
            continue;
        }
        accepted.push(candidate);
    }
    accepted
}

/// 源是否使用全局 cron 采集。
fn uses_global_schedule(source: &crate::epg_store::Source) -> bool {
    source.enabled && source.refresh_secs == 0
}

/// 启用中的源，按优先级升序。同优先级保持表内顺序。
fn enabled_sources(state: &AppState) -> Vec<crate::epg_store::Source> {
    let mut list: Vec<_> = state
        .epg_store
        .sources()
        .into_iter()
        .filter(|source| source.enabled)
        .collect();
    list.sort_by_key(|source| source.priority);
    list
}

/// 取一个源的合并文档。
///
/// `Fetch` 会抓取或执行脚本，并写 raw 缓存；`CacheOnly` 只读 raw 缓存。
async fn source_document(
    state: &Arc<AppState>,
    config: &Config,
    source: &crate::epg_store::Source,
    mode: SourceMode,
    filter: &SourceFilter,
) -> Result<DocumentData> {
    let directory = Path::new(&config.cache.disk_path);
    if mode == SourceMode::CacheOnly {
        let mut document =
            load_raw_document(config, source, filter).context("缺少缓存，请先采集")?;
        shift_document(&mut document, source.tz_shift_mins);
        return Ok(document);
    }
    if source.kind == "script" {
        if !config.epg.allow_scripts {
            bail!("已禁止脚本源");
        }
        let status_started = crate::users::model::now_ms();
        let body = match run_script(config, source).await {
            Ok(body) => body,
            Err(error) => {
                let status = SourceStatus {
                    last_fetch_started_at_ms: Some(status_started),
                    last_fetch_finished_at_ms: Some(crate::users::model::now_ms()),
                    last_fetch_ok: false,
                    last_error: Some(format!("{error:#}")),
                    ..SourceStatus::default()
                };
                store_source_status(state, &source.id, status);
                return Err(error);
            }
        };
        let cache = raw_file(directory, &source.id);
        let cache_dir = config.cache.disk_path.clone();
        let source_id = source.id.clone();
        let task_filter = filter.clone();
        let parsed = tokio::task::spawn_blocking(move || {
            let result = parse_source(&body, &task_filter);
            if result.as_ref().is_ok_and(|(_, stats)| stats.channels > 0) {
                if let Some(path) = raw_file(Path::new(&cache_dir), &source_id) {
                    if let Err(error) = write_raw_body(&path, body.as_bytes()) {
                        tracing::warn!(path = %path.display(), %error, "写 EPG raw 缓存失败");
                    }
                }
            }
            result
        })
        .await
        .context("解析任务失败")?;
        let (mut document, stats) = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                let status = SourceStatus {
                    last_fetch_started_at_ms: Some(status_started),
                    last_fetch_finished_at_ms: Some(crate::users::model::now_ms()),
                    last_fetch_ok: false,
                    last_error: Some(format!("解析失败 {error:#}")),
                    ..SourceStatus::default()
                };
                store_source_status(state, &source.id, status);
                return Err(error.context("解析失败"));
            }
        };
        if stats.channels == 0 {
            let status = SourceStatus {
                last_fetch_started_at_ms: Some(status_started),
                last_fetch_finished_at_ms: Some(crate::users::model::now_ms()),
                last_fetch_ok: false,
                last_error: Some("源没有频道".into()),
                ..SourceStatus::default()
            };
            store_source_status(state, &source.id, status);
            bail!("源没有频道");
        }
        // 先平移时区，再算覆盖区间。面板显示的时间与节目时间一致。
        shift_document(&mut document, source.tz_shift_mins);
        let mut status = build_source_status(&stats, status_started, true, None, Vec::new());
        status.last_fetch_finished_at_ms = Some(crate::users::model::now_ms());
        // 脚本缓存按源 id 命名；清掉旧的 URL 缓存，避免磁盘堆积。
        let cache_files: HashSet<PathBuf> = cache.into_iter().collect();
        prune_raw_files(directory, &source.id, Some(&cache_files));
        store_source_status(state, &source.id, status);
        return Ok(document);
    }
    if source.kind != "xml" {
        bail!("未知源类型 {}", source.kind);
    }
    if source.urls.is_empty() {
        bail!("缺少 URL");
    }
    let previous = state
        .epg
        .source_status
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&source.id)
        .cloned()
        .unwrap_or_default();
    let mut urls = source.urls.clone();
    urls.sort_by_key(|url| url.priority);
    let started = crate::users::model::now_ms();
    let mut merged = DocumentData::default();
    let mut stats = SourceStats::default();
    let mut succeeded = false;
    let mut statuses: Vec<UrlStatus> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut cache_headers = HashMap::new();
    let mut cache_files: HashSet<PathBuf> = HashSet::new();
    let timeout_secs = if source.timeout_secs > 0 {
        source.timeout_secs
    } else {
        FETCH_TIMEOUT_SECS
    };
    for url in &urls {
        if url.url.trim().is_empty() {
            continue;
        }
        let file = raw_url_file(directory, &source.id, &url.url);
        if let Some(path) = &file {
            cache_files.insert(path.clone());
        }
        let previous_url = previous
            .urls
            .iter()
            .find(|item| item.url == url.url.trim())
            .cloned()
            .unwrap_or_default();
        let mut status = UrlStatus {
            url: url.url.trim().to_string(),
            priority: url.priority,
            last_fetch_started_at_ms: Some(crate::users::model::now_ms()),
            ..UrlStatus::default()
        };
        let fetched = fetch_url(state, url, &previous_url, timeout_secs).await;
        match fetched {
            Ok(Fetched::Body {
                bytes,
                etag,
                last_modified,
            }) => {
                let path = file.clone();
                let task_filter = filter.clone();
                let parsed = tokio::task::spawn_blocking(move || {
                    let parsed = decode_body(&bytes)
                        .and_then(|body| parse_source(&body, &task_filter));
                    // 解析成功且有频道才替换缓存。坏响应不能毁掉上一份可用数据。
                    if parsed.as_ref().is_ok_and(|(_, stats)| stats.channels > 0) {
                        if let Some(path) = path {
                            if let Err(error) = write_raw_body(&path, &bytes) {
                                tracing::warn!(path = %path.display(), %error, "写 EPG raw 缓存失败");
                            }
                        }
                    }
                    parsed
                })
                .await
                .context("解析任务失败")?;
                match parsed {
                    Ok((_document, parsed_stats)) if parsed_stats.channels == 0 => {
                        status.last_error = Some("源没有频道".into());
                        errors.push(format!("{}：源没有频道", url.url.trim()));
                    }
                    Ok((document, parsed_stats)) => {
                        succeeded = true;
                        status.last_fetch_ok = true;
                        status.channels = parsed_stats.channels;
                        status.programmes = parsed_stats.programmes;
                        status.etag = etag.clone();
                        status.last_modified = last_modified.clone();
                        cache_headers.insert(url.url.trim().to_string(), (etag, last_modified));
                        stats.merge(&parsed_stats);
                        merge_document(&mut merged, document);
                    }
                    Err(error) => {
                        status.last_error = Some(format!("解析失败 {error:#}"));
                        errors.push(format!("{}：{}", url.url.trim(), error));
                    }
                }
            }
            Ok(Fetched::NotModified) => {
                let path = file.clone();
                let task_filter = filter.clone();
                let parsed = match path {
                    Some(path) => {
                        tokio::task::spawn_blocking(move || read_raw_source(&path, &task_filter))
                            .await
                            .context("解析任务失败")?
                    }
                    None => Err(anyhow::anyhow!("缺少缓存路径")),
                };
                match parsed {
                    Ok((_document, parsed_stats)) if parsed_stats.channels == 0 => {
                        status.last_error = Some("上游 304，但缓存没有频道".into());
                        errors.push(format!("{}：上游 304，但缓存没有频道", url.url.trim()));
                    }
                    Ok((document, parsed_stats)) => {
                        succeeded = true;
                        status.last_fetch_ok = true;
                        status.channels = parsed_stats.channels;
                        status.programmes = parsed_stats.programmes;
                        status.etag = previous_url.etag.clone();
                        status.last_modified = previous_url.last_modified.clone();
                        cache_headers.insert(
                            url.url.trim().to_string(),
                            (
                                previous_url.etag.clone(),
                                previous_url.last_modified.clone(),
                            ),
                        );
                        stats.merge(&parsed_stats);
                        merge_document(&mut merged, document);
                    }
                    Err(error) => {
                        status.last_error = Some(format!("上游 304，但缓存不可用：{error:#}"));
                        errors.push(format!(
                            "{}：上游 304，但缓存不可用：{error:#}",
                            url.url.trim()
                        ));
                    }
                }
            }
            Err(error) => {
                status.last_error = Some(format!("{error:#}"));
                errors.push(format!("{}：{error:#}", url.url.trim()));
            }
        }
        status.last_fetch_finished_at_ms = Some(crate::users::model::now_ms());
        statuses.push(status);
    }
    let finished = crate::users::model::now_ms();
    prune_raw_files(directory, &source.id, Some(&cache_files));
    if !succeeded {
        let status = SourceStatus {
            last_fetch_started_at_ms: Some(started),
            last_fetch_finished_at_ms: Some(finished),
            last_fetch_ok: false,
            last_error: Some(errors.join("；")),
            urls: statuses,
            cache_headers,
            ..SourceStatus::default()
        };
        store_source_status(state, &source.id, status);
        if errors.is_empty() {
            bail!("没有可用的 URL");
        }
        bail!("{}", errors.join("；"));
    }
    // 先平移时区，再算覆盖区间。面板显示的时间与节目时间一致。
    shift_document(&mut merged, source.tz_shift_mins);
    let mut status = build_source_status(&stats, started, true, None, statuses);
    status.last_fetch_finished_at_ms = Some(finished);
    status.last_error = (!errors.is_empty()).then(|| errors.join("；"));
    status.cache_headers = cache_headers;
    store_source_status(state, &source.id, status);
    Ok(merged)
}

enum Fetched {
    Body {
        /// 原始下载字节。可能是 gzip，也可能是明文 XML。
        bytes: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    NotModified,
}

async fn fetch_url(
    state: &AppState,
    url: &crate::epg_store::SourceUrl,
    previous: &UrlStatus,
    timeout_secs: u64,
) -> Result<Fetched> {
    let mut request = state
        .http
        .get(url.url.trim())
        .timeout(Duration::from_secs(timeout_secs.clamp(5, 3_600)));
    if !url.user_agent.trim().is_empty() {
        request = request.header(reqwest::header::USER_AGENT, url.user_agent.trim());
    }
    for header in &url.headers {
        let name = reqwest::header::HeaderName::from_bytes(header.name.as_bytes());
        let value = reqwest::header::HeaderValue::from_str(&header.value);
        if let (Ok(name), Ok(value)) = (name, value) {
            request = request.header(name, value);
        }
    }
    if let Some(etag) = previous.etag.as_deref() {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(etag) {
            request = request.header(reqwest::header::IF_NONE_MATCH, value);
        }
    }
    if let Some(modified) = previous.last_modified.as_deref() {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(modified) {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, value);
        }
    }
    let response = request.send().await.context("抓取失败")?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(Fetched::NotModified);
    }
    let response = response.error_for_status().context("上游状态异常")?;
    if let Some(length) = response.content_length() {
        if length > MAX_FETCH_BYTES as u64 {
            bail!("正文超过 {} MiB", MAX_FETCH_BYTES / 1024 / 1024);
        }
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let last_modified = response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    // 流式累计，先拦上限再扩容，避免无 Content-Length 的响应占满内存。
    let mut bytes: Vec<u8> = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.context("读取正文失败")? {
        if bytes.len() + chunk.len() > MAX_FETCH_BYTES {
            bail!("正文超过 {} MiB", MAX_FETCH_BYTES / 1024 / 1024);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Fetched::Body {
        bytes,
        etag,
        last_modified,
    })
}

/// 解压 gzip 正文；不是 gzip 时按 UTF-8 读取。
///
/// 解压上限为 [`MAX_XML_BYTES`]，防止 gzip 炸弹占满内存。
fn decode_body(bytes: &[u8]) -> Result<String> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .take(MAX_XML_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .context("解压失败")?;
        if out.len() > MAX_XML_BYTES {
            bail!("解压后正文超过 {} MiB", MAX_XML_BYTES / 1024 / 1024);
        }
        // 合法 UTF-8 时复用解压缓冲区，避免再复制一份几十 MB 的正文。
        Ok(match String::from_utf8(out) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        })
    } else {
        if bytes.len() > MAX_XML_BYTES {
            bail!("正文超过 {} MiB", MAX_XML_BYTES / 1024 / 1024);
        }
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn build_source_status(
    stats: &SourceStats,
    started: i64,
    ok: bool,
    error: Option<String>,
    urls: Vec<UrlStatus>,
) -> SourceStatus {
    SourceStatus {
        last_fetch_started_at_ms: Some(started),
        last_fetch_finished_at_ms: Some(crate::users::model::now_ms()),
        last_fetch_ok: ok,
        last_error: error,
        channels: stats.channels,
        programmes: stats.programmes,
        coverage_start_ms: stats.coverage_start_ms,
        coverage_end_ms: stats.coverage_end_ms,
        urls,
        cache_headers: HashMap::new(),
    }
}

fn store_source_status(state: &AppState, source_id: &str, status: SourceStatus) {
    state
        .epg
        .source_status
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(source_id.to_string(), status);
}

/// 合并同一个源内多个 URL 的文档。
///
/// 同一 `channel id` 只保留先到者。先到者由 URL 优先级决定。
fn merge_document(merged: &mut DocumentData, next: DocumentData) {
    let mut seen: HashSet<String> = merged
        .channels
        .iter()
        .map(|channel| channel.id.to_lowercase())
        .collect();
    let mut accepted: HashSet<String> = HashSet::new();
    for channel in next.channels {
        if seen.insert(channel.id.to_lowercase()) {
            accepted.insert(channel.id.clone());
            merged.channels.push(channel);
        }
    }
    merged.programmes.extend(
        next.programmes
            .into_iter()
            .filter(|programme| accepted.contains(&programme.channel)),
    );
}

/// 读 raw 缓存并按过滤条件合并。缺文件时返回 `None`。
fn load_raw_document(
    config: &Config,
    source: &crate::epg_store::Source,
    filter: &SourceFilter,
) -> Option<DocumentData> {
    let directory = Path::new(&config.cache.disk_path);
    if source.kind == "xml" && !source.urls.is_empty() {
        let mut urls = source.urls.clone();
        urls.sort_by_key(|url| url.priority);
        let mut merged = DocumentData::default();
        let mut found = false;
        for url in &urls {
            let Some(document) = raw_url_file(directory, &source.id, &url.url)
                .as_deref()
                .and_then(|path| read_raw_document(path, filter))
            else {
                continue;
            };
            found = true;
            merge_document(&mut merged, document);
        }
        if found {
            return Some(merged);
        }
    }
    raw_file(directory, &source.id)
        .as_deref()
        .and_then(|path| read_raw_document(path, filter))
}

/// 读 raw 缓存并完整统计。缓存可能是 gzip 或明文。
fn read_raw_source(path: &Path, filter: &SourceFilter) -> Result<(DocumentData, SourceStats)> {
    let bytes = fs::read(path).with_context(|| format!("读 {}", path.display()))?;
    let body = decode_body(&bytes)?;
    parse_source(&body, filter)
}

fn read_raw_document(path: &Path, filter: &SourceFilter) -> Option<DocumentData> {
    read_raw_source(path, filter)
        .ok()
        .map(|(document, _)| document)
}

/// 只读 raw 缓存中的频道。面板匹配工具用，不解析节目正文。
fn load_raw_channels(config: &Config, source: &crate::epg_store::Source) -> Option<Vec<Channel>> {
    let directory = Path::new(&config.cache.disk_path);
    if source.kind == "xml" && !source.urls.is_empty() {
        let mut urls = source.urls.clone();
        urls.sort_by_key(|url| url.priority);
        let mut merged = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut found = false;
        for url in &urls {
            let Some(channels) = raw_url_file(directory, &source.id, &url.url)
                .as_deref()
                .and_then(read_raw_channels)
            else {
                continue;
            };
            found = true;
            for channel in channels {
                if seen.insert(channel.id.to_lowercase()) {
                    merged.push(channel);
                }
            }
        }
        if found {
            return Some(merged);
        }
    }
    raw_file(directory, &source.id)
        .as_deref()
        .and_then(read_raw_channels)
}

fn read_raw_channels(path: &Path) -> Option<Vec<Channel>> {
    let bytes = fs::read(path).ok()?;
    let body = decode_body(&bytes).ok()?;
    scan_channels(&body, None)
        .ok()
        .map(|(channels, _, _)| channels)
}

/// 只读 raw 缓存中的第一条有时间字段的节目。时区预览用。
fn load_raw_first_programme(
    config: &Config,
    source: &crate::epg_store::Source,
) -> Option<Programme> {
    let directory = Path::new(&config.cache.disk_path);
    if source.kind == "xml" && !source.urls.is_empty() {
        let mut urls = source.urls.clone();
        urls.sort_by_key(|url| url.priority);
        for url in &urls {
            if let Some(programme) = raw_url_file(directory, &source.id, &url.url)
                .as_deref()
                .and_then(read_raw_first_programme)
            {
                return Some(programme);
            }
        }
        return None;
    }
    raw_file(directory, &source.id)
        .as_deref()
        .and_then(read_raw_first_programme)
}

fn read_raw_first_programme(path: &Path) -> Option<Programme> {
    let bytes = fs::read(path).ok()?;
    let body = decode_body(&bytes).ok()?;
    let mut reader = Reader::from_str(&body);
    let mut seen_root = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(start) => {
                if !seen_root {
                    seen_root = true;
                    if local_name(start.name().0) != "tv" {
                        return None;
                    }
                    continue;
                }
                if local_name(start.name().0) == "programme" {
                    if let Some(programme) = read_programme(&mut reader, &start, None).ok()? {
                        if parse_time(&programme.start).is_some() {
                            return Some(programme);
                        }
                    }
                } else {
                    reader.read_to_end(start.name()).ok()?;
                }
            }
            Event::Empty(start) => {
                if !seen_root {
                    seen_root = true;
                    if local_name(start.name().0) != "tv" {
                        return None;
                    }
                    continue;
                }
                if local_name(start.name().0) == "programme" {
                    let start_text = attr_value(&start, "start")?;
                    if parse_time(&start_text).is_some() {
                        let channel = attr_value(&start, "channel").unwrap_or_default();
                        return Some(Programme {
                            start: start_text.trim().to_string(),
                            stop: attr_value(&start, "stop").unwrap_or_default(),
                            channel: channel.trim().to_string(),
                            ..Programme::default()
                        });
                    }
                }
            }
            Event::End(_) | Event::Eof => return None,
            _ => {}
        }
    }
}

/// 写 raw 缓存。明文正文改写为 gzip，控制磁盘占用。
fn write_raw_body(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("建目录 {}", parent.display()))?;
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        fs::write(path, bytes).with_context(|| format!("写 {}", path.display()))
    } else {
        write_gzip(path, bytes).with_context(|| format!("写 {}", path.display()))
    }
}

/// 删除一个源的全部 raw 缓存。删除源时调用。
pub fn clear_raw_cache(state: &AppState, source_id: &str) {
    let config = state.snapshot();
    prune_raw_files(Path::new(&config.cache.disk_path), source_id, None);
}

/// 删除同一源已不再使用的 raw 缓存。
///
/// `keep` 为 `None` 时删除该源全部缓存；为空集时不做任何删除。
fn prune_raw_files(directory: &Path, source_id: &str, keep: Option<&HashSet<PathBuf>>) {
    let Some(name) = crate::logo::sanitize(source_id) else {
        return;
    };
    if keep.is_some_and(HashSet::is_empty) {
        return;
    }
    let Ok(entries) = fs::read_dir(raw_dir(directory)) else {
        return;
    };
    let own_file = format!("{name}.xml");
    let prefix = format!("{name}-");
    for entry in entries.flatten() {
        let path = entry.path();
        if keep.is_some_and(|keep| keep.contains(&path)) {
            continue;
        }
        let file = entry.file_name();
        let file = file.to_string_lossy();
        let ours = file == own_file
            || file.strip_prefix(&prefix).is_some_and(|rest| {
                rest.len() == 12
                    && rest.ends_with(".xml")
                    && rest[..8].bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        if ours {
            let _ = fs::remove_file(&path);
        }
    }
}

async fn run_script(config: &Config, source: &crate::epg_store::Source) -> Result<String> {
    let name = crate::logo::sanitize(&source.script).context("脚本名不合法")?;
    let dir = Path::new(&config.cache.disk_path)
        .join("epg")
        .join("scripts");
    let script = dir.join(&name);
    if !script.is_file() {
        bail!("脚本不存在: {}", script.display());
    }
    let timeout_secs = if source.timeout_secs > 0 {
        source.timeout_secs
    } else {
        config.epg.script_timeout_secs
    };
    let timeout = std::time::Duration::from_secs(timeout_secs.clamp(5, 3600));
    let python = config
        .epg
        .python_bin
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("python3");
    let mut command = tokio::process::Command::new(python);
    command
        .arg(&script)
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .with_context(|| format!("脚本超时（{}s）", timeout.as_secs()))?
        .context("执行 python3 失败")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "脚本退出码 {}: {}",
            output.status.code().unwrap_or(-1),
            stderr.trim().chars().take(200).collect::<String>()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if !stdout.trim().is_empty() {
        return Ok(stdout);
    }
    for file in &source.output_files {
        let Some(name) = crate::logo::sanitize(file) else {
            continue;
        };
        let path = dir.join(name);
        if path.is_file() {
            return fs::read_to_string(&path).context("读取脚本产物失败");
        }
    }
    bail!("脚本无输出")
}

fn write_gzip(path: &Path, data: &[u8]) -> Result<()> {
    let file = fs::File::create(path)?;
    let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    encoder.write_all(data)?;
    encoder.finish()?;
    Ok(())
}

/// 翻译配置（读 `[epg.translate]`）。
#[derive(Debug, Clone)]
pub struct TranslateCfg {
    pub enabled: bool,
    pub url: String,
    pub token: String,
    pub source: String,
    pub targets: Vec<String>,
    pub translation_first: bool,
    pub batch: usize,
}

/// 解析 `[epg.translate]`；`targets` 为空时回退到 `target`。
pub fn translate_config(config: &Config) -> TranslateCfg {
    let table = config.epg.extra.get("translate");
    let get = |key: &str| table.and_then(|table| table.get(key));
    let enabled = get("enabled")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let engine = get("engine")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let explicit_url = get("url")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim();
    let url = if !explicit_url.is_empty() {
        explicit_url.trim_end_matches('/').to_string()
    } else if engine.is_empty() || engine == "mtran" {
        get("mtran_url")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .trim_end_matches('/')
            .to_string()
    } else {
        String::new()
    };
    let token = get("token")
        .or_else(|| get("mtran_token"))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let source = get("source")
        .or_else(|| get("mtran_source"))
        .and_then(|value| value.as_str())
        .unwrap_or("auto")
        .to_string();
    let translation_first = get("translation_first")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let mut targets: Vec<String> = get("targets")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|text| text.trim().to_string()))
                .filter(|text| !text.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if targets.is_empty() {
        if let Some(target) = get("target").and_then(|value| value.as_str()) {
            let target = target.trim();
            if !target.is_empty() {
                targets.push(target.to_string());
            }
        }
    }
    let batch = get("mtran_batch")
        .and_then(|value| value.as_i64())
        .filter(|value| *value > 0)
        .unwrap_or(40)
        .min(500) as usize;
    TranslateCfg {
        enabled,
        url,
        token,
        source,
        targets,
        translation_first,
        batch,
    }
}

/// 翻译服务端点；未配置时返回空串。
pub fn translate_endpoint(config: &Config) -> String {
    let cfg = translate_config(config);
    crate::translate::endpoint(&cfg.url)
}

/// 翻译缓存条目数（状态页用）。
pub fn translate_cache_len(config: &Config) -> usize {
    load_translate_cache(config).len()
}

fn translate_cache_path(config: &Config) -> PathBuf {
    output_dir(Path::new(&config.cache.disk_path))
        .join(".translate")
        .join("cache.json")
}

fn load_translate_cache(config: &Config) -> HashMap<String, String> {
    fs::read_to_string(translate_cache_path(config))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_translate_cache(config: &Config, cache: &HashMap<String, String>) -> Result<()> {
    let path = translate_cache_path(config);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string(cache)?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, text)?;
    fs::rename(&temp, &path)?;
    Ok(())
}

fn translate_key(target: &str, text: &str) -> String {
    let digest = Sha256::digest(format!("{target}\u{1f}{text}").as_bytes());
    hex::encode(digest)
}

/// 逐目标翻译节目文本，并把译文追加到 `programme.texts`。
async fn translate_programmes(
    state: &Arc<AppState>,
    config: &Config,
    programmes: &mut [Programme],
    cfg: &TranslateCfg,
) -> Result<usize> {
    if cfg.targets.is_empty() {
        bail!("未配置翻译目标语言");
    }
    let mut cache = load_translate_cache(config);
    let mut translated = 0usize;
    for target in &cfg.targets {
        let mut pending: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for programme in programmes.iter() {
            for (_, lang, text) in &programme.texts {
                if lang.as_deref() == Some(target.as_str()) {
                    continue;
                }
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let key = translate_key(target, text);
                if cache.contains_key(&key) {
                    continue;
                }
                if seen.insert(key) {
                    pending.push(text.to_string());
                }
            }
        }
        for chunk in pending.chunks(cfg.batch) {
            let values = crate::translate::batch_with_token(
                &state.http,
                &cfg.url,
                &cfg.source,
                target,
                chunk,
                Some(cfg.token.as_str()),
            )
            .await?;
            for (text, value) in chunk.iter().zip(values) {
                cache.insert(translate_key(target, text), value);
            }
        }
        for programme in programmes.iter_mut() {
            let mut additions = Vec::new();
            for (name, lang, text) in &programme.texts {
                if lang.as_deref() == Some(target.as_str()) {
                    continue;
                }
                if let Some(value) = cache.get(&translate_key(target, text.trim())) {
                    additions.push((name.clone(), Some(target.clone()), value.clone()));
                }
            }
            translated += additions.len();
            if cfg.translation_first {
                let mut merged = additions;
                merged.extend(std::mem::take(&mut programme.texts));
                programme.texts = merged;
            } else {
                programme.texts.extend(additions);
            }
        }
    }
    save_translate_cache(config, &cache)?;
    Ok(translated)
}

/// 启动后台采集：启用时立即跑一次，之后按 `cron` 或 4 小时。
pub fn spawn(state: Arc<AppState>) {
    if !state.snapshot().epg.enabled {
        return;
    }
    tokio::spawn(async move {
        match refresh(&state).await {
            Ok(summary) => tracing::info!(
                channels = summary.channels,
                programmes = summary.kept,
                "EPG 采集完成"
            ),
            Err(error) => tracing::warn!(%error, "EPG 采集失败"),
        }
        // 全局节奏的最近一次尝试。启动时的全量采集也算一次。
        let mut last_global_try = now_secs() as i64;
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let config = state.snapshot();
            if !config.epg.enabled {
                continue;
            }
            let now = now_secs() as i64;
            let offset = config.server.timezone_offset_hours as i64;
            // 只用全局节奏自己的尝试时间。逐源采集成功不能推迟全局采集。
            if global_schedule_due(&config.epg.cron, now, offset, last_global_try) {
                let has_global = state
                    .epg_store
                    .sources()
                    .into_iter()
                    .any(|source| uses_global_schedule(&source));
                if has_global {
                    match refresh_managed(&state).await {
                        Ok(summary) => tracing::info!(
                            channels = summary.channels,
                            programmes = summary.kept,
                            "EPG 采集完成"
                        ),
                        Err(error) => tracing::warn!(%error, "EPG 采集失败"),
                    }
                    last_global_try = now_secs() as i64;
                    continue;
                }
            }
            let sources = state.epg_store.sources();
            for source in sources.iter().filter(|source| source.enabled) {
                let last = state
                    .epg
                    .source_status
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&source.id)
                    .and_then(|status| {
                        status
                            .last_fetch_started_at_ms
                            .or(status.last_fetch_finished_at_ms)
                    });
                let due = source_refresh_due(source.refresh_secs, last, now);
                if !due {
                    continue;
                }
                match refresh_source(&state, &source.id).await {
                    Ok(summary) => tracing::info!(
                        source = %source.name,
                        channels = summary.channels,
                        programmes = summary.kept,
                        "EPG 单源采集完成"
                    ),
                    Err(error) => {
                        tracing::warn!(source = %source.name, %error, "EPG 单源采集失败")
                    }
                }
            }
        }
    });
}

/// EPG 脚本条目（面板脚本列表）。
#[derive(Debug, Clone, Serialize)]
pub struct ScriptInfo {
    pub name: String,
    pub size: u64,
}

/// `<cache>/epg/scripts`。
pub fn scripts_dir(config: &Config) -> PathBuf {
    output_dir(Path::new(&config.cache.disk_path)).join("scripts")
}

/// 列出脚本目录中的 `.py` 文件。
pub fn list_scripts(config: &Config) -> Vec<ScriptInfo> {
    let mut scripts = Vec::new();
    if let Ok(read) = fs::read_dir(scripts_dir(config)) {
        for item in read.flatten() {
            let Ok(meta) = item.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let name = item.file_name().to_string_lossy().to_string();
            if name.ends_with(".py") {
                scripts.push(ScriptInfo {
                    name,
                    size: meta.len(),
                });
            }
        }
    }
    scripts.sort_by(|left, right| left.name.cmp(&right.name));
    scripts
}

/// 保存脚本；只接受 `.py` 文件名。
pub fn save_script(config: &Config, name: &str, content: &str) -> Result<ScriptInfo> {
    let name = crate::logo::sanitize(name).context("脚本名不合法")?;
    if !name.ends_with(".py") {
        bail!("只接受 .py 文件");
    }
    let dir = scripts_dir(config);
    fs::create_dir_all(&dir).with_context(|| format!("建目录 {}", dir.display()))?;
    let path = dir.join(&name);
    fs::write(&path, content.as_bytes()).with_context(|| format!("写 {}", path.display()))?;
    Ok(ScriptInfo {
        name,
        size: content.len() as u64,
    })
}

/// 删除脚本；文件不存在时返回 `false`。
pub fn delete_script(config: &Config, name: &str) -> Result<bool> {
    let name = crate::logo::sanitize(name).context("脚本名不合法")?;
    let path = scripts_dir(config).join(&name);
    if path.is_file() {
        fs::remove_file(&path).with_context(|| format!("删 {}", path.display()))?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// 探测 `python3` 版本；不可用时返回 `None`。
pub async fn python_version() -> Option<String> {
    let output = tokio::process::Command::new("python3")
        .arg("--version")
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stdout.is_empty() {
        return Some(stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        None
    } else {
        Some(stderr)
    }
}

/// Unix 秒 → `[server].timezone_offset_hours` 下的 `YYYY-MM-DDTHH:MM:SS`。
fn format_local(epoch: i64, offset_hours: i64) -> String {
    let local = epoch + offset_hours * 3_600;
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    )
}

/// Unix 秒 → `[server].timezone_offset_hours` 下的 `YYYY-MM-DD HH:MM:SS`。
///
/// cron 预览用。与 [`format_local`] 的区别是日期与时间之间用空格。
pub fn format_datetime(epoch: i64, offset_hours: i64) -> String {
    format_local(epoch, offset_hours).replace('T', " ")
}

/// XMLTV 时间 → `YYYYMMDDHHMMSS +0000`。
fn format_time(epoch: i64) -> String {
    let days = epoch.div_euclid(86_400);
    let secs = epoch.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02} +0000",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    )
}

/// 按源配置平移节目时间。
fn shift_document(document: &mut DocumentData, minutes: i64) {
    if minutes == 0 {
        return;
    }
    let delta = minutes * 60;
    for programme in &mut document.programmes {
        if let Some(start) = parse_time(&programme.start) {
            programme.start = format_time(start + delta);
        }
        if let Some(stop) = parse_time(&programme.stop) {
            programme.stop = format_time(stop + delta);
        }
    }
}

fn raw_channels(state: &AppState, source: &crate::epg_store::Source) -> Option<Vec<Channel>> {
    let config = state.snapshot();
    load_raw_channels(&config, source)
}

fn raw_first_programme(state: &AppState, source: &crate::epg_store::Source) -> Option<Programme> {
    let config = state.snapshot();
    load_raw_first_programme(&config, source)
}

fn title_text(programme: &Programme) -> String {
    programme
        .texts
        .iter()
        .find(|(name, _, _)| name == "title")
        .map(|(_, _, text)| text.clone())
        .unwrap_or_default()
}

fn desc_text(programme: &Programme) -> String {
    programme
        .texts
        .iter()
        .find(|(name, _, _)| name == "desc")
        .map(|(_, _, text)| text.clone())
        .unwrap_or_default()
}

/// 面板选节目用的频道节目表。
pub fn programmes_for(config: &Config, channel: &str) -> Result<Value> {
    let data = load_generated(config)?;
    let offset = config.server.timezone_offset_hours as i64;
    let now = now_secs() as i64;
    let pad_before = config.epg.record_pad_before_secs as i64;
    let pad_after = config.epg.record_pad_after_secs as i64;
    let mut rows: Vec<&Programme> = data
        .programmes
        .iter()
        .filter(|programme| programme.channel == channel)
        .collect();
    rows.sort_by_key(|programme| parse_time(&programme.start).unwrap_or(0));
    let programmes: Vec<Value> = rows
        .iter()
        .map(|programme| {
            let start = parse_time(&programme.start);
            let stop = parse_time(&programme.stop);
            json!({
                "channel": programme.channel,
                "start": programme.start,
                "stop": programme.stop,
                "start_epoch": start,
                "stop_epoch": stop,
                "disp_start": start.map(|value| format_local(value, offset)),
                "disp_end": stop.map(|value| format_local(value, offset)),
                "rec_start": start.map(|value| format_local(value - pad_before, offset)),
                "rec_end": stop.map(|value| format_local(value + pad_after, offset)),
                "live": matches!((start, stop), (Some(s), Some(e)) if s <= now && now < e),
                "title": title_text(programme),
                "desc": desc_text(programme),
            })
        })
        .collect();
    Ok(json!({
        "now": now,
        "channel": channel,
        "pad_before": pad_before,
        "pad_after": pad_after,
        "programmes": programmes,
    }))
}

/// 源频道搜索；`source_id = "__all__"` 时跨全部启用源。
pub fn source_channels(
    state: &AppState,
    source_id: &str,
    query: &str,
    offset: usize,
    limit: usize,
) -> Value {
    let query = query.trim().to_lowercase();
    let sources: Vec<_> = state
        .epg_store
        .sources()
        .into_iter()
        .filter(|source| source.enabled)
        .filter(|source| source_id == "__all__" || source.id == source_id)
        .collect();
    let mut items = Vec::new();
    for source in sources {
        let Some(channels) = raw_channels(state, &source) else {
            continue;
        };
        for channel in &channels {
            let names: Vec<String> = channel.names.iter().map(|(_, name)| name.clone()).collect();
            if !query.is_empty()
                && !channel.id.to_lowercase().contains(&query)
                && !names
                    .iter()
                    .any(|name| name.to_lowercase().contains(&query))
            {
                continue;
            }
            items.push(json!({
                "id": channel.id,
                "display_names": names,
                "source_id": source.id,
                "source_name": source.name,
            }));
        }
    }
    let total = items.len();
    let limit = limit.clamp(1, 200);
    let items: Vec<Value> = items
        .into_iter()
        .skip(offset.min(total))
        .take(limit)
        .collect();
    json!({ "items": items, "total": total, "offset": offset, "limit": limit })
}

/// 按名称相似度推荐源频道。
pub fn suggest(state: &AppState, gid: &str, cid: &str, limit: usize) -> Result<Value> {
    let config = state.snapshot();
    let Some(group) = config.group(gid) else {
        bail!("分组不存在");
    };
    let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) else {
        bail!("频道不存在");
    };
    let mut suggestions = Vec::new();
    for source in state
        .epg_store
        .sources()
        .into_iter()
        .filter(|source| source.enabled)
    {
        let Some(channels) = raw_channels(state, &source) else {
            continue;
        };
        for candidate in &channels {
            for (_, display_name) in &candidate.names {
                let score = crate::logo::similarity(&channel.name, display_name);
                if score > 0.0 {
                    suggestions.push(json!({
                        "source_id": source.id,
                        "source_channel_id": candidate.id,
                        "source_name": source.name,
                        "display_name": display_name,
                        "score": (score * 100.0).round() as i64,
                    }));
                }
            }
        }
    }
    suggestions.sort_by(|left, right| {
        right["score"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&left["score"].as_i64().unwrap_or(0))
    });
    suggestions.truncate(limit.clamp(1, 50));
    Ok(json!({ "suggestions": suggestions }))
}

/// 时间偏移预览：取源第一条节目，返回原文与本机时间、偏移后时间。
pub fn tz_preview(state: &AppState, source_id: &str, shift_secs: i64) -> Value {
    let config = state.snapshot();
    let offset = config.server.timezone_offset_hours as i64;
    let Some(source) = state.epg_store.source(source_id) else {
        return json!({ "ok": false, "error": "EPG 源不存在" });
    };
    let Some(programme) = raw_first_programme(state, &source) else {
        return json!({ "ok": false, "error": "该源暂无采集数据" });
    };
    let item = parse_time(&programme.start).map(|start| {
        json!({
            "raw": programme.start,
            "current": format_local(start, offset),
            "shifted": format_local(start + shift_secs, offset),
        })
    });
    match item {
        Some(item) => json!({ "ok": true, "items": [item] }),
        None => json!({ "ok": true, "items": [] }),
    }
}

/// 全局节奏是否到期。表达式无效时按 4 小时回退。
fn global_schedule_due(expr: &str, now: i64, offset_hours: i64, last_run: i64) -> bool {
    match cron_prev(expr, now, offset_hours) {
        Ok(prev) => last_run < prev,
        Err(_) => now.saturating_sub(last_run) >= 4 * 3_600,
    }
}

/// 源是否按自己的间隔到期。超大间隔按长期处理，避免 u64→i64 变负。
fn source_refresh_due(refresh_secs: u64, last_ms: Option<i64>, now: i64) -> bool {
    if refresh_secs == 0 {
        return false;
    }
    let interval_ms = i64::try_from(refresh_secs)
        .unwrap_or(i64::MAX / 1_000)
        .saturating_mul(1_000);
    last_ms.is_none_or(|at| at.saturating_add(interval_ms) <= now.saturating_mul(1_000))
}

/// 当前 Unix 秒。
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

/// 节目窗口的未来边界。极端配置下饱和，避免溢出。
fn future_limit(config: &Config, now: i64) -> i64 {
    now.saturating_add(config.epg.future_days.max(0).saturating_mul(86_400))
}

fn past_limit(config: &Config, now: i64) -> i64 {
    let by_days = now.saturating_sub(config.epg.keep_days.max(0).saturating_mul(86_400));
    if config.epg.keep_yesterday {
        // 保留昨天 0 点以后的内容。
        by_days.min(now - (now % 86_400) - 86_400)
    } else {
        by_days
    }
}

/// 解析结果。
#[derive(Debug, Default, Clone)]
pub struct DocumentData {
    pub channels: Vec<Channel>,
    pub programmes: Vec<Programme>,
}

impl DocumentData {
    /// 只保留给定频道 id 的频道与节目。
    ///
    /// 判定是「id 命中」或「任一显示名命中」。`epg.xml` 的频道 id 就是
    /// [`channel_out_id`] 的结果，所以按 id 过滤即可。
    pub fn retain_channels(self, ids: &HashSet<String>) -> Self {
        let channels: Vec<Channel> = self
            .channels
            .into_iter()
            .filter(|channel| {
                ids.contains(channel.id.trim())
                    || channel
                        .names
                        .iter()
                        .any(|(_, name)| ids.contains(name.trim()))
            })
            .collect();
        let kept: HashSet<String> = channels.iter().map(|c| c.id.clone()).collect();
        let programmes = self
            .programmes
            .into_iter()
            .filter(|programme| kept.contains(programme.channel.trim()))
            .collect();
        Self {
            channels,
            programmes,
        }
    }
}

/// 解析频道的重命名与显示名。
#[derive(Debug, Clone, Default)]
pub struct Channel {
    pub id: String,
    pub names: Vec<(Option<String>, String)>,
    /// 原样保留的子节点（如 `icon`）。
    pub raw_children: Vec<String>,
}

/// 解析一条节目。
#[derive(Debug, Clone, Default)]
pub struct Programme {
    pub start: String,
    pub stop: String,
    pub channel: String,
    /// 文本子节点：`(元素名, lang, 文本)`。
    pub texts: Vec<(String, Option<String>, String)>,
    /// 原样保留的子节点（`icon`、`credits` 等）。
    pub raw_children: Vec<String>,
}

/// 源文档统计。统计整份文档，不受频道过滤影响。
#[derive(Debug, Default, Clone)]
struct SourceStats {
    channels: usize,
    programmes: usize,
    coverage_start_ms: Option<i64>,
    coverage_end_ms: Option<i64>,
    /// 频道 id → 节目数。多 URL 合并时按先到频道去重。
    channel_ids: HashSet<String>,
    programme_counts: HashMap<String, usize>,
}

impl SourceStats {
    fn record_channel(&mut self, id: &str) {
        self.channel_ids.insert(id.to_string());
        self.channels = self.channel_ids.len();
    }

    /// 累计一条有效节目（`channel` 非空）。
    fn record_programme(&mut self, channel: &str, start: &str, stop: &str) {
        self.programmes += 1;
        let channel = channel.trim();
        match self.programme_counts.get_mut(channel) {
            Some(count) => *count += 1,
            None => {
                self.programme_counts.insert(channel.to_string(), 1);
            }
        }
        if let Some(start) = parse_time(start) {
            let start = start.saturating_mul(1_000);
            self.coverage_start_ms = Some(
                self.coverage_start_ms
                    .map_or(start, |value| value.min(start)),
            );
        }
        if let Some(stop) = parse_time(stop) {
            let stop = stop.saturating_mul(1_000);
            self.coverage_end_ms = Some(self.coverage_end_ms.map_or(stop, |value| value.max(stop)));
        }
    }

    /// 合并同一源内多个 URL 的统计。
    ///
    /// 与 [`merge_document`] 一致：同一频道只算先到 URL 的节目。
    fn merge(&mut self, other: &Self) {
        for id in &other.channel_ids {
            if self.channel_ids.insert(id.clone()) {
                self.programmes += other.programme_counts.get(id).copied().unwrap_or(0);
            }
        }
        self.channels = self.channel_ids.len();
        self.coverage_start_ms = match (self.coverage_start_ms, other.coverage_start_ms) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        };
        self.coverage_end_ms = match (self.coverage_end_ms, other.coverage_end_ms) {
            (Some(left), Some(right)) => Some(left.max(right)),
            (left, right) => left.or(right),
        };
    }
}

/// 采集过滤：只解析可能命中的频道与时间窗内的节目。
///
/// 上游 XMLTV 可能有几十万条节目。全量建 DOM 会占用约 1 GiB 内存，
/// 所以流式解析时按这个集合裁剪。
#[derive(Debug, Clone, Default)]
struct SourceFilter {
    /// 上游频道 id（小写）。
    keep_ids: HashSet<String>,
    /// 归一化后的显示名。`match_by_name` 关闭时为空。
    keep_names: HashSet<String>,
    past: i64,
    future: i64,
}

impl SourceFilter {
    fn new(
        targets: &[Target],
        mappings: &HashMap<String, Mapping>,
        extras: &[Extra],
        source_id: &str,
        config: &Config,
        past: i64,
        future: i64,
    ) -> Self {
        let mut keep_ids = HashSet::new();
        let mut keep_names = HashSet::new();
        for target in targets {
            if let Some(tvg_id) = &target.tvg_id {
                keep_ids.insert(tvg_id.to_lowercase());
            }
            let name = target.match_name.trim();
            if !name.is_empty() {
                keep_ids.insert(name.to_lowercase());
            }
            if config.epg.match_by_name && !target.normalized.is_empty() {
                keep_names.insert(target.normalized.clone());
            }
        }
        for mapping in mappings.values() {
            if mapping.source_id == source_id && !mapping.source_channel_id.trim().is_empty() {
                keep_ids.insert(mapping.source_channel_id.trim().to_lowercase());
            }
        }
        for extra in extras {
            if extra.source_id == source_id && !extra.source_channel_id.trim().is_empty() {
                keep_ids.insert(extra.source_channel_id.trim().to_lowercase());
            }
        }
        Self {
            keep_ids,
            keep_names,
            past,
            future,
        }
    }

    fn keeps_channel(&self, channel: &Channel) -> bool {
        self.keep_ids.contains(&channel.id.to_lowercase())
            || channel
                .names
                .iter()
                .any(|(_, name)| self.keep_names.contains(&normalize_name(name)))
    }
}

/// 节目过滤：命中频道的上游 id 集合 + 时间窗。
///
/// 频道可能按显示名命中，所以 id 集合要等频道扫描结束后才能确定。
struct ProgrammeFilter {
    ids: HashSet<String>,
    past: i64,
    future: i64,
}

impl ProgrammeFilter {
    fn keeps(&self, channel: &str, start: &str, stop: &str) -> bool {
        if !self.ids.contains(&channel.trim().to_lowercase()) {
            return false;
        }
        let start = parse_time(start);
        let stop = parse_time(stop).or(start);
        match (start, stop) {
            (Some(start), Some(stop)) => stop >= self.past && start <= self.future,
            _ => true,
        }
    }
}

/// 解析 XMLTV 正文。
pub fn parse(body: &str) -> Result<DocumentData> {
    let (channels, _, _) = scan_channels(body, None)?;
    let programmes = scan_programmes(body, None)?;
    Ok(DocumentData {
        channels,
        programmes,
    })
}

/// 采集解析：只保留 [`SourceFilter`] 选中的频道与节目，并返回整份文档的统计。
fn parse_source(body: &str, filter: &SourceFilter) -> Result<(DocumentData, SourceStats)> {
    let (channels, stats, ids) = scan_channels(body, Some(filter))?;
    let programmes = scan_programmes(
        body,
        Some(&ProgrammeFilter {
            ids,
            past: filter.past,
            future: filter.future,
        }),
    )?;
    Ok((
        DocumentData {
            channels,
            programmes,
        },
        stats,
    ))
}

/// 解析频道节点并统计节目总数。`filter` 为空时保留全部频道。
fn scan_channels(
    body: &str,
    filter: Option<&SourceFilter>,
) -> Result<(Vec<Channel>, SourceStats, HashSet<String>)> {
    let mut reader = Reader::from_str(body);
    let mut channels = Vec::new();
    let mut matches: HashSet<String> = HashSet::new();
    let mut stats = SourceStats::default();
    let mut seen_root = false;
    loop {
        let event = reader.read_event().context("XML 不合法")?;
        match event {
            Event::Start(start) => {
                if !seen_root {
                    seen_root = true;
                    if local_name(start.name().0) != "tv" {
                        bail!("根节点不是 tv");
                    }
                    continue;
                }
                match local_name(start.name().0) {
                    "channel" => {
                        let id = attr_value(&start, "id").unwrap_or_default();
                        if id.is_empty() {
                            skip_element(&mut reader, start.name())?;
                            continue;
                        }
                        let mut channel = Channel {
                            id,
                            ..Channel::default()
                        };
                        read_channel_children(&mut reader, &mut channel)?;
                        stats.record_channel(&channel.id);
                        if filter.is_none_or(|filter| filter.keeps_channel(&channel)) {
                            matches.insert(channel.id.to_lowercase());
                            channels.push(channel);
                        }
                    }
                    "programme" => {
                        let channel = attr_value(&start, "channel").unwrap_or_default();
                        if !channel.trim().is_empty() {
                            stats.record_programme(
                                &channel,
                                &attr_value(&start, "start").unwrap_or_default(),
                                &attr_value(&start, "stop").unwrap_or_default(),
                            );
                        }
                        skip_element(&mut reader, start.name())?;
                    }
                    _ => skip_element(&mut reader, start.name())?,
                }
            }
            Event::Empty(start) => {
                if !seen_root {
                    seen_root = true;
                    if local_name(start.name().0) != "tv" {
                        bail!("根节点不是 tv");
                    }
                    continue;
                }
                match local_name(start.name().0) {
                    "channel" => {
                        let id = attr_value(&start, "id").unwrap_or_default();
                        if id.is_empty() {
                            continue;
                        }
                        let channel = Channel {
                            id,
                            ..Channel::default()
                        };
                        stats.record_channel(&channel.id);
                        if filter.is_none_or(|filter| filter.keeps_channel(&channel)) {
                            matches.insert(channel.id.to_lowercase());
                            channels.push(channel);
                        }
                    }
                    "programme" => {
                        let channel = attr_value(&start, "channel").unwrap_or_default();
                        if !channel.trim().is_empty() {
                            stats.record_programme(
                                &channel,
                                &attr_value(&start, "start").unwrap_or_default(),
                                &attr_value(&start, "stop").unwrap_or_default(),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Event::End(_) => break,
            Event::Eof => break,
            _ => {}
        }
    }
    if !seen_root {
        bail!("根节点不是 tv");
    }
    Ok((channels, stats, matches))
}

/// 解析节目节点。`filter` 为空时保留全部节目。
fn scan_programmes(body: &str, filter: Option<&ProgrammeFilter>) -> Result<Vec<Programme>> {
    let mut reader = Reader::from_str(body);
    let mut programmes = Vec::new();
    let mut seen_root = false;
    loop {
        let event = reader.read_event().context("XML 不合法")?;
        match event {
            Event::Start(start) => {
                if !seen_root {
                    seen_root = true;
                    if local_name(start.name().0) != "tv" {
                        bail!("根节点不是 tv");
                    }
                    continue;
                }
                if local_name(start.name().0) == "programme" {
                    if let Some(programme) = read_programme(&mut reader, &start, filter)? {
                        programmes.push(programme);
                    }
                } else {
                    skip_element(&mut reader, start.name())?;
                }
            }
            Event::Empty(start) => {
                if !seen_root {
                    seen_root = true;
                    if local_name(start.name().0) != "tv" {
                        bail!("根节点不是 tv");
                    }
                    continue;
                }
                if local_name(start.name().0) == "programme" {
                    let channel = attr_value(&start, "channel").unwrap_or_default();
                    let start_text = attr_value(&start, "start").unwrap_or_default();
                    let stop_text = attr_value(&start, "stop").unwrap_or_default();
                    if !channel.trim().is_empty()
                        && filter
                            .is_none_or(|filter| filter.keeps(&channel, &start_text, &stop_text))
                    {
                        programmes.push(Programme {
                            start: start_text.trim().to_string(),
                            stop: stop_text.trim().to_string(),
                            channel: channel.trim().to_string(),
                            ..Programme::default()
                        });
                    }
                }
            }
            Event::End(_) => break,
            Event::Eof => break,
            _ => {}
        }
    }
    if !seen_root {
        bail!("根节点不是 tv");
    }
    Ok(programmes)
}

fn read_channel_children(reader: &mut Reader<&[u8]>, channel: &mut Channel) -> Result<()> {
    loop {
        match reader.read_event().context("XML 不合法")? {
            Event::Start(start) => match local_name(start.name().0) {
                "display-name" => {
                    let lang = element_lang(&start);
                    let text = read_element_text(reader)?;
                    channel.names.push((lang, text));
                }
                "icon" => channel.raw_children.push(read_raw_element(reader, &start)?),
                _ => skip_element(reader, start.name())?,
            },
            Event::Empty(start) => match local_name(start.name().0) {
                "display-name" => channel.names.push((element_lang(&start), String::new())),
                "icon" => channel.raw_children.push(write_empty(&start)),
                _ => {}
            },
            Event::End(_) => return Ok(()),
            Event::Eof => bail!("XML 意外结束"),
            _ => {}
        }
    }
}

fn read_programme(
    reader: &mut Reader<&[u8]>,
    start: &BytesStart,
    filter: Option<&ProgrammeFilter>,
) -> Result<Option<Programme>> {
    let start_text = attr_value(start, "start").unwrap_or_default();
    let stop_text = attr_value(start, "stop").unwrap_or_default();
    let channel = attr_value(start, "channel").unwrap_or_default();
    if channel.trim().is_empty()
        || filter.is_some_and(|filter| !filter.keeps(&channel, &start_text, &stop_text))
    {
        skip_element(reader, start.name())?;
        return Ok(None);
    }
    let mut programme = Programme {
        start: start_text.trim().to_string(),
        stop: stop_text.trim().to_string(),
        channel: channel.trim().to_string(),
        ..Programme::default()
    };
    loop {
        match reader.read_event().context("XML 不合法")? {
            Event::Start(child) => {
                let name = local_name(child.name().0);
                if is_text_element(name) {
                    let lang = element_lang(&child);
                    let text = read_element_text(reader)?;
                    programme.texts.push((name.to_string(), lang, text));
                } else {
                    programme
                        .raw_children
                        .push(read_raw_element(reader, &child)?);
                }
            }
            Event::Empty(child) => {
                let name = local_name(child.name().0);
                if is_text_element(name) {
                    programme
                        .texts
                        .push((name.to_string(), element_lang(&child), String::new()));
                } else {
                    programme.raw_children.push(write_empty(&child));
                }
            }
            Event::End(_) => return Ok(Some(programme)),
            Event::Eof => bail!("XML 意外结束"),
            _ => {}
        }
    }
}

/// 读取元素内的文本。实体引用由独立事件给出，需要逐个还原。
fn read_element_text(reader: &mut Reader<&[u8]>) -> Result<String> {
    let mut text = String::new();
    let mut depth = 0usize;
    loop {
        match reader.read_event().context("XML 不合法")? {
            Event::Text(event) => text.push_str(&decode_text(&event)?),
            Event::GeneralRef(reference) => text.push_str(&resolve_reference(&reference)?),
            Event::CData(event) => text.push_str(event.as_ref()),
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => return Ok(text.trim().to_string()),
            Event::End(_) => depth -= 1,
            Event::Eof => bail!("XML 意外结束"),
            _ => {}
        }
    }
}

/// 原样保留一个非文本子节点。空白与引号形式会规范化，语义不变。
fn read_raw_element(reader: &mut Reader<&[u8]>, start: &BytesStart) -> Result<String> {
    let mut out = write_start(start);
    let mut depth = 1usize;
    loop {
        match reader.read_event().context("XML 不合法")? {
            Event::Start(child) => {
                out.push_str(&write_start(&child));
                depth += 1;
            }
            Event::Empty(child) => out.push_str(&write_empty(&child)),
            Event::End(child) => {
                out.push_str("</");
                out.push_str(child.name().0);
                out.push('>');
                depth -= 1;
                if depth == 0 {
                    return Ok(out);
                }
            }
            Event::Text(event) => out.push_str(&escape(&decode_text(&event)?)),
            Event::GeneralRef(reference) => {
                out.push_str(&escape(&resolve_reference(&reference)?));
            }
            Event::CData(event) => {
                out.push_str("<![CDATA[");
                out.push_str(event.as_ref());
                out.push_str("]]>");
            }
            Event::Comment(event) => {
                out.push_str("<!--");
                out.push_str(event.as_ref());
                out.push_str("-->");
            }
            Event::PI(event) => {
                out.push_str("<?");
                out.push_str(event.as_ref());
                out.push_str("?>");
            }
            Event::Eof => bail!("XML 意外结束"),
            Event::Decl(_) | Event::DocType(_) => {}
        }
    }
}

fn write_start(start: &BytesStart) -> String {
    let mut out = String::from("<");
    out.push_str(start.name().0);
    for attribute in start.attributes().with_checks(false).flatten() {
        out.push(' ');
        out.push_str(attribute.key.0);
        match attribute.normalized_value(XmlVersion::Implicit1_0) {
            Ok(value) => {
                out.push_str("=\"");
                out.push_str(&escape(&value));
                out.push('"');
            }
            Err(_) => out.push_str("=\"\""),
        }
    }
    out.push('>');
    out
}

fn write_empty(start: &BytesStart) -> String {
    let mut out = write_start(start);
    out.truncate(out.len() - 1);
    out.push_str("/>");
    out
}

fn decode_text(text: &BytesText) -> Result<String> {
    match quick_xml::escape::unescape(&text.xml10_content()) {
        Ok(value) => Ok(value.into_owned()),
        Err(error) => bail!("文本实体不合法：{error}"),
    }
}

fn resolve_reference(reference: &BytesRef) -> Result<String> {
    if let Some(character) = reference.resolve_char_ref().context("字符引用不合法")? {
        return Ok(character.to_string());
    }
    match reference.as_ref() {
        "amp" => Ok("&".into()),
        "lt" => Ok("<".into()),
        "gt" => Ok(">".into()),
        "quot" => Ok("\"".into()),
        "apos" => Ok("'".into()),
        other => bail!("未知实体 &{other};"),
    }
}

fn local_name(name: &str) -> &str {
    match name.rfind(':') {
        Some(index) => &name[index + 1..],
        None => name,
    }
}

fn attr_value(start: &BytesStart, name: &str) -> Option<String> {
    for attribute in start.attributes().with_checks(false) {
        let Ok(attribute) = attribute else {
            continue;
        };
        if local_name(attribute.key.0) == name {
            return attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|value| value.trim().to_string());
        }
    }
    None
}

fn element_lang(start: &BytesStart) -> Option<String> {
    let mut plain = None;
    for attribute in start.attributes().with_checks(false).flatten() {
        let key = attribute.key.0;
        let value = attribute
            .normalized_value(XmlVersion::Implicit1_0)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if key == "xml:lang" {
            return value;
        }
        if key == "lang" && plain.is_none() {
            plain = value;
        }
    }
    plain
}

fn skip_element(reader: &mut Reader<&[u8]>, name: quick_xml::name::QName<'_>) -> Result<()> {
    reader.read_to_end(name).context("XML 不合法")?;
    Ok(())
}

fn is_text_element(name: &str) -> bool {
    matches!(
        name,
        "title"
            | "sub-title"
            | "desc"
            | "category"
            | "keyword"
            | "language"
            | "orig-language"
            | "date"
            | "episode-num"
            | "country"
    )
}

#[cfg(test)]
fn in_window(programme: &Programme, past: i64, future: i64) -> bool {
    let start = parse_time(&programme.start);
    let stop = parse_time(&programme.stop).or(start);
    match (start, stop) {
        (Some(start), Some(stop)) => stop >= past && start <= future,
        _ => true,
    }
}

/// 生成 XMLTV 正文。
pub fn render(channels: &[Channel], programmes: &[Programme]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<tv generator-info-name=\"tv-buddy\">\n");
    for channel in channels {
        out.push_str(&format!("  <channel id=\"{}\">\n", escape(&channel.id)));
        if channel.names.is_empty() {
            out.push_str(&format!(
                "    <display-name lang=\"zh\">{}</display-name>\n",
                escape(&channel.id)
            ));
        }
        for (lang, name) in &channel.names {
            out.push_str(&format!(
                "    <display-name{}>{}</display-name>\n",
                lang_attr(lang),
                escape(name)
            ));
        }
        for raw in &channel.raw_children {
            out.push_str(&format!("    {raw}\n"));
        }
        out.push_str("  </channel>\n");
    }
    for programme in programmes {
        out.push_str(&format!(
            "  <programme start=\"{}\" stop=\"{}\" channel=\"{}\">\n",
            escape(&programme.start),
            escape(&programme.stop),
            escape(&programme.channel)
        ));
        for (name, lang, text) in &programme.texts {
            out.push_str(&format!(
                "    <{name}{}>{}</{name}>\n",
                lang_attr(lang),
                escape(text)
            ));
        }
        for raw in &programme.raw_children {
            out.push_str(&format!("    {raw}\n"));
        }
        out.push_str("  </programme>\n");
    }
    out.push_str("</tv>\n");
    out
}

fn lang_attr(lang: &Option<String>) -> String {
    match lang {
        Some(value) => format!(" lang=\"{}\"", escape(value)),
        None => " lang=\"zh\"".to_string(),
    }
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// 解析 XMLTV 时间：`YYYYMMDDHHMMSS[ +HHMM]` → Unix 秒。
pub fn parse_time(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.len() < 14 {
        return None;
    }
    let digits = value.get(..14)?;
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i64 = digits[0..4].parse().ok()?;
    let month: i64 = digits[4..6].parse().ok()?;
    let day: i64 = digits[6..8].parse().ok()?;
    let hour: i64 = digits[8..10].parse().ok()?;
    let minute: i64 = digits[10..12].parse().ok()?;
    let second: i64 = digits[12..14].parse().ok()?;

    let rest = value[14..].trim();
    let offset = if rest.is_empty() {
        0
    } else {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let body: String = rest
            .trim_start_matches(['+', '-'])
            .chars()
            .filter(|c| *c != ':')
            .collect();
        if body.len() < 4 {
            return None;
        }
        let hours: i64 = body[0..2].parse().ok()?;
        let minutes: i64 = body[2..4].parse().ok()?;
        sign * (hours * 3600 + minutes * 60)
    };

    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// 公历日期 → 1970-01-01 起的天数。
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="src">
  <channel id="cctv1"><display-name lang="zh">CCTV-1</display-name><icon src="http://logo/1.png"/></channel>
  <channel id="other"><display-name>Other</display-name></channel>
  <programme start="20261020080000 +0800" stop="20261020090000 +0800" channel="cctv1">
    <title lang="zh">新闻</title>
    <desc>早间新闻</desc>
    <category lang="en">News</category>
    <icon src="http://img/1.jpg"/>
  </programme>
  <programme start="20261020090000 +0800" stop="20261020100000 +0800" channel="other">
    <title>别的台</title>
  </programme>
</tv>"#;

    #[test]
    fn parse_keeps_structure() {
        let data = parse(SAMPLE).expect("应解析成功");
        assert_eq!(data.channels.len(), 2);
        assert_eq!(data.programmes.len(), 2);
        assert_eq!(data.channels[0].names[0].1, "CCTV-1");
        assert!(data.channels[0].raw_children[0].contains("icon"));
        assert_eq!(data.programmes[0].texts[0].0, "title");
        assert!(data.programmes[0].texts[1].1.is_none());
        assert!(data.programmes[0].raw_children[0].contains("icon"));
    }

    #[test]
    fn parse_source_keeps_only_matched_channel_and_window() {
        let past = parse_time("20261020000000").unwrap();
        let future = parse_time("20261021000000").unwrap();
        let body = r#"<tv>
  <channel id="cctv1"><display-name lang="zh">CCTV-1</display-name><icon src="http://logo/1.png"/></channel>
  <channel id="other"><display-name>Other</display-name></channel>
  <programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="cctv1">
    <title lang="zh">A &amp; B</title>
    <credits><director>Someone</director></credits>
  </programme>
  <programme start="20200101080000 +0000" stop="20200101090000 +0000" channel="cctv1"><title>Old</title></programme>
  <programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="other"><title>Other</title></programme>
</tv>"#;
        let filter = SourceFilter {
            keep_ids: HashSet::new(),
            keep_names: [normalize_name("CCTV-1")].into_iter().collect(),
            past,
            future,
        };
        let (document, stats) = parse_source(body, &filter).expect("应解析成功");
        assert_eq!(document.channels.len(), 1, "按显示名命中频道");
        assert_eq!(document.programmes.len(), 1, "只保留窗口内匹配频道");
        assert_eq!(document.programmes[0].channel, "cctv1");
        assert_eq!(document.programmes[0].texts[0].2, "A & B");
        assert!(document.programmes[0].raw_children[0].contains("credits"));
        assert_eq!(stats.channels, 2, "统计覆盖整份文档");
        assert_eq!(stats.programmes, 3);
        assert_eq!(
            stats.coverage_start_ms,
            parse_time("20200101080000").map(|value| value * 1_000)
        );
    }

    #[test]
    fn decode_body_handles_gzip_and_plain() {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(SAMPLE.as_bytes()).expect("压缩");
        let gz = encoder.finish().expect("收尾");
        assert_eq!(decode_body(&gz).expect("解压"), SAMPLE);
        assert_eq!(decode_body(SAMPLE.as_bytes()).expect("明文"), SAMPLE);
    }

    #[test]
    fn prune_raw_files_keeps_current_and_other_sources() {
        let directory =
            std::env::temp_dir().join(format!("tv-buddy-epg-raw-{}", uuid::Uuid::new_v4()));
        let raw = raw_dir(&directory);
        fs::create_dir_all(&raw).expect("建目录");
        let current = raw.join("abc-123-0123abcd.xml");
        let stale = raw.join("abc-123-89abcdef.xml");
        let script = raw.join("abc-123.xml");
        let other = raw.join("abc-1234-0123abcd.xml");
        for path in [&current, &stale, &script, &other] {
            fs::write(path, b"x").expect("写");
        }
        let keep: HashSet<PathBuf> = [current.clone()].into_iter().collect();
        prune_raw_files(&directory, "abc-123", Some(&keep));
        assert!(current.exists(), "保留当前 URL 缓存");
        assert!(!stale.exists(), "删除旧 URL 缓存");
        assert!(!script.exists(), "删除旧的脚本缓存");
        assert!(other.exists(), "其他源不受影响");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn match_filters_unknown_channels() {
        let data = parse(SAMPLE).expect("应解析成功");
        let mut keys = HashSet::new();
        keys.insert("CCTV-1".to_string());
        let matched = data.retain_channels(&keys);
        assert_eq!(matched.channels.len(), 1);
        assert_eq!(matched.channels[0].id, "cctv1");
        assert_eq!(matched.programmes.len(), 1);
    }

    #[test]
    fn retain_channels_filters_by_id() {
        let data = parse(SAMPLE).expect("应解析成功");
        let keys: HashSet<String> = ["cctv1".to_string()].into_iter().collect();
        let matched = data.retain_channels(&keys);
        assert_eq!(matched.channels.len(), 1);
        assert!(matched.programmes.iter().all(|p| p.channel == "cctv1"));
    }

    #[test]
    fn retain_channels_keeps_nothing_when_empty() {
        let data = parse(SAMPLE).expect("应解析成功");
        let matched = data.retain_channels(&HashSet::new());
        assert!(matched.channels.is_empty());
        assert!(matched.programmes.is_empty());
    }

    #[test]
    fn channel_out_id_prefers_tvg_id_and_lowercases() {
        let mut channel = crate::config::model::Channel {
            id: "C1".into(),
            ..crate::config::model::Channel::default()
        };
        assert_eq!(channel_out_id(&channel), "c1", "无 tvg_id 时用小写频道 id");
        channel
            .extra
            .insert("tvg_id".into(), serde_json::json!("CCTV-1"));
        assert_eq!(channel_out_id(&channel), "cctv-1");
        channel
            .extra
            .insert("tvg_id".into(), serde_json::json!("   "));
        assert_eq!(channel_out_id(&channel), "c1", "空 tvg_id 按未配置");
    }

    #[test]
    fn translate_config_reads_targets_and_endpoint() {
        let mut config = Config::default();
        let mut translate = serde_json::Map::new();
        translate.insert("enabled".into(), serde_json::Value::Bool(true));
        translate.insert(
            "url".into(),
            serde_json::Value::String("http://mtran/".into()),
        );
        translate.insert("target".into(), serde_json::Value::String(" ja ".into()));
        let mut epg = serde_json::Map::new();
        epg.insert("translate".into(), serde_json::Value::Object(translate));
        config.epg.extra = epg;

        let cfg = translate_config(&config);
        assert!(cfg.enabled);
        assert_eq!(cfg.url, "http://mtran");
        assert_eq!(cfg.targets, vec!["ja"]);
        assert_eq!(cfg.source, "auto");
        assert!(!cfg.translation_first);
        assert_eq!(translate_endpoint(&config), "http://mtran/translate/batch");
    }

    #[test]
    fn translate_config_reads_mtran_aliases() {
        let mut config = Config::default();
        let mut translate = serde_json::Map::new();
        translate.insert("enabled".into(), serde_json::Value::Bool(true));
        translate.insert("engine".into(), serde_json::Value::String("mtran".into()));
        translate.insert(
            "mtran_url".into(),
            serde_json::Value::String("https://translate.example/translate".into()),
        );
        translate.insert(
            "mtran_token".into(),
            serde_json::Value::String("secret".into()),
        );
        translate.insert(
            "mtran_source".into(),
            serde_json::Value::String("en".into()),
        );
        translate.insert("mtran_batch".into(), serde_json::Value::Number((50).into()));
        translate.insert("target".into(), serde_json::Value::String("zh-cn".into()));
        let mut epg = serde_json::Map::new();
        epg.insert("translate".into(), serde_json::Value::Object(translate));
        config.epg.extra = epg;

        let cfg = translate_config(&config);
        assert_eq!(cfg.url, "https://translate.example/translate");
        assert_eq!(cfg.token, "secret");
        assert_eq!(cfg.source, "en");
        assert_eq!(cfg.batch, 50);
        assert_eq!(
            translate_endpoint(&config),
            "https://translate.example/translate/batch"
        );
    }

    #[test]
    fn translate_config_prefers_explicit_targets() {
        let mut config = Config::default();
        let mut translate = serde_json::Map::new();
        translate.insert(
            "targets".into(),
            serde_json::Value::Array(vec![
                serde_json::Value::String("zh-cn".into()),
                serde_json::Value::String("".into()),
                serde_json::Value::String("en".into()),
            ]),
        );
        translate.insert("target".into(), serde_json::Value::String("ja".into()));
        let mut epg = serde_json::Map::new();
        epg.insert("translate".into(), serde_json::Value::Object(translate));
        config.epg.extra = epg;

        assert_eq!(translate_config(&config).targets, vec!["zh-cn", "en"]);
    }

    #[test]
    fn render_adds_lang_and_escapes() {
        let channels = vec![Channel {
            id: "cctv1".into(),
            names: vec![(None, "CCTV & 1".into())],
            raw_children: vec![],
        }];
        let programmes = vec![Programme {
            start: "20261020080000 +0800".into(),
            stop: "20261020090000 +0800".into(),
            channel: "cctv1".into(),
            texts: vec![("title".into(), None, "新闻".into())],
            raw_children: vec![],
        }];
        let xml = render(&channels, &programmes);
        assert!(xml.contains("generator-info-name=\"tv-buddy\""));
        assert!(xml.contains("<display-name lang=\"zh\">CCTV &amp; 1</display-name>"));
        assert!(xml.contains("<title lang=\"zh\">新闻</title>"));
        // 结构可再解析。
        parse(&xml).expect("输出应可再解析");
    }

    #[test]
    fn parse_time_handles_offsets() {
        // 2026-10-20T08:00:00+08:00 == 2026-10-20T00:00:00Z
        assert_eq!(parse_time("20261020080000 +0800"), Some(1_792_454_400));
        assert_eq!(parse_time("20261020000000 +0000"), Some(1_792_454_400));
        assert_eq!(parse_time("短"), None);
    }

    #[test]
    fn window_filters_old_and_far_future() {
        let now = 1_792_454_400;
        let old = Programme {
            start: "20260101000000 +0000".into(),
            stop: "20260101010000 +0000".into(),
            ..Programme::default()
        };
        let fresh = Programme {
            start: "20261020080000 +0800".into(),
            stop: "20261020090000 +0800".into(),
            ..Programme::default()
        };
        let far = Programme {
            start: "20300101000000 +0000".into(),
            stop: "20300101010000 +0000".into(),
            ..Programme::default()
        };
        assert!(!in_window(&old, now - 3 * 86_400, now + 86_400));
        assert!(in_window(&fresh, now - 3 * 86_400, now + 86_400));
        assert!(!in_window(&far, now - 3 * 86_400, now + 86_400));
    }

    #[test]
    fn channel_targets_use_tvg_id_and_normalized_name() {
        let mut config = Config::default();
        let mut group = crate::config::model::Group {
            id: "g".into(),
            ..crate::config::model::Group::default()
        };
        let mut first = crate::config::model::Channel {
            id: "e1".into(),
            name: "CCTV-1 综合".into(),
            ..crate::config::model::Channel::default()
        };
        first
            .extra
            .insert("tvg_id".into(), serde_json::Value::String("CCTV1".into()));
        let second = crate::config::model::Channel {
            id: "e2".into(),
            name: " cctv-3　综艺 ".into(),
            ..crate::config::model::Channel::default()
        };
        let third = crate::config::model::Channel {
            id: "E3".into(),
            name: "E3".into(),
            ..crate::config::model::Channel::default()
        };
        group.channels = vec![first, second, third];
        config.groups.push(group);

        let targets = channel_targets(&config);
        assert_eq!(targets[0].out_id, "cctv1");
        assert_eq!(targets[1].out_id, "e2");
        assert_eq!(targets[2].out_id, "e3");
        assert_eq!(targets[1].normalized, "cctv-3综艺");
        assert_eq!(normalize_name("  A　B  "), "ab");
    }

    #[test]
    fn renamed_channel_uses_display_name_for_epg_match() {
        let mut config = Config::default();
        let mut group = crate::config::model::Group {
            id: "g".into(),
            ..crate::config::model::Group::default()
        };
        let mut channel = crate::config::model::Channel {
            id: "e1".into(),
            name: "央视一套".into(),
            source_name: "CCTV-1 高清".into(),
            ..crate::config::model::Channel::default()
        };
        channel
            .extra
            .insert("tvg_name".into(), serde_json::Value::String("CCTV1".into()));
        group.channels = vec![channel];
        config.groups.push(group);
        let targets = channel_targets(&config);
        assert_eq!(targets[0].name, "央视一套");
        assert_eq!(targets[0].match_name, "央视一套");
        assert_eq!(targets[0].normalized, "央视一套");
        let document = parse(
            r#"<tv><channel id="cctv1"><display-name>CCTV1</display-name></channel>
<channel id="cctv1-hd"><display-name>央视一套</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="cctv1-hd"><title>A</title></programme></tv>"#,
        )
        .expect("解析");
        let result = match_source(&targets, document, &HashMap::new(), "s1", &config);
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].channel_id, "cctv1-hd");
        assert_eq!(result.candidates[0].via, "name");
    }

    #[test]
    fn match_source_prefers_tvg_then_name_and_allows_shared_source() {
        let mut config = Config::default();
        let mut group = crate::config::model::Group {
            id: "g".into(),
            ..crate::config::model::Group::default()
        };
        let mut e1 = crate::config::model::Channel {
            id: "e1".into(),
            name: "CCTV-1 综合".into(),
            ..crate::config::model::Channel::default()
        };
        e1.extra
            .insert("tvg_id".into(), serde_json::Value::String("cctv1".into()));
        let e2 = crate::config::model::Channel {
            id: "e2".into(),
            name: "cctv-1 综合".into(),
            ..crate::config::model::Channel::default()
        };
        let e3 = crate::config::model::Channel {
            id: "e3".into(),
            name: "CCTV-3 综艺".into(),
            ..crate::config::model::Channel::default()
        };
        let mut e4 = crate::config::model::Channel {
            id: "e4".into(),
            name: "CCTV-1 综合".into(),
            ..crate::config::model::Channel::default()
        };
        e4.extra
            .insert("tvg_id".into(), serde_json::Value::String("missing".into()));
        group.channels = vec![e1, e2, e3, e4];
        config.groups.push(group);
        let targets = channel_targets(&config);
        let document = parse(
            r#"<tv><channel id="cctv1"><display-name>CCTV-1 综合</display-name></channel>
<channel id="cctv3"><display-name>CCTV-3 综艺</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="cctv1"><title>A</title></programme>
<programme start="20261020090000 +0000" stop="20261020100000 +0000" channel="cctv1"><title>B</title></programme>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="cctv3"><title>C</title></programme></tv>"#,
        )
        .expect("解析");
        let result = match_source(&targets, document, &HashMap::new(), "s1", &config);
        assert_eq!(result.candidates.len(), 4);
        assert_eq!(result.candidates[0].via, "tvg-id");
        assert_eq!(result.candidates[1].via, "name");
        assert_eq!(result.candidates[3].via, "name", "tvg_id 未命中时回退名称");
        assert_eq!(
            result
                .candidates
                .iter()
                .filter(|candidate| candidate.channel_id == "cctv1")
                .count(),
            3,
            "多个本地频道都可指向同一个源频道"
        );
        assert_eq!(result.source_programmes["cctv1"].len(), 2);
        assert_eq!(result.source_programmes["cctv3"].len(), 1);
    }

    #[test]
    fn tvg_name_alias_matches_same_name_channels() {
        let mut config = Config::default();
        let mut group = crate::config::model::Group {
            id: "g".into(),
            ..crate::config::model::Group::default()
        };
        group.channels = (1..=5)
            .map(|index| {
                let mut channel = crate::config::model::Channel {
                    id: format!("c{index}"),
                    name: "无线新闻台".into(),
                    source_name: "无线新闻台".into(),
                    ..crate::config::model::Channel::default()
                };
                channel.extra.insert(
                    "tvg_name".into(),
                    serde_json::Value::String("无线新闻".into()),
                );
                channel
            })
            .collect();
        config.groups.push(group);
        let targets = channel_targets(&config);
        assert!(targets.iter().all(|target| target.normalized == "无线新闻"));
        let document = parse(
            r#"<tv><channel id="wx"><display-name>无线新闻</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="wx"><title>A</title></programme></tv>"#,
        )
        .expect("解析");
        let result = match_source(&targets, document, &HashMap::new(), "s1", &config);
        assert_eq!(result.candidates.len(), 5, "5 个同名频道都通过别名命中");
        assert!(result
            .candidates
            .iter()
            .all(|candidate| candidate.channel_id == "wx" && candidate.via == "name"));
        let accepted = effective_candidates(
            &result.candidates,
            &targets,
            &HashMap::new(),
            "s1",
            &HashSet::new(),
        );
        assert_eq!(accepted.len(), 5, "输出 ID 不同，5 个频道都可共享节目");
    }

    #[test]
    fn epg_alias_matches_subscription_channels_without_editing_channel() {
        let mut config = Config::default();
        config
            .epg
            .aliases
            .insert("无线新闻台".into(), "无线新闻".into());
        let mut group = crate::config::model::Group {
            id: "g".into(),
            ..crate::config::model::Group::default()
        };
        group.channels = (1..=5)
            .map(|index| crate::config::model::Channel {
                id: format!("c{index}"),
                name: "无线新闻台".into(),
                source_name: "无线新闻台".into(),
                ..crate::config::model::Channel::default()
            })
            .collect();
        config.groups.push(group);
        let targets = channel_targets(&config);
        assert!(targets.iter().all(|target| target.normalized == "无线新闻"));
        let document = parse(
            r#"<tv><channel id="wx"><display-name>无线新闻</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="wx"><title>A</title></programme></tv>"#,
        )
        .expect("解析");
        let result = match_source(&targets, document, &HashMap::new(), "s1", &config);
        assert_eq!(
            result.candidates.len(),
            5,
            "订阅频道不改字段也能通过别名命中"
        );
        assert!(result
            .candidates
            .iter()
            .all(|candidate| candidate.channel_id == "wx" && candidate.via == "name"));
    }

    fn target(gid: &str, cid: &str, name: &str, out_id: &str) -> Target {
        Target {
            gid: gid.into(),
            cid: cid.into(),
            name: name.into(),
            match_name: name.into(),
            group_name: gid.into(),
            out_id: out_id.into(),
            tvg_id: None,
            normalized: normalize_name(name),
        }
    }

    #[test]
    fn manual_mapping_missing_channel_falls_back_to_auto() {
        let config = Config::default();
        let targets = vec![target("g", "e6", "CCTV1", "cctv1")];
        let document = parse(
            r#"<tv><channel id="auto"><display-name>CCTV1</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="auto"><title>A</title></programme></tv>"#,
        )
        .expect("解析");
        let mut mappings = HashMap::new();
        mappings.insert(
            "g/e6".into(),
            Mapping {
                source_id: "s1".into(),
                source_channel_id: "missing".into(),
                ..Mapping::default()
            },
        );
        let result = match_source(&targets, document, &mappings, "s1", &config);
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].channel_id, "auto");
        assert!(!result.candidates[0].manual, "失效的手工绑定回退自动匹配");
        assert_eq!(result.candidates[0].via, "name");
    }

    #[test]
    fn manual_binding_requires_enabled_source_and_channel() {
        let targets = vec![
            target("g", "e1", "A", "a"),
            target("g", "e2", "B", "b"),
            target("g", "e3", "C", "c"),
        ];
        let mut mappings = HashMap::new();
        for (cid, source, raw) in [
            ("e1", "s1", "raw1"),
            ("e2", "s2", "raw2"),
            ("e3", "s1", "missing"),
        ] {
            mappings.insert(
                format!("g/{cid}"),
                Mapping {
                    source_id: source.into(),
                    source_channel_id: raw.into(),
                    ..Mapping::default()
                },
            );
        }
        let mut documents = HashMap::new();
        documents.insert(
            "s1".to_string(),
            parse(r#"<tv><channel id="raw1"/></tv>"#).expect("解析"),
        );
        // s2 不在 documents 中：停用或采集失败。
        let manual = resolvable_manual_sources(&targets, &mappings, &documents);
        assert_eq!(manual.get(&0), Some(&"s1".to_string()));
        assert!(!manual.contains_key(&1), "源不可用时绑定不阻塞自动匹配");
        assert!(!manual.contains_key(&2), "上游频道不存在时绑定不生效");
    }

    #[test]
    fn effective_candidates_shares_source_for_distinct_out_ids() {
        let targets = vec![
            target("g", "a", "A", "a"),
            target("g", "b", "B", "b"),
            target("g", "c", "C", "b"),
        ];
        let candidates = vec![
            Candidate {
                target: 0,
                channel_id: "X".into(),
                via: "name".into(),
                manual: false,
            },
            Candidate {
                target: 1,
                channel_id: "X".into(),
                via: "name".into(),
                manual: false,
            },
            Candidate {
                target: 2,
                channel_id: "X".into(),
                via: "name".into(),
                manual: false,
            },
        ];
        let accepted = effective_candidates(
            &candidates,
            &targets,
            &HashMap::new(),
            "s1",
            &HashSet::new(),
        );
        let ids: Vec<usize> = accepted.iter().map(|candidate| candidate.target).collect();
        assert_eq!(
            ids,
            vec![0, 1],
            "同一源频道可给不同输出 ID 使用，重复输出 ID 只保留第一个"
        );

        let mut manual_source = HashMap::new();
        manual_source.insert(0, "other".to_string());
        let accepted =
            effective_candidates(&candidates, &targets, &manual_source, "s1", &HashSet::new());
        let ids: Vec<usize> = accepted.iter().map(|candidate| candidate.target).collect();
        assert_eq!(ids, vec![1], "被手工绑定到其他源的候选跳过");
    }

    #[test]
    fn manual_mapping_channel_is_used() {
        let mut config = Config::default();
        let mut group = crate::config::model::Group {
            id: "g".into(),
            ..crate::config::model::Group::default()
        };
        let channel = crate::config::model::Channel {
            id: "e6".into(),
            name: "本地频道".into(),
            ..crate::config::model::Channel::default()
        };
        group.channels = vec![channel];
        config.groups.push(group);
        let targets = channel_targets(&config);
        let document = parse(
            r#"<tv><channel id="only"><display-name>ONLY</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="only"><title>A</title></programme></tv>"#,
        )
        .expect("解析");
        let mut mappings = HashMap::new();
        mappings.insert(
            "g/e6".into(),
            Mapping {
                source_id: "s1".into(),
                source_channel_id: "only".into(),
                ..Mapping::default()
            },
        );
        let result = match_source(&targets, document, &mappings, "s1", &config);
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].via, "manual");
        assert_eq!(result.candidates[0].channel_id, "only");
    }

    #[test]
    fn merge_document_keeps_first_url_channel() {
        let mut merged = parse(
            r#"<tv><channel id="1"><display-name>CCTV1</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="1"><title>A</title></programme></tv>"#,
        )
        .expect("解析");
        let next = parse(
            r#"<tv><channel id="1"><display-name>CCTV1 备用</display-name></channel>
<channel id="2"><display-name>CCTV2</display-name></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="1"><title>B</title></programme>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="2"><title>C</title></programme></tv>"#,
        )
        .expect("解析");
        merge_document(&mut merged, next);
        assert_eq!(merged.channels.len(), 2);
        let titles: Vec<&str> = merged
            .programmes
            .iter()
            .map(|programme| {
                programme
                    .texts
                    .iter()
                    .find(|(name, _, _)| name == "title")
                    .map(|(_, _, text)| text.as_str())
                    .unwrap_or("")
            })
            .collect();
        assert!(titles.contains(&"A"));
        assert!(titles.contains(&"C"));
        assert!(!titles.contains(&"B"), "低优先级 URL 的同频道节目应丢弃");
    }

    #[test]
    fn matches_channel_id_equal_to_channel_name() {
        let mut config = Config::default();
        let mut group = crate::config::model::Group {
            id: "g".into(),
            ..crate::config::model::Group::default()
        };
        let channel = crate::config::model::Channel {
            id: "c1".into(),
            name: "CCTV1".into(),
            ..crate::config::model::Channel::default()
        };
        group.channels = vec![channel];
        config.groups.push(group);
        let targets = channel_targets(&config);
        let document = parse(
            r#"<tv><channel id="CCTV1"></channel>
<programme start="20261020080000 +0000" stop="20261020090000 +0000" channel="CCTV1"><title>A</title></programme></tv>"#,
        )
        .expect("解析");
        let result = match_source(&targets, document, &HashMap::new(), "s1", &config);
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].via, "id");
        assert_eq!(result.candidates[0].channel_id, "CCTV1");
    }

    #[test]
    fn source_refresh_due_handles_huge_intervals() {
        let now = 1_700_000_000;
        assert!(!source_refresh_due(0, None, now));
        assert!(source_refresh_due(60, None, now));
        assert!(source_refresh_due(60, Some((now - 60) * 1_000), now));
        assert!(!source_refresh_due(60, Some((now - 59) * 1_000), now));
        assert!(!source_refresh_due(u64::MAX, Some(0), now));
        assert!(!source_refresh_due(u64::MAX, Some(now * 1_000), now));
    }

    #[test]
    fn global_schedule_only_uses_default_sources() {
        let mut source = crate::epg_store::Source {
            enabled: true,
            refresh_secs: 0,
            ..crate::epg_store::Source::default()
        };
        assert!(uses_global_schedule(&source));
        source.refresh_secs = 3_600;
        assert!(!uses_global_schedule(&source), "显式间隔不跟全局 cron");
        source.refresh_secs = 0;
        source.enabled = false;
        assert!(!uses_global_schedule(&source), "停用源不采集");
    }

    #[test]
    fn format_datetime_uses_space_and_offset() {
        assert_eq!(format_datetime(1_700_000_000, 0), "2023-11-14 22:13:20");
        assert_eq!(format_datetime(1_700_000_000, 8), "2023-11-15 06:13:20");
    }

    #[test]
    fn cron_preview_parses_full_expression() {
        // 2023-11-14T22:13:20Z
        let now = 1_700_000_000;
        let next = cron_preview("0 3,5,12 * * *", now, 0, 3).expect("表达式应有效");
        let hours: Vec<i64> = next
            .iter()
            .map(|epoch| epoch.rem_euclid(86_400) / 3_600)
            .collect();
        assert_eq!(hours, vec![3, 5, 12]);
        assert!(cron_preview("bad", now, 0, 1).is_err());
    }

    #[test]
    fn cron_prev_finds_the_last_trigger() {
        let now = 1_700_000_000;
        let prev = cron_prev("0 */4 * * *", now, 0).expect("表达式应有效");
        let next = cron_preview("0 */4 * * *", now, 0, 1).expect("表达式应有效")[0];
        assert!(prev <= now);
        assert_eq!(next - prev, 4 * 3_600, "前后两个四点边界");
        assert_eq!(
            cron_prev("* * * * *", now, 0).unwrap(),
            now.div_euclid(60) * 60
        );
        assert!(cron_prev("bad", now, 0).is_err());
    }

    #[test]
    fn schedule_due_uses_last_trigger_not_next() {
        let now = 1_700_000_000;
        let prev = cron_prev("0 */4 * * *", now, 0).expect("表达式应有效");

        assert!(global_schedule_due("0 */4 * * *", now, 0, prev - 1));
        assert!(!global_schedule_due("0 */4 * * *", now, 0, prev));
        // 非法表达式回退到 4 小时。
        assert!(global_schedule_due("bad", now, 0, now - 4 * 3_600 - 1));
        assert!(!global_schedule_due("bad", now, 0, now - 3_600));
    }

    #[test]
    fn future_and_past_limits_saturate() {
        let mut config = Config::default();
        config.epg.future_days = i64::MAX;
        config.epg.keep_days = i64::MAX;
        let now = 1_700_000_000;
        assert_eq!(future_limit(&config, now), i64::MAX);
        assert!(
            past_limit(&config, now) <= now.saturating_sub(365 * 86_400),
            "极大 keep_days 不能回绕成近期"
        );
    }
}
