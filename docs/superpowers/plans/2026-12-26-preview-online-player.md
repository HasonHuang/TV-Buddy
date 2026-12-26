# 频道预览与在线播放 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在分组管理与订阅源频道行提供点击预览播放，并新增「在线播放」管理员页面；播放器使用 Video.js 10 + HlsJsVideo（hls.js），调试面板自研并展示统计、码率档位、网络、清单与日志。

**Architecture:** 后端新增临时预览会话服务，把任意频道地址或上游地址统一转成同源 HLS（MPD 复用 DASH→HLS）或同源直链代理。前端按需加载 Video.js 10 与 hls.js，读取 `HlsJsVideo` 暴露的原始 hls.js 实例驱动自研调试面板；预览弹窗与在线播放页共用同一套组件。

**Tech Stack:** Rust（axum、reqwest、serde）、React 18、Vite、Video.js 10（`@videojs/react`、`@videojs/hlsjs-video`）、hls.js 1.7.5。

**Spec:** `docs/superpowers/specs/2026-12-26-channel-preview-online-player-design.md`

## Global Constraints

- 仅管理员可创建/删除预览会话；普通用户返回 `403`。
- 只允许 `http` 与 `https`；拒绝其他协议。
- 预览会话不修改频道、分组、源配置；不写入频道切片索引；默认 600 秒无访问过期；并发上限 8；超限 `429`。
- 同源播放地址只使用不可猜测的 32 位十六进制会话 ID，会话删除后立即失效。
- MPD 预览复用现有 DASH→HLS 能力；不引入 dash.js 或 `DashVideo`。
- 前端新增依赖只允许 `@videojs/react@10.10.0`、`@videojs/hlsjs-video@10.10.0` 与直接声明的 `hls.js@1.7.5`。
- 不引入 UI 组件库（除 Video.js 播放器壳）、图标库或字体库；自研调试 UI 使用现有令牌。
- 新颜色必须写入 `:root` 与 `:root[data-theme='dark']` 两套令牌：`--player-bg`、`--player-ink`、`--player-scrim`。
- 日志与网络列表上限 500 / 200 条；日志中的令牌与签名段打码。
- 不使用 `!important`；不写死颜色、圆角、控件高度、过渡时长。
- 每次提交只包含本任务文件；提交信息沿用中文 Conventional Commits 风格。

## Review Focus

- 会话 ID 被任意外部请求枚举：ID 必须 128 位随机，未知 ID 一律 `404`，不得回显上游地址。
- 上游重定向与相对清单地址：HLS 清单改写必须基于响应最终地址解析，不能使用请求前地址。
- 源请求头与访问令牌泄露：`source_id` 继承的请求头与在线页请求头只发给目标上游，不写入日志或响应；日志打码。
- 直链媒体 Range 请求：浏览器拖动进度需要 `Range` 透传，响应保留 `206`、`Content-Range`、`Accept-Ranges`。
- 订阅源未保存频道的 URL 为空或非法：前端禁用按钮并给出可读说明；后端也拒绝并返回结构化 `reason`。
- 预览会话清理：关闭弹窗或离开在线播放页必须调用 `DELETE`；组件卸载不得继续请求分片。

---

### Task 1: 预览会话存储与生命周期

**Files:**
- Create: `src/preview/mod.rs`
- Modify: `src/lib.rs`（注册 `pub mod preview;`）
- Modify: `src/state.rs`（`AppState` 新增 `pub preview: crate::preview::Manager`，在 `AppState::new` 初始化）
- Test: `src/preview/mod.rs` 内单元测试

**Interfaces:**
- Consumes: 无
- Produces:
  - `pub const SESSION_TTL: Duration = Duration::from_secs(600);`
  - `pub const MAX_SESSIONS: usize = 8;`
  - `pub enum SessionKind { Hls, Dash, Native }`
  - `pub struct Session { pub id: String, pub kind: SessionKind, pub created: Instant, pub last: Instant, pub play_url: String, ... }`
  - `pub struct Manager`：`new()`, `create(kind, play_url_builder) -> Result<SessionMeta, CreateError>`, `get(&self, id: &str) -> Option<Arc<Session>>`, `remove(&self, id: &str) -> bool`, `count(&self) -> usize`, `prune(&self, now: Instant)`
  - `pub enum CreateError { Limit }`

**Steps:**
- [ ] **Step 1: 写失败测试。** 在 `src/preview/mod.rs` 的 `#[cfg(test)]` 中测试：两次创建返回不同 32 位小写十六进制 ID；达到 `MAX_SESSIONS` 时第 9 个返回 `CreateError::Limit`；`prune(now + SESSION_TTL + 1s)` 清掉会话且 `get` 返回 `None`；`remove` 后 `count` 减一且 `get` 返回 `None`。
- [ ] **Step 2: 运行 `cargo test preview:: --lib` 确认失败。**
- [ ] **Step 3: 实现 `Manager` 与会话结构。** 用 `std::sync::Mutex<HashMap<String, Arc<Session>>>`（或 `RwLock`）。随机 ID 复用 crate 已有 `rand` 依赖：16 字节 `fill_bytes` + `hex::encode`。`create` 前先 `prune(Instant::now())`。`get` 命中时更新 `last`（使用内部 `Mutex<Instant>` 或 `AtomicU64`）。存储时间使用 `Instant`，对外 `expires_at` 由调用方转 Unix 秒。
- [ ] **Step 4: 运行 `cargo test preview:: --lib` 确认通过。**
- [ ] **Step 5: Commit** `feat(preview): 增加临时预览会话存储`

---

### Task 2: 目标解析与上游请求上下文

**Files:**
- Create: `src/preview/target.rs`
- Modify: `src/preview/mod.rs`（导出 `target`）
- Test: `src/preview/target.rs` 单元测试 + `tests/http_contract.rs` 会话接口测试（随 Task 6 路由一起跑）

**Interfaces:**
- Consumes: Task 1 的会话类型；现有 `AppState`、`crate::config::Config`、`crate::resolver::resolve`、`crate::http::routes::stream::channel_headers`
- Produces:
  - `pub struct ResolvedTarget { pub url: String, pub headers: Vec<(String, String)>, pub proxy: Option<ProxyCfg> }`
  - `pub async fn resolve_target(state: &Arc<AppState>, target: &SessionTarget) -> Result<ResolvedTarget, ResolveError>`
  - `pub enum SessionTarget { Channel { gid: String, cid: String }, Url { url: String, source_id: Option<String>, headers: BTreeMap<String, String> } }`（serde `tag = "type"`, `rename_all = "snake_case"`）
  - `pub enum ResolveError { BadRequest(&'static str, String), NotFound(String), Archived }`
  - `pub fn parse_header_lines(lines: &[String]) -> Vec<(String, String)>`：每行 `Name: Value`，空名/空值忽略；测试覆盖合法、缺冒号、空值。
  - `pub fn validate_http_url(raw: &str) -> Result<Url, ResolveError>`：只接受 `http`/`https`，其余 `BadRequest("unsupported_scheme", ...)`；空串 `BadRequest("missing_url", ...)`。

**Steps:**
- [ ] **Step 1: 写失败测试。** 测试 `validate_http_url` 接受 `https://example.com/a.m3u8`，拒绝 `ftp://`、`file://`、空串；`parse_header_lines` 覆盖 `"X-A: 1"`、`"bad"`、`"X-B: "`。构造构型：`Channel` 不存在返回 `NotFound`；`group.access == "archived"` 返回 `Archived`。
- [ ] **Step 2: 运行 `cargo test preview::target --lib` 确认失败。**
- [ ] **Step 3: 实现 `resolve_target`。**
  - `Channel`: 从 `state.snapshot()` 取分组与频道；归档返回 `Archived`；调用 `crate::resolver::resolve(state, gid, cid, channel).await` 得到 URL（错误转 `BadRequest("resolver_failed", ...)`）；请求头用 `channel_headers(state, gid, cid)`；代理由 `config.proxy_for(gid, cid).cloned()` 得到。
  - `Url`: `validate_http_url`；`source_id` 存在时在 `config.playlist.sources` 查找，合并 `parse_header_lines(&source.headers)` 与请求 `headers`（请求头覆盖同名项，名称比较不区分大小写）；代理取 `source.proxy.clone()`；`source_id` 找不到返回 `NotFound`。
- [ ] **Step 4: 运行 `cargo test preview::target --lib` 确认通过。**
- [ ] **Step 5: Commit** `feat(preview): 解析预览目标与请求头`

---

### Task 3: HLS 预览清单改写与切片代理

**Files:**
- Create: `src/preview/hls.rs`
- Modify: `src/preview/mod.rs`（导出 `hls`）
- Test: `src/preview/hls.rs` 单元测试 + `tests/http_contract.rs`（Task 6 接口）

**Interfaces:**
- Consumes: Task 1 `Session`、Task 2 `ResolvedTarget`
- Produces:
  - `pub fn rewrite_playlist(body: &str, base_url: &str, self_base: &str, sid: &str, keywords: &str) -> (String, Vec<(String, String)>)`：返回改写后的清单与新增的 `(关键词, 绝对地址)` 映射。关键词 = `sha256(绝对地址)[..32]`。
  - `pub struct HlsState { pub items: Mutex<HashMap<String, String>> }`（关键词 → 上游绝对 URL）
  - `pub async fn detect_and_build(...) -> Result<(SessionKind, HlsState), ...>` 具体签名由实现者按会话结构落定，但必须提供 `pub fn classify_manifest(body: &str) -> ManifestKind`，返回 `Hls | Dash | Direct`。
  - 复用 `crate::proxy::media::suffix(url)` 计算关键词，避免新哈希约定。

**改写规则（测试必须覆盖）：**
- `classify_manifest`: `#EXTM3U` 开头（允许 BOM/空白）→ `Hls`；`<MPD` 根元素文本 → `Dash`；其余 → `Direct`。
- `rewrite_playlist` 必须：
  1. 相对 URI 先对 `base_url`（响应最终地址）`Url::join`。
  2. 普通行（非 `#`）改为 `{self_base}/api/play/preview/{sid}/item/{key}.{ext}`；`ext` 取路径后缀，缺省 `bin`。
  3. 标签里的 `URI="..."`（`#EXT-X-MEDIA`、`#EXT-X-MAP`、`#EXT-X-KEY`、`#EXT-X-I-FRAME-STREAM-INF`、`#EXT-X-SESSION-KEY`）同样改写为 `/item/{key}.{ext}`；保留标签其他属性与引号。
  4. 注释与 `#EXTINF` 等非 URI 标签原样保留。
  5. 不依赖请求前 URL；测试用重定向后的 `base_url` 与相对 `sub/seg.ts` 断言得到最终目录下的地址。
- 请求改写的 item 时：根据扩展名选 `Content-Type`（`.m3u8`/无扩展名且正文以 `#EXTM3U` 开头 → `application/vnd.apple.mpegurl`；否则 `video/mp4`/`video/mp2t`/`application/octet-stream` 由实现决定，测试只断言播放器可读）；正文是清单时再次 `rewrite_playlist`，否则返回字节。
- 上游请求必须携带 `ResolvedTarget.headers` 并使用由 `proxy` 构造的客户端（空代理用 `state.http`）；使用 `?` 错误返回 `502`；响应最终地址取 `response.url()`。

**Steps:**
- [ ] **Step 1: 写失败单元测试。** 覆盖分类、主清单变体改写、媒体清单相对切片、`#EXT-X-MEDIA`/`#EXT-X-MAP`/`#EXT-X-KEY` 的 `URI` 改写、重定向最终地址基准、扩展名保留。
- [ ] **Step 2: 运行 `cargo test preview::hls --lib` 确认失败。**
- [ ] **Step 3: 实现 `rewrite_playlist`、`classify_manifest` 与 item 拉取函数。** `items` 插入上限 4096，超过时丢弃最旧或拒绝新增（测试断言不会无限增长）。
- [ ] **Step 4: 运行单元测试通过。**
- [ ] **Step 5: Commit** `feat(preview): 增加 HLS 预览改写与代理`

---

### Task 4: DASH 预览复用 DASH→HLS

**Files:**
- Modify: `src/dash_hls.rs`（新增预览会话路径与请求头覆盖，不改变普通频道行为）
- Create: `src/preview/dash.rs`（若需要薄封装；也可直接在 `dash_hls.rs` 暴露接口）
- Test: `src/dash_hls.rs` 单元测试 + `tests/http_contract.rs`（Task 6 接口）

**Interfaces:**
- Consumes: Task 2 `ResolvedTarget`；现有 `dash_hls::Manager`、`dash::parse_presentation`、`render_master`、`render_media`、`serve`、`master`
- Produces:
  - `pub struct PreviewDashConfig { pub upstream: String, pub headers: Vec<(String, String)>, pub proxy: Option<ProxyCfg>, pub keep_seconds: u64, pub pool: u32 }`（可放在 `dash_hls.rs`）
  - `dash_hls::Manager::preview_master(self: &Arc<Self>, state: &Arc<AppState>, sid: &str, cfg: PreviewDashConfig, self_base: &str) -> Result<String, String>`
  - `dash_hls::Manager::preview_serve(self: &Arc<Self>, state: &Arc<AppState>, sid: &str, rest: &str, self_base: &str) -> Option<Response>`
  - 内部预览会话不得进入 `/api/panel/dash/status` 与看门狗普通会话表；使用独立 `preview_sessions` 映射或带标记键隔离。

**实现要求：**
- 预览会话使用固定 `keep_seconds = min(30, cfg.keep_seconds.max(1))` 或调用方传值；固定 `pool = 1`（避免多 BaseURL 探测与额外请求）；静态 MPD 保留全部分段（`render_media` 对 `!is_live` 不截断窗口，作为本任务测试，写失败测试先覆盖）。
- 新增内部取数辅助 `fetch_text(state, gid, cid, url)` / `fetch_bytes(state, gid, cid, url)` 的预览分支：普通会话继续调用 `stream::fetch_with_url`/`stream::fetch_bytes`；预览会话用 `state.client_for_proxy(&proxy)` 或 `state.http` 发请求并附加 `headers`。
- `preview_master` 输出的本地 URL 使用 `gid = "preview"`、`cid = sid`，因此生成地址为 `/media/preview/{sid}/...` 与 `/api/play/preview/{sid}/...`；`preview_serve` 用同一 `gid/cid` 读取会话。
- 行为测试：`DASH_MPD` 与 `POOL_MPD` 普通模式行为不变；新测试驱动 `preview_master` + `preview_serve` 断言视频/音频轨道媒体清单、init 与切片字节正确；静态 MPD（`DASH_BASE_MPD` 或 `bbb_30fps` 简化夹具）媒体清单包含全部分段且无 `#EXT-X-MEDIA-SEQUENCE` 截断。

**Steps:**
- [ ] **Step 1: 写失败单元/集成测试。** 覆盖静态 MPD 不截断窗口、预览会话独立于 `status()`、预览取数携带自定义请求头。
- [ ] **Step 2: 运行 `cargo test --lib dash_hls` 确认失败。**
- [ ] **Step 3: 实现预览会话存储、取数辅助与公开方法。** 不改动现有测试所依赖的普通会话键与响应形状。
- [ ] **Step 4: 运行 `cargo test --lib dash_hls` 与已有 DASH 测试通过。**
- [ ] **Step 5: Commit** `feat(preview): 复用 DASH 转 HLS 会话支持预览`

---

### Task 5: 直链媒体预览代理

**Files:**
- Create: `src/preview/native.rs`
- Modify: `src/preview/mod.rs`
- Test: `src/preview/native.rs` 单元测试 + `tests/http_contract.rs`（Task 6 接口）

**Interfaces:**
- Consumes: Task 1 会话、Task 2 `ResolvedTarget`
- Produces:
  - `pub async fn stream_direct(state: &Arc<AppState>, session: &Session, range: Option<&str>) -> Response`
  - 上游请求：GET，附加会话 `headers`，用会话 `proxy` 构建客户端；透传 `Range` 请求头。
  - 响应：透传上游状态码（`200`/`206`）、`Content-Type`、`Content-Length`、`Content-Range`、`Accept-Ranges`；字节流式转发（`response.bytes_stream()` + `Body::from_stream`）；上游非 2xx 返回 `502` 并写日志（日志不含 headers）。
  - 默认 `Cache-Control: no-store`。

**Steps:**
- [ ] **Step 1: 写失败单元测试。** 测试 `Content-Range`/`Range` 透传与非法 Range 的 `416` 或 `502` 行为；用 axum 本地夹具或纯响应转换函数测试。
- [ ] **Step 2: 运行 `cargo test preview::native --lib` 确认失败。**
- [ ] **Step 3: 实现流式代理。** 不把完整媒体读入内存。
- [ ] **Step 4: 运行测试通过。**
- [ ] **Step 5: Commit** `feat(preview): 增加直链媒体流式代理`

---

### Task 6: 预览会话 API 与播放路由

**Files:**
- Create: `src/http/routes/preview.rs`
- Modify: `src/http/routes.rs`（`pub mod preview;`）
- Modify: `src/http.rs`（注册面板 API 与播放路由）
- Test: `tests/http_contract.rs`

**Interfaces:**
- Consumes: Task 1–5
- Produces（HTTP 契约）：
  - `POST /api/panel/play/session`
    - 需要 `PanelUser` 且 `is_admin`，否则 `403`。
    - 请求 JSON：`{"target":{"type":"channel","gid":"g1","cid":"c1"}}` 或 `{"target":{"type":"url","url":"https://...","source_id":"s1","headers":{"X-A":"1"}}}`（`source_id`、`headers` 可选）。
    - 响应 `200` JSON：`{"id":"<32hex>","play_url":"<self_base>/api/play/preview/<id>.m3u8","protocol":"hls"|"native","expires_at":<unix秒>,"note":"临时预览，不修改配置"}`；直链媒体 `play_url` 为 `<self_base>/api/play/preview/<id>/direct`。
    - 错误 JSON：`{"error":<消息>,"reason":"<snake_case>"}`；状态码：`400` 非法目标/归档、`403` 非管理员、`404` 频道或源不存在、`429` 会话超限、`502` 上游抓取失败。
    - 上游抓取预检：发 GET 请求（带 headers/proxy、跟随重定向），按 `classify_manifest` 决定 HLS/DASH/Direct；超时 15 秒；响应正文读取上限 4 MiB 用于分类；分类后 HLS 保存根 URL 与 headers。
  - `DELETE /api/panel/play/session/:id`：管理员；存在返回 `200 {"ok":true}`，不存在返回 `404 {"error":"会话不存在","reason":"not_found"}`。
  - `GET /api/play/preview/:file`：解析 `{sid}.m3u8`；HLS 返回改写后的根清单，DASH 返回 `preview_master`；未知会话 `404`。
  - `GET /api/play/preview/:sid/*rest`：HLS `item/<key>.<ext>` 返回改写后的子清单或字节；DASH 交给 `preview_serve`；`direct` 交给 `stream_direct`；其余 `404`。
  - `GET /media/preview/:sid/*rest`：交给 DASH `preview_serve`；HLS 若返回 media 路径也走 item 逻辑；未知 `404`。
  - 播放路由不需要面板会话头（同为 capability ID）；`Cache-Control: no-store` 或 DASH 清单现有缓存头；不触发切片签名校验与面板限流中间件。
  - 创建会话成功后所有路由的 `self_base` 使用现有 `self_base(&config, &headers)` 或 `ext::base_url`（保持反向代理一致）。
- 测试（`tests/http_contract.rs` 新增，复用现有 `fixture_with_extra`、mock 上游）：
  1. 未登录 `401`，普通用户 `403`，管理员 `200`。
  2. URL 预览 HLS：`POST` → `play_url` 返回改写清单，含 `/api/play/preview/{id}/item/`；跟随变体、媒体清单、切片得到 mock 字节；删除后再次请求 `404`。
  3. URL 预览 DASH：`{upstream}/dash/live.mpd` → `protocol:"hls"`，主清单含 `video_720p/index.txt`，媒体清单与切片可用。
  4. URL 预览直链：新增 mock `"clip.mp4" => ("video/mp4", b"mp4-bytes")`，响应 `protocol:"native"`，`play_url` GET 返回字节与 `video/mp4`；带 `Range: bytes=0-3` 时 `206` 与 `Content-Range`。
  5. 请求头继承：`target.headers` 含 `X-Token: abc123` 时 mock `live.m3u8` 的注释回显出现在改写清单中；`source_id` 继承 `PlaylistSource.headers`（构造带 `headers:["X-Token: abc123"]` 的源）。
  6. 频道目标：`target.type = "channel"` 使用已保存频道 URL 与频道请求头，返回可播放会话。
  7. 未知会话 ID 返回 `404`，响应正文不含上游地址；删除后再请求也返回 `404`。
  8. 非法：`ftp://` `400`；归档频道 `400`；未知频道/源 `404`；超过 8 个会话 `429`。
- 注意现有测试 fixture 中 mock 上游路由若无 `clip.mp4` 需添加；`live.m3u8` 只有在 `x-token` 等头存在时才回显注释。

**Steps:**
- [ ] **Step 1: 写失败契约测试。** 先添加上述 1–6 中最少的 HLS 与会话创建测试，跑 `cargo test --test http_contract preview_` 确认失败。
- [ ] **Step 2: 实现路由与 handler。** 按 `target` 解析、创建 Session、按 `kind` 分发；错误用统一 helper `preview_error(status, reason, message) -> Response` 返回 JSON。
- [ ] **Step 3: 运行 `cargo test --test http_contract preview_` 确认通过。**
- [ ] **Step 4: 补全 DASH、直链、请求头继承、上限与鉴权测试并运行全部 `cargo test --test http_contract`。**
- [ ] **Step 5: Commit** `feat(preview): 增加预览会话与播放路由`

---

### Task 7: 前端依赖、会话 API 与纯逻辑测试

**Files:**
- Modify: `frontend/package.json`、`frontend/pnpm-lock.yaml`（安装 `@videojs/react@10.10.0`、`@videojs/hlsjs-video@10.10.0`、`hls.js@1.7.5`，保存精确版本）
- Create: `frontend/src/player/session.ts`、`frontend/src/player/telemetry-core.js`
- Modify: `frontend/src/api.ts`（可选：类型直接放 `session.ts`，但请求用 `api` helper）
- Test: `frontend/tests/player-telemetry.test.mjs`

**Interfaces:**
- Consumes: 后端 `POST/DELETE /api/panel/play/session`
- Produces:
  - TypeScript：
    - `export type PreviewTarget = { kind: 'channel'; gid: string; cid: string } | { kind: 'url'; url: string; sourceId?: string; headers?: Record<string,string> }`
    - `export type PreviewSession = { id: string; playUrl: string; protocol: 'hls' | 'native'; expiresAt: number; note: string }`
    - `export async function createPreviewSession(target: PreviewTarget): Promise<PreviewSession>`
    - `export async function deletePreviewSession(id: string): Promise<void>`（失败忽略）
    - `export function toSessionPayload(target: PreviewTarget)`（纯函数：`kind: 'channel'` → `{type:'channel',gid,cid}`；url → `{type:'url',url,source_id,headers}`，去掉空字段）
    - `export function errorReason(error: unknown): { status?: number; reason?: string; message: string }`
  - `telemetry-core.js`（Node 测试可导入）：
    - `export function pushCapped(list, item, max)`
    - `export function redactPlayUrl(url)`：替换 `/api/play/token/<token>/` → `/api/play/token/***/`，`/l/<exp>/<sig>/` → `/l/***/***/`，查询 `token=...` → `token=***`
    - `export function formatRate(bytesPerSecond)`、`formatBytes(bytes)`、`formatDuration(seconds)`
    - `export function classifyError(error)`：按 `reason` 与 hls.js `details` 返回 `{kind, title, hint}`，覆盖 `unsupported_scheme`、`archived`、`not_found`、`rate_limit`（429）、`upstream`（502）、`network`、`decode`、`timeout`、`unknown`。
- 测试：`frontend/tests/player-telemetry.test.mjs` 断言 `pushCapped` 截断保留最后 N 条、`redactPlayUrl` 三种形态、`classifyError` 的 429/502/未知分支、`formatBytes`/`formatDuration` 边界（0、1.5s、65s、1.2 MiB）。

**Steps:**
- [ ] **Step 1: 写失败前端测试。** 创建 `telemetry-core.js` 空实现或先写测试导入失败，运行 `cd frontend && pnpm test` 确认失败。
- [ ] **Step 2: 实现 `telemetry-core.js`，运行 `pnpm test` 确认通过。**
- [ ] **Step 3: 安装依赖（`pnpm add --save-exact ...`），实现 `session.ts` 与类型。** 会话请求返回字段映射为 camelCase；`errorReason` 解析 `ApiError` 或响应 JSON。
- [ ] **Step 4: 运行 `cd frontend && pnpm build` 确认类型与构建通过。**
- [ ] **Step 5: Commit** `feat(player): 增加预览会话接口与调试纯逻辑`

---

### Task 8: hls.js 遥测采集

**Files:**
- Create: `frontend/src/player/telemetry.ts`
- Test: `frontend/src/player/telemetry.ts` 的纯核心逻辑复用 `telemetry-core.js`；`pnpm build` 与类型检查覆盖接口

**Interfaces:**
- Consumes: Task 7 `telemetry-core.js`；Video.js `useMedia` 暴露的 `HlsJsAdapter`（`adapter.engine` 为 hls.js `Hls` 实例）
- Produces:
  - `export type TelemetrySnapshot`：`state: 'idle'|'playing'|'buffering'|'paused'|'error'`，`resolution`、`bitrateKbps`、`bandwidthKbps`、`bufferSecs`、`droppedFrames`、`totalFrames`、`latencySecs`、`engine`、`manifestKind`、`levelIndex`、`autoLevel`、`startupMs`、`requests`、`failedRequests`、`bytes`。
  - `export type LevelInfo = { index: number; width?: number; height?: number; bitrate?: number; codecs?: string; frameRate?: number }`
  - `export type NetworkEntry`、`export type LogEntry`、`export type ManifestInfo = { kind: 'master'|'media'; text: string; url: string }`
  - `export function usePlayerTelemetry(adapter: HlsJsAdapter | null, video: HTMLVideoElement | null, protocol: 'hls'|'native'): TelemetryState`，返回 `{snapshot, levels, network, logs, manifests, clearNetwork, clearLogs, copyLogText}` 或等价拆分；所有数组通过 `pushCapped` 有界。
- 实现要求：
  - `useEffect` 订阅 `adapter.engine` 的 `Hls.Events`：`MANIFEST_LOADED`/`LEVEL_LOADED` 保存清单文本（用 `data.networkDetails` 的 `responseText`，做安全取字符串，缺失显示空态），`LEVEL_SWITCHED` 更新当前档位，`FRAG_LOADING`/`FRAG_LOADED`/`FRAG_LOAD_ERROR` 记录网络项（时间、type、status、耗时、size、speed、sn；失败标 warn），`ERROR` 记日志并分类，`LEVEL_LOADED`/manifest 更新 `levels` 从 engine.levels。
  - 1 Hz `setInterval` 采集视频元素：`getVideoPlaybackQuality()` 丢帧、`buffered` 前方秒数、`currentTime/duration`、`hls.latency`（直播）、估计带宽；不在 `timeupdate` 上 setState。
  - 卸载时 `hls.off(...)`/移除监听/清理 interval；不访问已销毁 engine。
  - 原生回退 `protocol === 'native'` 时 `levels` 为空，`manifests` 为空；仅用 video 元素数据。

**Steps:**
- [ ] **Step 1: 定义类型与事件订阅骨架。** 运行 `pnpm build` 确保类型通过。
- [ ] **Step 2: 实现事件与采样。** 所有写入经 `pushCapped`；日志文本调 `redactPlayUrl`。
- [ ] **Step 3: 运行 `pnpm build`。**
- [ ] **Step 4: Commit** `feat(player): 增加 hls.js 遥测采集`

---

### Task 9: Video.js 10 播放器壳与调试面板

**Files:**
- Create:
  - `frontend/src/player/PlayerSurface.tsx`（默认导出，动态导入入口：VideoPlayer + 皮肤 + HlsJsVideo/Video + `useMedia` 桥接）
  - `frontend/src/player/PlayerStage.tsx`（会话状态、错误/空状态、状态条、懒加载 PlayerSurface、调试面板布局）
  - `frontend/src/player/DebugPanel.tsx`（五标签）
  - `frontend/src/player/PlayerStage.css` 或写入 `style.css`（按现有项目样式组织）
- Modify: `frontend/src/style.css`（新增令牌与播放器样式）
- Test: `pnpm build` + 手动/契约联调；纯逻辑由 Task 7 覆盖

**Interfaces:**
- Consumes: Task 7 session、Task 8 telemetry
- Produces:
  - `export function PlayerStage({ session, title, meta, onRetry, onCopyUrl, className }: { ... })`
  - `PlayerStage` 内部 `React.lazy(() => import('./PlayerSurface'))` + `Suspense` 加载占位（延迟淡入）；读取 `session.protocol`。
  - `DebugPanel` 接收遥测状态与回调；五个标签 `统计 / 码率档位 / 网络 / 清单 / 日志`，每标签内容按设计文档 §10。
  - 状态条 6 项按设计文档 §9.2；直播/VOD 差异由 snapshot 字段决定。
- PlayerSurface 细节：
  - 导入 `{ createRoot }` 不在此使用；使用 `VideoPlayer, NeutralVideoSkin`（或 `ScaffoldVideoSkin`）来自 `@videojs/react/video`，`HlsJsVideo` 来自 `@videojs/react/media/hlsjs-video`，`Video` 用于原生直链。样式导入对应 CSS（`@videojs/react/video/neutral-skin.css` 或 skin.css，按包导出选择）。
  - 在 `VideoPlayer` 内子组件调用 `useMedia()`（或 `mediaRef` 回调）把 `HlsJsAdapter` 引用交给遥测；`ref` 取 `<video>` 元素（HlsJsVideo 的 `ref`）。
  - 错误：监听 Video.js 错误/`onError` 与遥测错误，传给 `PlayerStage` 显示错误卡片；原生直链无 engine 时不显示档位/清单空表，显示说明。
  - 传给 `HlsJsVideo` 的 `source` 中 `engine.hlsJs` 固定 `{ enableWorker: true, maxBufferLength: 30, backBufferLength: 15 }`，`preferPlayback: 'mse'`（原生回退由 `HlsJsVideo`/Video 组件按支持度处理，若选原生时无 mse 的浏览器由 `fallback` 说明）。
  - 清理：PlayerStage 卸载惰性销毁 Video.js 与遥测；会话删除由上层 hook 负责。
- DebugPanel 细节：
  - 标签使用 `role="tablist"`/`role="tab"`/`role="tabpanel"`，左右方向键切换；窄屏标签容器 `overflow-x:auto`；日志自动滚动，用户上滚显示「回到最新」；复制日志用 `navigator.clipboard.writeText`（已有 `copyText` 可复用）。
  - 样式只用令牌；新增 `--player-bg`、`--player-ink`、`--player-scrim` 两套主题值；调试表格用 `--panel-2`、`--line`；数字等宽。Video.js 皮肤 CSS 变量覆盖到这些令牌。
  - 错误卡片与空状态按设计 §9.3；`role="alert"` 仅用于错误。

**Steps:**
- [ ] **Step 1: 新增令牌与播放器样式。** 在 `:root` 与 `[data-theme='dark']` 加值；写 `PlayerStage` 基础布局和 16:9 占位。
- [ ] **Step 2: 实现 PlayerSurface 动态组件与遥测桥接。** 运行 `pnpm build` 确认打包成功且生成独立 chunk。
- [ ] **Step 3: 实现 DebugPanel 五标签、状态条与错误/空状态。**
- [ ] **Step 4: 运行 `pnpm build`；用真实 HLS 地址手动检查播放、档位切换、日志与关闭清理。**
- [ ] **Step 5: Commit** `feat(player): 增加 Video.js 播放器壳与调试面板`

---

### Task 10: 预览弹窗与频道行入口

**Files:**
- Create: `frontend/src/player/ChannelPreviewModal.tsx`、`frontend/src/player/PreviewButton.tsx`
- Modify: `frontend/src/ui.tsx`（`Modal` 增加可选 `actions?: React.ReactNode` 渲染在关闭按钮前，不改变现有调用）
- Modify: `frontend/src/groups.tsx`（频道行 `ch-ops` 增加预览按钮，`GroupsPage` 持有 `preview` 状态并渲染弹窗）
- Modify: `frontend/src/source/channel-table.tsx`（频道行操作区增加预览按钮，新增 `onPreview` prop）
- Modify: `frontend/src/source/groups-channels.tsx`（透传 `onPreview`）
- Modify: `frontend/src/source/workspace.tsx`（向 `GroupsChannels` 传 `onPreview`，弹窗状态在工作台持有；预览数据用行 `url` + `sourceId: draft.id || undefined`）
- Test: `pnpm build` + 手动交互检查

**Interfaces:**
- Consumes: Task 7 `session.ts`、Task 9 `PlayerStage`
- Produces:
  - `export type PreviewRequest = { kind:'channel'; gid:string; cid:string; name:string; mode?:string; groupName?:string } | { kind:'url'; url:string; sourceId?:string; name:string; sourceName?:string }`
  - `export function PreviewButton({ request, onOpen, disabled, reason }: { request: PreviewRequest; onOpen:(r:PreviewRequest)=>void; disabled?: boolean; reason?: string })`：`chip icon-only` + 自研 `play` 图标，`title="预览频道"`，`aria-label="预览频道：${request.name}"`；`disabled` 时带 `title={reason}`；默认样式沿用现有行操作显隐规则（桌面悬停/聚焦，触屏常显；多选模式由调用方不渲染）。
  - `export function ChannelPreviewModal({ request, onClose }: { request: PreviewRequest | null; onClose: () => void })`：
    - 调用 `createPreviewSession`（effect 依赖 request；卸载/关闭时 `deletePreviewSession(id)`，吞错）。
    - 状态：`creating` / `ready` / `error`；成功后渲染 `PlayerStage`；归档或无地址时直接显示错误卡片（不请求）。
    - 标题栏：`预览 · {name}` + 等宽 ID/来源；`actions` 中含「复制播放地址」与「重新加载」；关闭时销毁。
    - 用 `Modal` 加 `className="preview-modal"`；无 footer 或 footer 留空（`footer={<span />}` 或扩展 Modal 支持隐藏 footer：若新增 `hideFooter` 属性，保持旧调用默认行为）。
  - 频道行位置：分组管理 `ch-ops` 在「复制播放地址」左侧；订阅源 `ChannelTable` 操作列同样在其附近；`multi` 时不渲染。
  - 订阅源 `PreviewChannel` 的 `url` 为空时禁用按钮，`reason="该频道没有地址"`；`draft.id` 为空时不传 `sourceId`。

**Steps:**
- [ ] **Step 1: 扩展 `Modal` 可选 `actions`（含类型与样式）并把 `PreviewButton` 接入分组管理频道行。**
- [ ] **Step 2: 实现 `ChannelPreviewModal` 会话加载、重试、复制地址、关闭清理。** 运行 `pnpm build`。
- [ ] **Step 3: 接入订阅源频道表与工作台；确认未保存草稿行可用 URL 预览。**
- [ ] **Step 4: 运行 `pnpm build`，手动检查分组管理与订阅源两个入口。**
- [ ] **Step 5: Commit** `feat(player): 增加频道预览弹窗与行入口`

---

### Task 11: 在线播放页面与导航

**Files:**
- Create: `frontend/src/online.tsx`
- Modify: `frontend/src/panel.tsx`（`SectionId` 增加 `'play'`；`NAV` 在 `groups` 之后增加 `{ id: 'play', label: '在线播放', icon: 'play', adminOnly: true }`；渲染 `{active === 'play' && <OnlinePlayPage />}`；不加入 sub 菜单）
- Modify: `frontend/src/style.css`（在线播放页样式与响应式）
- Test: `pnpm build` + 手动检查（播放/切换分区销毁/最近记录/请求头）

**Interfaces:**
- Consumes: Task 7 session、Task 9 PlayerStage
- Produces:
  - `export function OnlinePlayPage()`
  - 状态：`url`、`recent`（localStorage key `tv-buddy.online.recent`，最多 5 条，仅保存 URL）、`headersText`（折叠 `<details>`，每行 `Name: Value` 解析为 `Record<string,string>`）、`request`（已提交的 `{name:'在线播放', url, headers}`）与 `errorText`。
  - 地址校验：`http://` 或 `https://`；空或非法时不发请求，字段下就地错误。
  - 提交：回车或点击「播放」→ 设置新 request；若已有播放中会话，先由 PlayerStage/上层卸载清理旧会话再创建新会话（用 request key 触发 effect）。
  - 最近记录：提交成功（会话创建成功）后把 URL 前插去重截断 5 条；点击最近项填入输入框；「清空」清空 localStorage 与状态。
  - 布局：`PageHead`（标题「在线播放」，说明）→ 地址卡（输入框 + 主按钮；最近记录行；折叠请求头）→ 播放卡（无请求时空状态说明；有请求时 `PlayerStage`）。
  - 切换分区卸载组件即销毁播放器与会话（session 删除在 effect cleanup）。
  - 窄屏输入框/按钮换行，无横向滚动。

**Steps:**
- [ ] **Step 1: 写纯函数解析请求头文本（复用或放在 `online.tsx`），先写 node 测试或随 `telemetry-core` 补测试。**
- [ ] **Step 2: 实现 `OnlinePlayPage` 的地址卡、最近记录与空状态。**
- [ ] **Step 3: 接入 `panel.tsx` 导航、渲染与 `PlayerStage`，处理切换分区清理。**
- [ ] **Step 4: 写响应式与令牌样式；`pnpm build`；手动验证 HLS、DASH、直链、错误地址、切换分区停止。**
- [ ] **Step 5: Commit** `feat(player): 增加在线播放页面`

---

### Task 12: 端到端验收与回归

**Files:**
- Modify: `tests/http_contract.rs`（若前序测试有遗漏）
- Review: `docs/superpowers/specs/2026-12-26-channel-preview-online-player-design.md` 验收要点 1–10

**Steps:**
- [ ] **Step 1: 运行 `cargo test --test http_contract` 与 `cargo test --lib`，全部通过。**
- [ ] **Step 2: 运行 `cd frontend && pnpm test && pnpm build`，全部通过。**
- [ ] **Step 3: 按验收要点逐项手工检查：** 分组管理预览、订阅源未保存频道预览、在线播放 HLS/DASH/直链、标签页数据、主题对比度、键盘与焦点、关闭无请求、日志无明文令牌、窄屏无横向滚动、上游无 CORS 仍能播放。
- [ ] **Step 4: 提交剩余修复；提交信息说明验证结果。**

---

## 执行注意

- 后端 Task 1–6 可独立先交付并通过 `tests/http_contract.rs` 验证；前端 Task 7–11 依赖 Task 6 的 HTTP 契约，但可用契约测试中的 `play_url` 手动联调。
- Task 4 对 `dash_hls.rs` 的重构必须先跑现有 DASH 契约测试，确保普通模式零回归。
- Video.js 皮肤覆盖只能改 CSS 变量与类名覆盖样式，不改 `@videojs` 源码；必要时在 `PlayerSurface.tsx` 使用 `NeutralVideoSkin`/`ScaffoldVideoSkin` 并追加外层类名。
- 每个任务结束运行对应的验证命令后再提交。
