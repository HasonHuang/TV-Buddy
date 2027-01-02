# 04 · 配置与存储设计

> 设计版本 v1.0 ｜ 2026-10-19 ｜ 状态：**初稿**
> 上游：[`03-http-contract.md`](03-http-contract.md) ｜ 判据：[`../spec/08-target-spec.md`](../spec/08-target-spec.md) §11 ｜ 证据：F-006、F-008、F-015、F-013

## 1. 配置存储

配置存 SQLite，不再用 TOML 文件。一个库文件装配置、用户、令牌与指标历史。

| 项 | 设计 | 依据 |
| --- | --- | --- |
| 路径 | 来自启动参数（`tv-buddy <tv-buddy.db>`），默认 `./tv-buddy.db`。裸词按未知子命令拒绝，避免误建库 | S-ENV-06 |
| 存储 | `settings` 表一行 JSON 文档，键为 `config`，值是整份配置 | 设计决策（2026-10-31） |
| 默认值 | 库为空时写入内置默认；默认值对齐目标 v0.8.2 | S-CFG-04 |
| 未建模键 | 存 `extra`（`serde_json::Map<String, Value>`），随 JSON 往返保留 | 设计决策（避免丢第三方配置） |
| 写回 | 单条 UPSERT，事务原子 | S-CFG-01（F-006） |
| 并发 | 进程内一把写锁；跨进程靠 SQLite 锁与 `busy_timeout=5000` | 设计决策 |
| 指标历史 | `metrics_sample` 表：采样任务每 10 秒写一行（网卡入/出速率、主机/进程 CPU），保留 7 天，每小时清理一次。查询按窗口聚合，不在内存保留历史 | 设计决策（2026-11-14） |

子命令：

| 命令 | 作用 |
| --- | --- |
| `config import <config.json> [--db <路径>] [--force]` | 从 JSON 文件导入整份配置 |
| `config get <a.b.c> [--db <路径>] [--reveal]` | 读一个配置值；默认隐藏密钥 |
| `config set <a.b.c> <值> [--db <路径>] [--allow-extra]` | 写一个配置值；未知键告警 |
| `config reset [--db <路径>] [--force]` | 配置恢复默认，保留用户 |
| `pass` / `passwd <用户名> [--db <路径>] [--stdin]` | 重设口令 |

`config set/import/reset` 用 `revision` 条件保存（`ConfigStore::save_if_revision`）。
并发冲突时 `set` 重读重放；路径含数组下标时不重试。`import` / `reset` 冲突时报错。
`import --force` 与 `reset --force` 覆盖前把当前配置写到 `<库>.bak.json`（权限 0600）。
`config get` 默认隐藏 `share.key`、翻译 token、代理口令与认证头；`--reveal` 显示原文。`config get .` 打印整份配置。

### 1.1 段与职责

| 段 | 关键键 | P0 用途 |
| --- | --- | --- |
| `[server]` | `bind`、`not_found_url`、`error_url`、`home_url`、`m3u_header_lines`、`timezone_offset_hours`、`log_level`、`trust_proxy` | 监听、跳转、订阅头行、日志级别。`trust_proxy` 兼容保留，当前未读取 |
| `[panel]` | `enabled`、`session_ttl` | 面板登录。账号与口令在 `users` 表（见 `09-users-and-devices.md`） |
| `[cache]` | `disk_path`、`limit_mb`、`auto_tune`、`prefetch`、`segments`、`gc`、`ttl`、`dash`、`remux`、`disguise` | 缓存与伪装。只有磁盘后端；`limit_mb = 0` 自动，非 0 手动且优先（§11） |
| `[cache.prefetch]` | `enabled`、`concurrency`、`timeout`、`prefetch_limit`、`skip_tail`、`mpd_readahead` | 媒体清单刷新后按并发与超时预取切片；`skip_tail` 跳过尾部。分组/频道可用 `[groups.prefetch]` 覆盖（见 §11） |
| `[cache.segments]` | `per_channel_max` | 单频道切片索引条目上限；`0` = 内置 4096。也约束磁盘索引条数（`seg_url/*.json`） |
| `[cache.gc]` | `max_age_secs` | 磁盘回收常开；过期删除阈值，`0` = 不按时间删除，1–59 拒绝。其余参数为代码常量。见 §11 |
| `[cache.ttl]` | `sub_url_secs`、`segment_secs` | 订阅地址与切片缓存时长。`segment_secs = 0` 用实测值，无数据用 600 秒回退 |
| `[cache.dash]` | `mpd_refresh_*`、`*_timeout_secs`、`fetch_concurrency`、`ondemand_idle_secs`、`retry_*`、`watchdog_*` 等 | MPD/切片超时、重试退避、会话空闲回收、`playlist_min_secs` 媒体窗口、`start_time_offset_secs`、`publish_delay_secs`、看门狗 tick/stall/stagger/上限/冷却已接入；`fast_start_secs` 目标无可观测语义，仅保留配置 |
| `[cache.remux]` | `target_duration_secs`、`window_segments`、`publish_delay_segments`、`reconnect_backoff_ms` | Remux 切片时长、窗口与重连退避 |
| `[auth]` | `token_enabled`、`token_ttl_hours`、`token_failure_url`、`whitelist`、`max_sessions_per_ip`、`session_ttl_secs`、`ip_guard_enabled`、`ip_stats_ttl_days` | 播放 Token 与播放会话。`ip_stats_ttl_days` 是 IP 统计的闲置保留天数，默认 7，`0` = 不按时间清理 |
| `[subtitle]` | `compat_mode`、`srt_ua_keywords`、`style.{enabled,color,font_size,bold,position}`、`translate.{enabled,url,token,source,target,targets,translation_first,bilingual,set_default,timeout_ms,batch}` | 字幕样式与机翻。`translate.*` 已实现；`style.*` **样式注入未实现**，`compat_mode` 与 `srt_ua_keywords` 兼容保留，均未读取（`PROGRESS.md` §2.3、D19）。缺省 `translation_first = true`（对齐目标） |
| `[cdn]` | `enabled`、`shared_cache_hits`、`dont_cache_empty`、`empty_status`、`public_base` | 外部 CDN 侧兜底；`enabled=false`（默认）时响应头与状态码逐字节不变。切片 TTL 由 `[cache.ttl].segment_secs` 控制。见 §11 |
| `[health]`/`[stats]` | `enabled`、`interval_secs`、`online_window_secs` | 健康与指标 |
| `[assets]` | `map`（原始 URL → 本地 HLS 入口） | 占位/错误视频转换 |
| `[epg]` | `enabled`、`cron`、`public_viewer_enabled`、`keep_days`、`future_days`、`keep_yesterday`、`match_by_name`、`aliases`、`allow_scripts`、`python_bin`、`script_timeout_secs`、`record_pad_before_secs`、`record_pad_after_secs` | 节目单采集与浏览。`enabled` 默认开启，只控制采集与浏览接口，不控制侧栏入口；`public_viewer_enabled` 兼容保留；`aliases` 是本地频道名到 EPG 频道名的映射 |
| `epg_sources` | `id`、`name`、`kind`、`enabled`、`urls[]{url,priority,user_agent,headers}`、`refresh_secs`、`priority`、`script`、`output_files`、`timeout_secs`、`tz_shift_mins` | 面板管理。保存即生效 |
| `epg_bindings` | `gid`、`cid`、`source_id`、`raw_channel_id`、`origin`、`upstream_display_name` | 频道绑定。`origin` 为 `auto` 或 `manual` |
| `epg_rules` | `name`、`gid`、`cid`、`condition`、`action`、`lead_secs`、`tail_secs`、`output_dir`、`name_template`、`enabled` | 关键字规则 |
| `[epg.translate]` | `enabled`、`url`/`mtran_url`、`token`/`mtran_token`、`source`、`target(s)`、`mtran_batch` | EPG 机翻 |
| `[subtitle.translate]` | `enabled`、`url`、`token`、`source`、`target(s)`、`batch` | 字幕机翻 |
| `[playlist]` | `merge_ttl_secs`、`merge_position`、`global_exclude`、`name_rules`、`sync_*` | 聚合缓存参数、插入位置、全局排除、全局名称规则与同步默认值。见 §1.2 |
| `[[playlist.sources]]` | `id`、`name`、`url`、`enabled`、`ttl_secs`、`group_map`、`group_mode`、`merge_group`、`unlisted_groups`、`include`、`exclude`、`group_include`、`name_rules`、`channel_overrides`、`mode`、`merge_into`、`merge_new`、同步与抓取字段 | 源缓存、分组选择/改名、过滤、组内白名单、名称规则、频道覆盖、托管同步。见 §1.2；`ttl_secs=0` 按 3600 秒 |
| `[[groups]]`/`[[groups.channels]]` | 见 `02-architecture.md` §4.1；新增 `origin`、`source_id`、`source_group`、`source_key`、`sync_follow`、`sort_view` | 数据面。见 §1.3 |

### 1.2 订阅同步配置

设计见 [`11-subscription-sync.md`](11-subscription-sync.md)。

`[playlist]` 新增：

| 字段 | 默认 | 含义 |
| --- | --- | --- |
| `sync_enabled` | true | 自动同步总开关 |
| `sync_schedule` | `interval` | 全局默认调度：`interval` / `daily` |
| `sync_interval_secs` | 21600 | 默认间隔。非零范围 300–2592000 |
| `sync_daily_times` | `["03:30"]` | 每天时间点数组，`HH:MM`；排序去重，最多 24 个 |
| `sync_allow_empty` | false | 允许空清单清空内容 |
| `sync_warn_removal_ratio` | 0.2 | 缩水标红阈值。只影响显示 |
| `sync_max_channels` | 20000 | 单源频道上限 |
| `sync_total_warn` | 5000 | 总频道数警告阈值 |
| `sync_concurrency` | 1 | 同步并发。当前串行 |
| `sync_fetch_timeout_secs` | 25 | 抓取超时。范围 1–600 |

`[[playlist.sources]]` 新增：

| 字段 | 默认 | 含义 |
| --- | --- | --- |
| `mode` | `aggregate` | `aggregate` 渲染时拼接；`sync` 物化 |
| `schedule` | `inherit` | `inherit` / `interval` / `daily` |
| `sync_interval_secs` | 0 | 0 继承全局 |
| `sync_daily_times` | 空 | `HH:MM` 数组。空继承全局；最多 24 个 |
| `group_prefix` | 空 | 新分组前缀。空值 = 保留原名 |
| `playback_mode` | `auto` | `auto` / `proxy` / `remux` / `dash` / `redirect` / `rewrite` / `passthrough` |
| `format` | `auto` | `auto` / `hls` / `mpd` |
| `position` | 空 | `top` / `bottom`。空继承 `merge_position` |
| `headers` | 空 | 抓取请求头，`名称: 值` |
| `proxy` | 空 | 抓取代理 |
| `max_channels` | 0 | 0 继承全局 |
| `merge_into` | 空 | 上游分组名 → 已有分组 id |
| `merge_new` | 空 | 上游分组名 → 新组名。同名合并为一组 |
| `group_include` | 空 | 上游原分组名 → 组内白名单。只收窄；每源合计最多 5000 条 |
| `name_rules` | 空 | 源级名称规则。按序首条命中。每条规则有多个匹配值，共用一个新名称。规则最多 64 条，匹配值合计最多 256 个 |
| `channel_overrides` | 空 | 规则键 → 频道级名称、输出动作与单独目标。覆盖 5000 条、单独目标 5000 条，独立计数 |

`merge_into` 优先于 `merge_new`。两者只在托管源（`mode=sync`）生效，聚合源忽略。`unlisted_groups` 默认 `keep`。见 `07` `D-007`。

`channel_overrides` 项可带 `target_group: {mode, value}`。`mode` 为 `map`、`existing` 或 `new`；聚合源只允许 `map`。只有目标的项也保留。`existing` 的 `value` 不要求保存时存在。独立上限与频道目标判定见 [`11-subscription-sync.md`](11-subscription-sync.md)。

名称规则与频道覆盖的语义见 [`11-subscription-sync.md`](11-subscription-sync.md) §3.1 与 [`03-http-contract.md`](03-http-contract.md) §6.16。`NameRule` 内部用 `values: [{kind, pattern}]` 与 `replacement`。单值规则读写 `kind` + `pattern`；其他数量读写 `values`。读取时同时接受两种形态；同时出现时以 `values` 为准。单值写出字节与旧版一致，旧配置可直接读取，`plan_hash` 不变。多值规则写出 `values`，旧版本不能理解。回退旧版本前，先导出配置并把多值规则改回单值或删除。空规则、空覆盖、空 `source_name` 与缺省 `target_group` 不序列化。全局名称规则在源级未命中时生效。旧 `sync_daily_at` 不读取、不迁移，加载与保存时从 `extra` 移除；缺省全局时间为 `["03:30"]`。

### 1.3 分组与频道的来源字段

| 结构 | 字段 | 序列化 |
| --- | --- | --- |
| `Group` | `origin`（`manual` / `sync`） | `manual` 时省略 |
| `Group` | `source_id`、`source_group` | 空时省略 |
| `Group` | `offline_on_fail`（默认 false） | 总是写出 |
| `Group` | `sort_view` | 可选。空视图或没有视图时省略。见 §1.3.2 |
| `Channel` | `source_id`、`source_key` | 空时省略 |
| `Channel` | `source_name` | 上游 `#EXTINF` 原名。空时省略。名称规则、取消改名与防回流键用它 |
| `Channel` | `sync_follow`（默认 true） | true 时省略，只写 false |
| `Channel` | `offline_on_fail`（三态） | 未设置时省略，表示继承分组 |
| `Channel` | `mode` | 未设置时省略，表示继承分组的工作模式 |
| `Channel` | `mode_source` | 内部标记，`sync:auto` / `sync:<模式>` / `manual` |

### 1.3.1 频道级工作模式

`Group.mode` 是分组默认值。`Channel.mode` 缺省时继承分组；设置后以频道为准。
所有播放、订阅、探测、录制、时移、统计路径按有效模式判断：

```text
有效模式 = channel.mode ?? group.mode
```

同步源创建频道时把源的工作模式写成频道显式值，并写 `mode_source`。
`sync:auto` 表示创建时源为 `auto`；只有源仍为 `auto` 时，URL 类型变化才重算。
`sync:passthrough` 表示创建时源为直通。
管理员在频道上设置或清空模式时写 `manual`。回填只处理没有 `manual` 标记的频道。
同步频道可以显式或继承使用 `passthrough`，加载时不再自动改写为其他模式。
`quality.probe_passthrough` 已废弃；质量参与只看全局质量开关与免检层。

「探测失败下线」只在 `[health].enabled = true` 时生效。

有效值按频道级 > 分组级解析（`Config::offline_on_fail_for`）。
该开关只控制手工频道失败后是否从订阅隐藏，不决定是否参与质量检测。
全局质量检测开启时，手工频道按质量结果隐藏；全局质量检测关闭时，按 `/api/panel/health`
的最近结果隐藏。探测成功后立即恢复。
没有探测记录（新频道、刚启动）按在线处理。
该开关只影响清单，不拦截播放。

### 1.3.2 分组排序视图

`Group.sort_view` 是可选的对象：

```json
{
  "sort_view": {
    "items": [
      { "key": "cctv-1", "name": "CCTV-1" },
      { "key": "cctv-5", "name": "CCTV-5", "zone": "bottom" }
    ]
  }
}
```

| 字段 | 默认 | 规则 |
| --- | --- | --- |
| `items` | 空 | 最多 5000 项。空数组等价于没有视图 |
| `items[].key` | — | 必填。必须等于显示名按匹配键规则生成的键。同组唯一 |
| `items[].name` | — | 必填。按匹配键规则非空。匹配频道当前显示名 |
| `items[].zone` | `top` | `top` 或 `bottom`。`top` 时省略序列化 |

匹配键规则：只修剪并折叠 ASCII 空格、`\t`、`\r`、`\n`，只把 ASCII `A-Z` 转小写。其他码位逐字符比较。不做 Unicode NFC、全角折叠或 locale 转换。Rust 与前端使用同一规则，并共用 `tests/fixtures/sort-view-vectors.json`。

派生顺序：

1. 置顶项匹配的频道。按视图项顺序排列；同一项匹配多个同名频道时，保持基础相对顺序。
2. 其余未匹配频道。保持基础相对顺序。
3. 置底项匹配的频道。按视图项顺序排列；同名频道保持基础相对顺序。

`Group.channels` 始终是基础顺序。只有在播放输出（`playlist::push_group`、`playlist::user_view`）与面板显示时派生有效顺序。配置、导出、备份、同步、EPG 与质量规划都读基础顺序。视图不在 `PlanProjection` 中，保存视图不改变 `plan_hash`。

归一与校验：

- `Config::validate` 拒绝非法视图。写入接口在 `state.mutate` 前校验并返回 `400`。
- `Config::normalize` 只修复加载的存储数据：空视图清为 `None`；项数超限、区不合法、名称为空或过长、键与名称不一致时丢弃整个视图；重复键保留先出现的项。修复不改基础频道数组。

### 1.3.3 分组同名规则

`Group.same_name` 是可选对象：

```json
{
  "same_name": {
    "order": "speed",
    "limit": 2,
    "overrides": [
      { "key": "cctv-1", "name": "CCTV-1", "order": "resolution" },
      { "key": "cctv-5", "name": "CCTV-5", "limit": 0 }
    ]
  }
}
```

| 字段 | 默认 | 规则 |
| --- | --- | --- |
| `order` | `base` | `base`、`speed` 或 `resolution`。`speed` 按有效测速降序；`resolution` 按有效宽 × 高降序。 |
| `limit` | `0` | 每个同名频道最多进入订阅的数量；0 表示不限，最大 10000。 |
| `overrides` | 空 | 最多 5000 项。按 `key` 匹配，`name` 只用于显示；`key` 必须等于 `name` 的匹配键。 |
| `overrides[].order` | 继承默认 | 显式指定 `base`、`speed` 或 `resolution`。 |
| `overrides[].limit` | 继承默认 | 显式 `0` 表示覆盖为不限。每项至少设置排序或上限中的一项。 |

匹配键与排序视图相同：只折叠 ASCII 空白与大小写。空名称不参与同名分组。

- 所有写路径在归一前校验；非法字段返回 400。加载归一按字段修复：未知排序回落默认/继承，超限上限收敛到 10000，空键补键，重复键保留首个，无显式字段的覆盖项丢弃，未匹配项保留。默认空规则归一为 `null`。
- 规则不写回 `Group.channels`。只在订阅输出与「实际输出」中派生；管理列表、排序视图预览、导出与质量规划使用基础数组。规则不进入质量规划投影，不改变 `plan_hash`。
- 输出时先完成现有过滤，再按 `quality_results` 中最新且地址匹配的测速或分辨率排序同名候选，写回候选槽位，最后按上限裁剪。无测量、探测失败、地址变化、质量检测关闭或免检的频道按无测量排后。
- 分组导出保留规则；同步更新保留规则；M3U `merge` 保留，`replace` 重建并清空（与 `sort_view` 一致）。
- `GET /api/panel/groups` 不返回原始 `same_name`，只返回 `same_name_summary`；完整规则由 `GET /api/panel/groups/{gid}/same-name` 读取。

### 1.4 归一与并发

- `Config::normalize()` 在加载、保存、`save_config`、`mutate` 前运行。
  - `group.origin` 为空时补 `manual`。
  - 源 `mode`、`schedule`、`playback_mode`、`format` 为空时补默认值。
  - 名称规则逐值归一：`kind` 转小写，空值按 `literal`；`pattern` 去除控制字符。`replacement` 去除控制字符。频道覆盖的动作转小写，`default` 写为空串。空覆盖项删除。
- `ConfigStore::save_conn_full` 在归一后重算托管频道名。
  - 只处理 `mode=sync` 且 `sync_follow=true` 的频道。
  - 名称优先级：频道级 `new_name` → 源级名称规则 → `source_name`。
  - `source_name` 为空时，先用当前 `channel.name` 作为基线。
  - 所有保存路径共用这一步：源保存、`PUT /playlist`、`PUT /config`、备份恢复与 `state.mutate`。
- `Config.revision` 是并发令牌。
  - 唯一自增点：`ConfigStore::save`。
  - `PUT /api/panel/config` 必须从请求体读 `revision`。
  - 缺失 `revision` 或与库内值不同时返回 `409`，`code=stale_revision`，并附当前 `revision`。
  - 校验与写入在同一个 `IMMEDIATE` 事务内完成，跨进程写者不能插在两者之间。
- 专用端点走 `state.mutate`，只改自己的字段，不要求 `revision`。

## 2. 热重载矩阵

| 段 | 生效方式 | 依据 |
| --- | --- | --- |
| `[server]`（含 `m3u_header_lines`） | 立即 | S-CFG-02（F-006） |
| `[auth]` | 立即 | S-CFG-02 |
| `[[groups]]`/`[[groups.channels]]` | 立即 | 面板改动的实测行为 |
| `[cache]`（`disk_path`） | 需重启 | 目标同 |
| `[cache]`（`limit_mb`、`auto_tune`） | 立即（下一轮回收与采样按新值） | 本实现 |
| `[cache.segments]`/`[cache.ttl]` | 立即（单频道索引上限与 TTL 随快照更新） | 本实现 |
| `[cache.gc]` | 立即（下一轮扫描按新参数） | 本实现 |
| `[cache.prefetch]`/`[cache.dash]` | 下一次媒体清单刷新/抓取生效 | 本实现 |
| `[cdn]` | 立即（下一请求按新头值与 `public_base`） | 本实现 |
| `[cache.remux]` | 新会话生效；已有会话保留旧参数 | 本实现 |
| `[epg]` | `enabled` 从关到开需重启（启动时不建任务）；其余字段下一轮读取。源、绑定与规则存表，保存即生效 | F-008 |
| `[epg.translate]`/`[subtitle.translate]` | 立即（下次翻译生效） | 设计决策 |
| `[playlist]`/`[[playlist.sources]]` | 立即；源正文按源级 TTL 复用 | F-020 |
| `[panel]` | `enabled` 立即（拒绝新登录）；`session_ttl` 需重启 | 设计决策 |

EPG 到期判断用**最近触发时间**，不用“下次触发时间”。

- 全局 cron 用上次全局采集尝试时间。
- 源 `refresh_secs` 用上次采集开始时间。
- 全局表达式非法时回退 4 小时。

实现：没有文件可监视，也没有热重载线程。三条路径：

- 面板保存：写库后立即替换快照。
- `POST /api/panel/reload`：从库重读，替换快照。
- 管理 CLI 改库：需要重启服务，或调用上面这个接口。

> 竞态：面板保存、分组编辑与 CLI 改库都以**数据库为唯一事实源**。
> 进程内用一把写锁串行化「读库 → 改 → 写库 → 替换快照」，不会丢更新。

## 3. 存储布局

```text
<disk_path>/                     （默认 ./cache，相对路径按进程工作目录解析）
├─ m3u8/          入口与媒体清单缓存
├─ seg_url/       上游切片地址缓存
├─ seg_bytes/     切片正文缓存
├─ sub_url/       订阅源正文缓存
├─ subs/status.json 订阅源最近抓取状态
├─ dash/          DASH 会话（flush 保留）
├─ livestream/    本地回看
├─ recordings/    录制产物 + schedule.json
├─ logos/         台标文件（含 .orig/ 原图备份）
├─ assets/        素材；convert/<hash>/ 存本地 HLS
├─ resolvers/     解析脚本缓存
├─ epg/scripts/   EPG Python 脚本
├─ epg/raw/       每个源的原始 XMLTV（regenerate 用）
├─ epg/epg.xml    生成的 XMLTV；同目录有 `epg.xml.gz`
├─ epg/viewer.json 公开频道表快照（含源信息；重启后可查）
├─ epg/.translate/ EPG 翻译缓存
└─ subtitles/.translate/ 字幕翻译缓存
```

初始口令文件不在 `<disk_path>` 下。它在数据库所在目录的 `cache/`，即默认安装的
`/opt/tv-buddy/cache/admin_initial_credentials.txt`。

| 项 | 设计 | 依据 |
| --- | --- | --- |
| 目录创建 | 仅启动时创建 | F-006 |
| `disk_path` 相对路径 | 按进程的工作目录解析。三个启动入口都会设工作目录：systemd 单元 `WorkingDirectory`、OpenRC 单元 `directory`、PID 文件模式在 `daemon_start` 里 `cd "$BASE_DIR"`。漏设时缓存落到 `/cache` | 2026-10-31 缺陷修复 |
| 初始口令路径 | 固定取「数据库路径的父目录 + `/cache/admin_initial_credentials.txt`」。启动时先把数据库路径转成绝对路径，因此与工作目录、`cache.disk_path` 都无关 | 2026-10-31 缺陷修复 |
| 缓存键 | 清单：`{gid}_{cid}__{sha256(url)[..8]}`；切片：`sha256(上游绝对 URL)` | 内部实现，非兼容契约 |
| 切片伪装 | `<S>` = 同一 sha256 前 32 hex | S-DIS-04 |
| 切片索引（M2 已实现） | `seg_url/<sha256("{gid}/{cid}")[..16]>.json`：`<S>` → `{url, ext}`；内存 + 磁盘两级 | `src/proxy/segments.rs` |
| 切片正文（M2 已实现） | `seg_bytes/<gid>_<cid>_<S>.<ext>`；命中复用；上限由 `cache.limit_mb` 控制（§11） | 同上 |
| DASH 缓存（P4 已实现） | `dash/<gid>/<cid>/<track>/{index.txt,init.<ext>,<序号>_<hash>.<ext>}`；媒体清单按时重取，init/切片命中复用 | `src/dash_hls.rs` |
| DASH 时间窗 | `[groups].mpd_keep_seconds > 0` 时媒体清单只保留末尾累计时长；`0` 保留全部。`proxy` 模式 MPD 同样裁剪时间线并推进编号 | `src/dash_hls.rs`、`src/http/routes/stream.rs` |
| DASH URL 池 | 多个 `<BaseURL>` 时取前 N 条作候选，N = min(地址数, `url_pool_size`, 6)。视频固定 `pool[0]`；音频/字幕在 `pool[1..N]` 轮询。池启用时逐址快速回退，视频记住最近成功地址 300 秒。`url_pool_size<=1` 或单地址时行为完全不变。目标 `pool>=2` 的取用方式不可观测（F-015），本语义为自定 | `src/dash_hls.rs` |
| proxy MPD 反代 | `<BaseURL>`（绝对/相对/缺失）统一改为 `/media/{gid}/{cid}/mpd/{token}/{Base64URL(base)}/`；切片请求解码还原上游地址并校验令牌 | `src/http/routes/stream.rs` |
| 清单复用（M2 已实现） | 进程内 TTL 5 秒（`TtlCache`） | `src/proxy/mod.rs` |
| 订阅源缓存（U-07 已实现） | `sub_url/<sha256("sub:{id}:{url}")>.json`：`{key,body,stored_at}`；`subs/status.json` 保存 `channels/last_ok/last_try/error`；重启后按源级 TTL 命中 | `src/source_cache.rs`、F-020 |
| flush | 清 `m3u8`/`seg_url`/`seg_bytes`/`sub_url`，**保留 `dash/`**；同时清进程内切片索引、清单缓存与订阅源缓存 | S-CACHE-06 |
| 容量上限 | 本实现按 `cache.limit_mb` 的自动或手动值回收切片正文与磁盘索引（§11） | F-015 |
| 索引 | 进程内只保留活跃条目；未命中时按需读磁盘索引文件并回填内存；600 秒无活动淘汰 | 设计决策 |

## 4. 运行时数据

| 数据 | 存放 | 生命周期 | 依据 |
| --- | --- | --- | --- |
| 面板会话 | 内存 | 重启失效、TTL `session_ttl` | F-004 |
| 播放 Token | 内存 | 重启失效、TTL `token_ttl_hours`、旧值宽限 ≈1h | S-AUTH-09 |
| IP 封禁 | 内存 | 重启失效、默认 30 天 | S-AUTH-10 |
| 播放会话 | 内存 | 重启失效、空闲 `session_ttl_secs` 过期；只在 `ip_guard_enabled` 时登记 | 自定（F-010 未观测） |
| 限流窗口 | 内存 | 滑动窗口 | S-GAP-08 |
| 录制任务 | `cache/recordings/schedule.json` | 持久 | F-014 |
| 看门狗状态 | 内存 | 重启重置 | F-005 |

`schedule.json` 形状（F-014）：

```json
{ "version": 1, "tasks": [ { "id": "<uuid>", "name": "…", "group_id": "…", "channel_id": "…",
  "start_time": "2026-10-20T19:00:00", "end_time": "…", "format": "mkv", "status": "pending" } ] }
```

## 5. 日志

| 项 | 设计 | 依据 |
| --- | --- | --- |
| 出口 | 标准输出 + `<安装目录>/tv-buddy.log` | S-ENV-03 |
| 级别 | `[server].log_level`（`trace`/`debug`/`info`/`warn`/`error`） | S-CACHE-05 |
| 截断 | 文件超过 5 MB 截断 | S-CACHE-05 |
| 格式 | `tracing` 文本，含时间、级别、目标 | 设计决策 |

## 6. 发布布局

```text
/opt/tv-buddy/
├─ tv-buddy            静态 musl 二进制
├─ tv-buddy.db         配置 + 用户 + 令牌（首次启动生成，权限 600）
├─ tv-buddy.log
├─ cache/
└─ tv-buddy.sh         管理 CLI（无参数打开菜单）
```

数据库还有两个 WAL 旁路文件：`tv-buddy.db-wal`、`tv-buddy.db-shm`。
备份与迁移时不要把主文件单独拷走。

| 项 | 实现 | 依据 |
| --- | --- | --- |
| 目标平台 | `aarch64-unknown-linux-musl`、`x86_64-unknown-linux-musl` | 需求 |
| 交叉编译 | Docker `rust:1-alpine`：镜像宿主三元组本身就是 `*-linux-musl`，直接 `cargo build --release` 得静态二进制 | `scripts/build-release.sh` |
| 依赖来源 | 宿主 `~/.cargo/registry` 与 `~/.cargo/git` 挂进容器，`--offline` 构建 | 容器无外网 |
| 目标目录 | `CARGO_TARGET_DIR=target/pack-<arch>`，不污染本机构建 | — |
| 产物校验 | `scripts/verify-release.sh`：`ldd` 无动态依赖、能启动、`/api/health` 返回 `ok` | `scripts/verify-release.sh` |
| 服务 | systemd 单元；Alpine 用 OpenRC | S-ENV-04 |

发布包内容（`dist/tv-buddy-<version>-linux-<arch>.tar.gz`）：

```text
tv-buddy-<version>-linux-<arch>/
├─ tv-buddy            静态 musl 二进制
├─ tv-buddy.sh         管理 CLI（菜单、启停、端口、密码、更新、卸载）
├─ install.sh          安装到 /opt/tv-buddy，注册服务
├─ tv-buddy.service    systemd 单元
└─ tv-buddy.openrc     Alpine OpenRC 服务
```

> 说明：本机访问 `github.com` 的 release 资产与 `static.rust-lang.org` 会被中间设备断开 TLS，
> 因此不用 `cross`，改用 Docker Hub 可用的 `rust:1-alpine` 完成双架构静态构建。
| 备份（P2） | `tar.gz` 含 `config.json` + `cache/logos` + `schedule.json`；恢复时原配置另存 `tv-buddy.db.bak.json` | S-BAK-01/02、F-013 §9 |

## 7. 未决问题

| 问题 | 处理 |
| --- | --- |
| 是否复刻目标的"面板保存"规范化格式 | 配置存 JSON，不做 TOML 规范化 |
| CLI `update` 的下载源 | 用 `TV_BUDDY_{BIN,ARCHIVE,URL}` 覆盖；本仓库未发布 release 资产 |
| `disk_path` 变更是否允许热重载 | 当前要求重启（与目标一致） |

## 9. `[share]`

| 键 | 默认 | 说明 |
| --- | --- | --- |
| `enabled` | `false` | 启用分享端点与同步任务 |
| `role` | `master` | `master` 汇总从机；`follower` 采用主机 Token |
| `key` | 空 | 分享密钥；对端用 `?key=` 传入 |
| `trust_ips` | `[]` | 允许拉取的源地址；支持精确地址、CIDR 与 `*` |
| `master_url` | 空 | follower 拉取的基地址 |
| `follower_urls` | `[]` | master 汇总的基地址 |
| `poll_secs` | `300` | 同步周期（秒），最小 5 |
| `share_token` | `false` | 目标键：订阅地址是否带分享 token。**本实现未消费**，仅回显 |

## 10. 频道级解析脚本

`[groups.channels]` 支持 `resolver_script`、`resolver_arg` 与 `resolver_ttl`。
脚本位于 `<cache>/resolvers/`，通过 `python3` 执行。
详见 `03-http-contract.md` §6.12。

## 11. 低配置优化段

> 设计：[`06-low-spec-optimization.md`](06-low-spec-optimization.md)。
> 现成样例：[`config-low-spec.json`](config-low-spec.json)（1 vCPU / 128 MB / 1 GB + 多 CDN）。
> 导入：`tv-buddy config import docs/design/config-low-spec.json --db tv-buddy.db --force`。

三段都**默认不改变既有行为**：`[cdn].enabled = false`、磁盘回收常开（补洞，见下）、
分组/频道的 `prefetch` 缺省即继承全局。

### 11.1 `[cdn]`

| 键 | 默认 | 说明 |
| --- | --- | --- |
| `enabled` | `false` | 关闭时使用默认切片响应头与空体状态码 |
| `shared_cache_hits` | `false` | 开：命中路径也标 `public`（给只能「遵循源站头」的 CDN） |
| `dont_cache_empty` | `false` | 开：空体加 `no-store`（CDN 跟随源站头时有效） |
| `empty_status` | `502` | 上游失败改用的状态码；强制 TTL 时必须靠它挡住「200 + 空体」 |
| `public_base` | 无 | 固定对外基址；CDN 不下发 `X-Forwarded-Proto` 时用 |

切片 TTL 由 `[cache.ttl].segment_secs` 控制。`[cdn]` 不再控制 TTL 取值。

### 11.2 `[cache.gc]`

切片正文（`<cache>/seg_bytes/`）与磁盘索引（`<cache>/seg_url/*.json`）只写不删，
1 GB 盘会被吃满，所以磁盘回收**常开，没有开关**。

| 键 | 默认 | 说明 |
| --- | --- | --- |
| `max_age_secs` | `1800` | 过期删除阈值。`0` = 不按时间删除；`1..=59` 拒绝 |

其余参数是代码常量：

| 参数 | 值 | 说明 |
| --- | --- | --- |
| 上限公式 | `clamp(min(工作集, 可用×0.8−100), 50, 总×0.7)` | 工作集按活跃频道数计算，最低 3 |
| 扫描周期 | 60 秒 | 启动后首轮延迟 30 秒 |
| 单轮扫描数 | `clamp(上限 MB / 4, 500, 5000)` | 防止 1 vCPU 抖动 |
| 磁盘索引子预算 | 上限的 10% | 正文至少保留 90% |
| 进程内索引 TTL | 600 秒 | 超过 600 秒无活动的条目淘汰；磁盘索引仍可回退 |
| 预留空间 | 100 MB | 给系统、日志与其它缓存目录 |
| 自动下限 | 50 MB | 自动上限再小也保留 50 MB |
| 可用空间比例 | 0.8 | 自动上限最多占可用空间的 80% |

`cache.limit_mb = 0` 时按公式自动计算；非 0 时手动值生效，公式不参与。
`cache.auto_tune = false` 只停止新采样，不冻结上限：沿用上次实测值，仍按当前
`statvfs` 计算。

淘汰顺序：超龄 → 索引子预算（上限的 10%）→ 超量 LRU（按 mtime 最旧优先）→ 可用空间低于 100 MB 时进入紧急模式
（忽略 `max_age_secs`，删到 `cap / 2`）。不用「按频道整组淘汰」：`segment_path` 的文件名
经过 `slug()`，标识超 48 字符时被替换为 SHA-256，无法反解回 `gid/cid`；而直播切片的 mtime
本身就是热度信号。

`statvfs` 取的是 `f_bavail`（非特权用户真正可写的块数）。读不到空间时：
上限 = `max(50 MB, 实测工作集)`，无工作集用 150 MB；不进入紧急模式；
`recommend.limited_by = space_unknown`。

### 11.3 预取覆盖

`[groups.prefetch]` 与 `[groups.channels.prefetch]` 各三个**可选**字段，缺省即继承上层：

```json
{ "groups": [ { "id": "hk", "prefetch": { "enabled": true, "prefetch_limit": 6, "concurrency": 2 } } ] }
```

`enabled` 是三态：未设置 = 继承，`true` = 显式开，`false` = 显式关。
`prefetch_limit` 也接受别名 `limit`。

合并顺序与 `proxy_for` 一致：**频道 > 分组 > 全局**（`Config::prefetch_for`）。
面板「分组管理」的编辑弹窗提供同样四个选项：跟随全局 / 只覆盖数量与并发 / 开启 / 关闭。

### 11.4 运行时数据

| 路径 | 内容 |
| --- | --- |
| `<cache>/cache_estimate.json` | 被动实测统计（带 `v` 版本号；不匹配即丢弃）。由 GC tick 节流落盘（≥300s） |
| `GET /api/panel/cache/stats` | 新增只读 `recommend` 块：`ttl_source`、`cap_source`、`limited_by`、`channels`、`working_channels`、`segment_body_bytes`、`segment_index_bytes`、`segment_index_limit_bytes`、`segment_cache_bytes`、`gc_last_run_secs_ago` 等；来源值 `measured`/`manual`/`fallback` 与 `auto`/`manual` |
| `POST /api/panel/cdn/estimate` | 一次性估算：前 3 个非归档分组各第 1 个频道，抓清单与首个切片长度；全失败仍返回 `200`（`ttl_source` 回落 `fallback`），并发请求返回 `409` |

### 11.5 旧键处理

旧键**直接移除，不迁移**。服务不读取旧键；保存时从各层 `extra` 删除，避免回写数据库。
不提供旧路径兼容；文档和界面只使用新键。

## 12. 质量免检配置

### 12.1 新增字段

`[[playlist.sources]]` 增加两个映射。

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `quality_groups` | `BTreeMap<String, bool>` | 上游分组名 → 参与或免检。 |
| `quality_channels` | `BTreeMap<String, bool>` | 频道地址键 `url:<SHA-256>`（忽略 `$描述`）→ 参与或免检。旧规则键可读。 |

取值规则：

- `true` = 参与检测。
- `false` = 免检。
- 缺键 = 继承上一层。

源频道键按地址。地址不变时，`tvg-id`、名称、分组变化不影响免检。
地址变化时，新地址生成新键，旧键失效。旧规则键继续可读，打开源编辑器时迁移。

`PlaylistSource.quality`、`Group.quality`、`Channel.quality` 已有 `QualityOverride`。
本次只把 `enabled` 用作三态。阈值字段不改。

### 12.2 序列化

两个映射使用 `serde(default)`。空映射不输出。
旧配置缺字段时按空映射读取。不需要迁移。

### 12.3 归一

`PlaylistSource::normalize` 处理两个映射。

1. 删除空键。
2. 删除含控制字符的整键。频道键例外：保留 `\u001F` 作分组与名称的分隔符。
3. trim 键。
4. 按 `BTreeMap` 键序确定性去重。

`QualityOverride` 全空时置为 `null`。已知字段全为 `None` 且 `extra` 为空才算全空。
源、分组、频道三处都做这一步。

### 12.4 校验

`config::validate_playlist` 检查两个映射。

| 项 | 限制 |
| --- | --- |
| `quality_groups` 条数 | ≤ 2000 |
| `quality_channels` 条数 | ≤ 5000 |
| 键长度 | ≤ 512 字节 |
| 键内容 | 非空；`quality_groups` 无控制字符；`quality_channels` 只允许 `\u001F` 分隔符 |
| 频道键格式 | 通过 `naming::validate_rule_key`。接受 `url:<64 位十六进制>` 与旧规则键 |

保存路径不同，处理不同：

- 源 PUT：先归一后校验。含非法控制字符的键被静默丢弃。
- 全量 PUT：先校验后归一。含非法控制字符的键返回 400。

前端保存前先删除非法控制字符，并保留频道键的 `\u001F`。正常操作不会触发 400。

旧版本的前端曾删除 `\u001F`，导致 `name:` 频道键无法命中。
订阅源工作台在频道行加载后迁移旧键。迁移只做唯一匹配。
行被截断时只迁移已加载行能匹配的键。

迁移目标：

- 旧规则键 → `url:<SHA-256>`。
- 丢失 `\u001F` 的旧键 → 先唯一匹配行，再写地址键。
- 已有地址键时保留地址键，删除旧键。
- 无法匹配的键保留为失效项。地址可能已变化。

保存后写回地址键。引擎先查地址键，再查旧规则键。
