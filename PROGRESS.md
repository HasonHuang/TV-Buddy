# PROGRESS · TV Buddy（IPTV Proxy v0.8.2 兼容重实现）

> 本文件是**进度**与**功能缺口**的权威入口。
> 规范见 [`docs/spec/`](docs/spec/)。发现见 [`docs/findings/`](docs/findings/)。设计见 [`docs/design/`](docs/design/)。
> 目标版本：**IPTV Proxy v0.8.2**（上游提交 `d302316fb8`）。
> 写作风格：ASD-STE100 简化技术写作。一句一个意思。主动语态。用简单现在时。
> 最后更新：2027-01-01。

---

## 1. 目标与约束

| 项 | 内容 |
| --- | --- |
| 目标 | 逆向闭源 Linux 二进制 IPTV Proxy v0.8.2 |
| 交付 | Rust 写的 drop-in 替代服务 |
| 平台 | `linux-arm64`、`linux-amd64`、`macos-arm64` |
| 产物 | Linux 静态 musl 二进制；macOS 原生 Mach-O |
| 数据纪律 | 目标派生的代码、前端资源、面板文案是不可信数据。不复制 |
| 推送 | 每次提交后推送 `git@github.com:HasonHuang/TV-Buddy.git` 的 `main` 分支 |
| CI | 只在推送 `v*` tag 时执行 |

> 2026-10-27：项目更名为 TV-Buddy 后，开发分支由 `rust` 切回 `main`。
> `rust` 分支停在 `4ed7a91`，不再推进。新提交只推 `main`。

---

## 2. 状态总览

| 阶段 | 范围 | 状态 |
| --- | --- | --- |
| P0 | 逆向、配置、认证、代理/直连、缓存、播放链路 | 完成 |
| P1 | EPG、回看、Remux、录制、台标、分享、安全面 | 完成 |
| P2 | 订阅聚合、面板分区、EPG/字幕翻译、DASH 回看播放路由 | 完成 |
| P3 | 目标剩余端点与兼容细节 | 完成 |
| P4 | DASH 完整链路与 DASH→HLS | 完成 |
| P5 | 低配置优化：磁盘回收、CDN 兜底、预取覆盖、被动实测推荐 | 完成。CDN 面板侧待人工配置 |
| P6 | 存储重构：配置从 TOML 迁入 SQLite 单库；用户与配置合并；管理 CLI 走子命令 | 完成（`v2026.6`） |
| P7 | 用户功能收尾：禁止全局订阅、每用户 EPG、面板分权、「我的订阅」页 | 完成（`v2026.7`） |
| P8 | 订阅路径令牌与切片时间窗签名：CDN 共享缓存 + 切片级鉴权 | 完成（`v2026.8`） |
| P9 | 鉴权加固与订阅托管：令牌默认开启、公开面收紧、定时同步、差异管理 | 完成（`v2026.16`） |
| P10 | EPG 配置管理：源、频道绑定、关键字规则 | 完成（`v2026.32`） |
| P11 | 频道探测下线：分组与频道开关、订阅过滤 | 完成（`v2026.33`） |
| P12 | 频道级工作模式：分组默认、频道覆盖、同步默认落盘与回填 | 进行中 |
| P13 | 订阅源名称规则与频道保留/排除：源级匹配替换、频道级精确覆盖、可视化输出管理 | 完成（`v2026.70`） |
| P14 | 订阅源编辑工作台：全页、服务端快照、分组与频道融合、名称建议与子路由 | 完成（`v2026.71`） |
| P15 | 订阅源过滤整合：源级过滤并入工作台、组内白名单、全局改名规则、每天多时间 | 完成（`v2026.72`） |
| P16 | 名称规则多匹配值：每条规则多个「类型 + 匹配模式」，批量导入、频道多选与相邻同名合并 | 完成（`v2026.87`） |

规模：

| 项 | 数量 |
| --- | --- |
| 路由注册（`src/http.rs`） | 150 |
| 测试 | 922（4 个测试套件） |
| 冒烟脚本（`scripts/smoke-*.sh`） | 28 |

已覆盖的能力：

- 六种分组模式：`proxy`、`redirect`、`rewrite`、`passthrough`、`remux`、`dash`。分组设默认值，频道可覆盖。
- HLS、MPD、TS 与真实上游的兼容处理。
- 订阅聚合、托管同步、Token、访问范围、切片伪装、切片缓存。
- EPG 采集、匹配、手动映射、额外频道与面板接口。公开页已删除。
- EPG 配置页：源管理、频道绑定、关键字规则。源与绑定存数据库。
- EPG 翻译与字幕翻译。
- 定时录制、DASH 定时录制、本地回看、时移。
- 台标库、素材转换、分享、安全管控、备份恢复。
- 内嵌管理面板与交互式安装/管理 CLI。
- 单文件存储：配置、用户、令牌在 `tv-buddy.db`。运行时不再读写 TOML。
- 多用户：分组 + 频道两级可见范围、设备令牌、每用户订阅与 EPG、面板按角色分权。

### 2.1 最近功能

| 版本 | 功能 |
| --- | --- |
| `v2026.30` | 设备凭证可自定义或修改。旧凭证立即失效。 |
| `v2026.31` | 订阅源「只保留 / 排除」支持 `*` 与 `?` 通配符。 |
| `v2026.32` | EPG 配置管理：源、频道绑定、关键字规则。 |
| `v2026.33` | 分组与频道可设「探测失败下线」。探测失败的频道不进订阅，成功后自动恢复。 |
| `v2026.33.2` | EPG 定时刷新、匹配归属、迁移与清理竞态修复。 |
| `v2026.37` | 取消设备「改凭证」。凭证只在新建时自定义或随机生成。 |
| `v2026.36` | EPG 默认显示；系统设置补齐 30 项配置。 |
| `v2026.48` | 脚本管理入口：频道表单与 EPG 源表单可上传、覆盖、删除 Python 脚本，并显示开发指南。 |
| `v2026.70` | 订阅源名称规则与频道保留/排除：源级匹配→替换、频道级精确名称、可视化保留与输出排除。排除只影响播放列表与 EPG，频道仍参与质量检测。 |
| `v2026.71` | 订阅源添加/编辑改为全页工作台：一次读取生成服务端快照；分组、名称规则与频道动作共用同一份数据；分组与频道融合；整名规则带频道建议；子路由与未保存拦截。 |
| `v2026.72` | 源级过滤移入「分组与频道」；新增组内白名单，只保留指定频道并过滤以后新增频道；新增全局改名规则（源级未命中时生效）；每天定时支持多个时间点（`sync_daily_times`，旧 `sync_daily_at` 不迁移）。 |
| `v2026.73.6` | 订阅源工作台交互精简：源级过滤与批量改名说明折叠；组内白名单紧凑；频道行只显示可用动作；全局排除改为 chip 编辑器。 |
| `v2026.88` | 质量检测结果所有状态均可「重新校验」：已移除、未准入与源已移除结果按记录地址重测，合格按新候选流程恢复进分组。 |
| `v2026.89` | 订阅源与导入支持 TXT（tvlist）格式：按正文自动识别 M3U 或 `名称,地址` + `#genre#` 分组格式。 |
| `v2026.90` | 预览与代理改写清单时清理非法 `CODECS` 声明：去重编码项，截断 HEVC 多余参数，修复浏览器误判编码不支持。 |
| `v2026.91` | 全局频道匹配：在全局设置中按频道名规则把多个托管源的频道改派到手工分组，支持规则排序、源范围、跳过模式、可取消预览与质量结果联动。 |
| `v2026.92` | 订阅源页面与工作台交互优化：列表新增搜索与状态筛选、启用开关、状态摘要和空状态；全局设置拆分卡片并增加粘性保存条与放弃确认；工作台保存校验自动定位字段、支持 `Ctrl/Cmd+S`，摘要条仅在相关分区显示。 |
| `v2026.94` | 全局频道匹配支持限定上游分组：规则可在所选源内再限定一个或多个上游原分组，留空时保持全部上游分组。 |
| `v2026.102` | 订阅源配置档案导入导出：多选源导出（含全局配置档案）、导入向导（逐源跳过/覆盖/新建 ID、全局设置开关、分组引用映射）与预检接口。 |

---

## 3. 功能缺口

本章只写**本实现缺什么**。目标侧未验证的项不记为缺口，见 §3.4。

### 3.1 后端缺口（已清空）

当前没有需要新代码的后端缺口。B1–B4 的完成记录留在 §3.1.1 与 §3.1.2。

尚未实现的可选能力见 §6 的优先级清单。

### 3.1.1 B4 完成记录（2026-10-26）

新增模块 `src/dash_timeshift.rs`。做法如下：

1. 按 MPD 逐轨道抓取切片原字节。不转封装，不调用 ffmpeg。
2. 落盘布局与目标一致：`cache/dash_timeshift/{gid}_{cid}/{index.json, init/, segments/}`。
3. 切片名主干 = 上游 MPD 段号。`#EXT-X-MEDIA-SEQUENCE` 取首条段号。
4. `#EXT-X-PROGRAM-DATE-TIME` 取切片到达本机的时间，UTC。
5. 清单按 `playseek` 区间筛选。窗口 = 已录制区间，不取墙钟。
6. 错误分流按目标实测：
   - 缺 `playseek` 或格式错 → `400 missing playseek`。
   - 区间不重叠、反向、相等、未知轨道、非 `dash` 组 → `404 no segments in range`。
   - 切片未命中 → `404 segment not found`。
7. 切片扩展名白名单：5 项图片扩展名 + 磁盘原名 `m4s`。init 用 `mp4`。
8. 旧 `timeshift` 模块删掉 DASH 分支（原用 ffmpeg 转 HLS），避免两条路径重复录制。

对拍结果：同一份动态 MPD 与同一时间窗，目标与本实现逐项比对 18 项，差异 1 项。差异是音轨名，已于 2026-10-28 收口（P3-1）。

质量门：302 项测试通过（215 单元 + 87 契约）。`smoke-dash-timeshift.sh` 13 项全部通过。

### 3.1.2 B1 + B2 + B3 完成记录（2026-10-27）

目标 `/panel/api/status`、`/panel/api/cache/stats`、`/panel/api/health` 已实测（容器 `rea82v09`）。

新增两个模块：

| 模块 | 职责 |
| --- | --- |
| `src/metrics.rs` | 出网字节、在线观众窗口、进程 RSS 与 CPU、磁盘占用采样 |
| `src/health.rs` | 逐频道上游探测与结果缓存 |

实现要点：

1. `/panel/api/status` 补齐目标字段：`mem_rss_mb`、`cpu_seconds`、`cpu_cores`、`disk_cache_mb`、`recording_mb`、`low_resource_mode`、`poll_interval_secs`、`traffic_in_bytes`、`traffic_out_bytes`、`whole_file_*`、`online_viewers`、`active_sessions`、`group_count`、`channel_count`。
2. `traffic_in_bytes` 固定 0。目标同样恒 0，不修（S-BUG-01）。
3. `traffic_out_bytes` 由中间件累计。响应体边发边计数，不缓冲正文。
4. `online_viewers` = 窗口内**带播放 Token 的不同客户端 IP 数**。实测依据：
   - 同 IP 重复播放不增；
   - 换 `X-Forwarded-For` 增 1；
   - `token_enabled=false` 时恒 0。
5. `active_sessions` = 面板会话数。实测：登录 1 次为 1，播放请求不改变。
6. `entry_exts` 是 `gid → ".m3u8" | ".mpd"` 的映射，不是固定两项。
7. `/panel/api/cache/stats` 补齐目标字段：`disk_bytes`、`m3u8_entries`、`segment_entries`、`segment_url_entries`、`sub_url_entries`、`dash_disk_bytes`、`timeshift_disk_bytes`、`recording_disk_bytes`、`livestream_disk_bytes`。
8. `/panel/api/health` 返回 `{enabled, entries{"<gid>/<cid>": {checked_at, consecutive_fails, error, http_status, latency_ms, ok}}}`。
9. 探测按 `[health]` 的 `interval_secs`、`timeout_secs`、`concurrency` 运行。连接失败时 `error="连接失败"`，`latency_ms=null`。两者与目标实测一致。
10. 前端接线：
    - 分组页频道行按 `entries` 画绿点与 `异常`。
    - 系统页新增「频道探测」卡片。
11. 顺带对齐 `GET /panel/api/security/token` 与 `POST /panel/api/security/token/rotate` 的目标字段：
    - 前者补 `current_value`、`status.current/old`（掩码值 + 剩余秒数）。
    - 后者补 `new_token`、`expires_in_hours`。
    - 旧字段保留，面板与旧调用方不受影响。

对拍结果：三张接口的字段集合比对，目标字段缺失 0 项。本实现另外保留若干附加字段，供本地面板使用。

质量门：309 项测试通过（222 单元 + 87 契约）。`pnpm build` 通过。

### 3.1.3 P1 完成记录（2026-10-27）

`url_pool_size>1` 与多 `<BaseURL>` 的场景原来只有一处缺陷：池大小没有生效。
`choose_urls()` 用地址条数当池大小，`4` 个 `<BaseURL>` 配 `url_pool_size=2` 时仍会用满 4 个。
抓取循环也有问题。每个地址先跑满 `retry_max`（默认 8，退避到 2 秒）才换下一个地址。

改法是三点：

1. `choose_urls()` 把池大小当候选上限。N = min(地址数, `url_pool_size`, 6)。
   视频固定 `pool[0]`；音频/字幕在 `pool[1..N]` 轮询。
2. 新增纯函数 `attempt_plan()`。池启用时首轮逐址各试一次，失败立即换址，轮末才退避。
   总尝试数 = max(`retry_max+1`, 成员数)，不随成员数相乘膨胀。
3. 视频轨记住最近成功的上游目录前缀，300 秒内优先从该地址起步。
   看门狗重建时清空。键用目录前缀而不是整条 URL：切片名每个都不同，
   直接比 URL 永远不相等。

两项配套约束：

- 池启用时首轮单址超时降到 3 秒。黑洞型上游不报错，只会挂满 `segment_timeout_secs`。
- `url_pool_size<=1` 或单 `<BaseURL>` 时走旧路径，抓取序列逐项不变。

对拍结果：无法对拍。目标在 `pool>=2` 时只拉 MPD 后零切片、入口 503（F-015 §1.2）。
本实现不复刻该缺陷。语义记为自定，写在 `07` §E。

质量门：322 项测试通过（234 单元 + 88 契约）。

### 3.1.4 P2-1 完成记录（2026-10-28）

`[auth]` 的三个键原来只回显、不参与判定：`whitelist`、`max_sessions_per_ip`、`session_ttl_secs`。

新增模块 `src/auth/session_guard.rs`。规则是自定的，因为目标未观测到任何生效行为（F-010）：

| 项 | 规则 |
| --- | --- |
| 会话 | 一个会话 = `(客户端 IP, 频道)` |
| 续期 | 每次播放请求续期。超过 `session_ttl_secs` 没有请求即过期 |
| 超限 | 同一 IP 的会话数超过 `max_sessions_per_ip` 时，踢掉最久未用的那路 |
| 被踢方 | 在 TTL 内再请求同一频道 → `302 limit_url` |
| 白名单 | 精确地址、IPv4 CIDR、`*`。命中后豁免封禁与并发上限 |
| 开关 | 三项都只在 `ip_guard_enabled = true` 时生效 |

挂载点两处：

1. `src/http/guard.rs` 的中间件：白名单豁免封禁。
2. `src/http/routes/stream.rs` 的 `entry` 与 `wildcard`：播放会话判定。

为什么默认行为不变：`ip_guard_enabled` 默认 `false`，`session_limit()` 直接返回 `None`，
中间件的白名单判定也短路。所以默认配置下的请求路径与改动前逐项相同。

不做的事：

- `ban_url` 仍未消费。封禁仍返回 `403`，与今天一致。见 §3.1.5。
- 会话只在单进程内存里。多进程部署各自计数，与目标一致（目标也没有共享存储）。

质量门：331 项测试通过（242 单元 + 89 契约）。

### 3.1.5 P2-2 完成记录（2026-10-28）

`[auth]` 里与限流、违规、升级封禁相关的 13 个键原来只回显。目标侧没有复现过触发条件
（F-010），所以规则同样是自定的。

新增模块 `src/auth/rate_limit.rs`：

| 项 | 规则 |
| --- | --- |
| 计数范围 | **只计播放入口请求**（`/{gid}/{cid}` 的清单入口），不计切片 |
| L2 | 突发上限，默认 8 次 / 30 秒 |
| L1 | 持续上限，默认 30 次 / 30 秒 |
| 超限 | 冷却 `cooldown_secs` 秒，返回 `429` + `Retry-After`，并记一次违规 |
| 违规 | 在 `violation_window_secs` 内有效；每满 `violation_decay_secs` 失效一条 |
| 升级 | 有效违规达到 `ban_threshold` → 封禁 `ban_duration_secs`，计数清零 |

限流只限入口的理由：切片的频率由码率决定，限切片等于限画质；限入口等于限换台频率，
那才是滥用信号。按默认值算，正常播放不会触发。

登录锁也加了阶梯。原来固定 300 秒，现在：

| 触发次序 | 时长 | 键 |
| --- | --- | --- |
| 第 1 次 | 300 秒 | `auth_fail_lock_secs` |
| 第 2 次 | 1 小时 | `auth_fail_ban_duration_secs` |
| 第 3 次及以后 | 30 天 | `auth_fail_ban_repeat_duration_secs` |

第 2 次起要求在 `auth_fail_ban_escalate_window_secs` 窗口内重复触发。

全部新行为都在 `ip_guard_enabled = true` 时生效。该键默认 `false`，所以默认配置下
限流不计数、登录锁仍是固定 300 秒。

仍未消费：`ban_url`。封禁仍返回 `403`。

质量门：338 项测试通过（248 单元 + 90 契约）。

### 3.1.6 P2-3 完成记录（2026-10-28）

`[auth].random_id_enabled` 原来只回显。

目标侧唯一的正面证据是**否定**的：开启后入口路径与切片的 16 位前缀都没变（F-010 §4）。
所以它不作用于播放路径。按「random id」的字面含义与那条证据，落到导入环节：

| 项 | 规则 |
| --- | --- |
| 关闭（默认） | 导入 M3U 时频道 id 取 `tvg-id`；缺失时 `g-<6hex>` |
| 开启 | 忽略 `tvg-id`，每个新频道取 `r-<8hex>` |
| 已有频道 | 不变。所以切片前缀、索引文件名、已下发地址都不受影响 |

这与观测一致：开关只改变**新导入**频道的 id，既有频道的播放路径逐项不变。

质量门：340 项测试通过（249 单元 + 91 契约）。

### 3.1.7 P2-5 完成记录（2026-10-28）

> 2026-11-21 缓存配置收敛已删除内存后端。只保留磁盘后端；`cache.backend`、
> `cache.memory_max_mb` 与 `src/cache_memory.rs` 均已移除。以下为当时记录。

`[cache].backend` 原来只回显，实际仍写磁盘。

新增 `src/cache_memory.rs`。`backend = "memory"` 时：

| 项 | 规则 |
| --- | --- |
| 切片正文 | 留在进程内的字典，键为 `gid/cid/suffix`，不写 `seg_bytes` |
| 上限 | `[cache].memory_max_mb`（已移除）；`0` 按 512 MB 处理 |
| 淘汰 | 最近最少使用。单条超过上限时不存 |
| 清空 | `POST /panel/api/cache/flush` 一并清空，计入返回的释放字节 |
| 重启 | 全部丢失。这与磁盘后端不同，面板文案已写明 |

不做的事：索引与清单仍按原路径处理。`backend` 只影响切片正文。

质量门：347 项测试通过（255 单元 + 92 契约）。

### 3.1.8 P9 完成记录（2026-11-02，`v2026.16`）

鉴权加固（`v2026.16-beta.1`）：

| 项 | 规则 |
| --- | --- |
| 播放令牌 | `auth.token_enabled` 默认 `true`。旧 `false` 保留并告警 |
| `open` 分组 | 加载与保存时归一为 `public`。清单与播放入口不再免令牌 |
| 管理面 | `admin_gate` 未登录 `401`、非管理员 `403`。7 个共享处理器补 `PanelAuth` |
| 公开面 | 删除公开 EPG 页/XML/API、公开台标页与列表、全局 CORS |
| 解封 | 页面可匿名加载。`whoami` 与解封动作要求登录 |

订阅托管（`v2026.16-beta.2`）：

| 项 | 规则 |
| --- | --- |
| 源模式 | `aggregate` 渲染时拼接；`sync` 物化进 `config.groups` |
| 同步 | 稳定键匹配。新增、更新、移动、删除。第二次同步零变更 |
| 手工保护 | 手工分组与频道不变。固定频道不覆盖、不删除 |
| 保护 | 抓取失败与超限不改配置。空清单默认拦截。缩水照常应用并标红 |
| 调度 | 间隔或每天固定时间。启动补跑。失败退避 |
| 防回流 | 删除同步频道或分组时写入源 `exclude` |
| 并发 | 全量保存带 `revision`。冲突返回 `409` |
| 面板 | 订阅源列表加抽屉。分组/频道来源徽章、固定与 detach |

质量门：438 项测试通过（337 单元 + 98 契约 + 3 其余）。
运行验证：幂等、空清单拦截、`sync_allow_empty` 清空、上游变更差异、删除排除均通过。

代码评审修复（`v2026.16.2`）：

| 项 | 规则 |
| --- | --- |
| 抓取 | 流式累计。16 MiB 上限在扩容前检查 |
| 分组名 | 同步不改已有分组名。管理员的改名保留 |
| 频道 ID | 并入同一分组的多源频道 ID 唯一 |
| 稳定键 | `name:` 键转小写。旧大小写键归一后继续匹配 |
| 防回流 | 同源 `tvg-id` 不唯一时改用 `url:` 排除 |
| 转手工 | 分组转手工时，组内频道一并断开来源 |
| 聚合 | 聚合源使用源级请求头与代理。输出按本地 URL 去重 |
| 保存 | 保存成功后写回新 `revision`。全局设置先校验再保存 |
| 面板 | 代理凭据可编辑。缩水阈值与总量告警生效 |

质量门：446 项测试通过（345 单元 + 98 契约 + 3 其余）。

### 3.1.9 P10 完成记录（2026-11-08，`v2026.32`）

参考容器 `mpd-hls`（CharmingStreamer v1.6.0）的「EPG 配置」页。实现三块能力：

| 能力 | 规则 |
| --- | --- |
| 源管理 | 一个源可挂多个 URL。每个 URL 有优先级、User-Agent 与请求头 |
| 源合并 | 同源内按 URL 优先级合并。相同 `channel id` 只保留先到者 |
| 多源合并 | 源按优先级排序。相同输出频道只保留第一个匹配的源 |
| 条件请求 | 保存 ETag 与 Last-Modified。上游返回 304 时读 raw 缓存 |
| 健康状态 | 每个源与每个 URL 记录时间、结果、频道数、节目数与覆盖区间 |
| 调度 | `refresh_secs` 到期只采集该源。旧 `cron` 继续可用 |
| 绑定 | 采集后按频道 ID 或显示名精确匹配，写 `auto` 绑定 |
| 手工绑定 | 面板选择源频道，写 `manual` 绑定。手工绑定不被自动绑定覆盖 |
| 复用绑定 | 复制另一个频道的源与源频道 ID |
| 关键字规则 | 条件树支持 `all` / `any` / `not` 嵌套。标题做大小写不敏感子串匹配 |
| 规则动作 | `record` 建录制任务；`start` / `stop` 切换频道回看缓冲 |
| 规则预览 | 返回节目单未来窗口内的命中节目（最多 48 小时） |
| 任务去重 | 任务记录 `rule_id` 与 `programme_start`。同一节目只建一次 |
| 任务清理 | 删除规则时删除它生成的待执行任务 |
| 任务名模板 | 支持 `{program.title}`、`{channel.name}`、`{date}`、`{time}`、`{datetime}` 与 UTC 偏移后缀 |
| 输出子目录 | `output_dir` 与模板里的 `/` 转成 `<cache>/recordings` 下的子目录 |

存储：

| 表 | 内容 |
| --- | --- |
| `epg_sources` | 源配置与优先级 |
| `epg_bindings` | `gid/cid` → 源与源频道。`origin` 为 `auto` 或 `manual` |
| `epg_rules` | 条件树、动作、提前与延长、输出目录、名称模板 |

迁移：

1. 启动时源表为空，则导入旧配置 `[[epg.sources]]`。导入后清空旧字段。
2. 绑定表为空，则导入 `<cache>/epg/mappings.json`。导入后把文件改名为 `.migrated`。
3. 旧 `POST /panel/api/epg/mapping` 仍可用。它写 `manual` 绑定。

面板：

1. 「节目指南」页分四个 Tab：频道绑定、EPG 源、关键字规则、高级。
2. 高级保留原有状态、采集节奏、翻译、脚本、匹配报告与额外频道。
3. 绑定页支持分组过滤、名称搜索与来源过滤。
4. 规则页支持条件编辑、命中预览与启用开关。

质量门：521 项测试通过（414 单元 + 104 契约 + 3 其余）。`pnpm build` 通过。

代码评审修复（`v2026.33.1`）：

| 项 | 规则 |
| --- | --- |
| 多源节目 | 同一输出频道只接受第一个匹配源的节目。手工绑定源优先 |
| 源迁移 | 导入失败的旧源保留在配置，下次启动重试 |
| 脚本状态 | 脚本失败与解析失败也写源状态 |
| 源改动 | 保存或删除源后重新生成。没有启用的源时删除旧输出 |
| 规则窗口 | 规则只扫描生成节目单的未来窗口，最多 48 小时 |
| 全局 cron | 只抓 `refresh_secs = 0` 且无源 cron 的源 |
| 创建时间 | 更新规则不再重置 `created_at_ms` |
| 覆盖区间 | 先做时区平移，再算覆盖区间 |
| 解析开销 | 规则引擎复用 `load_generated_cached` |

代码评审修复（`v2026.33.2`）：

| 项 | 规则 |
| --- | --- |
| 全局 cron | 用最近一次触发时间判定。非法表达式回退 4 小时 |
| 源级 cron | 用最近一次结束时间与最近触发时间比较。非法表达式不采集 |
| 节目归属 | 只在本源实际写入的候选之间分配。被跳过的候选不占用上游频道 |
| 手工绑定 | 源停用、采集失败或上游频道不存在时回退自动匹配。源恢复后手工绑定优先 |
| 重生成 | 源改动遇到采集进行中时等待，不丢弃 |
| 清理 | 与采集共用 running 标志。写盘前再检查启用的源 |
| 旧映射迁移 | 自动绑定不算已迁移。旧 `mappings.json` 提升为手工绑定 |
| 窗口溢出 | 未来与过去窗口用饱和运算。规则窗口仍封顶 48 小时 |
| 清空状态 | `clear_generated` 同时清 `last_success` |
| 死代码 | 删除行写入后的不可达 `claimed` 检查 |

质量门：529 项测试通过（421 单元 + 105 契约 + 3 其余）。`pnpm build` 通过。

### 3.1.10 探测失败下线（2026-11-08，`v2026.33`）

| 项 | 规则 |
| --- | --- |
| 配置 | `Group.offline_on_fail` 默认 false；`Channel.offline_on_fail` 三态，缺省继承分组 |
| 判定 | `[health].enabled` 为真、有效开关为开、最近一次探测 `ok = false` |
| 范围 | `/sub/<token>/playlist.m3u` 与 `/panel/api/me` 的 `groups`。EPG 与播放链路不变 |
| 恢复 | 下一轮探测成功后立即回到清单 |
| 边界 | 没有探测记录按在线处理。服务重启后第一轮探测很快写入结果 |
| 面板 | 分组与频道编辑弹窗有开关；频道行只显示一条生效状态：质量开启时显示质量结果，关闭时显示健康探测的 `已下线` |

质量门：516 项测试通过（410 单元 + 103 契约 + 3 其余）。`pnpm build` 通过。

### 3.2 面板接线（已完成）

原清单由静态检索得出。2026-10-27 全部接线完成，逐项落点如下。

| 端点 | 面板位置 |
| --- | --- |
| `GET /panel/api/dash/status` | 系统页「DASH 会话」卡片 |
| `GET /panel/api/dash/tracks/:gid/:cid` | 分组页 DASH 频道的「轨道」按钮（弹窗） |
| `POST /panel/api/dash/scan-url` | 系统页「DASH 会话」卡片的「扫描轨道」 |
| `GET /panel/api/groups/:gid/export` | 分组卡片工具栏「导出」 |
| `POST /panel/api/resolver/remove` | 系统页「解析脚本」的「删除」 |
| `POST /panel/api/security/ip/unban-batch` | 安全页「批量解封」 |
| `POST /panel/api/security/ip/ban`（多地址） | 安全页支持逗号或换行分隔多个地址 |
| `POST /panel/api/assets/convert` | 素材页「远程转换」卡片 |
| `GET /panel/api/epg/{scripts,script,script-delete}` | EPG 页「采集脚本」卡片 |
| `GET /panel/api/epg/match-report` | EPG 页「匹配报告」卡片（原样显示表格） |
| `GET /panel/api/epg/suggest/:gid/:cid` | EPG 页「匹配工具」的建议表 |
| `GET /panel/api/epg/source-channels/:id` | EPG 页「匹配工具」的源频道浏览 |
| `GET /panel/api/epg/tz-preview/:id` | EPG 页「匹配工具」的时区预览 |
| `GET /panel/api/epg/viewer-channels` | EPG 页「公开查看器频道」卡片 |
| `GET /panel/api/epg/translate/{models,probe}` | EPG 页「翻译模型」卡片 |
| `GET /panel/api/link-info` | 安全页「播放链接审计」卡片 |
| `GET /panel/api/subs/status` | 订阅页每个源的状态行 |
| 分组工具栏「多选」 | 分组卡片复选框 + 「批量导出」「批量删除」（语义自定，见 §3.3） |

已确认等价、不算缺口：

| 端点 | 说明 |
| --- | --- |
| `GET /panel/api/logo/list` | 与公开的 `/logo/api/list` 返回**同一份** `list_body`；面板走公开入口即可 |

仍未接线：无。

### 3.3 已定案差异（15 项：9 项已实现或保留，6 项未实现）

下表是**与目标不完全一致、但已定案**的项。可以再做、但排在后面的能力见 §6。

状态词：

- `✅` 本实现已有对应代码，功能可用。与目标的差异只在算法或取值，不在行为。
- `❌` 本实现没有对应代码，且已决定不做。

| 项 | 状态 | 结论与实现位置 |
| --- | --- | --- |
| `<P>` 算法 | ✅ | 目标算法未解，本实现用自研算法：`sha256(域标签 ‖ len(gid) ‖ gid ‖ len(cid) ‖ cid)` 取前 16 位。四条可观测性质已对齐。`src/proxy/media.rs:58` |
| 伪装扩展名轮换顺序 | ✅ | 取自 `[cache.disguise].formats`，按序循环。目标序列未解，不影响功能。`src/http/routes/stream.rs:497`、`src/dash_hls.rs:606` |
| Remux 伪装后缀集合 | ✅ | 轮换 5 种图片扩展名，按 `seq % 5` 取值。目标具体序列未解。`src/remux.rs:33`、`src/remux.rs:256` |
| `out_groups`/`dropped_groups` 顺序 | ✅ | 本实现稳定排序，目标是哈希序。只影响展示顺序。`src/subs.rs:186` |
| 旧数据迁移 `./var/dash` | ❌ | 未实现。只有目标 v0.8.8 有这个行为。本实现直接读 `cache/` 新布局 |
| CENC/ClearKey 解密 | ✅ | 无解密代码，按原字节转发。目标也不解密，行为一致。F-009 |
| 面板语言（i18n） | ❌ | 未实现。目标是真 i18n，本实现只有中文文案。已决定不做。`07` §3.C4 |
| 素材「未被引用」判定 | ✅ | 自定：配置里没有字符串指向 `/assets/<文件名>`。只标不删。`frontend/src/assets.tsx:257` |
| 分组「多选」的批量语义 | ✅ | 自定：批量导出（合成 JSON 数组）与批量删除。目标语义未观测。`frontend/src/groups.tsx:409`、`:428` |
| `traffic_in_bytes` 恒 0 | ✅ | 固定输出 0。复刻目标缺陷，不要"修"。`src/http/routes/panel.rs:134`。S-BUG-01 |
| `[share].share_token` | ❌ | 未实现。实测 `share_token=false` 时 `/api/share/pull` 载荷里仍有 Token（F-013），所以该键不控制载荷。面板文案「同时分享 token」与实际行为不符，语义未知，不猜 |
| 缓存容量上限（3 键） | ✅ 已由新键替代 | 目标的 `segment_cache_max_mb`、`m3u8_max_entries`、`segment_max_entries` 均未观测到生效（S-CACHE-03），旧键仍不读取。本实现的容量上限由 `[cache].limit_mb` 提供：每 60 秒回收切片正文与索引（2026-11-21） |
| `[subtitle].style.*` 样式注入 | ❌ | 未实现。本实现没有面向播放器的字幕出口，注入样式无处生效 |
| 播放侧 `compat_mode`、`srt_ua_keywords` | ❌ | 未实现。目标未测出行为（D19），不猜 |
| DASH 文字轨出口 | ✅ 保留 | 目标夹具里不写 master。本实现输出 `SUBTITLES` 组，是超集，不影响播放 |

> `[cdn]`、`[cache.gc]`、分组 `prefetch` 是本实现新增的配置面。目标 v0.8.2 没有这些键。默认值不改变既有行为。

### 3.4 待补目标证据（仅验证类）

下表是**只缺证据、不缺代码**的项。要补代码的项见 §6。

| ID | 项 | 当前结论 |
| --- | --- | --- |
| V-10 | 面板逐屏视觉与交互 | API 对拍 22/22 差异 0。2026-10-29 完成逐屏对拍（P3-6）。页头骨架、侧栏、13 个分区可达性一致。版式栅格与 4 项功能入口不一致，见 §3.7 |
| — | `dash-timeshift/status` 的 `hours` | 本实现统一返回 `hours`。值按频道类型取 `dash_timeshift_hours` 或 `timeshift_hours`。目标的键名未验证（P3-7）。保持统一键 `hours` |
| — | U-06 其余 5 种台标效果 | 只有 `breathe` 逐字节一致。其余为近似 |

### 3.5 面板外观与安装行为（2026-10-29）

本节记录一次面向目标版式的外观重做，以及一键安装的默认行为调整。

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 配色 | shadcn/ui 风格：中性 zinc 灰阶打底，主色保留青绿 `#0f8f7f`，卡片白底 1 px 细边，页面底色 `#fafafa` | `frontend/src/style.css` |
| 图标 | 自绘 16×16 描边图标集，随文字颜色取色。不引第三方图标库 | `frontend/src/icons.tsx` |
| 页头 | 全部一级分区改为「图标 + 标题 + 副标题 + 右侧操作」的 `.page-head`，标题移出卡片 | `frontend/src/ui.tsx` |
| 分组页版式 | 分组头一行放名称、`[id]`、模式徽章、频道数、操作；频道逐行放状态点、名称、上游与本地地址、徽章 | `frontend/src/groups.tsx` |
| 频道字段 | 弹窗补齐 `logo`、`tvg_id`、`tvg_name`、`resolver_*`、回看、代理与请求头。这些键落在 `Channel.extra`，后端已消费 | `src/playlist.rs:87`、`src/resolver.rs:42` |
| 分组字段 | 弹窗补齐 `format`、`headers`、`proxy`。`access` 与 `mode` 用中文标签 | `src/config/model.rs:876` |
| 分组卡拖动把手 | ✅ 已实现（2026-10-29）。分组头左侧六点把手可拖动重排，落点画虚线框。顺序写回配置。上移/下移按钮保留 | `frontend/src/groups.tsx` |
| 分组 EPG 地址 | 未做。本实现没有读分组级 `epg_url`（EPG 走 `[[epg.sources]]`），加字段会是无出口的开关 | `src/epg.rs` |
| 安装后启动 | `install.sh` 默认启动服务；`--no-start` 关闭。启动失败只告警，不判安装失败 | `install.sh` |

2026-10-30 再做一轮视觉与交互打磨，风格取 shadcn/ui：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| Token 层 | 灰阶改 zinc；圆角 10 px / 控件 8 px；统一焦点环与过渡时长 | `frontend/src/style.css` |
| 控件 | 输入框白底 + 细边框；按钮高 34 px；徽章改 6 px 圆角 | 同上 |
| 表格 | 表头去底色；行 hover 高亮 | 同上 |
| 日志区 | 深色终端底；按级别着色（INFO/WARN/ERROR） | `style.css`、`ops.tsx` |
| 登录页 | 网格背景 + 中心光晕 | `style.css` |
| 页脚 | 自研品牌行。不复制目标文案 | `panel.tsx` |
| 侧栏底部 | 显示版本与运行时长 | `panel.tsx` |
| 指标卡 | 概览与热度页的卡片加图标 | `panel.tsx`、`cache.tsx` |
| 行内代码 | 界面文案里的配置键改用 `code` 标签，不再显示反引号 | 多个页面 |
| 表单排布 | 录制表单改双行紧凑排布；卡片头允许换行 | `schedule.tsx`、`style.css` |
| 缺标题的卡片 | 播放 Token、EPG 状态、缓存目录、聚合设置补标题 | 对应页面 |

2026-11-01 再做一轮 UI、交互与提示统一：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 内容宽度 | 去掉 `max-width: 1220px`。内容区铺满视口，保留 24–32 px 内边距 | `frontend/src/style.css` |
| 设置页版式 | 卡片改两列多栏布局，卡片高度互不拉伸；字段改「标签 + ? ｜ 控件 ｜ 单位」横向行；长卡片通栏 | `frontend/src/settings.tsx`、`style.css` |
| 保存栏 | 页头吸顶。显示未保存项数；`Ctrl/Cmd+S` 保存；离开分区与重新读取前弹确认 | `frontend/src/settings.tsx`、`panel.tsx` |
| 提示 | 表单标签后缀 `?`。气泡挂到 `body`，fixed 定位，不被卡片裁切，也不撑出横向滚动条。按钮补 `title`/`aria-label` | `frontend/src/ui.tsx`、各页面 |
| 确认框 | 原生 `window.confirm` 全部换成自研 `Confirm`；用户重置密码与台标重命名改用自研输入弹窗 | 各页面 |
| 设置分组 | 卡片按功能类型分组，组间留白；系统状态移到「概览」页底部，频道探测每页 10 条；备份卡片并入「备份与维护」分组 | `settings.tsx`、`system.tsx`、`ops.tsx`、`panel.tsx` |
| 表单组件 | 短下拉与数字框、时间框统一宽 148 px；订阅源表单改用 `form-grid` 对齐；调度切到「每天定时」时隐藏间隔 | `style.css`、`playlist.tsx` |
| 公开页 | 节目单改为独立两栏布局；解封页改为居中卡片；台标库去掉 760 px 窄容器 | `epg.tsx`、`unban.tsx`、`logo-main.tsx` |
| 回归 | 1920 / 1440 / 1024 / 390 四档 `scrollWidth` 等于视口宽；弹窗仍为 540 px；分组与频道弹窗标签文本不变 | 本机独立实例截图 |

2026-11-08 修复订阅源下拉裁切与频道排序：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 下拉菜单 | 菜单挂到 `body`，fixed 定位；表格与抽屉的滚动容器不再裁切。点击外部、滚动关闭与键盘操作不变 | `ui.tsx`、`style.css` |
| 订阅源工作模式 | 改名为「新分组工作模式 / 新分组内容格式」，并说明已有分组在「分组管理」里修改 | `playlist.tsx` |
| 频道排序 | 频道行支持拖动排序；悬停显示「置顶」，点击移到分组第一位 | `groups.tsx`、`icons.tsx`、`style.css` |
| 复核修正 | 下拉按按钮与视口空间定位，Tab 先把焦点还给按钮；频道排序按 id 定位，避免使用过期下标；置顶按钮可键盘聚焦 | `ui.tsx`、`groups.tsx`、`style.css` |

2026-11-08 优化分组与频道排序：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 定位方式 | 分组的上移、下移与拖动都按分组 id 定位，不用渲染快照里的下标 | `groups.tsx` |
| 请求次数 | 保存顺序后直接用 `/config` 返回的分组更新界面，不再重拉探测与播放列表。每次排序只发 `GET /config` 与 `PUT /config` | `groups.tsx` |
| 拖动落点 | 落点高亮直接切 DOM class，不写 React state。拖动经过频道或分组时不再整页重渲染 | `groups.tsx` |

2026-11-08 分组管理支持频道多选：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 选中范围 | 多选模式同时支持分组与频道。频道行显示复选框；点击名称、地址、徽章等行内区域都切换选中。按钮、输入框与拖动把手保持原操作 | `groups.tsx`、`style.css` |
| 批量删除 | 先删选中的频道，再删选中的分组。分组内的频道随分组一并删除，不重复请求 | `groups.tsx` |
| 选中清理 | 分组或频道被单独删除后，自动从选中列表移除，避免批量删除时报 404 | `groups.tsx` |
| 批量导出 | 只导出选中的分组；没有选中分组时隐藏该按钮 | `groups.tsx` |

2026-11-08 订阅源支持按分组选择目标：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 配置字段 | 新增 `merge_new`（上游分组 → 新组名）；`merge_into` 优先于它 | `config/model.rs`、`config.rs` |
| 目标解析 | 每个上游分组可选保持默认、合并到新组、并入已有组。多个上游分组用同一个新组名时共用一组 | `subscription.rs` |
| 同步更新 | 频道仍按 `source_id + source_key` 配对。已有组不改名称、模式、格式、权限与代理 | `subscription.rs` |
| 移组 | 目标切换时保留频道 ID，按计划顺序追加到目标组末尾。新组按计划顺序建立，空的同步组自动删除 | `subscription.rs` |
| 多源同组 | 显式并入已有组时不写分组级同步标记，避免多个源互相覆盖 | `subscription.rs` |
| 界面 | 分组表增加目标方式、新组名输入与已有组下拉。目标未选完整时阻止保存 | `playlist.tsx`、`style.css` |

2026-11-08 修正同步频道显示名：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 显示名来源 | 优先用 `#EXTINF` 逗号后的名称。为空时才用 `tvg-name`，再为空用 URL | `subscription.rs` |
| 原因 | `tvg-name` 是 EPG 元数据，可能只有「翡翠台」，会丢掉 `(字幕)`、`4K` 等后缀 | `subscription.rs` |

2026-11-15 脚本管理入口前置到选择脚本的位置：

| 项 | 结论 | 位置 |
| --- | --- | --- |
| 共用组件 | 解析脚本与 EPG 采集脚本共用列表、上传、覆盖、删除与开发指南 | `frontend/src/scripts.tsx` |
| 频道表单 | 「地址来源 → 解析脚本」旁增加「管理」。保存后自动选中新脚本；选中的脚本被删除时清空 | `groups.tsx` |
| EPG 源表单 | 脚本文件名改为下拉，旁边增加「管理」。未检测到 Python 时显示警告 | `epg.tsx` |
| EPG 源列表 | 脚本源行增加「脚本」入口 | `epg.tsx` |
| 系统页与节目指南 | 系统状态页新增解析脚本卡片；节目指南「高级」沿用同一张采集脚本卡片 | `system.tsx`、`ops.tsx` |
| 嵌套弹窗 | Esc 只关最上层弹窗。关闭脚本管理时不再同时关掉下层表单 | `ui.tsx` |
| 指南 | 写明目录、执行命令、参数、输出、超时、失败语义与最小示例。注明容器默认不装 Python | `scripts.tsx` |

### 3.8 小屏适配（2026-10-30）

样式表原来没有任何媒体查询。窄屏下侧栏固定 224 px，内容区被挤压。
现在加两个断点：

| 断点 | 行为 |
| --- | --- |
| ≤1080 px | 侧栏收成 64 px 图标栏。品牌文字、导航标签、侧栏底部信息隐藏。图标带 `title` 提示 |
| ≤720 px | 侧栏变顶部横向导航条，可横向滑动。内容区全宽。页头按钮换行。分组头与频道操作换行。宽表格横向滚动。模态框内边距收窄 |

配套修 3 处会撑破布局的地方：

1. `settings.tsx` 的栅格 `minmax(380px, 1fr)` 在窄屏固定 380 px。
   改为 `minmax(min(380px, 100%), 1fr)`。
2. 网格与弹性子项默认 `min-width: auto`，被长内容撑开。窄屏统一置 0。
3. 设置页「能力」卡的 ffmpeg 徽章带完整版本串，`white-space: nowrap` 撑到 430 px。
   改为徽章只写「已安装」，版本另起一节。

验证：1024、768、390 三档宽度下 `document.scrollWidth` 均等于视口宽。
13 个分区逐屏截图复核。

### 3.6 手工验收测试（2026-10-29）

新增 `docs/tests/`，存放**由项目负责人手工执行**的验收测试。共 6 份文档与 1 份索引。

| 文档 | 覆盖 | 对应进度项 |
| --- | --- | --- |
| `01-install-and-start.md` | 一键安装、服务注册与启动、面板可达、CLI | — |
| `02-panel-acceptance.md` | 13 个分区的元素存在性、顺序与尺寸 | P3-6、V-10 |
| `03-playback-modes.md` | 六种模式端到端播放、DASH 轨道、回看 | — |
| `04-security.md` | 会话上限、两级限流、违规封禁、白名单、登录锁、Token、随机 id | P2-1、P2-2、P2-3 |
| `05-low-spec-acceptance.md` | S4 磁盘回收与 S6 低配 24 小时 | E2、S4、S6 |
| `06-cdn-console.md` | T0 五处配置与命中验证 | E1、T0 |

约束：

- 判据只用「通过 / 不通过 / 未验证」三种取值。
- 记录落在 `docs/tests/runs/<日期>.md`。
- 截图脚本：`scripts/panel-shots.js`。用完不提交图片，只提交结论。
- 文档内所有命令、端点与配置键都按源码核对过。01 与 02 的关键路径在本机独立实例上实跑过。

不覆盖的内容：目标侧的像素比对、浏览器兼容性、真实付费上游。

### 3.7 P3-6 对拍发现的功能缺口（2026-10-29）

逐屏对拍的方法与结果见 §3.5。
本节只登记**功能面**的缺口。版式与装饰差异见该文档 §6，不在此登记。

| ID | 项 | 现状 | 影响 |
| --- | --- | --- | --- |
| VG-1 | 分组卡折叠 | ✅ 已实现（2026-10-29）。分组头末尾加折叠箭头，点击收起或展开频道列表。状态只在本页内存，不写回配置 | 分组多时只能滚动定位 |
| VG-2 | 台标批量动画与还原 | ✅ 已实现（2026-10-29）。页头加「一键全部动态化」「全部还原静态」，串行调用已有接口；统计卡加拖放上传区 | 批量处理台标要逐个点 |
| VG-3 | 素材页「配置中检测到的视频 URL」 | ✅ 已实现（2026-10-29）。新增 `GET /panel/api/assets/candidates`，扫描 5 个占位跳转键。素材页加卡片，支持逐项与一键转本地 HLS。转换只写 `[assets].map`，不改配置键 | 配置里的 404 跳转等 URL 要手工发现并逐个转换 |
| VG-4 | 频道热度排行维度 | ✅ 已实现（2026-10-29）。在线记录改存「时间、观众、频道」。`/panel/api/stats` 补 `online_viewers`、`active_channels`、`channels[]`（含频道名、在线数、累计请求）。热度页改为三张大数字卡 + 频道排行 | 看不到单个频道的热度 |

VG-3 与 VG-4 带后端改动。`src/stats.rs` 加频道维度计数，`src/metrics.rs` 加按频道统计。

参考截图里的页脚 `© 2026 YanG · GitHub` 与品牌名属目标派生内容。按数据纪律不复制。

### 3.9 面板功能入口开关（2026-10-31）

新增 `[features]` 配置段，控制功能是否可用。

| 开关 | 控制的功能 |
| --- | --- |
| `recording` | 定时录制 |
| `livestream` | 回看管理 |
| `logo` | 台标管理 |
| `playlist` | 订阅聚合与聚合源接口 |
| `assets` | 视频素材与字幕 |
| `users` | 用户与设备 |

节目指南与频道热度不在这里。它们分别由 `[epg].enabled` 与 `[stats].enabled`
控制，避免同一个功能有两套开关。

概览、缓存状态、分组管理、系统设置、安全管控、运行日志没有开关，始终显示。

语义约束：

1. **关闭即不可用**。侧栏不显示该分区，相关接口返回 `403`。
2. **与部署规格无关**。高配与低配行为一致，不做「低配才拦截」的分支。
3. 恢复路径不受拦截。`/panel/api/config`、`/panel/api/login`、`/panel/api/me` 始终可用。
4. 关闭某分区时，若前端停在上面，回退到概览。
5. 配置在 `/panel/api/status` 的 `features` 字段返回。

拦截在中间件里按路径前缀做，见 `src/http/guard.rs` 的 `feature_gate`。

面板位置：系统设置 → 功能开关。

低配与高配的参数差异见 [`docs/design/10-low-vs-high-spec.md`](docs/design/10-low-vs-high-spec.md)。

---

## 4. 质量门

2026-10-27 实测：

| 项 | 结果 |
| --- | --- |
| `cargo fmt --check` | 通过 |
| `cargo test --offline --all-targets` | 368 项通过（276 单元 + 92 契约） |
| `cargo clippy --offline --all-targets` | 0 error，31 条历史 warning |
| 冒烟脚本 | 25 个全部通过（`smoke-translate-live` 需外网翻译服务）。`smoke-record-dash` 需要 ffmpeg |
| `pnpm build` | 通过（含 `tsc --noEmit`） |
| 发布校验 | 上一轮双架构产物通过 `verify-release.sh`。本轮未重跑 |
| CI | 只在 `v*` tag 触发。fmt/clippy/test、CLI 冒烟、双架构校验已配置 |
| 2026-11-09 复核 | `cargo fmt --check`、`cargo clippy --all-targets` 通过；527 项测试通过（419 单元 + 3 其余 + 105 契约）；`pnpm build` 通过 |

---

## 5. 存储（v2026.6）

**事实源**：`<安装目录>/tv-buddy.db`。表 `settings`（配置 JSON）、`users`、`access_tokens`、
`epg_sources`、`epg_bindings`、`epg_rules`。

**读取**：启动时从库读配置。库为空时写入默认值。

**写入**：面板保存、分组编辑、CLI 都写库。进程内一把写锁串行化「读 → 改 → 写 → 替换快照」。

**子命令**：`config import/get/set/reset`、`passwd`。`config get/set` 的路径支持数组下标，
例如 `groups.0.channels.1.url`。

**未建模键**：`extra` 是 `serde_json::Map<String, Value>`。保存时原样写回，不丢第三方配置。
`toml` crate 已移除。

**备份**：包内 `config.json` 与 `epg.json`。恢复前当前配置另存 `tv-buddy.db.bak.json`，
EPG 配置另存 `tv-buddy.db.bak.epg.json`。

---

## 5.1 用户与订阅（v2026.7）

**入口**：订阅与 EPG 都只从 `/sub/<令牌>/...` 进入。全局 `/playlist.m3u` 与
`/{gid}/playlist.m3u` 返回 `404` 文本。

| 路径 | 内容 |
| --- | --- |
| `/sub/<令牌>/playlist.m3u` | 该用户可见频道 + 聚合源条目 |
| `/sub/<令牌>/epg.xml[.gz]` | 只含该用户可见频道的节目单 |

**可见范围**：`allowed_group_ids` 决定分组，空列表表示全部分组（含以后新增）。
`channel_filter_enabled` 为真时 `allowed_channel_ids` 再收窄。
`access = "archived"` 的分组一律排除。

**面板分权**：`guard::admin_gate` 拦非管理员的 `/panel/api/*`。
放行名单：`login`、`logout`、`me`、`my/*`。角色每次请求从库重读。

**面板令牌**：`GET /panel/api/me` 按需建一个 `Purpose::WebUiLinks` 令牌，
不过期，供「我的订阅」页与分组页复制播放地址。

**令牌维护**：启动时清理过期令牌；每 60 秒把 `last_seen_at_ms` 落盘。

---

## 5.2 初始口令文件（v2026.7.1）

路径固定在数据库所在目录的 `cache/` 下：

```text
/opt/tv-buddy/cache/admin_initial_credentials.txt
```

三点约束：

| 项 | 规则 |
| --- | --- |
| 起点 | 数据库路径先转绝对路径（`src/main.rs:24`），再取父目录拼 `cache/admin_initial_credentials.txt` |
| 无关项 | 与工作目录、`cache.disk_path`、启动方式都无关 |
| 生成条件 | 仅首次启动、`users` 表为空时写。库里有账号就不再生成 |

`v2026.7` 之前的缺陷：`cache.disk_path` 默认 `./cache` 是相对路径，OpenRC 单元没设
`directory`，进程工作目录是 `/`，凭据与全部缓存落到 `/cache`，而 `<prefix>/cache` 是空的。
OpenRC 单元已补 `directory="/opt/tv-buddy"`，`scripts/build-release.sh` 加了构建期断言。

`tv-buddy url` 现在打印凭据文件的绝对路径；启动日志与首次安装日志里的 `path=` 也是绝对路径。

---

## 5.3 切片签名（v2026.8）

**订阅条目**：`/l/<令牌>/<gid>/<cid>.<ext>`。旧的 `?token=` 入口继续可用。

**切片地址**：`/<gid>/<cid>/l/<exp>/<sig>/<name>`。

- `sig = HMAC-SHA256(secret, "v1|gid|cid|exp")` 的前 16 字节十六进制。
- 同一时间窗内所有用户 URL 相同。CDN 只缓存一份。
- 签名不绑定用户。撤销等窗口过期；改密钥立即失效。
- 签名开启时，无签名的本地切片一律 `302` 失败视频。
- 配置：`auth.slice_sign_enabled`、`auth.slice_sign_window_secs`、
  `auth.slice_sign_secret`。密钥留空时保存配置自动生成。
- 面板「访问控制 → 切片签名」可改密钥与窗口。

---

## 5.4 面板安装 ffmpeg（v2026.50）

- 面板下载静态 ffmpeg 到 `<数据库目录>/tools/ffmpeg`，校验固定 SHA-256 后原子启用。
- 解析顺序：面板版本 → 系统 `PATH`。删除面板版本后回退系统版本。
- 仅管理员。Docker 非 root 可用。下载源可用 `TV_BUDDY_FFMPEG_BASE_URL` 换镜像。
- 质量门（2026-11-18）：`cargo fmt --check` 通过；`cargo test --offline --all-targets` 687 项通过（555 单元 + 3 main + 129 契约）；`cargo clippy --offline --all-targets` 0 error；`pnpm build` 通过。
- 审查修复：不可执行的面板文件不再回退系统版本；安装轮询抗单次请求失败；删除与安装共用原子占位；补安装日志与 URL/解压/重装/删除权限测试。
- macOS 本机验收：真实下载 19,246,198 字节，状态为 `source=managed`；素材转换成功；删除后回退 `system`。DASH 录制未跑（需要 DASH 源）。

---

## 5.5 分组排序视图（v2026.76）

- 每个分组可有可选的 `sort_view`。项格式为 `{key, name, zone}`；`zone` 为 `top`（默认）或 `bottom`。视图只保存名称项，不保存频道 ID。
- 匹配键 `key` 与显示名一起保存。规则：只修剪并折叠 ASCII 空白（空格、`\t`、`\r`、`\n`），只把 ASCII `A-Z` 转小写；其他码位逐字符比较。Rust 与前端共用 `tests/fixtures/sort-view-vectors.json`。
- 派生顺序：置顶项匹配频道（按项顺序，同名保持基础相对顺序）→ 未匹配频道（保持基础顺序）→ 置底项匹配频道（按项顺序，同名保持基础相对顺序）。没有缺口项，每个频道恰好出现一次。
- `Group.channels` 始终是基础顺序。有效顺序只在播放输出（`playlist::push_group` 与 `playlist::user_view`）和分组页显示时派生。配置、导出、备份、同步、EPG 归属与质量规划仍读基础顺序；`sort_view` 不在 `PlanProjection` 中，保存视图不改变 `plan_hash`。
- 写入接口：`PUT /api/panel/groups/{gid}/sort-view` 与 `DELETE /api/panel/groups/{gid}/sort-view`。空 `items` 清除视图。`POST/PUT /groups`、`PUT /config` 与 JSON 导入都校验视图；非法时返回 `400` 且不改版本。`Config::normalize` 保守修复加载数据，只丢弃非法视图或重复项，不改基础频道。
- 界面：分组头「排序视图」打开弹窗。弹窗实时预览应用后的顺序（每页 200 行），可拖动、键盘上移/下移、区间移动与移除；未匹配项显示警告并可一次移除。添加频道使用独立选择器模态层：按唯一键合并同名频道，支持搜索名称、键、ID、来源与多选；全选作用于全部筛选结果；批量添加按基础顺序追加到区尾。
- 有视图时，分组页频道行的拖动、置顶、上移、下移禁用；拖动柄显示锁定说明。保存、删除或刷新后重新读取基础分组并重新派生显示。弹窗有未保存确认、`beforeunload` 与 Shell 切分区/浏览器后退拦截。
- 导入语义：JSON 导入保留视图；JSON `force` 导入按请求体重置；M3U `merge` 保留目标组视图；M3U `replace` 重建分组并清空视图；新组没有视图。
- 审查修复：自身拖放不再移到区尾；弹窗与选择器键盘监听挂到 window 并按最上层遮罩判断；缺组请求不写配置、不升版本；显示名判空与匹配键规则一致；补选择器关闭按钮 `title`；移除无关质量刷新事件；修正文档章节顺序。
- 复查修复：取消视图项名称 200 字符上限以匹配频道名称；保存期间禁用编辑、添加与拖动；刷新失败不再提示保存成功；缺组优先返回 404；选择器区分空分组与全部已添加；校验错误按区编号；行内操作按钮悬停/聚焦显示、触屏常显。
- 拖动优化：排序视图拖动影像改为整行内容（索引、名称、匹配数），光标保留抓取点，移除行内操作按钮。拖动经过目标项时实时重排草稿，列表直接显示落位；取消拖动恢复原顺序。
- 验证：`cargo fmt --check` 通过；`cargo clippy --all-targets` 0 问题；`cargo test --lib` 1109 项通过；`cargo test --test http_contract` 180 项通过（含排序视图契约用例）；`pnpm build`（`tsc --noEmit` + Vite）通过；前端 `node --test` 6 项通过；`scripts/smoke-groups.sh` 全部通过（含视图保存、订阅顺序、基础顺序不变、非法视图 `400`、删除恢复）。

---

## 6. 关键设计结论

EPG：

- `out_id = tvg_id || channel.id`。
- 匹配顺序：手工映射 → `tvg_id` → 名称。
- 名称规范化：删除全部空白，转小写。
- 手工映射存 `<cache>/epg/mappings.json`。额外频道存 `<cache>/epg/extra.json`。
- 源正文缓存到 `<cache>/epg/raw/<source_id>.xml`。`regenerate` 只读 raw 缓存。
- `public_viewer_enabled=false` 时，公开 `/epg` 返回 `404`。

DASH：

- 轨道命名：`video_{高}p`、`audio-{语言}`（缺语言时 `audio-{n}`）、`text-{n}`。
- 媒体清单路径：`/{gid}/{cid}/{track}/index.txt`。
- 媒体窗口取 `[cache.dash].playlist_min_secs`。分组 `mpd_keep_seconds > 0` 时优先。
- 直播清单按 `start_time_offset_secs` 输出 `#EXT-X-START:TIME-OFFSET=-…`。
- CENC/ClearKey 不解密，按原字节代理。

伪装与切片：

- `<S>` = `sha256(上游切片绝对 URL)` 的前 32 位十六进制。
- `<P>` = 16 位十六进制，只依赖 `(gid,cid)`。算法用域标签加长度前缀。
- 切片名文法：`<P>_<S>[.<ext>]`。扩展名可省。最多一个点。恰好一个下划线。
- `<P>` 与 `<S>` 必须定长小写十六进制。
- 切片 `Content-Type` 用 5 项白名单。其余一律 `video/mp2t`。
- 入口后缀白名单：`.m3u8`、`.mpd`、`.txt`、无后缀。四者正文相同。
- 占位分流：切片校验失败 → `error_url`。分组或频道不存在、非 `proxy` 模式子路径 → `not_found_url`。
- 切片正文缓存与扩展名解耦。同一 `(P,S)` 只存一份。

订阅：

- `group_map` 是选择集。`group_mode` 未知值按 `keep`。
- 源正文落盘 `<cache>/sub_url/`。状态在 `<cache>/subs/status.json`。
- `ttl_secs=0` 按 3600 秒。源级 TTL 优先于 `merge_ttl_secs`。
- 聚合按 URL 去重，覆盖同源与跨源。

缓存与低配：

- 推荐 TTL = `clamp(ceil60(W + 2T), 300, 900)`。取各分组最大值。无实测时回退 600 秒。
- 磁盘上限 = `clamp(min(工作集, 可用空间×0.8 − 100MB), 50MB, 总容量×0.7)`。
- 工作集 = `round10(3 × N × seg_mb × 1.5)`，按十进制 MB 计算。
- `statvfs` 取 `f_bavail` 与 `f_frsize`。失败时回退 150 MB。
- GC 淘汰顺序：超龄 → 超量 mtime LRU → 可用空间低于预留时紧急清理。
- 磁盘索引按登记时间截断。`per_channel_max=0` 时用内置 4096。
- 预取合并顺序与 `proxy_for` 相同：频道 > 分组 > 全局。
- 估算统计落盘 `<cache>/cache_estimate.json`。带版本号。落盘由 GC tick 节流。
- `[cdn].enabled=false`（默认）时，切片响应头、空体状态码与 `self_base` 推导逐字节等于旧行为。

哈希选型：

- 全部保持 SHA-256。不做非加密哈希替换。
- 理由：一次清单刷新只算 1 个 `<P>` 加 7–20 个 `<S>`，合计 2–15 µs。1 vCPU 下不可观测。
- 详见 `06` §12。

---

## 7. 推进顺序

排序原则：**反代与 302 转发 > 必须使用的功能 > 其他功能**。

同优先级内，先做有目标证据的项。没有证据的项，先按 `07` §5 出对比方案，再定实现。

### 6.1 优先级 1：反代与 302 转发（已完成 2026-10-27）

| # | 项 | 状态 | 依据 |
| --- | --- | --- | --- |
| P1-1 | URL 池回退顺序（`url_pool_size > 1`） | ✅ 池大小作候选上限，N = min(地址数, 池大小, 6)。视频固定 `pool[0]`；音频/字幕在 `pool[1..N]` 轮询 | V-01、F-015 |
| P1-2 | DASH 多 CDN 故障切换 | ✅ 池启用时首轮逐址各试一次，失败立即换址；视频记住最近成功的上游地址 300 秒 | F-015 |

两项语义都是自定。目标在 `pool>=2` 时只拉 MPD N 次后零切片、入口 503（F-015 §1.2），
取用方式不可对拍。本实现不复刻该缺陷，也不把它算作已对齐。

不变量：`url_pool_size<=1` 或单 `<BaseURL>` 时走旧路径，抓取序列逐项不变。
MPD 清单层保持单地址：`channel.url` 不支持多值（F-015 §1.3）。

测试：`pool_caps_to_size`、`pool_caps_audio_ring`、`pool_is_clamped_to_panel_max`、
`attempt_plan_legacy_matches_old_loop`、`attempt_plan_pool_round_robin`、
`render_media_caps_entry_urls`、`dash_pool_falls_back_and_remembers_success` 等 13 项。

### 6.2 优先级 2：必须使用的功能

| # | 项 | 现状 | 依据 |
| --- | --- | --- | --- |
| P2-1 | `[auth].whitelist`、`max_sessions_per_ip`、`session_ttl_secs` | ✅ 已实现（2026-10-28）。会话 = `(IP, 频道)`，超限踢掉最久未用的那路；白名单豁免封禁与会话上限。三项只在 `ip_guard_enabled=true` 时生效，默认行为不变。语义自定 | F-010 |
| P2-2 | `[auth]` 的 `l1/l2` 限流、违规计数、升级封禁（13 个键） | ✅ 已实现（2026-10-28）。只计播放入口请求；L2 突发、L1 持续；违规衰减后升级封禁；登录锁按阶梯升级。全部在 `ip_guard_enabled=true` 时生效 | F-010 |
| P2-3 | `random_id_enabled`（播放链接随机化） | ✅ 已实现（2026-10-28）。导入 M3U 时忽略 `tvg-id`，新频道取 `r-<8hex>`。目标开启后已有频道与切片前缀不变，所以只影响新导入的频道 | F-010 §4 |
| P2-4 | `[share].share_token` | ❌ 不做（2026-10-28）。实测 `share_token=false` 时载荷里仍有 Token（F-013），该键不控制 `/api/share/pull` 的内容；面板文案「同时分享 token」与实际行为不符，语义未知 | F-013、S-AUTH-06 |
| P2-5 | `cache.backend=memory`（内存缓存后端） | ❌ 已移除（2026-11-21）。缓存收敛后只保留磁盘后端，`cache.backend` 与 `memory_max_mb` 不再存在；切片正文只写 `seg_bytes` | F-015 |
| P2-6 | 缓存容量上限（`segment_cache_max_mb`、`m3u8_max_entries`、`segment_max_entries`） | ✅ 已实现（2026-11-21）。容量上限改由 `cache.limit_mb` 提供（`0` = 自动），回收切片正文与索引；目标侧三个旧键仍未观测到生效（S-CACHE-03），继续不读取 | S-CACHE-03、`04` §11.5 |

### 6.3 优先级 3：其他功能

| # | 项 | 现状 | 依据 |
| --- | --- | --- | --- |
| P3-1 | DASH 音轨命名对齐 `audio-{语言}` | ✅ 已实现（2026-10-28）。有 `lang` 时用 `audio-{语言}`，缺语言时退回序号；同名加 `-2` 后缀 | F-016 §5.1 |
| P3-2 | DASH 文字轨出口 | ✅ 定案保留（2026-10-28）。目标在夹具里不写 master，本实现输出 `SUBTITLES` 组：这是超集，播放器不用也不受影响 | F-016 §5.1 |
| P3-3 | `[subtitle].style.*` 样式注入 | ❌ 不做（2026-10-28）。本实现没有面向播放器的字幕出口：字幕只在面板里上传/管理，注入样式无处生效 | `05` §4.1 |
| P3-4 | 播放侧 `compat_mode`、`srt_ua_keywords` | ❌ 不做。目标未测出行为（D19），按「不猜」处理 | D19 |
| P3-5 | U-06 其余 5 种台标效果 | ✅ 定案（2026-10-29）。保持近似。`breathe` 已逐字节对齐，其余 5 种不补取证 | F-011 |
| P3-6 | 逐屏视觉对拍（验证类） | ✅ 已完成（2026-10-29）。13 个分区加登录页按 1440×1000 截图，与 `reference/img/` 并排比对。页头骨架与侧栏一致；发现 4 项功能缺口（VG-1 至 VG-4）与若干版式差异。见 §3.7 | V-10 |
| P3-7 | `dash-timeshift/status` 的 `hours` 键核对（验证类） | ✅ 定案（2026-10-29）。保持统一键 `hours` | F-016 §5.1 |

### 6.4 外部依赖（需要你参与）

| # | 项 | 说明 |
| --- | --- | --- |
| E1 | T0 CDN 面板配置 | 按 [`docs/tests/06-cdn-console.md`](docs/tests/06-cdn-console.md) 执行 |
| E2 | 真机验收 | 按 [`docs/tests/05-low-spec-acceptance.md`](docs/tests/05-low-spec-acceptance.md) 跑 S4/S6 |

### 6.5 每项完成后的固定动作

1. 运行完整质量门（§4）。
2. 更新本文件与对应 `docs/`。
3. 提交并立即推送 `main` 分支。

### 6.6 后续规划（需要单独设计）

| # | 项 | 说明 |
| --- | --- | --- |
| F-1 | 用户与设备管理 | 调研已完成（2026-10-30），见 [`09-users-and-devices.md`](docs/design/09-users-and-devices.md)。数据模型、API、面板结构、权限语义已按 mpd-hls 摸清。存储建议 SQLite（`rusqlite` bundled，已实测两个 musl 架构可静态构建）。待定案 3 点见该文档 §8 |

---

## 8. 文档入口

| 主题 | 路径 |
| --- | --- |
| 目标规范 | [`docs/spec/08-target-spec.md`](docs/spec/08-target-spec.md) |
| 验证矩阵 | [`docs/spec/07-baseline-and-verification.md`](docs/spec/07-baseline-and-verification.md) |
| F-1 用户与设备调研 | [`docs/design/09-users-and-devices.md`](docs/design/09-users-and-devices.md) |
| 低配与高配参数差异 | [`docs/design/10-low-vs-high-spec.md`](docs/design/10-low-vs-high-spec.md) |
| HTTP 契约 | [`docs/design/03-http-contract.md`](docs/design/03-http-contract.md) |
| 配置与存储 | [`docs/design/04-config-and-storage.md`](docs/design/04-config-and-storage.md) |
| 低配置优化 | [`docs/design/06-low-spec-optimization.md`](docs/design/06-low-spec-optimization.md) |
| 低配置示例 | [`docs/design/config-low-spec.json`](docs/design/config-low-spec.json) |
| 架构 | [`docs/design/02-architecture.md`](docs/design/02-architecture.md) |
| 面板字段清单 | [`docs/design/05-frontend.md`](docs/design/05-frontend.md) |
| Python 脚本开发 | [`docs/design/12-python-scripts.md`](docs/design/12-python-scripts.md) |
| 手工验收测试 | [`docs/tests/README.md`](docs/tests/README.md) |
| 发现索引 | [`docs/findings/README.md`](docs/findings/README.md) |

---

## 9. 归档

2026-10-25，本文件按 ASD-STE100 重写。

归档含：

- P0 至 P4 的逐项完成记录。
- 每轮实现、对拍、测试与发布细节。
- 旧任务编号与验证命令。
- 2026-10-25 之前的续接快照。

本文件只保留：目标与约束、状态总览、功能缺口、质量门、设计结论、推进顺序、文档入口。
