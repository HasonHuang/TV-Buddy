//! 配置模型。
//!
//! 键名与默认值对齐目标 v0.8.2（`docs/spec/08-target-spec.md` §11）。
//! 存储是 SQLite 里的 JSON 文档。未建模的段与键落在 `extra`，保存时原样写回，
//! 这样不丢第三方配置。

use std::collections::BTreeMap;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 未建模的段与键。
///
/// 与存储格式一致，直接用 JSON 值承载。保存时原样写回，不丢第三方配置。
pub type Extra = Map<String, Value>;

/// 支持的频道与分组工作模式。
pub const MODE_VALUES: [&str; 6] = [
    "proxy",
    "remux",
    "dash",
    "redirect",
    "rewrite",
    "passthrough",
];

/// 频道模式来源标记的 `extra` 键。
pub const MODE_SOURCE_KEY: &str = "mode_source";
/// 管理员显式设置或清空过模式。
pub const MODE_SOURCE_MANUAL: &str = "manual";

/// 是否为支持的工作模式。
pub fn valid_mode(mode: &str) -> bool {
    MODE_VALUES.contains(&mode)
}

/// 按源默认值决定频道模式。`auto` 按 URL 类型选择。
pub fn mode_for_source(source_mode: &str, dash: bool) -> String {
    match source_mode.trim() {
        "" | "auto" => {
            if dash {
                "dash".to_string()
            } else {
                "proxy".to_string()
            }
        }
        other => other.to_string(),
    }
}

/// 频道模式的来源标记。记录创建时的源模式。
pub fn source_mode_marker(source_mode: &str) -> String {
    match source_mode.trim() {
        "" | "auto" => "sync:auto".to_string(),
        value
            if matches!(
                value,
                "proxy" | "remux" | "dash" | "redirect" | "rewrite" | "passthrough"
            ) =>
        {
            format!("sync:{value}")
        }
        _ => MODE_SOURCE_MANUAL.to_string(),
    }
}

/// URL 是否为 DASH 清单。忽略查询串与片段，扩展名不区分大小写。
pub fn is_dash_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.to_ascii_lowercase().ends_with(".mpd")
}

/// 顶层配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerCfg,
    pub panel: PanelCfg,
    pub cache: CacheCfg,
    /// `[cdn]`——外部 CDN 兜底与被动实测开关（见 `docs/design/06-low-spec-optimization.md` §6）。
    pub cdn: CdnCfg,
    pub auth: AuthCfg,
    pub epg: EpgCfg,
    pub playlist: PlaylistCfg,
    pub share: ShareCfg,
    /// `[subtitle]`——字幕样式与机翻（面板「字幕设置」卡片）。
    pub subtitle: SubtitleCfg,
    pub health: HealthCfg,
    pub stats: StatsCfg,
    /// `[quality]`——可用性校验与测速筛选。
    pub quality: QualityCfg,
    /// `[features]`——面板功能入口开关。只影响侧栏入口，不拦截接口。
    pub features: FeaturesCfg,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<Group>,
    /// 并发令牌。每次保存自增。缺失时为 0。
    pub revision: u64,
    /// 未建模的段与键。
    #[serde(flatten)]
    pub extra: Extra,
}

impl Config {
    /// 按 id 找分组。
    pub fn group(&self, gid: &str) -> Option<&Group> {
        self.groups.iter().find(|group| group.id == gid)
    }

    /// 按 id 找可变分组。
    pub fn group_mut(&mut self, gid: &str) -> Option<&mut Group> {
        self.groups.iter_mut().find(|group| group.id == gid)
    }

    /// 按分组与频道 id 取有效工作模式。
    pub fn effective_mode(&self, gid: &str, cid: &str) -> Option<&str> {
        let group = self.group(gid)?;
        let channel = group.channels.iter().find(|channel| channel.id == cid)?;
        Some(group.effective_mode(channel))
    }

    /// 补齐默认值。
    pub fn normalize(&mut self) {
        if self.cache.disk_path.trim().is_empty() {
            self.cache.disk_path = "./cache".into();
        }
        // 面板提示「留空显示默认首页」。空串不能原样进 `Location`：
        // 客户端会收到 302 但没有跳转目标。这里按默认首页修复。
        if self.server.home_url.trim().is_empty() {
            self.server.home_url = DEFAULT_HOME_URL.into();
        }
        // 旧库可能存了 1..=59 的过期时长。校验要求 0 或 ≥60；加载时先夹到 60，
        // 否则下一次保存会失败。
        if (1..60).contains(&self.cache.gc.max_age_secs) {
            tracing::warn!(
                value = self.cache.gc.max_age_secs,
                "cache.gc.max_age_secs 在 1..=59 之间，按 60 处理"
            );
            self.cache.gc.max_age_secs = 60;
        }
        strip_legacy(
            &mut self.cache.extra,
            &[
                "backend",
                "m3u8_max_entries",
                "segment_max_entries",
                "disk_max_mb",
                "memory_max_mb",
                "segment_cache_max_mb",
            ],
        );
        strip_legacy(
            &mut self.cache.segments.extra,
            &["global_max", "retain_count"],
        );
        strip_legacy(
            &mut self.cache.gc.extra,
            &[
                "enabled",
                "max_disk_mb",
                "interval_secs",
                "scan_limit",
                "disk_budget_ratio",
                "reserve_mb",
                "min_mb",
            ],
        );
        strip_legacy(
            &mut self.cache.ttl.extra,
            &["refresh_ratio", "fallback_mpd_secs"],
        );
        strip_legacy(&mut self.cdn.extra, &["auto_tune", "segment_max_age_secs"]);
        for group in &mut self.groups {
            if !valid_mode(&group.mode) {
                tracing::warn!(
                    group = %group.id,
                    mode = %group.mode,
                    "分组工作模式不支持；按 proxy 修复"
                );
                group.mode = "proxy".to_string();
            }
            for channel in &mut group.channels {
                if channel
                    .mode
                    .as_deref()
                    .is_some_and(|mode| !valid_mode(mode))
                {
                    tracing::warn!(
                        group = %group.id,
                        channel = %channel.id,
                        mode = %channel.mode.as_deref().unwrap_or(""),
                        "频道工作模式不支持；改为继承分组"
                    );
                    channel.mode = None;
                    channel.clear_mode_source();
                }
            }
            if group.origin.trim().is_empty() {
                group.origin = "manual".to_string();
            }
            group.sort_view = crate::sort_view::repair(group.sort_view.take());
            group.same_name = crate::same_name::repair(group.same_name.take());
        }
        for group in &mut self.groups {
            if group
                .quality
                .as_ref()
                .is_some_and(QualityOverride::is_empty)
            {
                group.quality = None;
            }
            for channel in &mut group.channels {
                if channel
                    .quality
                    .as_ref()
                    .is_some_and(QualityOverride::is_empty)
                {
                    channel.quality = None;
                }
            }
        }
        for source in &mut self.playlist.sources {
            source.normalize();
            if source
                .quality
                .as_ref()
                .is_some_and(QualityOverride::is_empty)
            {
                source.quality = None;
            }
        }
        for rule in &mut self.playlist.name_rules {
            rule.normalize();
        }
        for rule in &mut self.playlist.group_matches {
            rule.normalize();
        }
        self.playlist.sync_daily_times =
            normalize_daily_times(std::mem::take(&mut self.playlist.sync_daily_times));
        strip_legacy(&mut self.playlist.extra, &["sync_daily_at"]);
        self.quality.daily_times =
            normalize_daily_times(std::mem::take(&mut self.quality.daily_times));
    }

    /// 管理员全量保存配置时，把真正改过的频道模式标成手工。
    ///
    /// 只比较已有频道。新增频道若自带来源标记则保留；没有标记时，
    /// 显式模式视为管理员输入。同步写入不经过本函数。
    pub fn mark_manual_mode_changes(old: &Config, new: &mut Config) {
        for group in &mut new.groups {
            let old_group = old.group(&group.id);
            for channel in &mut group.channels {
                let old_channel = old_group
                    .and_then(|group| group.channels.iter().find(|old| old.id == channel.id));
                match old_channel {
                    Some(old) => {
                        if old.mode != channel.mode || old.url != channel.url {
                            channel.set_mode_source(MODE_SOURCE_MANUAL);
                        }
                    }
                    None if channel.mode.is_some() && channel.mode_source().is_empty() => {
                        channel.set_mode_source(MODE_SOURCE_MANUAL);
                    }
                    None => {}
                }
            }
        }
    }

    /// `[assets].map`：原始 URL → 本地 HLS 入口。
    pub fn asset_map(&self) -> std::collections::BTreeMap<String, String> {
        let mut out = std::collections::BTreeMap::new();
        let Some(table) = self
            .extra
            .get("assets")
            .and_then(Value::as_object)
            .and_then(|assets| assets.get("map"))
            .and_then(Value::as_object)
        else {
            return out;
        };
        for (url, local) in table {
            if let Some(local) = local.as_str() {
                out.insert(url.clone(), crate::paths::normalize_asset_url(local));
            }
        }
        out
    }

    /// 查本地 HLS 入口。
    ///
    /// 旧 `/assets/*` 值归一化为新 `/static/assets/*` 前缀。
    pub fn asset_local(&self, url: &str) -> Option<String> {
        self.extra
            .get("assets")
            .and_then(Value::as_object)
            .and_then(|assets| assets.get("map"))
            .and_then(Value::as_object)
            .and_then(|map| map.get(url))
            .and_then(Value::as_str)
            .map(crate::paths::normalize_asset_url)
    }

    /// 频道的有效上游代理：频道级优先，其次分组级。
    pub fn proxy_for(&self, gid: &str, cid: &str) -> Option<&ProxyCfg> {
        let group = self.group(gid)?;
        group
            .channels
            .iter()
            .find(|channel| channel.id == cid)
            .and_then(|channel| channel.proxy.as_ref())
            .or(group.proxy.as_ref())
    }

    /// 频道的有效预取配置：频道级 > 分组级 > 全局。
    ///
    /// 与 [`Config::proxy_for`] 同序，但**返回合并后的值**——全局是基线，
    /// 分组/频道只覆盖显式设置过的字段（`docs/design/06-low-spec-optimization.md` §7）。
    pub fn prefetch_for(&self, gid: &str, cid: &str) -> CachePrefetchCfg {
        let mut cfg = self.cache.prefetch.clone();
        let Some(group) = self.group(gid) else {
            return cfg;
        };
        if let Some(over) = group.prefetch.as_ref() {
            cfg.apply(over);
        }
        if let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) {
            if let Some(over) = channel.prefetch.as_ref() {
                cfg.apply(over);
            }
        }
        cfg
    }

    /// 频道是否启用「探测失败下线」。
    ///
    /// 频道级三态优先，缺省继承分组级。只影响订阅清单，不影响播放。
    pub fn offline_on_fail_for(&self, gid: &str, cid: &str) -> bool {
        let Some(group) = self.group(gid) else {
            return false;
        };
        group
            .channels
            .iter()
            .find(|channel| channel.id == cid)
            .and_then(|channel| channel.offline_on_fail)
            .unwrap_or(group.offline_on_fail)
    }
}

/// 从 `extra` 删除旧键。迁移后不再有读者，保存时不再写回。
fn strip_legacy(extra: &mut Extra, keys: &[&str]) {
    for key in keys {
        extra.remove(*key);
    }
}

/// 默认首页。`server.home_url` 留空时使用。
pub const DEFAULT_HOME_URL: &str = "/page/panel";

/// `[server]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerCfg {
    pub bind: String,
    pub not_found_url: String,
    pub error_url: String,
    pub home_url: String,
    pub m3u_header_lines: Vec<String>,
    pub timezone_offset_hours: i32,
    pub catchup_tpl: String,
    pub log_level: String,
    pub trust_proxy: Vec<String>,
    /// 低配模式开关。目标只在 `/api/panel/status` 回显，本实现同此。
    pub low_resource_mode: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            bind: "[::]:9900".into(),
            not_found_url: "https://material.yang-1989.eu.org/v/404.mp4".into(),
            error_url: "https://material.yang-1989.eu.org/v/mistake.mp4".into(),
            home_url: DEFAULT_HOME_URL.into(),
            m3u_header_lines: Vec::new(),
            timezone_offset_hours: 8,
            catchup_tpl: "guonei".into(),
            log_level: "info".into(),
            trust_proxy: Vec::new(),
            low_resource_mode: false,
            extra: Extra::new(),
        }
    }
}

/// `[features]`——面板功能入口开关。
///
/// 关掉某项后，侧栏不再显示该分区，相关接口返回 `403`。
/// 语义与部署规格无关：高配与低配行为一致。
/// 节目指南与频道热度不在这里，分别由 `[epg].enabled` 与 `[stats].enabled` 控制。
/// 核心分区（概览、缓存、分组、设置、安全、日志）没有开关，始终显示。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FeaturesCfg {
    /// 定时录制。
    pub recording: bool,
    /// 回看管理。
    pub livestream: bool,
    /// 台标管理。
    pub logo: bool,
    /// 订阅聚合。
    pub playlist: bool,
    /// 视频素材。
    pub assets: bool,
    /// 用户与设备。
    pub users: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for FeaturesCfg {
    fn default() -> Self {
        Self {
            recording: true,
            livestream: true,
            logo: true,
            playlist: true,
            assets: true,
            users: true,
            extra: Extra::new(),
        }
    }
}

/// `[panel]`。
///
/// 账号不再存在这里。用户、角色与令牌在 `<cache>/users.db`，
/// 见 `docs/design/09-users-and-devices.md`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelCfg {
    pub enabled: bool,
    pub session_ttl: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for PanelCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            session_ttl: 86400,
            extra: Extra::new(),
        }
    }
}

/// `[cdn]`——外部 CDN 侧兜底。
///
/// 默认全关：`enabled=false` 时使用默认响应头与状态码，
/// 便于先配 CDN 面板再逐项打开（`docs/design/06-low-spec-optimization.md` §6）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CdnCfg {
    /// 总开关。
    pub enabled: bool,
    /// 命中路径（二次请求）也标 `public`，供只能「遵循源站头」的 CDN 共享缓存。
    pub shared_cache_hits: bool,
    /// 空体加 `no-store`；强制 TTL 时会被 CDN 忽略，此时用 [`CdnCfg::empty_status`]。
    pub dont_cache_empty: bool,
    /// 上游失败时改用的状态码（默认 `502`），避免「200 + 空体」被缓存一个周期。
    pub empty_status: u16,
    /// 固定对外基址；`None` 时仍按 `X-Forwarded-Proto` + `Host` 推导。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_base: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CdnCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            shared_cache_hits: false,
            dont_cache_empty: false,
            empty_status: 502,
            public_base: None,
            extra: Extra::new(),
        }
    }
}

/// `[cache]`——磁盘缓存。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheCfg {
    pub disk_path: String,
    /// 磁盘缓存总上限（MB），包含正文与索引；`0` = 自动。
    pub limit_mb: u64,
    /// 被动采样开关；关闭后沿用上次实测，不冻结上限。
    pub auto_tune: bool,
    pub prefetch: CachePrefetchCfg,
    pub segments: CacheSegmentsCfg,
    /// `[cache.gc]`——磁盘回收；补「切片只写不删」的洞。
    pub gc: CacheGcCfg,
    pub ttl: CacheTtlCfg,
    pub dash: CacheDashCfg,
    pub remux: CacheRemuxCfg,
    pub disguise: DisguiseCfg,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CacheCfg {
    fn default() -> Self {
        Self {
            disk_path: "./cache".into(),
            limit_mb: 0,
            auto_tune: true,
            prefetch: CachePrefetchCfg::default(),
            segments: CacheSegmentsCfg::default(),
            gc: CacheGcCfg::default(),
            ttl: CacheTtlCfg::default(),
            dash: CacheDashCfg::default(),
            remux: CacheRemuxCfg::default(),
            disguise: DisguiseCfg::default(),
            extra: Extra::new(),
        }
    }
}

/// `[cache.prefetch]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CachePrefetchCfg {
    pub enabled: bool,
    pub concurrency: u32,
    pub timeout: u64,
    pub prefetch_limit: u64,
    pub skip_tail: u64,
    pub mpd_readahead: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CachePrefetchCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            concurrency: 4,
            timeout: 10,
            prefetch_limit: 0,
            skip_tail: 1,
            mpd_readahead: 1,
            extra: Extra::new(),
        }
    }
}

impl CachePrefetchCfg {
    /// 叠加分组/频道级覆盖；`None` 字段保持基线值。
    pub fn apply(&mut self, over: &PrefetchOverrideCfg) {
        if let Some(enabled) = over.enabled {
            self.enabled = enabled;
        }
        if let Some(limit) = over.prefetch_limit {
            self.prefetch_limit = limit;
        }
        if let Some(concurrency) = over.concurrency {
            self.concurrency = concurrency;
        }
    }
}

/// `[[groups.prefetch]]` / `[[groups.channels.prefetch]]`——预取的三态覆盖。
///
/// 三态：未设置（`None`，继承上层）/ 显式开 / 显式关。全字段 `Option`，
/// 未设置时不序列化，因此「跟随全局」的分组写回配置不产生噪音。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefetchOverrideCfg {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// 目标只保留最近的 N 片；`0` 表示不限。
    #[serde(alias = "limit", skip_serializing_if = "Option::is_none")]
    pub prefetch_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `[cache.segments]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheSegmentsCfg {
    pub per_channel_max: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CacheSegmentsCfg {
    fn default() -> Self {
        Self {
            per_channel_max: 0,
            extra: Extra::new(),
        }
    }
}

/// `[cache.gc]`——磁盘回收。
///
/// 切片正文只写不删；1 GB 盘必须靠这里回收
/// （`docs/design/06-low-spec-optimization.md` §6）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheGcCfg {
    /// 超过该时长的文件直接删（秒）。
    pub max_age_secs: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CacheGcCfg {
    fn default() -> Self {
        Self {
            max_age_secs: 1_800,
            extra: Extra::new(),
        }
    }
}

/// `[cache.ttl]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheTtlCfg {
    pub sub_url_secs: u64,
    pub segment_secs: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CacheTtlCfg {
    fn default() -> Self {
        Self {
            sub_url_secs: 1_800,
            segment_secs: 0,
            extra: Extra::new(),
        }
    }
}

/// `[cache.dash]`——目标 DASH 会话调参。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheDashCfg {
    pub mpd_refresh_min_secs: f64,
    pub mpd_refresh_max_secs: f64,
    pub mpd_timeout_secs: u64,
    pub segment_timeout_secs: u64,
    pub fetch_concurrency: u32,
    pub ondemand_idle_secs: u64,
    pub mpd_body_dedup: bool,
    pub whole_file_serve: String,
    pub whole_file_budget_mb: u64,
    pub obfuscate_filenames: bool,
    pub playlist_min_secs: f64,
    pub retain_min_secs: f64,
    pub fetch_extra_segments: u64,
    /// 快速起播窗口。目标 v0.8.2 无可观测语义；保留字段以兼容配置回写。
    pub fast_start_secs: f64,
    pub start_time_offset_secs: f64,
    /// 直播清单发布延迟；>0 时按切片时长向上取整压后末端。
    pub publish_delay_secs: f64,
    pub continuous_tail_min_ratio: f64,
    pub retry_max: u32,
    pub retry_initial_ms: u64,
    pub retry_backoff: f64,
    pub retry_max_ms: u64,
    pub min_request_interval_ms: u64,
    pub playlist_stall_secs: u64,
    pub watchdog_tick_secs: u64,
    pub watchdog_stall_secs: u64,
    pub watchdog_rebuild_max: u32,
    pub watchdog_cooldown_secs: u64,
    pub watchdog_rebuild_stagger_ms: u64,
    pub session_max_lifetime_secs: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CacheDashCfg {
    fn default() -> Self {
        Self {
            mpd_refresh_min_secs: 4.0,
            mpd_refresh_max_secs: 12.0,
            mpd_timeout_secs: 10,
            segment_timeout_secs: 8,
            fetch_concurrency: 20,
            ondemand_idle_secs: 60,
            mpd_body_dedup: true,
            whole_file_serve: "auto".into(),
            whole_file_budget_mb: 0,
            obfuscate_filenames: true,
            playlist_min_secs: 30.0,
            retain_min_secs: 90.0,
            fetch_extra_segments: 2,
            fast_start_secs: 12.0,
            start_time_offset_secs: 15.0,
            publish_delay_secs: 0.0,
            continuous_tail_min_ratio: 0.6,
            retry_max: 8,
            retry_initial_ms: 200,
            retry_backoff: 2.0,
            retry_max_ms: 2_000,
            min_request_interval_ms: 80,
            playlist_stall_secs: 0,
            watchdog_tick_secs: 15,
            watchdog_stall_secs: 45,
            watchdog_rebuild_max: 5,
            watchdog_cooldown_secs: 3_600,
            watchdog_rebuild_stagger_ms: 300,
            session_max_lifetime_secs: 0,
            extra: Extra::new(),
        }
    }
}

/// `[cache.remux]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheRemuxCfg {
    pub target_duration_secs: f64,
    pub window_segments: u64,
    pub publish_delay_segments: u64,
    pub reconnect_backoff_ms: Vec<u64>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for CacheRemuxCfg {
    fn default() -> Self {
        Self {
            target_duration_secs: 5.0,
            window_segments: 6,
            publish_delay_segments: 2,
            reconnect_backoff_ms: vec![200, 1_000, 2_000],
            extra: Extra::new(),
        }
    }
}

/// `[cache.disguise]`——切片伪装（S-DIS-*）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DisguiseCfg {
    pub enabled: bool,
    pub formats: Vec<String>,
    pub subtitle: bool,
    pub playlist: bool,
    pub master: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for DisguiseCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            formats: ["jpg", "png", "gif", "bmp", "webp"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            subtitle: false,
            playlist: true,
            master: false,
            extra: Extra::new(),
        }
    }
}

/// `[subtitle]`——字幕样式与机翻。
///
/// 形状对齐目标 v0.8.2 的 `GET /panel/api/config`（默认值取自该抓包）。面板「系统设置 →
/// 字幕设置」按这段做字段级表单，所以必须建模：不建模时它落在 `extra` 里，新配置读不到默认值。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleCfg {
    /// 播放侧兼容模式。目标有该键，行为未测出（D19）。
    pub compat_mode: String,
    /// 播放侧字幕 UA 关键字。同上，未测出行为。
    pub srt_ua_keywords: Vec<String>,
    pub style: SubtitleStyleCfg,
    pub translate: SubtitleTranslateCfg,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for SubtitleCfg {
    fn default() -> Self {
        Self {
            compat_mode: "auto".into(),
            srt_ua_keywords: vec![
                "ijkplayer".into(),
                "ijkmediaplayer".into(),
                "tv.danmaku.ijk".into(),
            ],
            style: SubtitleStyleCfg::default(),
            translate: SubtitleTranslateCfg::default(),
            extra: Extra::new(),
        }
    }
}

/// `[subtitle.style]`。字段与目标一致；**样式注入尚未实现**（见 `PROGRESS.md` §2.3）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleStyleCfg {
    pub enabled: bool,
    /// 空串 = 跟随播放器默认。
    pub color: String,
    /// 百分比字符串，例如 `"80%"`。
    pub font_size: String,
    pub bold: bool,
    /// 0–100，越大越靠下。
    pub position: u32,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for SubtitleStyleCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            color: String::new(),
            font_size: "80%".into(),
            bold: false,
            position: 90,
            extra: Extra::new(),
        }
    }
}

/// `[subtitle.translate]`。机翻由 `src/http/routes/media.rs` 消费。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleTranslateCfg {
    pub enabled: bool,
    /// MTranServer 基址；留空则用内置免费机翻。
    pub url: String,
    /// 目标抓包里出现过 `mtran_token` 别名。
    #[serde(alias = "mtran_token")]
    pub token: String,
    pub source: String,
    /// 主目标语言。
    pub target: String,
    /// 多目标语言；空时回落到 `target`。
    pub targets: Vec<String>,
    /// `true` 时译文在上。
    pub translation_first: bool,
    pub bilingual: bool,
    pub set_default: bool,
    pub timeout_ms: u64,
    #[serde(alias = "mtran_batch")]
    pub batch: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for SubtitleTranslateCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            token: String::new(),
            source: "auto".into(),
            target: "zh-cn".into(),
            targets: Vec::new(),
            translation_first: true,
            bilingual: true,
            set_default: true,
            timeout_ms: 1500,
            batch: 40,
            extra: Extra::new(),
        }
    }
}

/// `[auth]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthCfg {
    /// 播放凭证。默认开启。
    pub token_enabled: bool,
    pub token_ttl_hours: u64,
    pub token_failure_url: String,
    /// 切片路径签名开关。只在 [`AuthCfg::token_enabled`] 为真时生效。
    ///
    /// 开启后清单里的切片地址带 `l/<exp>/<sig>` 前缀。同一时间窗内
    /// 所有用户拿到相同地址，CDN 可以共享缓存。
    pub slice_sign_enabled: bool,
    /// 签名时间窗（秒）。窗口越短，撤销越快，缓存复用越低。
    pub slice_sign_window_secs: u64,
    /// 签名密钥（十六进制）。留空时保存配置会自动生成 32 字节。
    pub slice_sign_secret: String,
    /// 导入 M3U 时忽略 `tvg-id`，每个新频道取随机 id（`r-<8hex>`）。
    ///
    /// 目标开启后已有频道与切片前缀不变（F-010 §4），所以它只影响新导入的频道。
    pub random_id_enabled: bool,
    /// IP 限流、播放会话上限与封禁。默认开启。
    pub ip_guard_enabled: bool,
    /// IP 统计保留天数。超过该时长没有活动的地址从列表移除。
    ///
    /// `0` = 不按时间清理。默认 7 天。封禁中的地址始终保留。
    pub ip_stats_ttl_days: u64,
    /// 每 IP 并发播放会话上限；`0` = 不限。
    ///
    /// 语义自定（F-010 未观测到目标行为）：会话 = `(IP, 频道)`，超出时踢掉最久未用的那路。
    /// 只在 [`AuthCfg::ip_guard_enabled`] 为真时生效。
    pub max_sessions_per_ip: u32,
    /// 播放会话空闲超时（秒）。超过该时长没有播放请求即释放会话。
    ///
    /// 只在 [`AuthCfg::ip_guard_enabled`] 为真时生效。
    pub session_ttl_secs: u64,
    pub limit_url: String,
    pub ban_url: String,
    /// 白名单（精确地址 / IPv4 CIDR / `*`）。命中后豁免封禁与并发会话上限。
    ///
    /// 只在 [`AuthCfg::ip_guard_enabled`] 为真时生效。语义自定（F-010）：
    /// 目标键面里有它，但豁免规则在目标上未观测到行为。
    pub whitelist: Vec<String>,
    /// 登录失败统计窗口（秒）。默认 10 分钟。
    pub auth_fail_window_secs: u64,
    /// 窗口内免费失败次数。默认 3 次。
    pub auth_fail_free_per_window: u64,
    /// 超出免费次数后，再累计多少次触发锁定。默认 2 次。
    ///
    /// 默认阈值 = `3 + 2`，即 10 分钟内第 5 次失败后锁定。目标默认 `15 + 6`；
    /// 这里收紧，避免 60 秒窗口内每分钟约 21 次的爆破速率。
    pub auth_fail_ban_threshold: u64,
    /// 首次锁定秒数。默认 10 分钟。
    ///
    /// 目标首次锁实测固定 ~300s（`auth_fail_ban_duration_secs` 改小也不变）；
    /// 这里取 600s 作为安全默认值。目标文件里没有这个键名。
    pub auth_fail_lock_secs: u64,
    // --- 限流、违规与升级封禁：语义自定（F-010 未观测到目标行为） ---
    // 只计播放入口请求，不计切片。全部只在 `ip_guard_enabled` 为真时生效。
    /// 一级（持续）限流窗口（秒）。
    pub l1_window_secs: u64,
    /// 一级窗口次数上限；`0` = 关闭该级。
    pub l1_limit: u64,
    /// 二级（突发）限流窗口（秒）。
    pub l2_window_secs: u64,
    /// 二级窗口次数上限；`0` = 关闭该级。
    pub l2_limit: u64,
    /// 超限后的冷却秒数。冷却期内返回 `429` + `Retry-After`。
    pub cooldown_secs: u64,
    /// 违规统计窗口（秒）。
    pub violation_window_secs: u64,
    /// 违规衰减（秒）：每满一个周期，最旧的一条违规失效。
    pub violation_decay_secs: u64,
    /// 有效违规多少次升级为封禁。
    pub ban_threshold: u64,
    /// 违规升级为封禁时的时长（秒）。面板手动封禁仍用接口入参。
    pub ban_duration_secs: u64,
    /// 第 2 次登录锁的时长（秒）。
    pub auth_fail_ban_duration_secs: u64,
    /// 第 3 次及以后登录锁的时长（秒）。
    pub auth_fail_ban_repeat_duration_secs: u64,
    /// 登录锁升级统计窗口（秒）。超出窗口后重新按第 1 次计。
    pub auth_fail_ban_escalate_window_secs: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for AuthCfg {
    fn default() -> Self {
        Self {
            token_enabled: true,
            token_ttl_hours: 24,
            token_failure_url: "https://material.yang-1989.eu.org/v/Failure.mp4".into(),
            slice_sign_enabled: true,
            slice_sign_window_secs: 300,
            slice_sign_secret: String::new(),
            random_id_enabled: false,
            ip_guard_enabled: true,
            ip_stats_ttl_days: 7,
            max_sessions_per_ip: 1,
            session_ttl_secs: 30,
            limit_url: "https://material.yang-1989.eu.org/v/limit.mp4".into(),
            ban_url: "https://material.yang-1989.eu.org/v/Ban.mp4".into(),
            whitelist: Vec::new(),
            auth_fail_window_secs: 600,
            auth_fail_free_per_window: 3,
            auth_fail_ban_threshold: 2,
            auth_fail_lock_secs: 600,
            l1_window_secs: 30,
            l1_limit: 30,
            l2_window_secs: 30,
            l2_limit: 8,
            cooldown_secs: 3,
            violation_window_secs: 300,
            violation_decay_secs: 1800,
            ban_threshold: 3,
            ban_duration_secs: 2_592_000,
            auth_fail_ban_duration_secs: 3_600,
            auth_fail_ban_repeat_duration_secs: 2_592_000,
            auth_fail_ban_escalate_window_secs: 86_400,
            extra: Extra::new(),
        }
    }
}

/// `[health]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthCfg {
    pub enabled: bool,
    pub interval_secs: u64,
    pub timeout_secs: u64,
    pub concurrency: u32,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for HealthCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 300,
            timeout_secs: 10,
            concurrency: 3,
            extra: Extra::new(),
        }
    }
}

/// `[stats]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsCfg {
    pub enabled: bool,
    pub online_window_secs: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for StatsCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            online_window_secs: 90,
            extra: Extra::new(),
        }
    }
}

/// `[quality]`——可用性校验与测速筛选。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityCfg {
    pub enabled: bool,
    /// `reachability` / `playlist` / `speed` / `full`。
    pub probe_mode: String,
    /// `interval`、`cron` 或 `daily`。
    pub schedule: String,
    /// 每天固定时间点，`HH:MM`，服务器本地时区。按时间升序。
    #[serde(default = "default_global_daily_times")]
    pub daily_times: Vec<String>,
    /// 周期小时数。1–8760。
    pub interval_hours: u64,
    /// 5 段 cron 表达式。
    pub cron: String,
    /// 安全阀开关。
    pub guard_enabled: bool,
    /// 将移出数 / 完成判定数。
    pub max_remove_ratio: f64,
    /// 小于该数量不触发安全阀。
    pub min_remove_count: u64,
    /// 非准入结果保留天数。0 表示不自动清理。
    pub result_retention_days: u64,
    /// 单轮墙钟上限（秒）。门控与周期/手动校验共用。0 表示不限制。
    pub gate_time_budget_secs: u64,
    pub timeout_secs: u64,
    pub concurrency: u32,
    /// 同时处理的槽任务数。默认 2，范围 1–32。
    pub worker_count: u32,
    /// 队列回滚开关。默认开启队列准入。
    pub queue_enabled: bool,
    /// 测量缓存开关。默认 true。
    pub probe_cache_enabled: bool,
    /// 正缓存窗口（秒）。0 表示关闭。
    pub probe_cache_ttl_secs: u64,
    /// 缓存 LRU 条目上限。
    pub probe_cache_max_entries: usize,
    pub speed_timeout_secs: u64,
    /// 启用 ffprobe 分辨率识别。只在完整档生效。
    pub ffprobe: bool,
    /// 单次 ffprobe 进程超时（秒）。1–30。超时后分辨率保持未知。
    pub ffprobe_timeout_secs: u64,
    /// ffprobe 子进程并发数。1–4。超过上限时排队，等待超时只跳过本次识别。
    pub probe_concurrency: u32,
    /// 单轮 ffprobe 尝试上限。0 表示不限。失败的尝试也计数。
    pub max_ffprobe_per_run: u64,
    /// 达到该速率才运行 ffprobe。低于门槛时用兜底速率判定。
    pub ffprobe_min_speed_mib: f64,
    /// 送给 ffprobe 的最大字节数（KB）。64–2048。字节经标准输入传入。
    pub ffprobe_sample_kb: u64,
    pub sample_bytes_kb: u64,
    pub sample_secs: f64,
    pub sample_segments: u32,
    pub max_playlist_kb: u64,
    pub budget_mb_per_run: u64,
    pub max_channels_per_run: u64,
    pub stale_keep_secs: u64,
    /// 已废弃；保留字段以兼容旧配置。质量参与只看全局开关与免检。
    pub probe_passthrough: bool,
    pub rules: QualityRules,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for QualityCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            probe_mode: "reachability".into(),
            schedule: "interval".into(),
            daily_times: default_global_daily_times(),
            interval_hours: 6,
            cron: "0 */6 * * *".into(),
            guard_enabled: true,
            max_remove_ratio: 0.5,
            min_remove_count: 10,
            result_retention_days: 7,
            gate_time_budget_secs: 0,
            timeout_secs: 20,
            concurrency: 2,
            worker_count: 2,
            queue_enabled: true,
            probe_cache_enabled: true,
            probe_cache_ttl_secs: 120,
            probe_cache_max_entries: 2048,
            speed_timeout_secs: 10,
            ffprobe: false,
            ffprobe_timeout_secs: 5,
            probe_concurrency: 1,
            max_ffprobe_per_run: 32,
            ffprobe_min_speed_mib: 0.5,
            ffprobe_sample_kb: 512,
            sample_bytes_kb: 8192,
            sample_secs: 5.0,
            sample_segments: 3,
            max_playlist_kb: 2048,
            budget_mb_per_run: 0,
            max_channels_per_run: 0,
            stale_keep_secs: 0,
            probe_passthrough: false,
            rules: QualityRules::default(),
            extra: Extra::new(),
        }
    }
}

/// 质量判定阈值与动作。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityRules {
    pub min_speed_mib: f64,
    /// 分辨率未知或映射未命中时的速率。0 表示使用 `min_speed_mib`。
    pub fallback_speed_mib: f64,
    pub max_delay_ms: u64,
    pub min_resolution: String,
    pub max_resolution: String,
    pub resolution_speed_map: BTreeMap<String, f64>,
    pub host_cache: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for QualityRules {
    fn default() -> Self {
        Self {
            min_speed_mib: 0.0,
            fallback_speed_mib: 0.0,
            max_delay_ms: 0,
            min_resolution: String::new(),
            max_resolution: String::new(),
            resolution_speed_map: BTreeMap::new(),
            host_cache: false,
            extra: Extra::new(),
        }
    }
}

/// 源、分组、频道的质量规则覆盖。未写的字段继承上一层。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityOverride {
    pub enabled: Option<bool>,
    pub min_speed_mib: Option<f64>,
    pub fallback_speed_mib: Option<f64>,
    pub max_delay_ms: Option<u64>,
    pub min_resolution: Option<String>,
    pub max_resolution: Option<String>,
    pub resolution_speed_map: Option<BTreeMap<String, f64>>,
    pub host_cache: Option<bool>,
    pub stale_keep_secs: Option<u64>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// 上游代理覆盖（分组或频道级）。
///
/// 证据：S-GAP-05、F-010 §3.2。目标字段为
/// `proxy{kind,addr,username,password}`；`addr` 通常不带协议前缀。
/// `kind` 见 `http`/`https`/`socks5`/`socks5h`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProxyCfg {
    pub kind: String,
    pub addr: String,
    #[serde(rename = "username")]
    pub user: Option<String>,
    #[serde(rename = "password")]
    pub pass: Option<String>,
}

impl Default for ProxyCfg {
    fn default() -> Self {
        Self {
            kind: "http".into(),
            addr: String::new(),
            user: None,
            pass: None,
        }
    }
}

impl ProxyCfg {
    /// 构造 reqwest 可接受的代理 URL。
    ///
    /// 目标允许 `addr` 省略协议：`kind` 决定协议，`addr` 只写 `host:port`。
    pub fn url(&self) -> Option<String> {
        let addr = self.addr.trim();
        if addr.is_empty() {
            return None;
        }
        if addr.contains("://") {
            return Some(addr.to_string());
        }
        let kind = self.kind.trim().to_ascii_lowercase();
        let scheme = match kind.as_str() {
            "" | "http" => "http",
            "https" => "https",
            "socks4" => "socks4",
            "socks4a" => "socks4a",
            "socks5" => "socks5",
            "socks5h" => "socks5h",
            other => {
                tracing::warn!(kind = other, "未知代理类型；按 http 处理");
                "http"
            }
        };
        Some(format!("{scheme}://{addr}"))
    }

    /// 代理认证用户名；空字符串按未配置处理。
    pub fn username(&self) -> Option<&str> {
        self.user
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    /// 代理认证密码。
    pub fn password(&self) -> Option<&str> {
        self.pass.as_deref()
    }
}

/// 分组同名频道规则。只在订阅输出时派生，不修改基础频道数组。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SameNamePolicy {
    /// `base` / `speed` / `resolution`。空值与非 `base` 的默认值共用。
    #[serde(skip_serializing_if = "is_base_order")]
    pub order: String,
    /// 每个同名频道最多进入订阅的数量。`0` 表示不限。
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub limit: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<SameNameOverride>,
}

/// 按频道名键覆盖分组默认规则。缺省字段继承默认。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SameNameOverride {
    pub key: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl SameNamePolicy {
    pub fn is_empty(&self) -> bool {
        self.order == "base" && self.limit == 0 && self.overrides.is_empty()
    }
}

/// 分组排序视图。只存名称项与区，频道顺序按名称在读取时派生。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SortView {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<SortViewItem>,
}

/// 一个排序视图项。`key` 是匹配键，`name` 是显示名。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SortViewItem {
    pub key: String,
    pub name: String,
    /// `top`（默认）或 `bottom`。
    #[serde(skip_serializing_if = "is_top_zone")]
    pub zone: String,
}

impl Default for SortViewItem {
    fn default() -> Self {
        Self {
            key: String::new(),
            name: String::new(),
            zone: "top".into(),
        }
    }
}

/// `[[groups]]`——工作模式属于分组（S-MODE-02）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Group {
    pub id: String,
    pub name: String,
    /// `proxy` / `remux` / `dash` / `redirect` / `rewrite` / `passthrough`。
    pub mode: String,
    /// `public` / `archived`。
    pub access: String,
    /// `hls` / `mpd`。
    pub format: String,
    pub remux_container: String,
    pub mpd_keep_seconds: u64,
    pub redirect_ttl: u64,
    pub redirect_mode: String,
    pub headers: Vec<Value>,
    /// 分组级上游代理；频道级优先。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyCfg>,
    /// 分组级预取覆盖；缺省继承全局。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefetch: Option<PrefetchOverrideCfg>,
    /// 探测失败下线。开启后，组内探测失败的频道不进订阅。
    ///
    /// 频道级 `offline_on_fail` 优先。默认关闭。
    pub offline_on_fail: bool,
    /// 分组级质量规则覆盖。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityOverride>,
    /// `manual` 或 `sync`。手工分组不写该键。
    #[serde(skip_serializing_if = "is_manual")]
    pub origin: String,
    /// 创建该分组的源 id。只用于显示与清理，不表示独占。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_id: String,
    /// 上游原分组名。同源内匹配用。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_group: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<Channel>,
    /// 分组排序视图；缺省表示按基础数组顺序输出。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_view: Option<SortView>,
    /// 同名频道上限与排序规则；缺省表示不限制、保持原顺序。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub same_name: Option<SameNamePolicy>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for Group {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            mode: "proxy".into(),
            access: "public".into(),
            format: "hls".into(),
            remux_container: "auto".into(),
            mpd_keep_seconds: 0,
            redirect_ttl: 0,
            redirect_mode: "direct".into(),
            headers: Vec::new(),
            proxy: None,
            prefetch: None,
            offline_on_fail: false,
            quality: None,
            origin: "manual".into(),
            source_id: String::new(),
            source_group: String::new(),
            channels: Vec::new(),
            sort_view: None,
            same_name: None,
            extra: Extra::new(),
        }
    }
}

/// `[[groups.channels]]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Channel {
    pub id: String,
    pub name: String,
    /// 上游 `#EXTINF` 原名。名称规则、EPG 匹配与防回流键使用。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_name: String,
    pub url: String,
    /// 频道级工作模式；缺省表示继承分组。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub headers: Vec<Value>,
    /// 频道级上游代理；覆盖分组级。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyCfg>,
    /// 频道级预取覆盖；覆盖分组级与全局。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefetch: Option<PrefetchOverrideCfg>,
    /// 探测失败下线。缺省继承分组级。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_on_fail: Option<bool>,
    /// 频道级质量规则覆盖。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityOverride>,
    pub selected_tracks: Vec<String>,
    pub dash_mode: String,
    pub livestream: bool,
    pub timeshift_hours: u32,
    pub timeshift_max_gb: u64,
    pub timeshift_offset_secs: u64,
    pub dash_timeshift: bool,
    pub dash_timeshift_hours: u32,
    pub dash_timeshift_max_gb: u64,
    pub dash_timeshift_offset_secs: u64,
    pub resolver_catchup: bool,
    pub catchup_days: u32,
    pub url_pool_size: u32,
    /// 来源 id。空值表示手工频道。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_id: String,
    /// 源内稳定键。同源内匹配用。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_key: String,
    /// 跟随上游字段。默认 true，为 true 时不写该键。
    #[serde(skip_serializing_if = "is_true")]
    pub sync_follow: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            source_name: String::new(),
            url: String::new(),
            mode: None,
            headers: Vec::new(),
            proxy: None,
            prefetch: None,
            offline_on_fail: None,
            quality: None,
            selected_tracks: Vec::new(),
            dash_mode: "continuous".into(),
            livestream: false,
            timeshift_hours: 4,
            timeshift_max_gb: 0,
            timeshift_offset_secs: 60,
            dash_timeshift: false,
            dash_timeshift_hours: 4,
            dash_timeshift_max_gb: 0,
            dash_timeshift_offset_secs: 60,
            resolver_catchup: false,
            catchup_days: 7,
            url_pool_size: 1,
            source_id: String::new(),
            source_key: String::new(),
            sync_follow: true,
            extra: Extra::new(),
        }
    }
}

impl Group {
    /// 频道有效工作模式：频道显式值优先，否则用分组默认值。
    pub fn effective_mode<'a>(&'a self, channel: &'a Channel) -> &'a str {
        channel.mode.as_deref().unwrap_or(self.mode.as_str())
    }
}

impl Channel {
    /// 当前模式来自哪里。空串表示没有标记。
    pub fn mode_source(&self) -> &str {
        self.extra
            .get(MODE_SOURCE_KEY)
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// 写入模式来源标记。
    pub fn set_mode_source(&mut self, value: &str) {
        self.extra.insert(
            MODE_SOURCE_KEY.to_string(),
            Value::String(value.to_string()),
        );
    }

    /// 删除模式来源标记。
    pub fn clear_mode_source(&mut self) {
        self.extra.remove(MODE_SOURCE_KEY);
    }
}

/// `[epg]`——节目单（S-EP-05、F-008）。
///
/// 默认开启，与参考实现的 EPG 页面默认可见一致。关闭后不建采集任务，
/// 面板仍显示「节目指南」入口，源、绑定与规则照常管理。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EpgCfg {
    /// 总开关。控制采集任务与浏览接口；不控制侧栏入口。
    pub enabled: bool,
    pub cron: String,
    pub public_viewer_enabled: bool,
    pub keep_days: i64,
    pub future_days: i64,
    pub keep_yesterday: bool,
    pub match_by_name: bool,
    pub allow_scripts: bool,
    pub python_bin: Option<String>,
    pub script_timeout_secs: u64,
    pub record_pad_before_secs: u64,
    pub record_pad_after_secs: u64,
    /// 本地频道名到 EPG 频道名的别名映射。用于订阅频道等不能改频道字段的场景。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for EpgCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            cron: "0 */4 * * *".into(),
            public_viewer_enabled: true,
            keep_days: 3,
            future_days: 1,
            keep_yesterday: true,
            match_by_name: true,
            allow_scripts: true,
            python_bin: None,
            script_timeout_secs: 300,
            record_pad_before_secs: 60,
            record_pad_after_secs: 180,
            aliases: BTreeMap::new(),
            extra: Extra::new(),
        }
    }
}

/// `[playlist]`——订阅聚合（F-013 §5）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaylistCfg {
    /// 聚合源缓存时长（秒）。
    pub merge_ttl_secs: u64,
    /// `top` 或 `bottom`。
    pub merge_position: String,
    pub global_exclude: Vec<String>,
    /// 全局频道改名规则。源级未命中时按序首条命中。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub name_rules: Vec<NameRule>,
    /// 全局频道匹配规则。按顺序首条命中生效。空列表仍写出。
    pub group_matches: Vec<GroupMatchRule>,
    /// 自动同步总开关。手动触发不受限。
    pub sync_enabled: bool,
    /// 全局默认调度：`interval` 或 `daily`。
    pub sync_schedule: String,
    pub sync_interval_secs: u64,
    /// 每天固定时间点，`HH:MM`，服务器本地时区。按时间升序。
    #[serde(default = "default_global_daily_times")]
    pub sync_daily_times: Vec<String>,
    /// 允许空清单清空内容。关闭时 0 条硬拦截。
    pub sync_allow_empty: bool,
    /// 移除比例达到该值时标红。只影响显示。
    pub sync_warn_removal_ratio: f64,
    /// 单源频道上限。超出不改配置。
    pub sync_max_channels: u64,
    /// 总频道数警告阈值。
    pub sync_total_warn: u64,
    /// 同步并发。低配默认 1。
    pub sync_concurrency: u64,
    /// 单次抓取超时（秒）。
    pub sync_fetch_timeout_secs: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<PlaylistSource>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for PlaylistCfg {
    fn default() -> Self {
        Self {
            merge_ttl_secs: 300,
            merge_position: "bottom".into(),
            global_exclude: Vec::new(),
            name_rules: Vec::new(),
            group_matches: Vec::new(),
            sync_enabled: true,
            sync_schedule: "interval".into(),
            sync_interval_secs: 21600,
            sync_daily_times: default_global_daily_times(),
            sync_allow_empty: false,
            sync_warn_removal_ratio: 0.2,
            sync_max_channels: 20000,
            sync_total_warn: 5000,
            sync_concurrency: 1,
            sync_fetch_timeout_secs: 25,
            sources: Vec::new(),
            extra: Extra::new(),
        }
    }
}

fn default_global_daily_times() -> Vec<String> {
    vec!["03:30".to_string()]
}

/// 清理每天时间：trim、去空、排序、去重。格式由校验拒绝。
pub fn normalize_daily_times(times: Vec<String>) -> Vec<String> {
    let mut times: Vec<String> = times
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    times.sort();
    times.dedup();
    times
}

/// 清理质量三态映射：trim、删除空键与控制字符键、按键序确定性去重。
fn normalize_toggle_map(map: BTreeMap<String, bool>) -> BTreeMap<String, bool> {
    map.into_iter()
        .filter_map(|(key, value)| {
            let key = key.trim();
            if key.is_empty() || key.chars().any(char::is_control) {
                return None;
            }
            Some((key.to_string(), value))
        })
        .collect()
}

/// 频道规则键的归一。`name:` 键用 `\u{1f}` 分隔分组与名称。
fn normalize_rule_key_map(map: BTreeMap<String, bool>) -> BTreeMap<String, bool> {
    map.into_iter()
        .filter_map(|(key, value)| {
            let key = key.trim();
            if key.is_empty() || key.chars().any(|ch| ch.is_control() && ch != '\u{1f}') {
                return None;
            }
            Some((key.to_string(), value))
        })
        .collect()
}

impl QualityOverride {
    /// 已知字段与 `extra` 都为空。用于归一清理空覆盖。
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.min_speed_mib.is_none()
            && self.fallback_speed_mib.is_none()
            && self.max_delay_ms.is_none()
            && self.min_resolution.is_none()
            && self.max_resolution.is_none()
            && self.resolution_speed_map.is_none()
            && self.host_cache.is_none()
            && self.stale_keep_secs.is_none()
            && self.extra.is_empty()
    }
}

/// 一条名称规则中的一个匹配值。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct NameValue {
    /// `literal`、`contains`、`wildcard` 或 `regex`。空值按 `literal`。
    pub kind: String,
    pub pattern: String,
}

impl NameValue {
    /// 清理类型与不可见字符。
    pub fn normalize(&mut self) {
        self.kind = self
            .kind
            .trim()
            .to_lowercase()
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
        if self.kind.is_empty() {
            self.kind = "literal".to_string();
        }
        self.pattern = self.pattern.chars().filter(|ch| !ch.is_control()).collect();
    }
}

/// 名称规则。一个规则有多个「类型 + 匹配值」，共用一个新名称。
///
/// 单值规则写出旧的 `kind` + `pattern` 形态，保证旧配置与 `plan_hash` 不变。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameRule {
    /// 匹配值。按数组顺序匹配，首个命中生效。
    pub values: Vec<NameValue>,
    /// 允许空串。结果为空时回退上游原名。
    pub replacement: String,
}

impl NameRule {
    /// 构造单值规则。
    pub fn single(
        kind: impl Into<String>,
        pattern: impl Into<String>,
        replacement: impl Into<String>,
    ) -> Self {
        Self {
            values: vec![NameValue {
                kind: kind.into(),
                pattern: pattern.into(),
            }],
            replacement: replacement.into(),
        }
    }

    /// 清理类型与不可见字符。源级与全局规则共用。
    pub fn normalize(&mut self) {
        for value in &mut self.values {
            value.normalize();
        }
        self.replacement = self
            .replacement
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
    }
}

impl Serialize for NameRule {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if self.values.len() == 1 {
            let value = &self.values[0];
            let mut state = serializer.serialize_struct("NameRule", 3)?;
            state.serialize_field("kind", &value.kind)?;
            state.serialize_field("pattern", &value.pattern)?;
            state.serialize_field("replacement", &self.replacement)?;
            state.end()
        } else {
            let mut state = serializer.serialize_struct("NameRule", 2)?;
            state.serialize_field("values", &self.values)?;
            state.serialize_field("replacement", &self.replacement)?;
            state.end()
        }
    }
}

impl<'de> Deserialize<'de> for NameRule {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct NameRuleVisitor;

        impl<'de> serde::de::Visitor<'de> for NameRuleVisitor {
            type Value = NameRule;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("名称规则对象")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut kind: Option<String> = None;
                let mut pattern: Option<String> = None;
                let mut values: Option<Vec<NameValue>> = None;
                let mut replacement: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "pattern" => {
                            if pattern.is_some() {
                                return Err(serde::de::Error::duplicate_field("pattern"));
                            }
                            pattern = Some(map.next_value()?);
                        }
                        "values" => {
                            if values.is_some() {
                                return Err(serde::de::Error::duplicate_field("values"));
                            }
                            values = Some(map.next_value()?);
                        }
                        "replacement" => {
                            if replacement.is_some() {
                                return Err(serde::de::Error::duplicate_field("replacement"));
                            }
                            replacement = Some(map.next_value()?);
                        }
                        _ => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }
                let values = match values {
                    Some(values) => values,
                    None => vec![NameValue {
                        kind: kind.unwrap_or_default(),
                        pattern: pattern.unwrap_or_default(),
                    }],
                };
                Ok(NameRule {
                    values,
                    replacement: replacement.unwrap_or_default(),
                })
            }
        }

        deserializer.deserialize_map(NameRuleVisitor)
    }
}

/// 全局频道匹配规则。按顺序首条命中生效。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GroupMatchRule {
    /// 规则稳定键。
    pub id: String,
    /// 关闭后保留规则，不参与匹配。
    pub enabled: bool,
    /// `all`：全部已启用托管源。`selected`：只匹配 `sources`。
    pub source_scope: String,
    /// `source_scope = selected` 时的源 id 列表。
    pub sources: Vec<String>,
    /// 限定的上游原分组名。空列表表示不限制分组。
    pub groups: Vec<String>,
    /// 目标手工分组 id。
    pub target_group: String,
    /// 命中的匹配模式。至少一条。
    pub include: Vec<String>,
    /// 跳过的匹配模式。命中任意一条时跳过本规则。
    pub exclude: Vec<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for GroupMatchRule {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            source_scope: "all".into(),
            sources: Vec::new(),
            groups: Vec::new(),
            target_group: String::new(),
            include: Vec::new(),
            exclude: Vec::new(),
            extra: Extra::new(),
        }
    }
}

impl GroupMatchRule {
    /// 清理首尾空白并去重。不删除控制字符，交给校验拒绝。
    pub fn normalize(&mut self) {
        self.id = self.id.trim().to_string();
        self.source_scope = self.source_scope.trim().to_lowercase();
        self.sources = normalize_list(std::mem::take(&mut self.sources));
        self.groups = normalize_list(std::mem::take(&mut self.groups));
        self.target_group = self.target_group.trim().to_string();
        self.include = normalize_list(std::mem::take(&mut self.include));
        self.exclude = normalize_list(std::mem::take(&mut self.exclude));
    }

    /// 规则是否对指定源生效（不检查目标分组）。
    pub fn matches_source(&self, source: &PlaylistSource) -> bool {
        if !self.enabled || source.mode != "sync" || !source.enabled {
            return false;
        }
        match self.source_scope.as_str() {
            "all" => true,
            "selected" => self.sources.iter().any(|id| id == &source.id),
            _ => false,
        }
    }
}

fn normalize_list(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        let value = value.trim().to_string();
        if value.is_empty() || out.contains(&value) {
            continue;
        }
        out.push(value);
    }
    out
}

/// 频道单独目标分组。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ChannelGroupTarget {
    /// `map` / `existing` / `new`。
    pub mode: String,
    /// `map` / `new`：目标组名。`existing`：已有分组 id。
    pub value: String,
}

/// 频道级名称覆盖与输出动作。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ChannelOverride {
    /// 保存时的上游 `tvg-id`，小写。可空。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tvg_id: String,
    /// 保存时的上游原名。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// 保存时的上游原分组。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// URL 的 SHA-256 十六进制。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url_hash: String,
    /// 频道级精确新名称。空表示不覆盖。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_name: Option<String>,
    /// `default`、`keep` 或 `exclude`。空按 `default`。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub action: String,
    /// 频道单独目标分组。缺省表示跟随分组目标。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_group: Option<ChannelGroupTarget>,
}

/// `[[playlist.sources]]`——聚合源。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlaylistSource {
    pub id: String,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    /// 源正文缓存时长（秒）；`0` 表示不按时间失效。
    pub ttl_secs: u64,
    /// 源分组名 → 目标分组名；空值表示保留原名。
    pub group_map: BTreeMap<String, String>,
    /// `keep`（默认）、`map` 或 `merge`；未知值按 `keep`。
    pub group_mode: String,
    /// `merge` 模式的目标分组名；空值表示保留原名。
    pub merge_group: String,
    /// 未出现在 `group_map` 的分组：`drop` 或 `keep`（默认）。
    pub unlisted_groups: String,
    /// 频道名白名单；支持 `group:` / `id:` / `url:` 前缀。
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    /// 上游原分组名 → 组内白名单。空列表表示全收。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub group_include: BTreeMap<String, Vec<String>>,
    /// `aggregate`（默认）渲染时拼接；`sync` 物化进总清单。
    pub mode: String,
    /// `inherit`（默认）、`interval` 或 `daily`。
    pub schedule: String,
    /// 0 继承全局。非零范围 300–2592000。
    pub sync_interval_secs: u64,
    /// `HH:MM` 列表。空值继承全局。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sync_daily_times: Vec<String>,
    /// 新分组显示名前缀。空值 = 保留原名。
    /// 控制字符会被移除，避免截断 `#EXTINF`。
    pub group_prefix: String,
    /// `auto` / `proxy` / `remux` / `dash` / `redirect` / `rewrite`。禁止 `passthrough`。
    pub playback_mode: String,
    /// `auto` / `hls` / `mpd`。
    pub format: String,
    /// `top` / `bottom`。空值继承 `merge_position`。
    pub position: String,
    /// 抓取请求头，格式 `名称: 值`。
    pub headers: Vec<String>,
    /// 抓取 M3U 的代理。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyCfg>,
    /// 单源频道上限。0 继承全局。
    pub max_channels: u64,
    /// 上游分组名 → 已有分组 id。显式并入。
    pub merge_into: BTreeMap<String, String>,
    /// 上游分组名 → 新组名。显式合并到新组；同名的新组合并为一组。
    pub merge_new: BTreeMap<String, String>,
    /// 源级名称规则。按序首条命中。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub name_rules: Vec<NameRule>,
    /// 规则键 → 频道级名称与输出动作。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub channel_overrides: BTreeMap<String, ChannelOverride>,
    /// 上游原分组名 → 质量检测三态。true 参与，false 免检，缺键继承。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub quality_groups: BTreeMap<String, bool>,
    /// 频道规则键 → 质量检测三态。true 参与，false 免检，缺键继承。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub quality_channels: BTreeMap<String, bool>,
    /// 源级质量规则覆盖。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityOverride>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// 只裁普通空白，保留控制字符交给校验拒绝。
fn trim_target_whitespace(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_whitespace() && !ch.is_control())
}

impl PlaylistSource {
    /// 分组是否被本源显式目标引用。
    ///
    /// 包括分组级 `merge_into` 与频道级 `existing` 目标。
    pub fn references_group_id(&self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        self.merge_into.values().any(|value| value.trim() == id)
            || self.channel_overrides.values().any(|item| {
                item.target_group.as_ref().is_some_and(|target| {
                    target.mode.trim().eq_ignore_ascii_case("existing") && target.value.trim() == id
                })
            })
    }

    /// 补空值默认项。`Config::normalize` 与单源保存接口共用。
    pub fn normalize(&mut self) {
        if self.mode.trim().is_empty() {
            self.mode = "aggregate".to_string();
        }
        if self.schedule.trim().is_empty() {
            self.schedule = "inherit".to_string();
        }
        if self.playback_mode.trim().is_empty() {
            self.playback_mode = "auto".to_string();
        }
        if self.format.trim().is_empty() {
            self.format = "auto".to_string();
        }
        // 控制字符会截断清单行。保存与加载时都清掉。
        if self.group_prefix.chars().any(char::is_control) {
            self.group_prefix = self
                .group_prefix
                .chars()
                .filter(|ch| !ch.is_control())
                .collect();
        }
        if self.unlisted_groups.trim().is_empty() {
            self.unlisted_groups = "keep".to_string();
        }
        for rule in &mut self.name_rules {
            rule.normalize();
        }
        self.sync_daily_times = normalize_daily_times(std::mem::take(&mut self.sync_daily_times));
        strip_legacy(&mut self.extra, &["sync_daily_at"]);
        let group_include = std::mem::take(&mut self.group_include);
        let mut normalized_groups = BTreeMap::new();
        for (key, patterns) in group_include {
            let key = key.trim().to_string();
            if key.is_empty() || key.chars().any(char::is_control) {
                continue;
            }
            let mut cleaned: Vec<String> = patterns
                .into_iter()
                .map(|pattern| {
                    pattern
                        .chars()
                        .filter(|ch| !ch.is_control())
                        .collect::<String>()
                })
                .map(|pattern| pattern.trim().to_string())
                .filter(|pattern| !pattern.is_empty())
                .collect();
            cleaned.sort();
            cleaned.dedup();
            if !cleaned.is_empty() {
                normalized_groups.insert(key, cleaned);
            }
        }
        self.group_include = normalized_groups;
        let overrides = std::mem::take(&mut self.channel_overrides);
        let mut normalized = BTreeMap::new();
        for (key, mut item) in overrides {
            let key = key.trim().to_string();
            item.tvg_id = item.tvg_id.trim().to_lowercase();
            item.name = item.name.trim().to_string();
            item.group = item.group.trim().to_string();
            item.url_hash = item.url_hash.trim().to_lowercase();
            item.action = item.action.trim().to_lowercase();
            if item.action == "default" {
                item.action.clear();
            }
            if let Some(name) = item.new_name.take() {
                let name: String = name.chars().filter(|ch| !ch.is_control()).collect();
                let name = name.trim().to_string();
                if !name.is_empty() {
                    item.new_name = Some(name);
                }
            }
            if let Some(target) = item.target_group.take() {
                // 保留控制字符交给校验拒绝，不静默删除；只裁普通空白。
                let mode = trim_target_whitespace(&target.mode).to_lowercase();
                let value = trim_target_whitespace(&target.value).to_string();
                if !mode.is_empty() || !value.is_empty() {
                    item.target_group = Some(ChannelGroupTarget { mode, value });
                }
            }
            if !key.is_empty()
                && (item.new_name.is_some()
                    || !item.action.is_empty()
                    || item.target_group.is_some())
            {
                normalized.insert(key, item);
            }
        }
        self.channel_overrides = normalized;
        self.quality_groups = normalize_toggle_map(std::mem::take(&mut self.quality_groups));
        self.quality_channels = normalize_rule_key_map(std::mem::take(&mut self.quality_channels));
    }
}

impl Default for PlaylistSource {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            url: String::new(),
            enabled: true,
            ttl_secs: 0,
            group_map: BTreeMap::new(),
            group_mode: "keep".into(),
            merge_group: String::new(),
            unlisted_groups: "keep".into(),
            include: Vec::new(),
            exclude: Vec::new(),
            group_include: BTreeMap::new(),
            mode: "aggregate".into(),
            schedule: "inherit".into(),
            sync_interval_secs: 0,
            sync_daily_times: Vec::new(),
            group_prefix: String::new(),
            playback_mode: "auto".into(),
            format: "auto".into(),
            position: String::new(),
            headers: Vec::new(),
            proxy: None,
            max_channels: 0,
            merge_into: BTreeMap::new(),
            merge_new: BTreeMap::new(),
            name_rules: Vec::new(),
            channel_overrides: BTreeMap::new(),
            quality_groups: BTreeMap::new(),
            quality_channels: BTreeMap::new(),
            quality: None,
            extra: Extra::new(),
        }
    }
}

fn is_manual(value: &str) -> bool {
    value == "manual"
}

fn is_top_zone(value: &str) -> bool {
    value == "top"
}

fn is_base_order(value: &str) -> bool {
    value == "base" || value.is_empty()
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn is_true(value: &bool) -> bool {
    *value
}

/// `[share]`——多 VPS 分享（F-013 §10）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ShareCfg {
    pub enabled: bool,
    /// `master` 或 `follower`。
    pub role: String,
    /// 分享密钥；对端用 `?key=` 传入。
    pub key: String,
    /// 允许拉取的源地址（精确或 `a.b.c.0/24`）。
    pub trust_ips: Vec<String>,
    /// follower 拉取 master 的基地址。
    pub master_url: String,
    /// master 汇总的 follower 基地址。
    pub follower_urls: Vec<String>,
    /// 同步周期（秒）。
    pub poll_secs: u64,
    /// 目标键：面板文案是「同时分享 token」。**本实现未消费**。
    ///
    /// 实测：`share_token = false` 时 `/api/share/pull` 载荷里仍有 Token（F-013），
    /// 所以该键不控制载荷内容。语义未知，见 `PROGRESS.md` §3.3。
    pub share_token: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for ShareCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            role: "master".into(),
            key: String::new(),
            trust_ips: Vec::new(),
            master_url: String::new(),
            follower_urls: Vec::new(),
            poll_secs: 300,
            share_token: false,
            extra: Extra::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_mode_inherits_group_and_overrides_it() {
        let mut group = Group {
            id: "g".into(),
            mode: "rewrite".into(),
            ..Group::default()
        };
        group.channels.push(Channel {
            id: "inherit".into(),
            ..Channel::default()
        });
        group.channels.push(Channel {
            id: "override".into(),
            mode: Some("redirect".into()),
            ..Channel::default()
        });
        assert_eq!(group.effective_mode(&group.channels[0]), "rewrite");
        assert_eq!(group.effective_mode(&group.channels[1]), "redirect");
    }

    #[test]
    fn channel_mode_is_omitted_when_none() {
        let channel = Channel::default();
        let value = serde_json::to_value(&channel).expect("序列化");
        assert!(value.get("mode").is_none());
    }

    #[test]
    fn is_dash_url_ignores_query_case_and_fragment() {
        assert!(is_dash_url("http://up/a.MPD?token=1"));
        assert!(is_dash_url("http://up/a.mpd#frag"));
        assert!(!is_dash_url("http://up/a.m3u8?x=.mpd"));
    }

    #[test]
    fn mode_source_helpers_round_trip() {
        let mut channel = Channel::default();
        assert_eq!(channel.mode_source(), "");
        channel.set_mode_source("sync:auto");
        assert_eq!(channel.mode_source(), "sync:auto");
        channel.clear_mode_source();
        assert_eq!(channel.mode_source(), "");
    }

    #[test]
    fn source_mode_marker_accepts_passthrough() {
        assert_eq!(source_mode_marker("passthrough"), "sync:passthrough");
    }

    #[test]
    fn normalize_keeps_sync_channel_in_passthrough_group() {
        let mut config = Config::default();
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            playback_mode: "redirect".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g".into(),
            mode: "passthrough".into(),
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/c1.m3u8".into(),
                source_id: "s1".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });

        config.normalize();

        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.mode, None, "同步频道继承直通分组时应保持继承");
        assert_eq!(channel.mode_source(), "");
    }

    #[test]
    fn normalize_keeps_inherited_passthrough_when_source_is_auto() {
        let mut config = Config::default();
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            playback_mode: "auto".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g".into(),
            mode: "passthrough".into(),
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/c1.mpd".into(),
                source_id: "s1".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });

        config.normalize();
        assert_eq!(config.groups[0].channels[0].mode, None);
    }

    #[test]
    fn normalize_keeps_explicit_passthrough_on_sync_channel() {
        let mut config = Config::default();
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            playback_mode: "proxy".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g".into(),
            mode: "rewrite".into(),
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/c1.m3u8".into(),
                source_id: "s1".into(),
                mode: Some("passthrough".into()),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });

        config.normalize();

        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.mode.as_deref(), Some("passthrough"));
    }

    #[test]
    fn normalize_repairs_unknown_group_and_channel_modes() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            mode: "magic".into(),
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/c1.m3u8".into(),
                mode: Some("magic".into()),
                ..Channel::default()
            }],
            ..Group::default()
        });

        config.normalize();

        let group = &config.groups[0];
        assert_eq!(group.mode, "proxy");
        assert_eq!(group.channels[0].mode, None);
        assert_eq!(group.channels[0].mode_source(), "");
        crate::config::validate(&config).expect("修复后应可保存");
    }

    #[test]
    fn manual_changes_stamp_only_changed_channels() {
        let mut old = Config::default();
        old.groups.push(Group {
            id: "g".into(),
            channels: vec![
                Channel {
                    id: "same".into(),
                    url: "http://up/same.m3u8".into(),
                    mode: Some("proxy".into()),
                    ..Channel::default()
                },
                Channel {
                    id: "changed".into(),
                    url: "http://up/changed.m3u8".into(),
                    mode: Some("proxy".into()),
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });
        old.groups[0].channels[0].set_mode_source("sync:proxy");
        old.groups[0].channels[1].set_mode_source("sync:proxy");

        let mut new = old.clone();
        new.groups[0].channels[1].mode = Some("redirect".into());
        Config::mark_manual_mode_changes(&old, &mut new);

        assert_eq!(new.groups[0].channels[0].mode_source(), "sync:proxy");
        assert_eq!(new.groups[0].channels[1].mode_source(), MODE_SOURCE_MANUAL);
    }

    #[test]
    fn token_check_is_on_by_default() {
        assert!(AuthCfg::default().token_enabled);
        assert!(Config::default().auth.token_enabled);
    }

    #[test]
    fn ip_guard_is_on_by_default() {
        assert!(AuthCfg::default().ip_guard_enabled);
        assert!(Config::default().auth.ip_guard_enabled);
        assert_eq!(AuthCfg::default().ip_stats_ttl_days, 7);
    }

    #[test]
    fn ip_stats_ttl_defaults_when_missing() {
        // 旧配置没有这个键时按 7 天处理。
        let auth: AuthCfg = serde_json::from_str("{}").expect("解析");
        assert_eq!(auth.ip_stats_ttl_days, 7);
    }

    #[test]
    fn login_lock_defaults_are_tight() {
        let auth = AuthCfg::default();
        // 10 分钟窗口内第 5 次失败后锁定 10 分钟。
        assert_eq!(auth.auth_fail_window_secs, 600);
        assert_eq!(auth.auth_fail_free_per_window, 3);
        assert_eq!(auth.auth_fail_ban_threshold, 2);
        assert_eq!(auth.auth_fail_lock_secs, 600);
    }

    #[test]
    fn asset_local_normalizes_legacy_prefix() {
        let raw = serde_json::json!({
            "assets": {
                "map": {
                    "http://upstream/placeholder.mp4": "/assets/convert/x/index.m3u8"
                }
            }
        });
        let config: Config = serde_json::from_value(raw).expect("解析");
        assert_eq!(
            config
                .asset_local("http://upstream/placeholder.mp4")
                .as_deref(),
            Some("/static/assets/convert/x/index.m3u8")
        );
        assert_eq!(config.asset_local("http://missing"), None);
    }

    #[test]
    fn asset_map_normalizes_legacy_prefix() {
        let raw = serde_json::json!({
            "assets": {
                "map": {
                    "http://upstream/placeholder.mp4": "/assets/convert/x/index.m3u8",
                    "http://upstream/other.mp4": "/static/assets/convert/y/index.m3u8"
                }
            }
        });
        let config: Config = serde_json::from_value(raw).expect("解析");
        let map = config.asset_map();
        assert_eq!(
            map.get("http://upstream/placeholder.mp4")
                .map(String::as_str),
            Some("/static/assets/convert/x/index.m3u8")
        );
        assert_eq!(
            map.get("http://upstream/other.mp4").map(String::as_str),
            Some("/static/assets/convert/y/index.m3u8")
        );
    }

    #[test]
    fn channel_proxy_overrides_group_proxy() {
        let mut config = Config::default();
        let mut group = Group {
            id: "g".into(),
            ..Group::default()
        };
        group.proxy = Some(ProxyCfg {
            addr: "http://group:8080".into(),
            ..ProxyCfg::default()
        });
        group.channels.push(Channel {
            id: "c".into(),
            proxy: Some(ProxyCfg {
                addr: "http://channel:8080".into(),
                ..ProxyCfg::default()
            }),
            ..Channel::default()
        });
        config.groups.push(group);

        assert_eq!(
            config.proxy_for("g", "c").expect("频道代理").addr,
            "http://channel:8080"
        );
        assert_eq!(
            config.proxy_for("g", "other").expect("分组代理").addr,
            "http://group:8080"
        );
        assert!(config.proxy_for("missing", "c").is_none());
    }

    #[test]
    fn offline_on_fail_inherits_group_and_channel_overrides_it() {
        let mut config = Config::default();
        let mut group = Group {
            id: "g".into(),
            offline_on_fail: true,
            ..Group::default()
        };
        group.channels.push(Channel {
            id: "inherit".into(),
            ..Channel::default()
        });
        group.channels.push(Channel {
            id: "off".into(),
            offline_on_fail: Some(false),
            ..Channel::default()
        });
        group.channels.push(Channel {
            id: "on".into(),
            offline_on_fail: Some(true),
            ..Channel::default()
        });
        config.groups.push(Group {
            id: "quiet".into(),
            ..Group::default()
        });
        config.groups[0].channels.push(Channel {
            id: "force".into(),
            offline_on_fail: Some(true),
            ..Channel::default()
        });
        config.groups[0].channels.push(Channel {
            id: "inherit".into(),
            ..Channel::default()
        });
        config.groups.push(group);

        assert!(config.offline_on_fail_for("g", "inherit"));
        assert!(!config.offline_on_fail_for("g", "off"));
        assert!(config.offline_on_fail_for("g", "on"));
        assert!(config.offline_on_fail_for("quiet", "force"));
        assert!(!config.offline_on_fail_for("quiet", "inherit"));
        assert!(!config.offline_on_fail_for("missing", "c"));
    }

    #[test]
    fn cache_subsections_round_trip() {
        let body = serde_json::json!({
            "cache": {
                "disk_path": "cache",
                "prefetch": { "enabled": false, "concurrency": 2 },
                "segments": { "per_channel_max": 3 },
                "ttl": { "segment_secs": 42 },
                "dash": { "mpd_timeout_secs": 7 },
                "remux": {
                    "window_segments": 8,
                    "publish_delay_segments": 2,
                    "reconnect_backoff_ms": [100, 500]
                }
            }
        });
        let config: Config = serde_json::from_value(body).expect("解析配置");
        assert!(!config.cache.prefetch.enabled);
        assert_eq!(config.cache.prefetch.concurrency, 2);
        assert_eq!(config.cache.segments.per_channel_max, 3);
        assert_eq!(config.cache.ttl.segment_secs, 42);
        assert_eq!(config.cache.dash.mpd_timeout_secs, 7);
        assert_eq!(config.cache.remux.window_segments, 8);
        let encoded = serde_json::to_value(&config).expect("序列化");
        let decoded: Config = serde_json::from_value(encoded).expect("再解析");
        assert_eq!(decoded.cache.remux.reconnect_backoff_ms, vec![100, 500]);
    }

    #[test]
    fn new_cache_keys_have_disk_only_defaults() {
        let cache = Config::default().cache;
        assert_eq!(cache.disk_path, "./cache");
        assert_eq!(cache.limit_mb, 0);
        assert!(cache.auto_tune);
    }

    #[test]
    fn normalize_fills_empty_cache_disk_path() {
        let mut config = Config::default();
        config.cache.disk_path = "  ".into();
        config.normalize();
        assert_eq!(config.cache.disk_path, "./cache");
    }

    #[test]
    fn normalize_fills_empty_home_url() {
        let mut config = Config::default();
        config.server.home_url = "   ".into();
        config.normalize();
        assert_eq!(config.server.home_url, DEFAULT_HOME_URL);
    }

    #[test]
    fn normalize_clamps_short_gc_max_age() {
        let mut config = Config::default();
        config.cache.gc.max_age_secs = 30;
        config.normalize();
        assert_eq!(config.cache.gc.max_age_secs, 60, "旧库短值夹到 60");

        config.cache.gc.max_age_secs = 0;
        config.normalize();
        assert_eq!(config.cache.gc.max_age_secs, 0, "0 表示关闭，保持不变");
    }

    #[test]
    fn cache_defaults_match_disk_only_design() {
        let cache = Config::default().cache;
        assert_eq!(cache.disk_path, "./cache");
        assert_eq!(cache.limit_mb, 0);
        assert!(cache.auto_tune);
        assert_eq!(cache.ttl.segment_secs, 0);
        assert_eq!(cache.gc.max_age_secs, 1_800);
        assert_eq!(cache.segments.per_channel_max, 0);
    }

    #[test]
    fn old_source_config_lacks_name_fields_and_roundtrips() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "playlist": { "sources": [{
                "id": "s1", "name": "旧源", "url": "http://up/a.m3u", "enabled": true
            }] },
            "groups": [{
                "id": "g1", "name": "组", "channels": [{
                    "id": "c1", "name": "频道", "url": "http://up/c.m3u8"
                }]
            }]
        }))
        .expect("解析旧配置");
        assert!(config.playlist.sources[0].name_rules.is_empty());
        assert!(config.playlist.sources[0].channel_overrides.is_empty());
        assert!(config.groups[0].channels[0].source_name.is_empty());
        config.normalize();
        let encoded = serde_json::to_value(&config).expect("序列化");
        assert!(encoded["playlist"]["sources"][0]
            .get("name_rules")
            .is_none());
        assert!(encoded["playlist"]["sources"][0]
            .get("channel_overrides")
            .is_none());
        assert!(encoded["groups"][0]["channels"][0]
            .get("source_name")
            .is_none());
    }

    #[test]
    fn normalize_strips_legacy_cache_keys() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "cache": {
                "backend": "memory",
                "disk_path": "",
                "m3u8_max_entries": 1,
                "segment_max_entries": 2,
                "disk_max_mb": 3,
                "memory_max_mb": 4,
                "segment_cache_max_mb": 5,
                "segments": { "global_max": 6, "retain_count": 7, "per_channel_max": 8 },
                "gc": {
                    "enabled": false, "max_disk_mb": 9, "max_age_secs": 1800,
                    "interval_secs": 300, "scan_limit": 500,
                    "disk_budget_ratio": 0.8, "reserve_mb": 100, "min_mb": 50
                },
                "ttl": { "refresh_ratio": 0.4, "fallback_mpd_secs": 8 }
            },
            "cdn": { "auto_tune": false, "segment_max_age_secs": 0 }
        }))
        .expect("解析旧配置");
        config.normalize();
        assert_eq!(config.cache.disk_path, "./cache", "空路径补默认值");
        let encoded = serde_json::to_value(&config).expect("序列化");
        let cache = &encoded["cache"];
        for key in [
            "backend",
            "m3u8_max_entries",
            "segment_max_entries",
            "disk_max_mb",
            "memory_max_mb",
            "segment_cache_max_mb",
        ] {
            assert!(cache.get(key).is_none(), "旧键 {key} 应被删除: {encoded}");
        }
        assert!(cache["segments"].get("global_max").is_none());
        assert!(cache["segments"].get("retain_count").is_none());
        for key in [
            "enabled",
            "max_disk_mb",
            "interval_secs",
            "scan_limit",
            "disk_budget_ratio",
            "reserve_mb",
            "min_mb",
        ] {
            assert!(cache["gc"].get(key).is_none(), "旧键 gc.{key} 应被删除");
        }
        assert!(cache["ttl"].get("refresh_ratio").is_none());
        assert!(cache["ttl"].get("fallback_mpd_secs").is_none());
        assert!(encoded["cdn"].get("auto_tune").is_none());
        assert!(encoded["cdn"].get("segment_max_age_secs").is_none());
    }

    #[test]
    fn normalize_strips_legacy_memory_config() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "cache": { "backend": "memory", "disk_path": "./cache" }
        }))
        .expect("解析旧内存配置");
        config.normalize();
        let encoded = serde_json::to_value(&config).expect("序列化");
        assert!(encoded["cache"].get("backend").is_none());
    }

    #[test]
    fn proxy_is_parsed_from_json() {
        let body = serde_json::json!({
            "groups": [{
                "id": "g",
                "name": "组",
                "proxy": {
                    "kind": "http",
                    "addr": "http://127.0.0.1:8080",
                    "username": "u",
                    "password": "p"
                },
                "channels": [{
                    "id": "c",
                    "name": "频道",
                    "url": "http://up/live.m3u8"
                }]
            }]
        });
        let config: Config = serde_json::from_value(body).expect("解析配置");
        let proxy = config.proxy_for("g", "c").expect("代理");
        assert_eq!(proxy.kind, "http");
        assert_eq!(proxy.user.as_deref(), Some("u"));
        assert_eq!(proxy.pass.as_deref(), Some("p"));
    }

    #[test]
    fn panel_json_accepts_target_proxy_and_header_objects() {
        let body = serde_json::json!({
            "groups": [{
                "id": "g",
                "name": "组",
                "headers": [{"name": "X-Group", "value": "g"}],
                "proxy": {
                    "kind": "socks5",
                    "addr": "127.0.0.1:1080",
                    "username": "u",
                    "password": "p"
                },
                "channels": [{
                    "id": "c",
                    "name": "频道",
                    "url": "http://up/live.m3u8",
                    "headers": [{"name": "X-Channel", "value": "c"}]
                }]
            }]
        });
        let config: Config = serde_json::from_value(body).expect("解析面板 JSON");
        let proxy = config.proxy_for("g", "c").expect("代理");
        assert_eq!(proxy.url().as_deref(), Some("socks5://127.0.0.1:1080"));
        assert_eq!(proxy.username(), Some("u"));
        assert_eq!(proxy.password(), Some("p"));
        let group = config.group("g").expect("分组");
        assert_eq!(
            group.headers[0]
                .as_object()
                .and_then(|table| table.get("name"))
                .and_then(Value::as_str),
            Some("X-Group")
        );

        let encoded = serde_json::to_value(&config).expect("序列化面板 JSON");
        assert_eq!(encoded["groups"][0]["proxy"]["username"], "u");
        assert!(encoded["groups"][0]["proxy"].get("user").is_none());
    }

    #[test]
    fn proxy_url_uses_kind_as_scheme() {
        let proxy = ProxyCfg {
            kind: "socks5".into(),
            addr: "127.0.0.1:1080".into(),
            ..ProxyCfg::default()
        };
        assert_eq!(proxy.url().as_deref(), Some("socks5://127.0.0.1:1080"));

        let proxy = ProxyCfg {
            kind: "socks5".into(),
            addr: "socks5h://proxy:1080".into(),
            ..ProxyCfg::default()
        };
        assert_eq!(proxy.url().as_deref(), Some("socks5h://proxy:1080"));

        let proxy = ProxyCfg {
            kind: "http".into(),
            addr: "".into(),
            ..ProxyCfg::default()
        };
        assert!(proxy.url().is_none());
    }

    /// 造一个带分组级/频道级预取覆盖的配置。
    fn config_with_prefetch(
        group_over: Option<PrefetchOverrideCfg>,
        channel_over: Option<PrefetchOverrideCfg>,
    ) -> Config {
        let mut config = Config::default();
        let mut group = Group {
            id: "g".into(),
            ..Group::default()
        };
        group.prefetch = group_over;
        group.channels.push(Channel {
            id: "c".into(),
            prefetch: channel_over,
            ..Channel::default()
        });
        config.groups.push(group);
        config
    }

    #[test]
    fn prefetch_channel_overrides_group_and_global() {
        let mut config = config_with_prefetch(
            Some(PrefetchOverrideCfg {
                enabled: Some(false),
                prefetch_limit: Some(6),
                ..PrefetchOverrideCfg::default()
            }),
            Some(PrefetchOverrideCfg {
                enabled: Some(true),
                concurrency: Some(2),
                ..PrefetchOverrideCfg::default()
            }),
        );
        config.cache.prefetch.concurrency = 8;

        let merged = config.prefetch_for("g", "c");
        assert!(merged.enabled, "频道覆盖分组的 false");
        assert_eq!(merged.prefetch_limit, 6, "频道未设，取分组值");
        assert_eq!(merged.concurrency, 2, "频道覆盖分组与全局");

        let group_only = config.prefetch_for("g", "other");
        assert!(!group_only.enabled);
        assert_eq!(group_only.prefetch_limit, 6);
        assert_eq!(group_only.concurrency, 8, "频道未命中时回落全局");
    }

    #[test]
    fn prefetch_partial_override_keeps_other_fields() {
        let config = config_with_prefetch(
            Some(PrefetchOverrideCfg {
                prefetch_limit: Some(3),
                ..PrefetchOverrideCfg::default()
            }),
            None,
        );
        let merged = config.prefetch_for("g", "c");
        assert_eq!(merged.prefetch_limit, 3);
        assert_eq!(merged.concurrency, 4, "全局默认");
        assert!(merged.enabled, "全局默认");
        assert_eq!(merged.skip_tail, 1, "全局默认");
    }

    #[test]
    fn prefetch_unset_equals_global_defaults() {
        let config = Config::default();
        let merged = config.prefetch_for("missing", "c");
        let base = CachePrefetchCfg::default();
        assert_eq!(merged.enabled, base.enabled);
        assert_eq!(merged.concurrency, base.concurrency);
        assert_eq!(merged.prefetch_limit, base.prefetch_limit);
        assert_eq!(merged.skip_tail, base.skip_tail);
        assert_eq!(merged.timeout, base.timeout);
    }

    #[test]
    fn prefetch_unknown_group_is_global() {
        let mut config = Config::default();
        config.cache.prefetch.enabled = false;
        config.groups.push(Group {
            id: "g".into(),
            ..Group::default()
        });
        assert!(!config.prefetch_for("nope", "c").enabled);
    }

    #[test]
    fn prefetch_override_reads_json_and_limit_alias() {
        let body = serde_json::json!({
            "groups": [{
                "id": "hot",
                "name": "热",
                "prefetch": { "enabled": true, "limit": 6, "concurrency": 2 },
                "channels": [{
                    "id": "c",
                    "name": "频道",
                    "url": "http://up/live.m3u8",
                    "prefetch": { "enabled": false }
                }]
            }]
        });
        let config: Config = serde_json::from_value(body).expect("解析配置");
        let group = config.group("hot").expect("分组");
        assert_eq!(
            group.prefetch.as_ref().and_then(|over| over.prefetch_limit),
            Some(6),
            "`limit` 是 `prefetch_limit` 的别名"
        );
        let merged = config.prefetch_for("hot", "c");
        assert!(!merged.enabled);
        assert_eq!(merged.prefetch_limit, 6);
        assert_eq!(merged.concurrency, 2);

        let channel = &group.channels[0];
        let over = channel.prefetch.as_ref().expect("频道覆盖");
        assert_eq!(over.enabled, Some(false));
        assert_eq!(over.prefetch_limit, None, "未设置的字段保持 None");
    }

    #[test]
    fn cdn_and_gc_defaults_are_inert() {
        let config = Config::default();
        assert!(!config.cdn.enabled);
        assert_eq!(config.cdn.empty_status, 502);
        assert!(config.cdn.public_base.is_none());
        assert!(config.cache.auto_tune);
        assert_eq!(config.cache.limit_mb, 0);
        assert_eq!(config.cache.gc.max_age_secs, 1_800);
    }

    #[test]
    fn cdn_and_gc_round_trip_through_json() {
        let mut config = Config::default();
        config.cdn.enabled = true;
        config.cdn.public_base = Some("https://cdn.example".into());
        config.cache.limit_mb = 200;
        let encoded = serde_json::to_value(&config).expect("序列化");
        assert_eq!(encoded["cdn"]["enabled"], true);
        assert_eq!(encoded["cache"]["limit_mb"], 200);
        assert_eq!(encoded["cdn"]["public_base"], "https://cdn.example");
        let decoded: Config = serde_json::from_value(encoded).expect("再解析");
        assert!(decoded.cdn.enabled);
        assert_eq!(
            decoded.cdn.public_base.as_deref(),
            Some("https://cdn.example")
        );
        assert_eq!(decoded.cache.limit_mb, 200);
    }

    #[test]
    fn group_without_prefetch_serializes_unchanged() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            ..Group::default()
        });
        let encoded = serde_json::to_value(&config).expect("序列化");
        assert!(encoded["groups"][0].get("prefetch").is_none(), "{encoded}");
        let decoded: Config = serde_json::from_value(encoded).expect("再解析");
        assert!(decoded.group("g").expect("分组").prefetch.is_none());
    }

    #[test]
    fn manual_group_and_following_channel_omit_source_keys() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            channels: vec![Channel {
                id: "c".into(),
                name: "频道".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let encoded = serde_json::to_value(&config).expect("序列化");
        let group = &encoded["groups"][0];
        assert!(group.get("origin").is_none(), "{encoded}");
        assert!(group.get("source_id").is_none(), "{encoded}");
        let channel = &group["channels"][0];
        assert!(channel.get("source_id").is_none(), "{encoded}");
        assert!(channel.get("source_key").is_none(), "{encoded}");
        assert!(channel.get("sync_follow").is_none(), "真值不写 {encoded}");

        let decoded: Config = serde_json::from_value(encoded).expect("再解析");
        assert_eq!(decoded.groups[0].origin, "manual");
        assert!(decoded.groups[0].channels[0].sync_follow);
    }

    #[test]
    fn sync_group_and_fixed_channel_write_source_keys() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "上游组".into(),
            channels: vec![Channel {
                id: "c".into(),
                name: "频道".into(),
                source_id: "s1".into(),
                source_key: "id:c".into(),
                sync_follow: false,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let encoded = serde_json::to_value(&config).expect("序列化");
        let group = &encoded["groups"][0];
        assert_eq!(group["origin"], "sync");
        assert_eq!(group["source_id"], "s1");
        assert_eq!(group["source_group"], "上游组");
        assert_eq!(group["channels"][0]["sync_follow"], false);
        let decoded: Config = serde_json::from_value(encoded).expect("再解析");
        assert!(!decoded.groups[0].channels[0].sync_follow);
    }

    #[test]
    fn normalize_fills_empty_source_mode() {
        let mut config = Config::default();
        let mut source = PlaylistSource::default();
        source.mode.clear();
        source.schedule.clear();
        source.playback_mode.clear();
        source.format.clear();
        config.playlist.sources.push(source);
        config.normalize();
        let source = &config.playlist.sources[0];
        assert_eq!(source.mode, "aggregate");
        assert_eq!(source.schedule, "inherit");
        assert_eq!(source.playback_mode, "auto");
        assert_eq!(source.format, "auto");
    }

    #[test]
    fn normalize_keeps_explicit_unlisted_drop() {
        let mut source = PlaylistSource {
            group_mode: "keep".into(),
            unlisted_groups: "drop".into(),
            ..PlaylistSource::default()
        };
        source.normalize();
        assert_eq!(source.unlisted_groups, "drop");
    }

    #[test]
    fn normalize_removes_control_chars_from_group_prefix() {
        let mut source = PlaylistSource {
            group_prefix: "我的\n · ".into(),
            ..PlaylistSource::default()
        };
        source.normalize();
        assert_eq!(source.group_prefix, "我的 · ");
    }

    #[test]
    fn source_without_optional_keys_gets_defaults() {
        let raw = serde_json::json!({
            "playlist": {
                "sources": [{ "id": "s1", "name": "源", "url": "http://up/a.m3u" }]
            }
        });
        let config: Config = serde_json::from_value(raw).expect("解析");
        let source = &config.playlist.sources[0];
        assert_eq!(source.mode, "aggregate");
        assert_eq!(source.schedule, "inherit");
        assert_eq!(source.playback_mode, "auto");
        assert_eq!(source.format, "auto");
        assert_eq!(source.max_channels, 0);
        assert!(source.merge_into.is_empty());
        assert!(config.playlist.sync_enabled);
    }

    #[test]
    fn quality_admission_defaults_are_bounded() {
        let quality = QualityCfg::default();
        assert_eq!(quality.schedule, "interval");
        assert_eq!(quality.interval_hours, 6);
        assert_eq!(quality.cron, "0 */6 * * *");
        assert!(quality.guard_enabled);
        assert_eq!(quality.max_remove_ratio, 0.5);
        assert_eq!(quality.min_remove_count, 10);
        assert_eq!(quality.result_retention_days, 7);
        assert_eq!(quality.gate_time_budget_secs, 0, "默认不限制单轮时限");
        assert_eq!(quality.budget_mb_per_run, 0, "默认不限制单轮流量");
    }

    #[test]
    fn quality_daily_times_default_and_normalize() {
        let quality = QualityCfg::default();
        assert_eq!(quality.daily_times, vec!["03:30".to_string()]);

        let mut config: Config = serde_json::from_value(serde_json::json!({
            "quality": {
                "schedule": "daily",
                "daily_times": ["18:00", " 03:30 ", "", "18:00"]
            }
        }))
        .expect("解析");
        config.normalize();
        assert_eq!(config.quality.daily_times, vec!["03:30", "18:00"]);

        let missing: Config =
            serde_json::from_value(serde_json::json!({ "quality": { "schedule": "daily" } }))
                .expect("解析");
        assert_eq!(missing.quality.daily_times, vec!["03:30".to_string()]);
    }

    #[test]
    fn quality_defaults_are_disabled_and_bounded() {
        let config = Config::default();
        assert!(!config.quality.enabled);
        assert_eq!(config.quality.probe_mode, "reachability");
        assert_eq!(config.quality.stale_keep_secs, 0, "默认立即下线");
        assert!(!config.quality.rules.host_cache, "Host 缓存默认关闭");

        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.rules.min_speed_mib = 1.5;
        config.groups.push(Group {
            id: "g".into(),
            quality: Some(QualityOverride {
                min_speed_mib: Some(2.0),
                ..QualityOverride::default()
            }),
            channels: vec![Channel {
                id: "c".into(),
                quality: Some(QualityOverride {
                    min_speed_mib: Some(3.0),
                    ..QualityOverride::default()
                }),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let encoded = serde_json::to_value(&config).expect("序列化");
        let decoded: Config = serde_json::from_value(encoded).expect("解析");
        assert!(decoded.quality.enabled);
        assert_eq!(decoded.quality.rules.min_speed_mib, 1.5);
        assert_eq!(
            decoded.groups[0]
                .quality
                .as_ref()
                .and_then(|q| q.min_speed_mib),
            Some(2.0)
        );
        assert_eq!(
            decoded.groups[0].channels[0]
                .quality
                .as_ref()
                .and_then(|q| q.min_speed_mib),
            Some(3.0)
        );
    }

    #[test]
    fn quality_channel_rule_keys_keep_unit_separator() {
        let mut source = PlaylistSource {
            id: "s".into(),
            ..PlaylistSource::default()
        };
        let key = "name:央视\u{1f}cctv1#abcd1234";
        source.quality_channels.insert(key.into(), false);
        source.quality_channels.insert("bad\u{7}key".into(), false);
        source.quality_groups.insert("组\u{1f}名".into(), false);
        source.normalize();
        assert_eq!(source.quality_channels.get(key), Some(&false));
        assert_eq!(source.quality_channels.len(), 1);
        assert!(source.quality_groups.is_empty());
    }

    #[test]
    fn quality_toggle_maps_normalize_and_clear_empty_overrides() {
        let mut config = Config::default();
        let mut source = PlaylistSource {
            id: "s".into(),
            ..PlaylistSource::default()
        };
        source.quality_groups.insert("  央视  ".into(), false);
        source.quality_groups.insert("bad\u{7}".into(), false);
        source.quality_groups.insert("".into(), false);
        source
            .quality_channels
            .insert("id:cctv1#abcd1234".into(), false);
        source.quality = Some(QualityOverride::default());
        source
            .extra
            .insert("note".into(), serde_json::Value::from("keep"));
        config.playlist.sources.push(source);
        config.groups.push(Group {
            id: "g".into(),
            quality: Some(QualityOverride::default()),
            channels: vec![Channel {
                id: "c".into(),
                quality: Some(QualityOverride::default()),
                ..Channel::default()
            }],
            ..Group::default()
        });
        config.normalize();
        let source = &config.playlist.sources[0];
        assert_eq!(source.quality_groups.get("央视"), Some(&false));
        assert_eq!(source.quality_groups.len(), 1);
        assert_eq!(
            source.quality_channels.get("id:cctv1#abcd1234"),
            Some(&false)
        );
        assert!(source.quality.is_none());
        assert_eq!(
            source.extra.get("note").and_then(|v| v.as_str()),
            Some("keep")
        );
        assert!(config.groups[0].quality.is_none());
        assert!(config.groups[0].channels[0].quality.is_none());
    }

    #[test]
    fn quality_overrides_round_trip_with_thresholds() {
        let mut source = PlaylistSource {
            id: "s".into(),
            ..PlaylistSource::default()
        };
        source.quality = Some(QualityOverride {
            enabled: Some(false),
            min_speed_mib: Some(1.5),
            ..QualityOverride::default()
        });
        source.quality_groups.insert("央视".into(), true);
        source
            .quality_channels
            .insert("id:cctv1#abcd1234".into(), false);
        let url_key = format!("url:{}", "b".repeat(64));
        source.quality_channels.insert(url_key.clone(), true);
        let json = serde_json::to_value(&source).expect("序列化");
        assert_eq!(json["quality"]["min_speed_mib"], 1.5);
        assert_eq!(json["quality_groups"]["央视"], true);
        assert_eq!(json["quality_channels"]["id:cctv1#abcd1234"], false);
        assert_eq!(json["quality_channels"][url_key.as_str()], true);
        let decoded: PlaylistSource = serde_json::from_value(json).expect("解析");
        assert_eq!(decoded.quality_groups.len(), 1);
        assert_eq!(decoded.quality_channels.len(), 2);
        assert_eq!(decoded.quality_channels.get(&url_key), Some(&true));
    }

    #[test]
    fn channel_target_keeps_control_whitespace_for_validation() {
        let mut source = PlaylistSource {
            id: "s".into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        };
        source.channel_overrides.insert(
            "id:a#0123abcd".into(),
            ChannelOverride {
                url_hash: "a".repeat(64),
                target_group: Some(ChannelGroupTarget {
                    mode: " map\n".into(),
                    value: " 体育\n".into(),
                }),
                ..ChannelOverride::default()
            },
        );
        source.normalize();
        let item = source
            .channel_overrides
            .get("id:a#0123abcd")
            .expect("含控制字符的目标项应保留给校验");
        assert_eq!(
            item.target_group,
            Some(ChannelGroupTarget {
                mode: "map\n".into(),
                value: "体育\n".into(),
            }),
            "只裁普通空白，控制字符不得静默删除"
        );
    }

    #[test]
    fn channel_target_normalizes_and_round_trips() {
        let mut source = PlaylistSource {
            id: "s".into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        };
        source.channel_overrides.insert(
            "id:a#0123abcd".into(),
            ChannelOverride {
                url_hash: "a".repeat(64),
                target_group: Some(ChannelGroupTarget {
                    mode: " MAP ".into(),
                    value: " 体育 ".into(),
                }),
                ..ChannelOverride::default()
            },
        );
        source.channel_overrides.insert(
            "id:b#0123abcd".into(),
            ChannelOverride {
                url_hash: "b".repeat(64),
                target_group: Some(ChannelGroupTarget {
                    mode: " ".into(),
                    value: "   ".into(),
                }),
                ..ChannelOverride::default()
            },
        );
        source.normalize();
        assert_eq!(source.channel_overrides.len(), 1, "空目标项应删除");
        let item = source
            .channel_overrides
            .get("id:a#0123abcd")
            .expect("只有目标的覆盖项应保留");
        assert_eq!(
            item.target_group,
            Some(ChannelGroupTarget {
                mode: "map".into(),
                value: "体育".into(),
            })
        );
        let json = serde_json::to_value(&source).expect("序列化");
        assert_eq!(
            json["channel_overrides"]["id:a#0123abcd"]["target_group"]["mode"],
            "map"
        );
        assert_eq!(
            json["channel_overrides"]["id:a#0123abcd"]["target_group"]["value"],
            "体育"
        );
        let none = ChannelOverride {
            url_hash: "c".repeat(64),
            action: "keep".into(),
            ..ChannelOverride::default()
        };
        assert!(serde_json::to_value(&none)
            .expect("序列化")
            .get("target_group")
            .is_none());
        let decoded: ChannelOverride = serde_json::from_value(serde_json::json!({
            "url_hash": "d".repeat(64),
            "target_group": { "mode": "new", "value": "合集" }
        }))
        .expect("旧配置缺字段可加载");
        assert_eq!(
            decoded.target_group,
            Some(ChannelGroupTarget {
                mode: "new".into(),
                value: "合集".into(),
            })
        );
    }

    #[test]
    fn name_rule_single_keeps_legacy_shape() {
        let rule: NameRule =
            serde_json::from_str(r#"{"kind":"literal","pattern":"测试","replacement":"新名"}"#)
                .expect("读取单值规则");
        assert_eq!(
            rule,
            NameRule::single("literal", "测试", "新名"),
            "旧 kind + pattern 读成一个匹配值"
        );
        assert_eq!(
            serde_json::to_string(&rule).unwrap(),
            r#"{"kind":"literal","pattern":"测试","replacement":"新名"}"#
        );
    }

    #[test]
    fn name_rule_multi_roundtrips_values() {
        let rule: NameRule = serde_json::from_str(
            r#"{"values":[{"kind":"literal","pattern":"CCTV1"},{"kind":"regex","pattern":"^CCTV-(\\d+)$"}],"replacement":"CCTV$1"}"#,
        )
        .expect("读取多值规则");
        assert_eq!(rule.values.len(), 2);
        assert_eq!(rule.values[0].kind, "literal");
        assert_eq!(rule.values[1].pattern, r"^CCTV-(\d+)$");
        let encoded = serde_json::to_value(&rule).unwrap();
        assert!(encoded.get("kind").is_none());
        assert!(encoded.get("pattern").is_none());
        assert_eq!(encoded["values"][1]["kind"], "regex");
        assert_eq!(encoded["replacement"], "CCTV$1");
        let decoded: NameRule = serde_json::from_value(encoded).expect("往返");
        assert_eq!(decoded, rule);
    }

    #[test]
    fn name_rule_values_win_over_legacy_fields() {
        let rule: NameRule = serde_json::from_str(
            r#"{"kind":"regex","pattern":"旧","values":[{"kind":"literal","pattern":"新"}],"replacement":"X"}"#,
        )
        .expect("读取规则");
        assert_eq!(
            rule,
            NameRule {
                values: vec![NameValue {
                    kind: "literal".into(),
                    pattern: "新".into(),
                }],
                replacement: "X".into(),
            }
        );
    }

    #[test]
    fn name_rule_missing_fields_and_unknown_fields() {
        let legacy: NameRule = serde_json::from_str(r#"{"pattern":"A","extra":1}"#).unwrap();
        assert_eq!(
            legacy,
            NameRule {
                values: vec![NameValue {
                    kind: String::new(),
                    pattern: "A".into(),
                }],
                replacement: String::new(),
            }
        );
        let empty_values: NameRule =
            serde_json::from_str(r#"{"values":[],"replacement":""}"#).unwrap();
        assert!(empty_values.values.is_empty());
        let unknown_value: NameRule =
            serde_json::from_str(r#"{"values":[{"kind":"literal","pattern":"A","extra":true}]}"#)
                .unwrap();
        assert_eq!(unknown_value.values[0].pattern, "A");
    }

    #[test]
    fn name_rule_normalize_handles_each_value() {
        let mut rule: NameRule = serde_json::from_str(
            r#"{"values":[{"kind":" REGEX ","pattern":"A\u0001B"},{"kind":"","pattern":"C"}],"replacement":"\u0002X"}"#,
        )
        .unwrap();
        rule.normalize();
        assert_eq!(rule.values[0].kind, "regex");
        assert_eq!(rule.values[0].pattern, "AB");
        assert_eq!(rule.values[1].kind, "literal");
        assert_eq!(rule.replacement, "X");
    }
}
