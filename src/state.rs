//! 共享状态。
//!
//! 播放路径**只读**配置快照。热重载用 `ArcSwap` 原子替换（ADR-02）。
//! 配置改动走 [`AppState::mutate`]：以数据库为准重读 → 改 → 校验落库 → 替换快照。

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;

use crate::{
    auth::SessionStore,
    config::Config,
    logging::RingBuffer,
    proxy::{AddressCache, SegmentIndex, TtlCache},
    quality::store::QualityResult,
    stats::Stats,
    watchdog::Watchdog,
};

/// 配置写入模式。质量联动钩子按模式决定源代次与队列清理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigWriteMode {
    /// 编辑类写入。按配置差异决定每个源的影响。
    Edit,
    /// 整份替换。例如备份恢复。
    ReplaceAll,
}

/// 一次配置写入在事务内产生的附加输出。
#[derive(Debug, Default)]
pub struct MutationOutput {
    /// 要写入的质量结果。
    pub results: Vec<QualityResult>,
    /// 要删除的质量结果键。
    pub delete_keys: Vec<String>,
    /// 要写入质量 meta 的键值。
    pub meta: Vec<(String, String)>,
}

/// 保存前的版本检查方式。
enum RevisionCheck {
    /// 不检查版本。
    Skip,
    /// 按 `save_if_revision` 语义检查。`None` 表示调用方未给出版本。
    Expected(Option<u64>),
}

/// 上游请求总超时。
///
/// v0.8.2 实测：慢速正文在 **25.0 秒** 中断；中断后仍以 200 返回已收到的部分字节。
const UPSTREAM_TIMEOUT_SECS: u64 = 25;

/// 目标默认上游 User-Agent（F-010 §3.2）。
pub(crate) const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

pub struct AppState {
    /// 数据库文件路径（备份恢复时另存旁路文件用）。
    pub db_path: PathBuf,
    /// 进程内共用的数据库连接。
    pub conn: crate::db::SharedConn,
    /// 配置仓库（SQLite 单行文档）。
    pub config_store: crate::config::ConfigStore,
    /// 质量结果仓库。
    pub quality_store: crate::quality::store::QualityStore,
    /// 质量任务队列的 pending、账本与源状态仓库。
    pub task_store: crate::quality::task_store::TaskStore,
    /// 当前配置快照。
    pub config: ArcSwap<Config>,
    /// 配置里的频道键 `gid/cid`。统计中间件用它做 O(1) 校验，
    /// 避免随机 cid 每次都扫描分组频道列表。
    channel_keys: ArcSwap<HashSet<String>>,
    /// 面板会话（内存，重启失效）。
    pub sessions: SessionStore,
    /// 用户、角色与访问令牌（SQLite，跨重启保留）。
    pub users: crate::users::UserStore,
    /// 上游请求客户端。
    pub http: reqwest::Client,
    /// 切片索引。
    pub segments: SegmentIndex,
    /// 在线清单缓存（TTL 5 秒）。
    pub playlists: TtlCache,
    /// 订阅聚合源缓存（正文 + 状态，跨重启保留）。每个源按有效 `ttl_secs` 判定。
    pub sources: crate::source_cache::SourceCache,
    /// 面板预检的内存频道快照。不落盘，按 LRU 与字节上限淘汰。
    pub preview_snapshots: crate::preview_snapshot::PreviewSnapshots,
    /// 临时预览会话。
    pub preview: crate::preview::Manager,
    /// FLV 预览转封装会话。
    pub preview_flv: Arc<crate::preview::flv::Manager>,
    /// 上游解析脚本结果缓存（SWR）。
    pub resolver: crate::resolver::Cache,
    /// Remux 会话。
    pub remux: Arc<crate::remux::Manager>,
    /// DASH→HLS 会话与切片索引。
    pub dash_hls: Arc<crate::dash_hls::Manager>,
    /// DASH 时移录制会话。
    pub dash_timeshift: Arc<crate::dash_timeshift::Manager>,
    /// 定时录制任务。
    pub schedule: Arc<crate::schedule::Store>,
    /// 直播回看会话。
    pub timeshift: Arc<crate::timeshift::Manager>,
    /// 直连地址与模式分类缓存（每项自带 TTL）。
    pub modes: AddressCache,
    /// 缓存根目录（`[cache].disk_path`）。
    pub cache_dir: PathBuf,
    /// 面板 ffmpeg 安装任务。
    pub ffmpeg_install: Arc<crate::tools::install::Installer>,
    /// ffprobe 可用性缓存。`None` 表示尚未检测。
    pub ffprobe_ready: tokio::sync::RwLock<Option<bool>>,
    /// ffprobe 子进程许可。引擎与同步门控共享，限制同时运行的进程数。
    pub ffprobe_pool: ArcSwap<tokio::sync::Semaphore>,
    /// `ffprobe_pool` 的信号量容量。由私有锁保护比较与替换。
    ffprobe_pool_capacity: Mutex<usize>,
    /// 运行指标。
    pub stats: Stats,
    /// 出网字节、在线观众与资源占用。
    pub metrics: Arc<crate::metrics::Metrics>,
    /// 看门狗状态（冷却）。
    pub watchdog: Watchdog,
    /// 逐频道上游健康探测结果。
    pub health: crate::health::Health,
    /// 可用性校验结果与运行状态。
    pub quality: crate::quality::state::QualityState,
    /// 质量任务队列。
    pub quality_queue: Arc<crate::quality::queue::QualityQueue>,
    /// 进程级探测测量缓存。
    pub probe_cache: Arc<crate::quality::cache::ProbeCache>,
    /// 进程级质量探测运行时。
    pub probe_runtime: Arc<crate::quality::worker::ProbeRuntime>,
    /// 质量探测适配器。测试可替换。
    pub prober: ArcSwap<Arc<dyn crate::quality::worker::Prober>>,
    /// 质量 worker 池是否已启动。
    pub(crate) quality_workers_started: std::sync::atomic::AtomicBool,
    /// 节目单状态。
    pub epg: crate::epg::EpgState,
    /// EPG 源、绑定与关键字规则（SQLite）。
    pub epg_store: crate::epg_store::Store,
    /// 指标历史（SQLite）。
    pub history: crate::metrics_store::Store,
    /// IP 统计与封禁。
    pub ip_guard: crate::auth::IpGuard,
    /// 每 IP 播放会话上限与空闲超时。
    pub play_sessions: crate::auth::SessionGuard,
    /// 播放入口的两级限流与违规升级。
    pub rate_limiter: crate::auth::RateLimiter,
    /// 面板登录失败锁。
    pub login_guard: crate::auth::LoginGuard,
    /// 自助解封配额。
    pub unban_quota: crate::auth::UnbanQuota,
    /// 被动实测统计（推荐 TTL 与磁盘上限）。
    pub estimate: crate::cache_estimate::Estimator,
    /// 最近一次磁盘回收的 Unix 秒；`0` 表示尚未运行。
    pub gc_last_run_epoch: std::sync::atomic::AtomicU64,
    /// 按代理配置缓存的 HTTP 客户端。
    proxy_clients: std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>,
    /// 质量探测客户端。重定向上限更小。
    probe_clients: std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>,
    /// 同一时间只跑一次订阅同步。
    pub sync_lock: Arc<tokio::sync::Mutex<()>>,
    /// 质量准入与同步门控串行化。
    pub admission_lock: Arc<tokio::sync::Mutex<()>>,
    /// 已排队或正在执行的手动同步源 id。同一源不重复排队。
    pub sync_pending: Mutex<std::collections::HashSet<String>>,
    /// 最近日志行。
    pub logs: Arc<RingBuffer>,
    /// 进程启动时刻。
    pub started: Instant,
    /// 串行化配置改动。
    write_lock: Mutex<()>,
}

/// 代理客户端缓存键。
///
/// 复用质量门控的规范代理身份：长度前缀 + SHA-256，避免 `|` 分隔符碰撞。
/// 无代理或无效代理统一为 `direct`。
fn proxy_client_cache_key(proxy: Option<&crate::config::model::ProxyCfg>) -> String {
    crate::quality::gate::proxy_identity(proxy)
}

impl AppState {
    pub fn new(db_path: PathBuf, config: Config, logs: Arc<RingBuffer>) -> anyhow::Result<Self> {
        let ttl = Duration::from_secs(config.panel.session_ttl.max(60));
        let cache_dir = PathBuf::from(&config.cache.disk_path);
        let conn = crate::db::connect(&db_path)?;
        let config_store = crate::config::ConfigStore::new(conn.clone());
        // 库为空：把调用方给的配置写进去，作为初始状态。
        if config_store.load()?.is_none() {
            config_store.save(&config)?;
        }
        // 启用了切片签名但没有密钥：生成一个并落库，避免每次重启都换密钥。
        if crate::sign::needs_secret(&config) {
            config_store.save(&config)?;
        }
        // `save` 可能补了密钥；以库里的版本进快照。
        let config = config_store.load()?.unwrap_or(config);
        if !config.auth.token_enabled {
            tracing::warn!("auth.token_enabled=false：播放地址不校验令牌。建议在面板安全页开启。");
        }
        let users = crate::users::UserStore::attach(conn.clone())?;
        let history = crate::metrics_store::Store::new(conn.clone())?;
        let quality_store = crate::quality::store::QualityStore::new(conn.clone());
        let task_store = crate::quality::task_store::TaskStore::new(conn.clone());
        let epg_store = crate::epg_store::Store::attach(conn.clone())?;
        let epg = crate::epg::EpgState::load(&cache_dir);
        let offset_hours = config.server.timezone_offset_hours as i64;
        ensure_cache_dirs(&cache_dir);
        let segments = SegmentIndex::new();
        segments.set_limits(config.cache.segments.per_channel_max);
        let sources_ttl = Duration::from_secs(config.cache.ttl.sub_url_secs.max(1));
        let estimate = crate::cache_estimate::Estimator::load_or_default(&cache_dir);
        estimate.set_auto_tune(config.cache.auto_tune);
        let channel_keys = channel_keys_of(&config);
        let ffprobe_permits = config.quality.probe_concurrency.max(1) as usize;
        let quality_queue = Arc::new(crate::quality::queue::QualityQueue::new());
        let probe_cache = Arc::new(crate::quality::cache::ProbeCache::new());
        probe_cache.configure(
            config.quality.probe_cache_enabled && config.quality.enabled,
            config.quality.probe_cache_ttl_secs,
            config.quality.probe_cache_max_entries,
        );
        let probe_runtime = Arc::new(crate::quality::worker::ProbeRuntime::new(&config));
        let prober: Arc<dyn crate::quality::worker::Prober> =
            Arc::new(crate::quality::worker::RealProber);
        let state = Self {
            db_path,
            conn,
            config_store,
            quality_store,
            task_store,
            config: ArcSwap::from_pointee(config),
            channel_keys: ArcSwap::from_pointee(channel_keys),
            sessions: SessionStore::new(ttl),
            users,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(UPSTREAM_TIMEOUT_SECS))
                .user_agent(DEFAULT_USER_AGENT)
                .build()
                .unwrap_or_default(),
            segments,
            playlists: TtlCache::new(Duration::from_secs(5)),
            sources: crate::source_cache::SourceCache::load(&cache_dir, sources_ttl),
            preview_snapshots: crate::preview_snapshot::PreviewSnapshots::new(),
            preview: crate::preview::Manager::new(),
            preview_flv: Arc::new(crate::preview::flv::Manager::new()),
            resolver: crate::resolver::Cache::default(),
            remux: Arc::new(crate::remux::Manager::default()),
            dash_hls: Arc::new(crate::dash_hls::Manager::new()),
            dash_timeshift: Arc::new(crate::dash_timeshift::Manager::new()),
            schedule: Arc::new(crate::schedule::Store::load(&cache_dir, offset_hours)),
            timeshift: Arc::new(crate::timeshift::Manager::default()),
            modes: AddressCache::new(),
            epg,
            epg_store,
            history,
            cache_dir,
            ffmpeg_install: Arc::new(crate::tools::install::Installer::new()),
            ffprobe_ready: tokio::sync::RwLock::new(None),
            ffprobe_pool: ArcSwap::from_pointee(tokio::sync::Semaphore::new(ffprobe_permits)),
            ffprobe_pool_capacity: Mutex::new(ffprobe_permits),
            stats: Stats::default(),
            metrics: Arc::new(crate::metrics::Metrics::new()),
            watchdog: Watchdog::new(),
            health: crate::health::Health::new(),
            quality: crate::quality::state::QualityState::with_queue(quality_queue.clone()),
            quality_queue,
            probe_cache,
            probe_runtime,
            prober: ArcSwap::from_pointee(prober),
            quality_workers_started: std::sync::atomic::AtomicBool::new(false),
            ip_guard: crate::auth::IpGuard::new(),
            play_sessions: crate::auth::SessionGuard::new(),
            rate_limiter: crate::auth::RateLimiter::new(),
            login_guard: crate::auth::LoginGuard::new(),
            unban_quota: crate::auth::UnbanQuota::new(),
            estimate,
            gc_last_run_epoch: std::sync::atomic::AtomicU64::new(0),
            proxy_clients: std::sync::Mutex::new(std::collections::HashMap::new()),
            probe_clients: std::sync::Mutex::new(std::collections::HashMap::new()),
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            admission_lock: Arc::new(tokio::sync::Mutex::new(())),
            sync_pending: Mutex::new(std::collections::HashSet::new()),
            logs,
            started: Instant::now(),
            write_lock: Mutex::new(()),
        };
        state.hydrate_manual_quality()?;
        Ok(state)
    }

    /// 从结果表恢复手工频道的下线状态。重启后订阅渲染不丢失。
    ///
    /// 先按当前配置对账：删除失效结果，归一化不允许隐藏的 hidden。
    /// 只有地址匹配且仍允许隐藏的 hidden 才恢复内存条目。
    pub fn hydrate_manual_quality(&self) -> anyhow::Result<()> {
        let config = self.snapshot();
        let now = crate::schedule::now_epoch();
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction()?;
        crate::quality::manual::reconcile_tx(&tx, &config, &config, now)?;
        let rows = crate::quality::store::QualityStore::manual_entries_tx(&tx)?;
        tx.commit()?;
        drop(conn);
        for result in rows {
            if result.action != "hidden" {
                continue;
            }
            let Some(group) = config.group(&result.gid) else {
                continue;
            };
            let Some(channel) = group
                .channels
                .iter()
                .find(|channel| channel.id == result.cid)
            else {
                continue;
            };
            if channel.source_id.is_empty()
                && result.url_hash == crate::quality::admission::url_hash_hex(&channel.url)
                && crate::quality::rules::manual_hide_allowed(&config, group, channel)
            {
                let entry = crate::quality::state::Entry::from_result(
                    &result,
                    crate::quality::state::url_hash(&channel.url),
                );
                self.quality.put(&result.gid, &result.cid, entry);
            }
        }
        Ok(())
    }

    /// 数据目录：数据库文件所在目录。面板安装的外部工具放在这里。
    pub fn data_dir(&self) -> PathBuf {
        crate::tools::data_dir(&self.db_path)
    }

    pub fn tools_dir(&self) -> PathBuf {
        crate::tools::dir(&self.data_dir())
    }

    pub fn ffmpeg(&self) -> PathBuf {
        crate::tools::ffmpeg(&self.data_dir())
    }

    pub fn ffprobe(&self) -> PathBuf {
        crate::tools::ffprobe(&self.data_dir())
    }

    /// ffprobe 是否可用。首次检测后缓存结果。
    pub async fn ffprobe_ready(&self) -> bool {
        if let Some(value) = *self.ffprobe_ready.read().await {
            return value;
        }
        let mut guard = self.ffprobe_ready.write().await;
        if let Some(value) = *guard {
            return value;
        }
        let output = tokio::process::Command::new(self.ffprobe())
            .arg("-version")
            .output()
            .await;
        let value = output
            .map(|output| output.status.success() && ffprobe_version_ok(&output.stdout))
            .unwrap_or(false);
        *guard = Some(value);
        value
    }

    /// 清除 ffprobe 可用性缓存。安装或删除 ffprobe 后调用。
    pub async fn invalidate_ffprobe_ready(&self) {
        *self.ffprobe_ready.write().await = None;
    }

    /// 取当前配置快照。
    pub fn snapshot(&self) -> Arc<Config> {
        self.config.load_full()
    }

    /// 从数据库重读并替换快照。
    ///
    /// 锁顺序：`admission_lock` → `write_lock` → 连接锁。
    /// 对比内存快照与库内配置，执行替换与质量联动副作用。不写配置行。
    /// 返回 `Ok(false)` 表示库里没有配置。此时保留当前快照。
    pub async fn reload_from_db(&self) -> anyhow::Result<bool> {
        let ffprobe_ready = self.ffprobe_ready().await;
        let _admission = self.admission_lock.lock().await;
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(loaded) = self.config_store.load()? else {
            return Ok(false);
        };
        // 保持旧语义：签名开启但密钥为空时在内存补密钥。
        // 补密钥也是一次配置修改，必须落库；钩子未修改且密钥未变时不写配置行。
        let mut next = loaded;
        let before_secret = next.clone();
        crate::sign::ensure_secret(&mut next);
        let secret_changed = !crate::quality::hooks::config_equal(&before_secret, &next);
        let before_hook = next.clone();
        let old = (*self.snapshot()).clone();
        let mode = ConfigWriteMode::Edit;
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut out = MutationOutput::default();
        let now = crate::schedule::now_epoch();
        let mut effects = crate::quality::hooks::apply_config_effects(
            &tx,
            crate::quality::hooks::HookContext {
                old: &old,
                new: &mut next,
                mode,
                now,
                ffprobe_ready,
            },
        )?;
        out.results.append(&mut effects.results);
        out.delete_keys.append(&mut effects.delete_keys);
        for key in &out.delete_keys {
            self.quality_store.delete_tx(&tx, key)?;
        }
        self.quality_store.upsert_many_tx(&tx, &out.results)?;
        for (key, value) in &out.meta {
            self.quality_store.meta_set_tx(&tx, key, value)?;
        }
        let saved = if !secret_changed && crate::quality::hooks::config_equal(&before_hook, &next) {
            None
        } else {
            let (_, saved) = self.config_store.save_tx(&tx, &next)?;
            Some(saved)
        };
        tx.commit()?;
        // 先释放连接锁与写锁，只保留 admission_lock。
        drop(conn);
        drop(_write);
        let saved = saved.unwrap_or(next);
        // 先清理不再有效的手工内存状态，再替换快照，避免订阅短暂读取旧隐藏。
        crate::quality::hooks::apply_manual_quality_forget(self, &effects, &out.delete_keys);
        // 先替换快照，再执行提交后守卫回调。
        self.replace(saved.clone());
        crate::quality::hooks::apply_post_commit(self, &effects, &saved);
        Ok(true)
    }

    /// 选择频道上游客户端。
    ///
    /// 频道级代理优先于分组级。目标在代理不可用时**不回退**到分组代理或直连；
    /// 这里只对“未配置代理”或代理配置无效（无法构造客户端）回退直连。
    pub fn http_for(&self, gid: &str, cid: &str) -> reqwest::Client {
        let config = self.snapshot();
        let Some(proxy) = config.proxy_for(gid, cid) else {
            return self.http.clone();
        };
        self.client_for_proxy(proxy)
    }

    /// 按代理配置取客户端。相同配置复用同一个客户端。
    ///
    /// 代理地址为空或客户端创建失败时回退直连。
    pub fn client_for_proxy(&self, proxy: &crate::config::model::ProxyCfg) -> reqwest::Client {
        let Some(addr) = proxy.url() else {
            tracing::warn!(kind = %proxy.kind, "代理地址为空；改用直连");
            return self.http.clone();
        };
        let user = proxy.username().unwrap_or("");
        let pass = proxy.password().unwrap_or("");
        let key = proxy_client_cache_key(Some(proxy));
        {
            let cache = self
                .proxy_clients
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(client) = cache.get(&key) {
                return client.clone();
            }
        }
        let built = reqwest::Proxy::all(&addr).and_then(|mut candidate| {
            if !user.is_empty() {
                candidate = candidate.basic_auth(user, pass);
            }
            reqwest::Client::builder()
                .timeout(Duration::from_secs(UPSTREAM_TIMEOUT_SECS))
                .user_agent(DEFAULT_USER_AGENT)
                .proxy(candidate)
                .build()
        });
        match built {
            Ok(client) => {
                let mut cache = self
                    .proxy_clients
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                cache.insert(key, client.clone());
                client
            }
            Err(error) => {
                tracing::warn!(%error, "代理客户端创建失败；改用直连");
                self.http.clone()
            }
        }
    }

    /// 质量探测客户端。重定向上限 5，按代理配置缓存。
    pub fn probe_client_for(&self, gid: &str, cid: &str) -> reqwest::Client {
        let config = self.snapshot();
        let Some(proxy) = config.proxy_for(gid, cid) else {
            return self.probe_client(None, false);
        };
        self.probe_client(Some(proxy), false)
    }

    /// 质量候选的探测客户端。候选尚未进入配置，按给定代理构造。
    pub(crate) fn probe_client_for_candidate(
        &self,
        proxy: Option<&crate::config::model::ProxyCfg>,
    ) -> reqwest::Client {
        self.probe_client(proxy, false)
    }

    /// 不校验证书的质量候选探测客户端。仅用于证书校验失败后的兜底重试。
    pub(crate) fn probe_client_relaxed_for_candidate(
        &self,
        proxy: Option<&crate::config::model::ProxyCfg>,
    ) -> reqwest::Client {
        self.probe_client(proxy, true)
    }

    fn probe_client(
        &self,
        proxy: Option<&crate::config::model::ProxyCfg>,
        relaxed: bool,
    ) -> reqwest::Client {
        let base_key = proxy_client_cache_key(proxy);
        let key = if relaxed {
            format!("relaxed:{base_key}")
        } else {
            base_key
        };
        {
            let cache = self
                .probe_clients
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(client) = cache.get(&key) {
                return client.clone();
            }
        }
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(UPSTREAM_TIMEOUT_SECS))
            .user_agent(DEFAULT_USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(5));
        if relaxed {
            builder = builder.danger_accept_invalid_certs(true);
        }
        if let Some(proxy) = proxy {
            if let Some(addr) = proxy.url() {
                let user = proxy.username().unwrap_or("");
                let pass = proxy.password().unwrap_or("");
                let built = reqwest::Proxy::all(&addr).map(|mut candidate| {
                    if !user.is_empty() {
                        candidate = candidate.basic_auth(user, pass);
                    }
                    candidate
                });
                match built {
                    Ok(candidate) => builder = builder.proxy(candidate),
                    Err(error) => tracing::warn!(%error, "探测代理创建失败；改用直连"),
                }
            }
        }
        match builder.build() {
            Ok(client) => {
                let mut cache = self
                    .probe_clients
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                cache.insert(key, client.clone());
                client
            }
            Err(error) => {
                tracing::warn!(%error, "探测客户端创建失败；改用直连");
                self.http.clone()
            }
        }
    }

    /// 原子替换配置。同时解除全部冷却（S-MODE-17）。
    pub fn replace(&self, config: Config) {
        self.watchdog.clear_all();
        self.segments
            .set_limits(config.cache.segments.per_channel_max);
        self.sources
            .set_ttl(Duration::from_secs(config.cache.ttl.sub_url_secs.max(1)));
        self.estimate.set_auto_tune(config.cache.auto_tune);
        // 配置删除分组/频道后，统计键和频道校验集一起收缩，避免旧键常驻。
        let channel_keys = channel_keys_of(&config);
        let group_ids: HashSet<&str> = config
            .groups
            .iter()
            .map(|group| group.id.as_str())
            .collect();
        self.stats.retain_groups(|id| group_ids.contains(id));
        self.stats.retain_channels(|key| channel_keys.contains(key));
        self.channel_keys.store(Arc::new(channel_keys));
        // 进程许可仅在有效容量变化时重建。进行中的运行继续使用旧许可，结束后不再复用。
        let ffprobe_permits = config.quality.probe_concurrency.max(1) as usize;
        {
            let mut capacity = self
                .ffprobe_pool_capacity
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if *capacity != ffprobe_permits {
                self.ffprobe_pool
                    .store(Arc::new(tokio::sync::Semaphore::new(ffprobe_permits)));
                *capacity = ffprobe_permits;
            }
        }
        // 队列 worker 的全局探测运行时仅在容量变化时按新配置重建。在途许可随旧信号量释放。
        self.probe_runtime.reconfigure(&config);
        self.config.store(Arc::new(config));
    }

    /// 频道键是否在当前配置中。`key` 形如 `gid/cid`。
    pub fn channel_configured(&self, key: &str) -> bool {
        self.channel_keys.load().contains(key)
    }

    /// 外部配置写入口。锁顺序：`admission_lock` → `write_lock` → 连接锁。
    ///
    /// 事务内留出钩子调用点；Task 13 接入 quality::hooks::apply_config_effects。
    /// 提交后在仍持有 admission_lock 时调用守卫回调取消任务（Task 13 接入）。
    pub async fn mutate_config_with_hook<F>(
        &self,
        mode: ConfigWriteMode,
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<MutationOutput>,
    {
        // ffprobe 探测属于进程 I/O。取锁前读取，避免持锁等待。
        let ffprobe_ready = self.ffprobe_ready().await;
        let _admission = self.admission_lock.lock().await;
        let (_, results) =
            self.write_config_inner(mode, ffprobe_ready, RevisionCheck::Skip, change)?;
        Ok(results)
    }

    /// 调用方已持有 admission_lock。不取 admission_lock。
    ///
    /// 供同步、引擎与提交等内部路径使用。
    /// 本函数不能 `.await`。ffprobe 可用性只读缓存；缓存未命中或正在更新时
    /// 传给钩子的值为 `false`。需要准确值时，调用方应在取锁前预热缓存。
    pub fn mutate_config_locked<F>(
        &self,
        mode: ConfigWriteMode,
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<MutationOutput>,
    {
        let ffprobe_ready = self.ffprobe_ready_cached();
        let (_, results) =
            self.write_config_inner(mode, ffprobe_ready, RevisionCheck::Skip, change)?;
        Ok(results)
    }

    /// 读取已缓存的 ffprobe 可用性。未知或正在更新时返回 `false`。
    fn ffprobe_ready_cached(&self) -> bool {
        self.ffprobe_ready
            .try_read()
            .ok()
            .and_then(|guard| *guard)
            .unwrap_or(false)
    }

    /// 事务内执行配置写入。调用方持有 `admission_lock`。
    ///
    /// 锁顺序：`write_lock` → 连接锁。版本检查与钩子调用点都在事务内。
    /// 提交后先释放连接锁与写锁，再替换快照，最后运行提交后回调。
    fn write_config_inner<F>(
        &self,
        mode: ConfigWriteMode,
        ffprobe_ready: bool,
        revision_check: RevisionCheck,
        change: F,
    ) -> anyhow::Result<(u64, Vec<QualityResult>)>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<MutationOutput>,
    {
        self.write_config_inner_with_post_commit(
            mode,
            ffprobe_ready,
            true,
            revision_check,
            change,
            |_| {},
        )
    }

    /// 同 [`Self::write_config_inner`]，并允许注入提交后回调。
    ///
    /// 测试用它验证锁释放与快照替换顺序。Task 13 在这里接入
    /// `quality::hooks::apply_post_commit`。回调运行时：
    /// - 事务已提交；
    /// - 连接锁与写锁已释放；
    /// - 内存快照已替换为 `saved`；
    /// - 调用方持有的 `admission_lock` 仍在。
    fn write_config_inner_with_post_commit<F, H>(
        &self,
        mode: ConfigWriteMode,
        ffprobe_ready: bool,
        apply_hooks: bool,
        revision_check: RevisionCheck,
        change: F,
        post_commit: H,
    ) -> anyhow::Result<(u64, Vec<QualityResult>)>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<MutationOutput>,
        H: FnOnce(&Config),
    {
        let write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let db_config = self.config_store.load_tx(&tx)?;
        // 版本检查必须在闭包、钩子与任何副作用之前完成。
        if let RevisionCheck::Expected(expected) = revision_check {
            let current = db_config
                .as_ref()
                .map(|config| config.revision)
                .unwrap_or(0);
            match expected {
                Some(expected) if expected == current => {}
                _ => return Err(anyhow::Error::new(crate::config::StaleRevision(current))),
            }
        }
        let old = match &db_config {
            Some(config) => config.clone(),
            None => (*self.snapshot()).clone(),
        };
        let mut next = old.clone();
        let mut out = change(&mut next)?;
        // 钩子在事务内对比 `old` 与 `next`，更新 pending/账本/源状态并返回结果。
        let effects = if apply_hooks {
            let now = crate::schedule::now_epoch();
            let mut effects = crate::quality::hooks::apply_config_effects(
                &tx,
                crate::quality::hooks::HookContext {
                    old: &old,
                    new: &mut next,
                    mode,
                    now,
                    ffprobe_ready,
                },
            )?;
            out.results.append(&mut effects.results);
            out.delete_keys.append(&mut effects.delete_keys);
            Some(effects)
        } else {
            None
        };
        // 落库只归一化一次。用实际保存的配置替换快照，避免内存与数据库不一致。
        let (new_revision, saved) = self.config_store.save_tx(&tx, &next)?;
        for key in &out.delete_keys {
            self.quality_store.delete_tx(&tx, key)?;
        }
        self.quality_store.upsert_many_tx(&tx, &out.results)?;
        for (key, value) in &out.meta {
            self.quality_store.meta_set_tx(&tx, key, value)?;
        }
        tx.commit()?;
        // 先释放连接锁与写锁，只保留调用方持有的 admission_lock。
        drop(conn);
        drop(write_guard);
        // 先清理不再有效的手工内存状态，再替换快照，避免订阅短暂读取旧隐藏。
        if let Some(effects) = &effects {
            crate::quality::hooks::apply_manual_quality_forget(self, effects, &out.delete_keys);
        }
        // 先替换快照，再执行提交后守卫回调。
        self.replace(saved.clone());
        // 事务已提交、连接锁与写锁已释放、快照已替换且仍持有 admission_lock。
        if let Some(effects) = &effects {
            crate::quality::hooks::apply_post_commit(self, effects, &saved);
        }
        // `saved` 保留到回调之后，供注入回调观察已保存配置。
        post_commit(&saved);
        Ok((new_revision, out.results))
    }

    /// 保存整份配置。与 [`AppState::mutate`] 共用锁顺序，避免并发丢更新。
    ///
    /// `expected` 与库中版本不同时返回 [`crate::config::StaleRevision`]。
    /// 版本检查在钩子与任何副作用之前完成。每次成功写入都自增版本，并返回新值。
    pub async fn save_config(&self, config: Config, expected: Option<u64>) -> anyhow::Result<u64> {
        let ffprobe_ready = self.ffprobe_ready().await;
        let _admission = self.admission_lock.lock().await;
        let (revision, _) = self.write_config_inner(
            ConfigWriteMode::Edit,
            ffprobe_ready,
            RevisionCheck::Expected(expected),
            move |next| {
                *next = config;
                Ok(MutationOutput::default())
            },
        )?;
        Ok(revision)
    }

    /// 整份替换配置，跳过 `revision` 校验。用于备份恢复等显式覆盖操作。
    ///
    /// 与 [`AppState::save_config`] 共用锁顺序，使用 [`ConfigWriteMode::ReplaceAll`]。
    /// 写入后返回新版本并替换快照。
    pub async fn replace_config(&self, config: Config) -> anyhow::Result<u64> {
        let ffprobe_ready = self.ffprobe_ready().await;
        let _admission = self.admission_lock.lock().await;
        let (revision, _) = self.write_config_inner(
            ConfigWriteMode::ReplaceAll,
            ffprobe_ready,
            RevisionCheck::Skip,
            move |next| {
                *next = config;
                Ok(MutationOutput::default())
            },
        )?;
        Ok(revision)
    }

    /// 只调整分组或频道的基础顺序。
    ///
    /// 排序不改变源计划语义，不运行质量联动钩子；但 `plan_hash` 包含数组顺序，
    /// 所以同一事务内把源状态与 pending 的计划指纹对齐到新顺序，保持代次不变。
    pub async fn mutate_order<F>(&self, change: F) -> anyhow::Result<()>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<()>,
    {
        let _admission = self.admission_lock.lock().await;
        let write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut next = match self.config_store.load_tx(&tx)? {
            Some(config) => config,
            None => (*self.snapshot()).clone(),
        };
        change(&mut next)?;
        let (_, saved) = self.config_store.save_tx(&tx, &next)?;
        crate::quality::hooks::realign_plan_hashes_for_order_tx(
            &tx,
            &saved,
            crate::schedule::now_epoch(),
        )?;
        tx.commit()?;
        drop(conn);
        drop(write_guard);
        self.replace(saved);
        Ok(())
    }

    /// 改配置：读库 → 改 → 落库 → 替换快照。
    ///
    /// 以数据库为唯一事实源，避免内存态覆盖外部直改
    /// （管理 CLI 也写同一个库）。
    pub async fn mutate<F>(&self, change: F) -> anyhow::Result<()>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<()>,
    {
        self.mutate_config_with_hook(ConfigWriteMode::Edit, move |config| {
            change(config)?;
            Ok(MutationOutput::default())
        })
        .await?;
        Ok(())
    }

    /// 改配置并原子写入质量结果。
    ///
    /// 闭包在事务内执行。闭包返回的结果与实际成员变更一起提交。
    pub async fn mutate_admission<F>(
        &self,
        meta: &[(String, String)],
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<Vec<QualityResult>>,
    {
        let meta = meta.to_vec();
        self.mutate_config_with_hook(ConfigWriteMode::Edit, move |config| {
            let results = change(config)?;
            Ok(MutationOutput {
                results,
                meta,
                ..MutationOutput::default()
            })
        })
        .await
    }

    /// 同 [`Self::mutate_admission`]，并在同一事务里删除指定结果键。
    pub async fn mutate_admission_with_delete<F>(
        &self,
        meta: &[(String, String)],
        delete_keys: &[String],
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<Vec<QualityResult>>,
    {
        let meta = meta.to_vec();
        let delete_keys = delete_keys.to_vec();
        self.mutate_config_with_hook(ConfigWriteMode::Edit, move |config| {
            let results = change(config)?;
            Ok(MutationOutput {
                results,
                delete_keys,
                meta,
            })
        })
        .await
    }

    /// 同 [`Self::mutate_admission`]，闭包同时返回要删除的结果键。
    pub async fn mutate_admission_full<F>(
        &self,
        meta: &[(String, String)],
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<(Vec<QualityResult>, Vec<String>)>,
    {
        let meta = meta.to_vec();
        self.mutate_config_with_hook(ConfigWriteMode::Edit, move |config| {
            let (results, delete_keys) = change(config)?;
            Ok(MutationOutput {
                results,
                delete_keys,
                meta,
            })
        })
        .await
    }

    /// 调用方已持有 admission_lock。不取 admission_lock。
    pub fn mutate_admission_locked<F>(
        &self,
        meta: &[(String, String)],
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<Vec<QualityResult>>,
    {
        let meta = meta.to_vec();
        self.mutate_config_locked(ConfigWriteMode::Edit, move |config| {
            let results = change(config)?;
            Ok(MutationOutput {
                results,
                meta,
                ..MutationOutput::default()
            })
        })
    }

    /// 调用方已持有 admission_lock。不取 admission_lock。
    ///
    /// 内部自提交路径使用：与 [`Self::mutate_admission_locked`] 共享事务与锁语义，
    /// 但不运行外部配置联动钩子（`apply_config_effects` / `apply_post_commit`）。
    pub(crate) fn mutate_admission_locked_without_hooks<F>(
        &self,
        meta: &[(String, String)],
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<Vec<QualityResult>>,
    {
        let meta = meta.to_vec();
        let (_, results) = self.write_config_inner_with_post_commit(
            ConfigWriteMode::Edit,
            false,
            false,
            RevisionCheck::Skip,
            move |config| {
                let results = change(config)?;
                Ok(MutationOutput {
                    results,
                    meta,
                    ..MutationOutput::default()
                })
            },
            |_| {},
        )?;
        Ok(results)
    }

    /// 同 [`Self::mutate_admission_full`]，调用方已持有 admission_lock。
    pub fn mutate_admission_full_locked<F>(
        &self,
        meta: &[(String, String)],
        change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where
        F: FnOnce(&mut Config) -> anyhow::Result<(Vec<QualityResult>, Vec<String>)>,
    {
        let meta = meta.to_vec();
        self.mutate_config_locked(ConfigWriteMode::Edit, move |config| {
            let (results, delete_keys) = change(config)?;
            Ok(MutationOutput {
                results,
                delete_keys,
                meta,
            })
        })
    }

    /// 提交质量结果与 meta，不改配置，但与配置写入共用写锁。
    ///
    /// 闭包拿最新配置复核结果。源停用/删除与结果提交因此串行。
    pub fn commit_quality_results<F>(
        &self,
        meta: &[(String, String)],
        mut results: Vec<crate::quality::store::QualityResult>,
        change: F,
    ) -> anyhow::Result<Vec<(String, String, crate::quality::state::Entry)>>
    where
        F: FnOnce(
            &Config,
            &mut Vec<crate::quality::store::QualityResult>,
        ) -> Vec<(String, String, crate::quality::state::Entry)>,
    {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        let config = match self.config_store.load_tx(&tx)? {
            Some(from_db) => from_db,
            None => (*self.snapshot()).clone(),
        };
        let manual = change(&config, &mut results);
        self.quality_store.upsert_many_tx(&tx, &results)?;
        for (key, value) in meta {
            self.quality_store.meta_set_tx(&tx, key, value)?;
        }
        tx.commit()?;
        Ok(manual)
    }

    /// 在写锁与单事务内读取最新配置并执行质量提交。
    ///
    /// 调用方必须先持有 [`AppState::admission_lock`]。闭包返回 `(value, dirty)`。
    /// `dirty=true` 时保存配置，并在提交后替换内存快照。
    pub(crate) fn commit_quality_config_tx<T, F>(&self, change: F) -> anyhow::Result<T>
    where
        F: FnOnce(&rusqlite::Transaction<'_>, &mut Config) -> anyhow::Result<(T, bool)>,
    {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction()?;
        let mut config = match self.config_store.load_tx(&tx)? {
            Some(config) => config,
            None => (*self.snapshot()).clone(),
        };
        let (value, dirty) = change(&tx, &mut config)?;
        let saved = if dirty {
            let (_, saved) = self.config_store.save_tx(&tx, &config)?;
            Some(saved)
        } else {
            None
        };
        tx.commit()?;
        if let Some(saved) = saved {
            self.replace(saved);
        }
        Ok(value)
    }

    /// 启动恢复的无探测 flush。锁顺序：`admission_lock` → `write_lock` → 连接锁。
    ///
    /// 调用方必须在拿 `admission_lock` 前读取实际 ffprobe 就绪状态并传入。
    pub(crate) async fn startup_flush_pending_source(
        &self,
        source_id: &str,
        now: i64,
        ffprobe_ready: bool,
    ) -> anyhow::Result<usize> {
        let _admission = self.admission_lock.lock().await;
        let source_id = source_id.to_string();
        self.commit_quality_config_tx(|tx, config| {
            let before = config.clone();
            let flushed = crate::quality::commit::startup_flush_source_tx(
                tx,
                config,
                &self.quality_store,
                &source_id,
                now,
                ffprobe_ready,
            )?;
            let dirty = !crate::quality::hooks::config_equal(&before, config);
            Ok((flushed, dirty))
        })
    }

    pub fn version(&self) -> &'static str {
        crate::VERSION
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// 在线清单缓存条目数。
    pub fn playlist_cache_entries(&self) -> usize {
        self.playlists.len()
    }
}

/// 输出是否来自 ffprobe。`ffmpeg -version` 不含该标记。
fn ffprobe_version_ok(stdout: &[u8]) -> bool {
    String::from_utf8_lossy(stdout).contains("ffprobe version")
}

/// 收集配置里的 `gid/cid`。统计中间件用它判断请求是否指向真实频道。
fn channel_keys_of(config: &Config) -> HashSet<String> {
    let mut keys = HashSet::new();
    for group in &config.groups {
        for channel in &group.channels {
            keys.insert(format!("{}/{}", group.id, channel.id));
        }
    }
    keys
}

/// 建立缓存子目录。失败只记日志（后续写缓存会再报错）。
fn ensure_cache_dirs(root: &std::path::Path) {
    for name in ["m3u8", "seg_url", "seg_bytes", "sub_url", "dash"] {
        let dir = root.join(name);
        if let Err(err) = std::fs::create_dir_all(&dir) {
            tracing::warn!(dir = %dir.display(), error = %err, "创建缓存目录失败");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{Channel, Group};
    use crate::quality::store::QualityResult;

    fn test_state() -> (std::sync::Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tvb-state-{}", uuid::Uuid::new_v4()));
        let state = AppState::new(
            dir.join("tvb.db"),
            Config::default(),
            std::sync::Arc::new(crate::logging::RingBuffer::default()),
        )
        .expect("state");
        (std::sync::Arc::new(state), dir)
    }

    /// 内存快照必须与落库结果一致：直通同步频道保持继承。
    #[tokio::test]
    async fn mutate_admission_keeps_inherited_passthrough_config() {
        let (state, dir) = test_state();
        state
            .mutate_admission_full(&[], |config| {
                config
                    .playlist
                    .sources
                    .push(crate::config::model::PlaylistSource {
                        id: "s1".into(),
                        playback_mode: "auto".into(),
                        ..crate::config::model::PlaylistSource::default()
                    });
                config.groups.push(Group {
                    id: "g".into(),
                    mode: "passthrough".into(),
                    channels: vec![Channel {
                        id: "c".into(),
                        url: "http://up/c.m3u8".into(),
                        source_id: "s1".into(),
                        ..Channel::default()
                    }],
                    ..Group::default()
                });
                Ok((Vec::new(), Vec::new()))
            })
            .await
            .unwrap();
        let snapshot = state.snapshot();
        let group = snapshot.group("g").expect("分组");
        assert_eq!(group.channels[0].mode, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn replace_keeps_probe_semaphores_when_capacities_unchanged() {
        let (state, dir) = test_state();
        let pool_before = state.ffprobe_pool.load_full();
        let ffprobes_before = state.probe_runtime.ffprobes_arc();
        let captures_before = state.probe_runtime.captures_arc();

        state
            .mutate(|config| {
                config.quality.probe_mode = "full".into();
                config.quality.timeout_secs = config.quality.timeout_secs.saturating_add(5);
                config.quality.interval_hours = 12;
                Ok(())
            })
            .await
            .expect("保存无关配置");
        assert!(std::sync::Arc::ptr_eq(
            &pool_before,
            &state.ffprobe_pool.load_full()
        ));
        assert!(std::sync::Arc::ptr_eq(
            &ffprobes_before,
            &state.probe_runtime.ffprobes_arc()
        ));
        assert!(std::sync::Arc::ptr_eq(
            &captures_before,
            &state.probe_runtime.captures_arc()
        ));

        state
            .mutate(|config| {
                config.quality.probe_concurrency = 2;
                Ok(())
            })
            .await
            .expect("修改探测并发");
        assert!(!std::sync::Arc::ptr_eq(
            &pool_before,
            &state.ffprobe_pool.load_full()
        ));
        assert!(!std::sync::Arc::ptr_eq(
            &ffprobes_before,
            &state.probe_runtime.ffprobes_arc()
        ));
        assert_eq!(state.ffprobe_pool.load().available_permits(), 2);
        assert_eq!(state.probe_runtime.ffprobes_arc().available_permits(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mutate_admission_commits_config_and_results() {
        let (state, dir) = test_state();
        let item = QualityResult {
            key: "sync:s:c".into(),
            action: "admitted".into(),
            ..QualityResult::default()
        };
        let written = state
            .mutate_admission(&[("last_run_at".into(), "1".into())], |config| {
                config.groups.push(Group {
                    id: "g".into(),
                    ..Group::default()
                });
                Ok(vec![item])
            })
            .await
            .unwrap();
        assert_eq!(written.len(), 1);
        assert!(state.snapshot().group("g").is_some());
        assert!(state.quality_store.get("sync:s:c").unwrap().is_some());
        assert_eq!(
            state
                .quality_store
                .meta_get("last_run_at")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mutate_admission_rolls_back_on_closure_error() {
        let (state, dir) = test_state();
        let error = state
            .mutate_admission(&[], |config| {
                config.groups.push(Group {
                    id: "g".into(),
                    ..Group::default()
                });
                anyhow::bail!("stop");
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("stop"));
        assert!(state.snapshot().group("g").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mutate_admission_rolls_back_on_invalid_config() {
        let (state, dir) = test_state();
        let error = state
            .mutate_admission(&[], |config| {
                config.server.bind = String::new();
                Ok(vec![QualityResult {
                    key: "sync:s:c".into(),
                    ..QualityResult::default()
                }])
            })
            .await
            .unwrap_err();
        assert!(!error.to_string().is_empty());
        assert!(state.quality_store.get("sync:s:c").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manual_entries_hydrate_after_restart() {
        let dir = std::env::temp_dir().join(format!("tvb-hydrate-{}", uuid::Uuid::new_v4()));
        let mut config = Config::default();
        config.quality.enabled = true;
        config.groups.push(Group {
            id: "g1".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/live.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        state
            .quality_store
            .upsert(&QualityResult {
                key: "channel:g1/c1".into(),
                scope: "manual".into(),
                action: "hidden".into(),
                reason: "unreachable".into(),
                gid: "g1".into(),
                cid: "c1".into(),
                url_hash: crate::quality::admission::url_hash_hex("http://up/live.m3u8"),
                checked_at: 1,
                ..QualityResult::default()
            })
            .unwrap();
        state.hydrate_manual_quality().unwrap();
        assert!(state.quality.get("g1", "c1").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn grace_kept_manual_result_is_not_hydrated() {
        let dir = std::env::temp_dir().join(format!("tvb-hydrate-{}", uuid::Uuid::new_v4()));
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g1".into(),
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/live.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        state
            .quality_store
            .upsert(&QualityResult {
                key: "channel:g1/c1".into(),
                scope: "manual".into(),
                action: "kept".into(),
                reason: "unreachable".into(),
                gid: "g1".into(),
                cid: "c1".into(),
                url_hash: crate::quality::admission::url_hash_hex("http://up/live.m3u8"),
                checked_at: 1,
                ..QualityResult::default()
            })
            .unwrap();
        state.hydrate_manual_quality().unwrap();
        assert!(
            state.quality.get("g1", "c1").is_none(),
            "宽限内保留不得恢复为失败状态"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hydrate_normalizes_hidden_when_offline_on_fail_is_off() {
        let dir = std::env::temp_dir().join(format!("tvb-hydrate-{}", uuid::Uuid::new_v4()));
        let mut config = Config::default();
        config.quality.enabled = true;
        config.groups.push(Group {
            id: "g1".into(),
            offline_on_fail: false,
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/live.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        state
            .quality_store
            .upsert(&QualityResult {
                key: "channel:g1/c1".into(),
                scope: "manual".into(),
                action: "hidden".into(),
                reason: "unreachable".into(),
                ok: false,
                gid: "g1".into(),
                cid: "c1".into(),
                url_hash: crate::quality::admission::url_hash_hex("http://up/live.m3u8"),
                checked_at: 1,
                ..QualityResult::default()
            })
            .unwrap();
        state.hydrate_manual_quality().unwrap();
        assert!(
            state.quality.get("g1", "c1").is_none(),
            "关闭失败隐藏后不得恢复隐藏状态"
        );
        let row = state.quality_store.get("channel:g1/c1").unwrap().unwrap();
        assert_eq!(row.action, "kept");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hydrate_deletes_result_for_changed_url() {
        let dir = std::env::temp_dir().join(format!("tvb-hydrate-{}", uuid::Uuid::new_v4()));
        let mut config = Config::default();
        config.quality.enabled = true;
        config.groups.push(Group {
            id: "g1".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "c1".into(),
                url: "http://up/new.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        state
            .quality_store
            .upsert(&QualityResult {
                key: "channel:g1/c1".into(),
                scope: "manual".into(),
                action: "hidden".into(),
                reason: "unreachable".into(),
                ok: false,
                gid: "g1".into(),
                cid: "c1".into(),
                url_hash: crate::quality::admission::url_hash_hex("http://up/old.m3u8"),
                checked_at: 1,
                ..QualityResult::default()
            })
            .unwrap();
        state.hydrate_manual_quality().unwrap();
        assert!(state.quality_store.get("channel:g1/c1").unwrap().is_none());
        assert!(state.quality.get("g1", "c1").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ffprobe_version_marker_is_required() {
        assert!(ffprobe_version_ok(b"ffprobe version 6.1"));
        assert!(!ffprobe_version_ok(b"ffmpeg version 6.1"));
    }

    #[tokio::test]
    async fn mutate_config_with_hook_waits_for_admission_lock() {
        let (state, dir) = test_state();
        // 预热 ffprobe 缓存，避免把首次探测耗时算进等待窗口。
        let _ = state.ffprobe_ready().await;
        let guard = state.admission_lock.clone().lock_owned().await;
        let task_state = state.clone();
        let mut handle = tokio::spawn(async move {
            task_state
                .mutate(|config| {
                    config.groups.push(Group {
                        id: "g".into(),
                        ..Group::default()
                    });
                    Ok(())
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !handle.is_finished(),
            "持有 admission_lock 时写配置必须等待"
        );
        drop(guard);
        tokio::time::timeout(Duration::from_secs(2), &mut handle)
            .await
            .expect("释放锁后应完成")
            .expect("任务未 panic")
            .expect("写配置成功");
        assert!(state.snapshot().group("g").is_some());
        let saved = state.config_store.load().unwrap().expect("库内配置");
        assert!(saved.group("g").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mutate_config_locked_does_not_wait_for_admission_lock() {
        let (state, dir) = test_state();
        let _guard = state.admission_lock.lock().await;
        state
            .mutate_config_locked(ConfigWriteMode::Edit, |config| {
                config.groups.push(Group {
                    id: "locked".into(),
                    ..Group::default()
                });
                Ok(MutationOutput::default())
            })
            .unwrap();
        assert!(state.snapshot().group("locked").is_some());
        let saved = state.config_store.load().unwrap().expect("库内配置");
        assert!(saved.group("locked").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn post_commit_callback_sees_replaced_snapshot_without_locks() {
        let (state, dir) = test_state();
        let expected_bind = "127.0.0.1:4321".to_string();
        let observed = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let hook_state = state.clone();
        let hook_expected = expected_bind.clone();
        let hook_observed = observed.clone();
        state
            .write_config_inner_with_post_commit(
                ConfigWriteMode::Edit,
                false,
                true,
                RevisionCheck::Skip,
                |config| {
                    config.server.bind = expected_bind.clone();
                    Ok(MutationOutput::default())
                },
                move |saved| {
                    assert_eq!(saved.server.bind, hook_expected);
                    assert_eq!(hook_state.snapshot().server.bind, hook_expected);
                    assert!(
                        hook_state.write_lock.try_lock().is_ok(),
                        "提交后回调不得持有 write_lock"
                    );
                    assert!(
                        hook_state.conn.try_lock().is_ok(),
                        "提交后回调不得持有连接锁"
                    );
                    *hook_observed.lock().unwrap() = saved.server.bind.clone();
                },
            )
            .unwrap();
        assert_eq!(observed.lock().unwrap().as_str(), expected_bind.as_str());
        let saved = state.config_store.load().unwrap().expect("库内配置");
        assert_eq!(saved.server.bind, expected_bind);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn save_config_revision_conflict_leaves_database_unchanged() {
        let (state, dir) = test_state();
        let before = state.config_store.load().unwrap().expect("初始配置");
        // 种子 pending 与结果，确认版本冲突不改动质量数据。
        {
            let mut conn = state.conn.lock().unwrap();
            let tx = conn.transaction().unwrap();
            crate::quality::task_store::TaskStore::replace_source_pending_tx(
                &tx,
                "s1",
                &[crate::quality::task_store::NewPending {
                    source_id: "s1".into(),
                    incarnation: "inc".into(),
                    generation: 1,
                    kind: crate::quality::identity::PendingKind::New,
                    existing_gid: String::new(),
                    existing_cid: String::new(),
                    existing_key: String::new(),
                    existing_url_hash: String::new(),
                    planned_key: "k1".into(),
                    candidate_fingerprint: "fp".into(),
                    payload_version: 1,
                    payload: "{}".into(),
                    plan_hash: "plan".into(),
                    state: crate::quality::task_store::PendingState::AwaitingProbe,
                    attempts: 0,
                    guard_scope: crate::quality::task_store::GuardScope::Source,
                    next_due: 0,
                }],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        state
            .quality_store
            .upsert(&QualityResult {
                key: "sync:s1:k1".into(),
                action: "admitted".into(),
                ..QualityResult::default()
            })
            .unwrap();
        let queued_at = crate::schedule::now_epoch();
        let task = crate::quality::queue::Task::admission_sync(
            crate::quality::queue::SlotKey::Source("s1".into()),
            "s1",
            "inc",
            1,
            None,
            false,
            queued_at,
        );
        assert_eq!(
            state.quality_queue.enqueue(task, queued_at),
            crate::quality::queue::EnqueueOutcome::Queued
        );
        let mut next = before.clone();
        next.server.bind = "127.0.0.1:1".into();
        let stale = state
            .save_config(next, Some(before.revision + 1))
            .await
            .unwrap_err();
        assert!(stale
            .downcast_ref::<crate::config::StaleRevision>()
            .is_some());
        let after = state.config_store.load().unwrap().expect("库内配置");
        assert_eq!(after.revision, before.revision);
        assert_eq!(after.server.bind, before.server.bind);
        assert_eq!(state.snapshot().server.bind, before.server.bind);
        let pending = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].planned_key, "k1");
        assert!(state.quality_store.get("sync:s1:k1").unwrap().is_some());
        assert_eq!(
            state.quality_queue.snapshot(queued_at).queued,
            1,
            "版本冲突不得运行提交后取消"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn hook_test_config() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config
            .playlist
            .sources
            .push(crate::config::model::PlaylistSource {
                id: "s1".into(),
                name: "s1".into(),
                url: "http://up/list.m3u".into(),
                enabled: true,
                mode: "sync".into(),
                ..crate::config::model::PlaylistSource::default()
            });
        config
            .playlist
            .sources
            .push(crate::config::model::PlaylistSource {
                id: "s2".into(),
                name: "s2".into(),
                url: "http://up/list2.m3u".into(),
                enabled: true,
                mode: "sync".into(),
                ..crate::config::model::PlaylistSource::default()
            });
        config
    }

    fn hook_test_pending(now: i64) -> crate::quality::task_store::NewPending {
        use crate::quality::identity::PENDING_PAYLOAD_VERSION;
        let payload = crate::quality::task_store::PendingPayload {
            channel: crate::subscription::PlannedChannel {
                key: "k1".into(),
                id_base: "id-k1".into(),
                name: "频道k1".into(),
                source_name: "频道k1".into(),
                rule_key: format!("url:{}", crate::naming::address_hash("http://up/k1.m3u8")),
                output_hidden: false,
                match_rule: String::new(),
                url: "http://up/k1.m3u8".into(),
                source_group: "新组".into(),
                target: "group:新组".into(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: crate::subscription::PlannedGroup {
                original: "新组".into(),
                target: "group:新组".into(),
                name: "新组".into(),
                merge_id: String::new(),
                count: 1,
                quality: None,
            },
        };
        crate::quality::task_store::NewPending {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            kind: crate::quality::identity::PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: "k1".into(),
            candidate_fingerprint: "fp".into(),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).unwrap(),
            plan_hash: "plan".into(),
            state: crate::quality::task_store::PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: crate::quality::task_store::GuardScope::Source,
            next_due: now,
        }
    }

    fn seed_hook_state(state: &AppState, inc: &str, generation: u64) {
        let config = state.snapshot();
        let now = crate::schedule::now_epoch();
        let mut conn = state.conn.lock().unwrap();
        let tx = conn.transaction().unwrap();
        let source = config.playlist.sources[0].clone();
        let plan_hash = crate::quality::identity::plan_hash(&config, &source);
        crate::quality::task_store::TaskStore::put_source_state_tx(
            &tx,
            &crate::quality::task_store::SourceState {
                source_id: "s1".into(),
                incarnation: inc.into(),
                generation,
                plan_hash,
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: now,
            },
        )
        .unwrap();
        crate::quality::task_store::TaskStore::replace_source_pending_tx(
            &tx,
            "s1",
            &[hook_test_pending(now)],
        )
        .unwrap();
        crate::quality::task_store::TaskStore::ledger_put_tx(
            &tx,
            &crate::quality::task_store::LedgerRow {
                source_id: "s1".into(),
                incarnation: inc.into(),
                candidate_fingerprint: "fp".into(),
                source_key: "k1".into(),
                url_hash: "url".into(),
                rule_hash: "rule".into(),
                probe_fingerprint: "probe".into(),
                status: crate::quality::task_store::LedgerStatus::Measured,
                attempts: 0,
                checked_at: now,
                next_check_at: 0,
                measurement: "{}".into(),
            },
        )
        .unwrap();
        tx.commit().unwrap();
    }

    fn enqueue_source_task(state: &AppState, source_id: &str) {
        let now = crate::schedule::now_epoch();
        let task = crate::quality::queue::Task::admission_sync(
            crate::quality::queue::SlotKey::Source(source_id.into()),
            source_id,
            "inc",
            1,
            None,
            false,
            now,
        );
        assert_eq!(
            state.quality_queue.enqueue(task, now),
            crate::quality::queue::EnqueueOutcome::Queued
        );
    }

    #[tokio::test]
    async fn quality_disable_hook_flushes_pending_and_persists_results() {
        let dir = std::env::temp_dir().join(format!("tvb-hook-state-{}", uuid::Uuid::new_v4()));
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                hook_test_config(),
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        seed_hook_state(&state, "inc", 1);
        enqueue_source_task(&state, "s1");
        let before = crate::schedule::now_epoch();
        state
            .mutate(|config| {
                config.quality.enabled = false;
                Ok(())
            })
            .await
            .unwrap();
        let snapshot = state.snapshot();
        assert!(!snapshot.quality.enabled);
        let added = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.source_id == "s1" && channel.source_key == "k1")
            .expect("flush 候选写入配置快照");
        assert!(!added.id.is_empty());
        let saved = state.config_store.load().unwrap().expect("库内配置");
        assert!(saved
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_key == "k1"));
        let result = state
            .quality_store
            .get("sync:s1:k1")
            .unwrap()
            .expect("flush 结果落库");
        assert_eq!(result.action, "admitted");
        assert!(result.ok);
        assert!(result.measured_at >= before);
        assert!(!result.cached);
        assert_eq!(result.attempts, 0);
        assert_eq!(result.guard_scope, "source");
        let after_state = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("源状态");
        assert_eq!(after_state.generation, 2);
        assert_eq!(result.source_generation, 2);
        assert!(state.task_store.all_pending().unwrap().is_empty());
        assert!(state
            .task_store
            .ledger_get("s1", "inc", "fp")
            .unwrap()
            .is_none());
        assert_eq!(state.quality_queue.snapshot(before).queued, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn url_replacement_cancels_only_affected_source_tasks_after_commit() {
        let dir = std::env::temp_dir().join(format!("tvb-hook-state-{}", uuid::Uuid::new_v4()));
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                hook_test_config(),
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        seed_hook_state(&state, "inc", 1);
        enqueue_source_task(&state, "s1");
        enqueue_source_task(&state, "s2");
        state
            .mutate(|config| {
                config.playlist.sources[0].url = "http://up/other.m3u".into();
                Ok(())
            })
            .await
            .unwrap();
        let after = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("s1 状态");
        assert_ne!(after.incarnation, "inc");
        assert_eq!(after.generation, 1);
        assert!(after.resync_due > 0);
        assert!(state
            .task_store
            .pending_for_source("s1")
            .unwrap()
            .is_empty());
        assert!(state
            .task_store
            .ledger_get("s1", "inc", "fp")
            .unwrap()
            .is_none());
        let snapshot = state.quality_queue.snapshot(crate::schedule::now_epoch());
        assert_eq!(snapshot.slots.len(), 1, "只保留未受影响源的排队任务");
        assert_eq!(
            snapshot.slots[0].slot,
            crate::quality::queue::SlotKey::Source("s2".into())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn add_planned_sync_channel(config: &mut Config) {
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "组".into(),
            channels: vec![Channel {
                id: "c1".into(),
                name: "A".into(),
                url: "http://up/a.m3u8".into(),
                source_id: "s1".into(),
                source_key: "k1".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
    }

    #[tokio::test]
    async fn mutate_admission_locked_without_hooks_skips_config_effects() {
        let dir = std::env::temp_dir().join(format!("tvb-hook-state-{}", uuid::Uuid::new_v4()));
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                hook_test_config(),
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        seed_hook_state(&state, "inc", 1);
        enqueue_source_task(&state, "s1");
        let before_snapshot = state.snapshot();
        let before_revision = before_snapshot.revision;
        let before_plan_hash = crate::quality::identity::plan_hash(
            &before_snapshot,
            &before_snapshot.playlist.sources[0],
        );
        let guard = state.admission_lock.lock().await;
        let written = state
            .mutate_admission_locked_without_hooks(
                &[("last_run_at".into(), "7".into())],
                |config| {
                    add_planned_sync_channel(config);
                    Ok(vec![QualityResult {
                        key: "sync:s1:k2".into(),
                        action: "admitted".into(),
                        ..QualityResult::default()
                    }])
                },
            )
            .expect("内部无钩子写入");
        drop(guard);
        assert_eq!(written.len(), 1);
        let snapshot = state.snapshot();
        assert!(snapshot.group("g").is_some(), "配置写入必须替换内存快照");
        let saved = state.config_store.load().unwrap().expect("库内配置");
        assert!(saved.group("g").is_some());
        assert_eq!(snapshot.revision, saved.revision);
        assert_eq!(saved.revision, before_revision + 1);
        let after_plan_hash =
            crate::quality::identity::plan_hash(&saved, &saved.playlist.sources[0]);
        assert_ne!(after_plan_hash, before_plan_hash, "测试必须改变 plan_hash");
        assert!(state.quality_store.get("sync:s1:k2").unwrap().is_some());
        assert_eq!(
            state
                .quality_store
                .meta_get("last_run_at")
                .unwrap()
                .as_deref(),
            Some("7")
        );
        let after = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("s1 状态");
        assert_eq!(after.incarnation, "inc");
        assert_eq!(after.generation, 1, "无钩子入口不得自增源代次");
        assert_eq!(after.resync_due, 0, "无钩子入口不得设置 resync_due");
        assert_eq!(
            after.plan_hash, before_plan_hash,
            "无钩子入口不得改写源规划指纹"
        );
        assert_eq!(state.task_store.pending_for_source("s1").unwrap().len(), 1);
        assert!(state
            .task_store
            .ledger_get("s1", "inc", "fp")
            .unwrap()
            .is_some());
        assert_eq!(
            state
                .quality_queue
                .snapshot(crate::schedule::now_epoch())
                .queued,
            1,
            "无钩子入口不得取消排队任务"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mutate_admission_locked_still_runs_config_effects() {
        let dir = std::env::temp_dir().join(format!("tvb-hook-state-{}", uuid::Uuid::new_v4()));
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                hook_test_config(),
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        seed_hook_state(&state, "inc", 1);
        enqueue_source_task(&state, "s1");
        let guard = state.admission_lock.lock().await;
        state
            .mutate_admission_locked(&[], |config| {
                add_planned_sync_channel(config);
                Ok(Vec::new())
            })
            .expect("内部有钩子写入");
        drop(guard);
        let after = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("s1 状态");
        assert_eq!(after.generation, 2, "规划变更仍应触发钩子自增代次");
        assert!(after.resync_due > 0, "规划变更仍应触发钩子设置 resync_due");
        assert!(state
            .task_store
            .pending_for_source("s1")
            .unwrap()
            .is_empty());
        assert_eq!(
            state
                .quality_queue
                .snapshot(crate::schedule::now_epoch())
                .queued,
            0,
            "规划变更仍应触发提交后取消源任务"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn failed_config_write_rolls_back_hook_state_and_keeps_queue() {
        let dir = std::env::temp_dir().join(format!("tvb-hook-state-{}", uuid::Uuid::new_v4()));
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                hook_test_config(),
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        seed_hook_state(&state, "inc", 1);
        enqueue_source_task(&state, "s1");
        let error = state
            .mutate(|config| {
                config.playlist.sources[0].url = "http://up/other.m3u".into();
                config.server.bind = String::new();
                Ok(())
            })
            .await
            .expect_err("无效配置必须回滚");
        assert!(!error.to_string().is_empty());
        assert_eq!(
            state.snapshot().playlist.sources[0].url,
            "http://up/list.m3u"
        );
        let after = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("s1 状态");
        assert_eq!(after.incarnation, "inc");
        assert_eq!(after.generation, 1);
        assert_eq!(state.task_store.pending_for_source("s1").unwrap().len(), 1);
        assert!(state
            .task_store
            .ledger_get("s1", "inc", "fp")
            .unwrap()
            .is_some());
        assert_eq!(
            state
                .quality_queue
                .snapshot(crate::schedule::now_epoch())
                .queued,
            1,
            "事务回滚不得运行提交后取消"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reload_from_db_applies_config_hook_effects() {
        let dir = std::env::temp_dir().join(format!("tvb-hook-state-{}", uuid::Uuid::new_v4()));
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                hook_test_config(),
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        seed_hook_state(&state, "inc", 1);
        let mut external = (*state.snapshot()).clone();
        external.playlist.sources[0].url = "http://up/external.m3u".into();
        state.config_store.save(&external).unwrap();
        let revision = state.config_store.load().unwrap().unwrap().revision;
        assert!(state.reload_from_db().await.unwrap());
        assert_eq!(
            state.snapshot().playlist.sources[0].url,
            "http://up/external.m3u"
        );
        assert_eq!(
            state.config_store.load().unwrap().unwrap().revision,
            revision,
            "钩子未修改配置时 reload 不写配置行"
        );
        let after = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("s1 状态");
        assert_ne!(after.incarnation, "inc");
        assert_eq!(after.generation, 1);
        assert!(after.resync_due > 0);
        assert!(state
            .task_store
            .pending_for_source("s1")
            .unwrap()
            .is_empty());
        assert!(state
            .task_store
            .ledger_get("s1", "inc", "fp")
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reload_quality_disabled_flushes_pending_and_saves_config() {
        let dir = std::env::temp_dir().join(format!("tvb-hook-state-{}", uuid::Uuid::new_v4()));
        let state = std::sync::Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                hook_test_config(),
                std::sync::Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        seed_hook_state(&state, "inc", 1);
        let mut external = (*state.snapshot()).clone();
        external.quality.enabled = false;
        state.config_store.save(&external).unwrap();
        let before = state.config_store.load().unwrap().unwrap().revision;

        assert!(state.reload_from_db().await.unwrap());

        let saved = state.config_store.load().unwrap().expect("库内配置");
        assert!(!saved.quality.enabled);
        assert!(saved
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_id == "s1" && channel.source_key == "k1"));
        assert!(
            saved.revision > before,
            "flush 修改配置时必须落库并递增版本"
        );
        assert!(state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_key == "k1"));
        let result = state
            .quality_store
            .get("sync:s1:k1")
            .unwrap()
            .expect("flush 结果写入");
        assert_eq!(result.action, "admitted");
        assert!(result.ok);
        assert!(!result.cached);
        assert!(state
            .task_store
            .pending_for_source("s1")
            .unwrap()
            .is_empty());
        assert!(state
            .task_store
            .ledger_get("s1", "inc", "fp")
            .unwrap()
            .is_none());

        let saved_revision = saved.revision;
        assert!(state.reload_from_db().await.unwrap());
        let loaded = state.config_store.load().unwrap().expect("库内配置");
        assert_eq!(
            loaded.revision, saved_revision,
            "无变更 reload 不得再次写配置"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn concurrent_mutations_serialize_without_lost_update() {
        let (state, dir) = test_state();
        let before = state
            .config_store
            .load()
            .unwrap()
            .expect("初始配置")
            .revision;
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let first = {
            let state = state.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                state
                    .mutate(|config| {
                        config.groups.push(Group {
                            id: "a".into(),
                            ..Group::default()
                        });
                        Ok(())
                    })
                    .await
            })
        };
        let second = {
            let state = state.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                state
                    .mutate(|config| {
                        config.groups.push(Group {
                            id: "b".into(),
                            ..Group::default()
                        });
                        Ok(())
                    })
                    .await
            })
        };
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        let snapshot = state.snapshot();
        assert!(snapshot.group("a").is_some());
        assert!(snapshot.group("b").is_some());
        let saved = state.config_store.load().unwrap().expect("库内配置");
        assert!(saved.group("a").is_some());
        assert!(saved.group("b").is_some());
        assert_eq!(saved.revision, before + 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reload_from_db_persists_generated_slice_secret() {
        let (state, dir) = test_state();
        let revision_before = state
            .config_store
            .load()
            .unwrap()
            .expect("初始配置")
            .revision;
        // 模拟旧库：签名开启但落库密钥为空。
        let mut raw = (*state.snapshot()).clone();
        raw.auth.token_enabled = true;
        raw.auth.slice_sign_enabled = true;
        raw.auth.slice_sign_secret.clear();
        {
            let conn = state.conn.lock().unwrap();
            conn.execute(
                "UPDATE settings SET value = ?1 WHERE key = ?2",
                rusqlite::params![serde_json::to_string(&raw).unwrap(), crate::db::CONFIG_KEY],
            )
            .unwrap();
        }

        assert!(state.reload_from_db().await.unwrap());
        let first = state.config_store.load().unwrap().expect("库内配置");
        assert!(
            !first.auth.slice_sign_secret.is_empty(),
            "reload 必须持久化补出的切片签名密钥"
        );
        assert_eq!(
            state.snapshot().auth.slice_sign_secret,
            first.auth.slice_sign_secret,
            "内存快照与库内密钥一致"
        );
        assert!(
            first.revision > revision_before,
            "补密钥必须写入配置并递增版本"
        );

        assert!(state.reload_from_db().await.unwrap());
        let second = state.config_store.load().unwrap().expect("库内配置");
        assert_eq!(
            second.auth.slice_sign_secret, first.auth.slice_sign_secret,
            "二次 reload 必须保持同一个密钥"
        );
        assert_eq!(
            second.revision, first.revision,
            "密钥未变时 reload 不重复写配置"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn proxy_client_caches_separate_credential_boundaries() {
        use crate::config::model::ProxyCfg;

        let (state, dir) = test_state();
        let left = ProxyCfg {
            kind: "http".into(),
            addr: "http://proxy.example:8080".into(),
            user: Some("alice|p".into()),
            pass: Some("q".into()),
        };
        let right = ProxyCfg {
            kind: "http".into(),
            addr: "http://proxy.example:8080".into(),
            user: Some("alice".into()),
            pass: Some("p|q".into()),
        };
        let left_key = proxy_client_cache_key(Some(&left));
        let right_key = proxy_client_cache_key(Some(&right));
        assert_eq!(
            left_key,
            proxy_client_cache_key(Some(&left.clone())),
            "相同代理凭据 key 稳定"
        );
        assert_ne!(left_key, right_key, "凭据边界不得因 | 碰撞");
        assert_ne!(left_key, "direct");
        assert_eq!(proxy_client_cache_key(None), "direct");

        let _ = state.client_for_proxy(&left);
        let _ = state.client_for_proxy(&right);
        {
            let cache = state.proxy_clients.lock().unwrap();
            assert_eq!(cache.len(), 2, "两种凭据必须各自缓存客户端");
            assert!(cache.contains_key(&left_key));
            assert!(cache.contains_key(&right_key));
        }

        let _ = state.probe_client_for_candidate(Some(&left));
        let _ = state.probe_client_for_candidate(Some(&right));
        let _ = state.probe_client_for_candidate(None);
        {
            let cache = state.probe_clients.lock().unwrap();
            assert_eq!(cache.len(), 3, "探测客户端缓存同样区分凭据与直连");
            assert!(cache.contains_key(&left_key));
            assert!(cache.contains_key(&right_key));
            assert!(cache.contains_key("direct"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mutate_order_realigns_plan_hashes_without_bumping_generation() {
        use crate::quality::identity::{PendingKind, PENDING_PAYLOAD_VERSION};
        use crate::quality::task_store::{
            GuardScope, NewPending, PendingState, SourceState, TaskStore,
        };

        let (state, dir) = test_state();
        let mut config = (*state.snapshot()).clone();
        config
            .playlist
            .sources
            .push(crate::config::model::PlaylistSource {
                id: "s1".into(),
                name: "源".into(),
                url: "http://up/list.m3u".into(),
                mode: "sync".into(),
                enabled: true,
                ..Default::default()
            });
        config.groups.push(Group {
            id: "g1".into(),
            name: "同步组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            mode: "proxy".into(),
            channels: vec![
                Channel {
                    id: "c1".into(),
                    url: "http://up/c1.m3u8".into(),
                    source_id: "s1".into(),
                    source_key: "k1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
                Channel {
                    id: "c2".into(),
                    url: "http://up/c2.m3u8".into(),
                    source_id: "s1".into(),
                    source_key: "k2".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });
        state.replace_config(config).await.expect("保存配置");

        let before_config = state.snapshot();
        let source = before_config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == "s1")
            .expect("源")
            .clone();
        let before_hash = crate::quality::identity::plan_hash(&before_config, &source);
        let seeded_state = SourceState {
            source_id: "s1".into(),
            incarnation: "inc-order".into(),
            generation: 7,
            plan_hash: before_hash.clone(),
            resync_due: 99,
            recovery_attempts: 2,
            recovery_next_due: 55,
            updated_at: 10,
        };
        let pending = NewPending {
            source_id: "s1".into(),
            incarnation: "inc-order".into(),
            generation: 7,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: "k3".into(),
            candidate_fingerprint: "fp".into(),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: "{}".into(),
            plan_hash: before_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
        };
        state
            .task_store
            .with_tx(|tx| {
                TaskStore::put_source_state_tx(tx, &seeded_state)?;
                TaskStore::replace_source_pending_tx(tx, "s1", std::slice::from_ref(&pending))
            })
            .expect("写入源状态与 pending");

        state
            .mutate_order(|config| {
                let group = config
                    .groups
                    .iter_mut()
                    .find(|group| group.id == "g1")
                    .expect("分组");
                group.channels.reverse();
                Ok(())
            })
            .await
            .expect("调整顺序");

        let after_config = state.snapshot();
        let after_hash = crate::quality::identity::plan_hash(&after_config, &source);
        assert_ne!(after_hash, before_hash, "排序必须改变 plan_hash");
        let saved = state
            .task_store
            .source_state("s1")
            .expect("查询源状态")
            .expect("源状态存在");
        assert_eq!(saved.plan_hash, after_hash, "源状态指纹必须对齐新顺序");
        assert_eq!(saved.generation, 7, "排序不得递增代次");
        assert_eq!(saved.incarnation, "inc-order");
        assert_eq!(saved.resync_due, 99, "排序不得设置重新同步标记");
        assert_eq!(saved.recovery_attempts, 2);
        assert_eq!(saved.recovery_next_due, 55);
        let rows = state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].plan_hash, after_hash, "pending 指纹必须对齐新顺序");
        assert_eq!(rows[0].generation, 7, "pending 代次不得变化");
        let _ = std::fs::remove_dir_all(dir);
    }
}
