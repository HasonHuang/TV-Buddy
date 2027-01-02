# 03 · HTTP 契约

> 设计版本 v1.0 ｜ 2026-10-19 ｜ 状态：**初稿**
> 上游：[`02-architecture.md`](02-architecture.md) ｜ 判据：[`../spec/08-target-spec.md`](../spec/08-target-spec.md) §2–§4
> 证据：F-004、F-006、F-009、F-010、F-012 §3（路由表）、F-013（导入导出）、F-014

## 1. 范围

| 面 | 本文件覆盖 | 说明 |
| --- | --- | --- |
| 公开面 | 全部路由的**存在性** | P0 的播放与订阅给完整契约 |
| 播放面 | proxy 模式全链路、access、Token、缓存头 | 其余模式给状态码契约 |
| 面板面 | 已实现端点 + M1 端点 | 其余端点登记存在性，后续里程碑补契约 |
| 分享面 | `/api/share/pull` | 登记存在性（P2 实现） |

## 2. 通用约定

| 项 | 约定 | 依据 |
| --- | --- | --- |
| 会话鉴权 | `Authorization: Bearer <uuid>` 或 `X-Token: <uuid>` | S-AUTH-01、F-004 |
| 面板错误体 | `{"error":"<文本>"}` | F-013 §5 |
| 播放失败 | `302` 跳占位视频；**不用错误体** | S-DIS-15、F-004 |
| 面板兜底 | `/api/panel/*` 未匹配 → `404` JSON；其余未匹配 → `302` 占位 | S-EP-08 |
| 播放令牌 | 路径：`/api/play/token/<token>/<gid>/<cid>.<ext>`；查询参数 `?token=` 也接受；`?t=` 无效 | S-URL-06 |
| 切片签名 | 清单：`/api/play/<gid>/<cid>/l/<exp>/<sig>/<name>`；媒体：`/media/<gid>/<cid>/l/<exp>/<sig>/<name>`；同一时间窗内全用户相同 | 设计决策（CDN 共享缓存） |
| 前端资源前缀 | `/static/panel/*` | S-EP-16 |
| 系统时区 | 回看时间戳按 `server.timezone_offset_hours` 解析 | S-URL-05 |

状态码用量：

| 码 | 用途 |
| --- | --- |
| `200` | 成功；面板成功体多为 `{"ok":true}` |
| `302` | 占位跳转（未知频道、归档组、Token 失效、未匹配路径）、直连模式跳转 |
| `400` | 参数或请求体不合法 |
| `401` | 未登录、口令错误 |
| `403` | 边缘密钥不符、面板关闭 |
| `404` | 分组订阅（归档组）、未知面板接口、`/static/logo/<缺文件>` |
| `409` | 分组 id 已存在 |
| `422` | 请求体字段缺失（如 `subs/preview` 缺 `source.id`） |
| `500` | 内部错误 |
| `502` | 上游返回非预期内容 |
| `503` | `remux`/`dash` 预热；`Retry-After: 2`（remux） |

## 3. 公开面路由

| 方法 | 路径 | 鉴权 | 响应 | 阶段 | 依据 |
| --- | --- | --- | --- | --- | --- |
| GET | `/playlist.m3u` | 无 | `404` 文本，指路 `/sub/<令牌>/playlist.m3u` | ✅ | 设计决策（订阅只从用户令牌进入） |
| GET | `/{gid}/playlist.m3u` | 无 | `404` 文本，同上 | ✅ | 设计决策 |
| GET | `/api/panel/subs/status` | 管理员会话 | `200` JSON 源列表；未登录 `401`；非管理员 `403` | ✅ v2026.16 | S-GAP-07 |
| POST | `/api/panel/subs/groups` | 管理员会话 | `200` JSON 分组；非 http(s) → `400`；抓取失败 → `502` | ✅ v2026.16 | S-GAP-07 |
| POST | `/api/panel/subs/preview` | 管理员会话 | `200` JSON 预检 | ✅ v2026.16 | S-GAP-07 |
| GET | `/sub/:token/playlist.m3u` | 令牌 | `200` M3U；令牌无效或过期 → `404`；`Cache-Control: private, no-store` | ✅ v2026.7 | F-1 §3.3 |
| GET | `/sub/:token/epg.xml` | 令牌 | `200` XMLTV，只含该用户可见频道；令牌无效 → `404`；EPG 关 → `404`；`private, no-store` | ✅ v2026.7 | F-1 §3.3 |
| GET | `/sub/:token/epg.xml.gz` | 令牌 | 同上，`application/gzip` | ✅ v2026.7 | F-1 §3.3 |
| GET | `/api/play/token/:token/:gid/:file` | 路径令牌 | `200` 清单；令牌无效 → `302` 失败视频 | ✅ v2026.8 | 设计决策 |
| GET | `/api/play/:gid/:cid/l/:exp/:sig/*path` | 签名 | `200` 清单；签名错或过期 → `302` 失败视频 | ✅ v2026.8 | 设计决策 |
| GET | `/media/:gid/:cid/l/:exp/:sig/*path` | 签名 | `200` 媒体数据；签名错或过期 → `302` 失败视频 | ✅ v2026.8 | 设计决策 |
| GET | `/api/play/{gid}/{cid}.{ext}` | 按 token 开关 | `200` 清单 / `302` 占位 | M2 | S-EP-03 |
| GET | `/api/play/{gid}/{cid}/index.m3u8` | 同上 | 同上（路径别名） | M2 | F-012 §3 |
| GET | `/api/play/{gid}/{cid}/video/index.txt` | 无 | `200` `text/plain` 媒体清单（仅主清单上游）；否则 `302 error_url` | M2 | F-004、F-018 |
| GET | `/api/play/{gid}/{cid}/<rest>` | 无 | 清单形状：同上；媒体形状：`404 not found` | ✅ 本次 | 路径面约束 |
| GET | `/media/{gid}/{cid}/<rest>` | 无 | 媒体形状：`200`；清单形状：`404 not found` | ✅ 本次 | 路径面约束 |
| GET | `/media/{gid}/{cid}/<P>_<S>.<ext>` | 无 | `200` 切片 | M2 | S-DIS-04 |
| GET | `/media/{gid}/{cid}/timeshift/{filename}` | 按 token 开关 | `200` 本地回看 | P1 | F-014 |
| GET | `/api/play/{gid}/{cid}/dash-timeshift/{track}[/{playlist,playlist.txt,playlist.m3u8}]` | 无 | `200` VOD 清单；缺或错 `playseek` → `400 missing playseek`；区间不重叠、未知轨道、非 `dash` 组 → `404 no segments in range` | P3.5 | S-EP-16、S-TS-01、F-016 §5.1 |
| GET | `/media/{gid}/{cid}/dash-timeshift/{track}/<段号>.<ext>` | 无 | `200` 切片；ext 取伪装扩展名或 `m4s`；未命中 → `404 segment not found` | P3.5 | 同上 |
| GET | `/epg` | — | 已删除公开路由，`404`。改用 `/sub/<令牌>/epg.xml` 与面板「节目指南」 | ✅ v2026.16 | 安全收紧 |
| GET | `/epg.xml`、`/epg.xml.gz` | — | 已删除公开路由，`404`。改用 `/sub/<令牌>/epg.xml[.gz]` | ✅ v2026.16 | 安全收紧 |
| GET | `/epg/api/{channels,programmes/:channel,search}` | — | 已删除公开路由，`404`。改用 `/api/panel/epg/*` | ✅ v2026.16 | 安全收紧 |
| GET | `/logo` | — | 已删除公开页面，`404`。改用面板「台标管理」 | ✅ v2026.16 | 安全收紧 |
| GET | `/static/logo/<file>` | 无 | `200` 图片 + `public, max-age=3600`；缺文件、越界名、非白名单扩展 → `404` | ✅ P1 | F-011 §6 |
| GET | `/logo/api/list` | — | 已删除公开接口，`404`。改用 `/api/panel/logo/list` | ✅ v2026.16 | 安全收紧 |
| GET | `/page/unban` | 无 | `200` `text/html`；封禁期也可访问。无会话时页面提示先登录 | ✅ P3 | S-EP-07 |
| POST | `/api/unban` | 登录会话 | `200` `{"msg","ok","remaining"}`（IP 管控关闭时无 `remaining`）；未登录 `401`；未封禁、配额用完、IP 管控关闭均为 `ok:false` | ✅ v2026.16 | S-AUTH-07 |
| GET | `/api/unban/whoami` | 登录会话 | 开启 IP 管控：`{"banned","enabled":true,"ip","max_per_month":3,"remaining","used"}`；关闭：`{"enabled":false,"ip"}`；未登录 `401`；XFF 取末项，其次 `X-Real-IP`，最后 TCP 对端 | ✅ v2026.16 | S-EP-15 |
| GET | `/whoami` | 无 | `404`（目标未注册） | ✅ P3 | S-EP-15 |
| GET | `/api/health` | 无 | `200` `ok`（`text/plain`） | ✅ M0 | S-EP-10 |
| GET | `/` | 无 | `302` → `[server].home_url`（默认 `/page/panel`） | ✅ M0 | S-EP-01 |
| GET | `/page/panel`、`/page/panel/` | 无 | `200` `text/html`；未登录时前端显示登录表单 | ✅ M0 | S-EP-01 |
| GET | `/static/panel/*path` | 无 | `200` 静态资源 / `404` | ✅ M0 | S-EP-16 |
| GET | `/static/assets/*path` | 无 | `200` 本地 HLS 清单或切片 / `404` | ✅ P2 | S-EP-16 |
| GET | `/api/share/pull?key=` | 分享密钥 | `200` JSON；见 §6.10 | ✅ P1 | F-013 |

### 3.1 页面入口

`GET /page/panel` 返回面板 HTML。未登录时，前端显示登录表单。没有独立登录页。

| 旧路径 | 改写目标 |
| --- | --- |
| `GET /health` | `/api/health` |
| `/panel/api/*` | `/api/panel/*` |
| `/subs/*` | `/api/panel/subs/*` |
| `/epg/translate/*` | `/api/panel/epg/translate/*` |
| `/subtitle/*` | `/api/panel/subtitle/*` |
| `/sub/*` | `/sub/*`（v2026.60 短暂使用的前缀） |
| `/l/*` | `/api/play/token/*` |
| `/logo/*` | `/static/logo/*` |
| `/__assets/*` | `/static/panel/*` |
| `/assets/*` | `/static/assets/*` |
| `GET /unban/whoami` | `/api/unban/whoami` |
| `POST /unban` | `/api/unban` |
| `GET /panel`、`GET /panel/` | `/page/panel`、`/page/panel/` |

播放形状按顺序判断：

| 旧路径形状 | 改写目标 |
| --- | --- |
| `/<gid>/<file>` | `/api/play/<gid>/<file>` |
| `/<gid>/<cid>/l/<exp>/<sig>/<rest>`，清单形状 | `/api/play/<gid>/<cid>/l/<exp>/<sig>/<rest>` |
| `/<gid>/<cid>/l/<exp>/<sig>/<rest>`，其余形状 | `/media/<gid>/<cid>/l/<exp>/<sig>/<rest>` |
| `/<gid>/<cid>/<rest>`，清单形状 | `/api/play/<gid>/<cid>/<rest>` |
| `/<gid>/<cid>/<rest>`，其余形状 | `/media/<gid>/<cid>/<rest>` |

清单形状：`index.m3u8`、`<track>/index.txt`、`<track>/index.m3u8`、`dash-timeshift/<track>/playlist[.txt|.m3u8]`。其余形状按媒体数据处理。

两段 `/<gid>/<file>` 一律改写，不限于入口文件名。旧 `/<gid>/<cid>.mp4` 返回占位 `302`，改写后保持该响应。这是兼容性放宽。处理器的扩展名白名单不变。

`/playlist.m3u` 与 `/<gid>/playlist.m3u` 是固定 `404` 指路。它们不改写。`/api/`、`/media/`、`/static/`、`/page/` 与 `/` 不参与改写。

## 4. 播放契约（proxy）

> 状态：**已实现，并经对拍确认**（`src/http/routes/stream.rs`、`src/proxy/`）。
> 验证：`scripts/smoke-m2.sh`、`scripts/compare-p0.sh`（22 项全一致）。

代理链路按**上游清单类型**分两支（F-018）：

```text
上游是媒体清单（单码率）
GET /api/play/{gid}/{cid}.m3u8
  → 200  text/plain; charset=utf-8
         cache-control: public, max-age=<TARGETDURATION>, s-maxage=<同上>
         正文 = 上游媒体清单；切片改写为绝对伪装地址
                http://<host>/media/{gid}/{cid}/<16hex>_<32hex>.<ext>
GET /api/play/{gid}/{cid}/video/index.txt
  → 302  跳 error_url（该路径只在主清单上游时存在）

上游是主清单（多码率）
GET /api/play/{gid}/{cid}.m3u8
  → 200  application/vnd.apple.mpegurl
         cache-control: no-cache, no-store
         正文 = #EXTM3U
                #EXT-X-VERSION:6
                #EXT-X-INDEPENDENT-SEGMENTS
                #EXT-X-STREAM-INF:<白名单属性>
                http://<host>/api/play/{gid}/{cid}/video/index.txt
GET /api/play/{gid}/{cid}/video/index.txt
  → 200  text/plain; charset=utf-8
         cache-control: public, max-age=<变体 TARGETDURATION>, s-maxage=<同上>
         正文 = 最佳变体的媒体清单；切片改写为绝对伪装地址

GET /api/play/{gid}/{cid}/index.m3u8
  → 与入口同义（路径别名）
GET /media/{gid}/{cid}/<P>_<S>.<ext>
  → 200  切片；忽略 Range（返回全量）
         首次写入 public, max-age=<TTL>；命中缓存 private, max-age=<TTL>
```

| 项 | 契约 | 依据 |
| --- | --- | --- |
| 清单缓存窗口 | **VOD**：`max-age` = `#EXT-X-TARGETDURATION`（缺失按 6 秒）；**直播**：`no-cache, no-store` | F-018、F-019 |
| 切片 TTL | `cache.ttl.segment_secs`：手动值优先；`0` 用实测值，无数据 600 秒。CDN 开/关都生效 | 设计决策（2026-11-21） |
| 切片地址 | 绝对地址（`http://<Host>/…`），不是根相对路径 | F-018 |
| 扩展名 | 入口后缀白名单 `.m3u8` / `.mpd` / `.txt`，**或不带后缀**；三者正文相同。`format` 只决定订阅里下发哪个后缀 | S-URL-01、F-017 §5.2 |
| `<S>` | `sha256(上游切片绝对 URL)` 前 32 hex，小写 | S-DIS-04 |
| `<P>` | 16 hex，仅依赖 `(gid,cid)`，小写；错/缺/截短/大写 → `302 error_url` | S-DIS-17、F-017 |
| 切片文件名 | `<P>_<S>[.<ext>]`：扩展名整段可省，但最多一个 `.`；只允许恰好一个 `_` | S-DIS-12、F-017 §5.2 |
| 扩展名轮换 | 上游扩展名已在 `[cache.disguise].formats` 中时保留；否则按频道序列轮换 | S-DIS-04、F-019 |
| 上游超时 | 单个上游请求总超时 **25 秒**；正文中断后保持 `200` 并发送已收字节 | F-019 |
| 切片类型 | 白名单 `jpg/jpeg`→`image/jpeg`、`png`/`gif`/`bmp`/`webp` 各自对应；**其余一律 `video/mp2t`**（含空后缀） | S-DIS-13、F-017 §5.2 |
| 载荷 | 不改字节 | S-DIS-02 |
| Token | 入口按开关校验；**切片与子路径不校验** | F-007、F-018 |
| 未知分组/频道（入口形状） | 无/错 Token → `token_failure_url`；Token 合法 → `not_found_url` | F-018 |
| 未知路径（其它形状） | `302 not_found_url`，不看 Token | F-018 |
| 切片段占位分流 | `<P>`/`<S>` 取值或形状不对、形状合法但未登记 → `302 error_url`；非 `proxy` 模式的任意子路径 → `302 not_found_url` | S-DIS-15、F-017 §5.2 |
| 归档组 | 入口 `302 not_found_url`（先于 Token 判定）；订阅 `404` | F-009、F-018 |
| `Range` | 忽略 | S-DIS-07 |
| 回看 `playseek` | 只把 `playseek` 原样追加到上游 URL；`start`/`end`/`utc`/`utcend` 丢弃 | S-EP-04 |
| 未知单段路径 | `404`（如 `/status`）；两段及以上按播放形状处理 | S-EP-08 |
| remux 预热 | `503` + `Retry-After: 2`，体 `remux warming up` | S-MODE-16 |
| dash 未就绪 | `503 timeout waiting for master playlist` | S-MODE-15 |

**跳转地址为空。** `server.not_found_url` 或 `server.error_url` 为空时，
对应响应改为 `404 not found`。服务端不发送空 `Location`，也不回退到外部默认地址。
空值表示「不要占位视频」。

### 4.1 实现细节（内部，不是兼容契约）

| 项 | 取值 | 说明 |
| --- | --- | --- |
| `<P>` 算法 | `sha256("rea-iptv/segment-v1\0" ‖ len(gid) ‖ gid ‖ len(cid) ‖ cid)` 前 16 位十六进制 | 目标算法未解（F-017）；长度前缀避免 `("a:b","c")` 与 `("a","b:c")` 撞车；校验失败仍按契约 302 |
| 扩展名轮换起点 | 同一份频道摘要的首字节 + 切片序号 | 目标轮换算法未解；只保证取自配置列表 |
| 入口 Host | 取请求 `Host` 头；有 `X-Forwarded-Proto` 时用其 scheme | 用于拼切片绝对地址 |
| 上游清单复用 | 进程内 TTL 5 秒 | 防突发请求打穿上游 |
| 切片索引 | `cache/seg_url/<P>.json`（`S` → 上游 URL + 扩展名） | 内部实现；文件名用 `<P>` 保证 `(gid,cid)` 不共用 |
| 切片正文 | `cache/seg_bytes/<gid>_<cid>_<S>.<ext>` | 与扩展名无关地复用：先按 `<S>` 查索引 |
| 伪装关闭 | 媒体清单直接给上游绝对地址，不建索引 | 目标行为未采证 |
| `#EXT-X-KEY` 等 | `URI="…"` 绝对化，不改名 | S-DIS-02（不改载荷） |
| 主清单属性 | 只保留 `BANDWIDTH`、`CODECS`、`RESOLUTION`、`FRAME-RATE` | F-019 |
| HLS 清单重试 | 传输错误、正文解码错误、5xx、408、429 最多 4 次；退避 1/2/4 秒；其它 4xx 不重试 | F-019 |
| 切片失败 | 上游 404/连接错误 → `200` 空正文；正文中断 → `200` 部分正文；半包不写缓存；上游切片正文是文本或 HTML 错误页 → `200` 空正文，不写缓存 | F-019 |
| 清单失败 | 入口或变体清单失败 → `302 error_url`；上游正文不是 HLS 或 DASH 清单（如 HTML 错误页）→ `302 error_url` | F-019 |

### 4.2 直连模式（M3）

| 模式 | 入口行为 | 细节 | 依据 |
| --- | --- | --- | --- |
| `redirect` | `302` 到上游 URL | `redirect_mode` = `解析最佳画质` 时先取主清单挑**最高码率**变体；地址按 `redirect_ttl`（0 → 300 s）缓存；失败不缓存，改跳 `error_url` | S-MODE-08/13、F-018 |
| `passthrough` | `302` 到上游 URL | **校验 Token**（与其它模式一致），不缓存上游清单 | S-MODE-11、F-018 |
| `rewrite` | `200 text/plain; charset=utf-8` + `no-cache, must-revalidate` | 相对地址改绝对，切片客户端直连；清单缓存 ≈5 s | S-MODE-09/14、F-018 |
| `remux` | 预热期 `503` + `Retry-After: 2`，体 `remux warming up`；就绪后 `200` 清单 | 纯 Rust 把连续 TS 切成 HLS；HLS 上游永不就绪（S-MODE-18） | S-MODE-16/18 |
| `dash` | `200 application/vnd.apple.mpegurl` + `no-cache, no-store` | MPD→HLS；主清单指向 `/api/play/{gid}/{cid}/{track}/index.txt`；轨道名 `video_{高}p` / `audio-{n}`；init/切片伪装为图片；就绪门 30 s，超时 → `503 timeout waiting for master playlist` | S-MODE-06/15 |
| `proxy` | 代理链路（§4） | — | S-MODE-03 |

> `remux` 已实现（纯 Rust 切片，不调用 ffmpeg）。`dash` 已实现 MPD→HLS：解析 `BaseURL`、`SegmentTemplate`/`SegmentTimeline`、`SegmentList`，按需代理 init 与切片。`proxy` 模式下的 MPD 保留正文，把绝对、相对与缺失 `<BaseURL>` 都改写成本地 `/media/{gid}/{cid}/mpd/{token}/{base64}/` 并代理 init/切片与查询串；错误令牌 → `302 error_url`；已有 `minimumUpdatePeriod` 改为 `PT1S`，已有 `publishTime` 改为当前 UTC；响应头为 `application/dash+xml; charset=utf-8` + `max-age=1, s-maxage=1`。`mpd_keep_seconds > 0` 时裁剪时间线，并同步推进 `$Number$` 的 `startNumber`；DASH 媒体清单窗口按 `[cache.dash].playlist_min_secs`（默认 30 秒）取最后 N 秒，分组 `mpd_keep_seconds > 0` 优先。直播媒体清单按 `start_time_offset_secs` 输出 `#EXT-X-START:TIME-OFFSET=-…`。

## 5. 订阅契约

订阅有两个入口：

- `/sub/:token/playlist.m3u`：用户订阅，含该用户可见的全部分组。
- `/sub/:token/:gid/playlist.m3u`：单个分组的订阅，只含指定分组的频道。

令牌即身份，范围由用户决定。全局 `/playlist.m3u` 与 `/{gid}/playlist.m3u` 返回 `404` 文本，指路用户订阅。

### 5.1 响应头

| 路径 | 头 |
| --- | --- |
| `/sub/:token/playlist.m3u` | `content-type: application/vnd.apple.mpegurl; charset=utf-8`、`content-disposition: inline; filename="playlist.m3u"` |
| `/sub/:token/:gid/playlist.m3u` | `content-type: application/vnd.apple.mpegurl; charset=utf-8`、`content-disposition: inline; filename="<gid>.m3u"` |
| `/sub/:token/epg.xml` | `content-type: application/xml; charset=utf-8` |
| `/sub/:token/epg.xml.gz` | `content-type: application/gzip` |
| `/playlist.m3u`、`/{gid}/playlist.m3u` | `404` + `text/plain` 提示 |

### 5.2 正文形状

```text
#EXTM3U x-tvg-url="http://<host>/sub/<token>/epg.xml.gz"   ← EPG 开启才有
<server.m3u_header_lines 逐行原文>
#EXTINF:-1 tvg-id="<tvg_id||id>" tvg-name="<tvg_name||name>" tvg-logo="<logo>" group-title="<分组显示名>",<频道名>
http://<host>/api/play/token/<该用户的令牌>/<gid>/<cid>.<ext>
<聚合源条目，原样保留上游地址>                              ← merge_position 决定位置
```

| 项 | 规则 | 依据 |
| --- | --- | --- |
| `tvg-id` | 缺省用频道 id | S-MODEL-04 |
| `tvg-name` | 缺省用频道名 | S-MODEL-04 |
| `group-title` | 分组**显示名** | F-013 §3 |
| 令牌段 | 一律用 `/api/play/token/<token>/…` 路径段 | S-URL-04、F-009 |
| `x-tvg-url` | 指向该用户自己的 `/sub/<token>/epg.xml.gz` | F-1 §3.3 |
| `m3u_header_lines` | 追加在 `#EXTM3U` 后；热重载生效 | S-URL-07 |
| 范围 | 只含 `allowed_group_ids` 与 `allowed_channel_ids` 允许的频道 | F-1 §5 |
| 频道顺序 | 有 `sort_view` 时按派生顺序输出：置顶项匹配频道 → 未匹配频道（保持基础顺序）→ 置底项匹配频道；同名频道保持基础相对顺序。没有视图时按 `Group.channels` 基础顺序。播放过滤在派生顺序上执行 | 本实现扩展 |
| 分组订阅范围 | 只含指定分组；分组不存在、已归档或对用户不可见时返回 `404` | — |
| 分组订阅聚合源 | 不含聚合源条目；聚合源不属于任何本地分组 | — |

> 分组订阅的正文形状与用户订阅相同。

### 5.3 `access` 矩阵

`access` 在用户订阅里只影响一件事：归档组停播。
可见性由用户授权决定。

| access | 用户订阅 | 分组订阅 | 直播入口 | 每用户 EPG |
| --- | --- | --- | --- | --- |
| `public` | 授权即含 | 授权即含 | 按 Token 开关 | ✅ |
| `archived` | ❌ 一律排除 | ❌ `404` | ❌ `302` 占位 | ❌ 排除 |

> 全局订阅已停用。`access` 只区分 `public` 与 `archived`。

### 5.4 订阅聚合

聚合源条目追加到**每个用户**的订阅（F-013 §5）。`/api/panel/playlist` 管配置。

> 外部源条目不属于任何本地分组，无法映射到 `allowed_group_ids`，所以对所有用户一视同仁。
> 这是已确认的取舍。

| 配置 | 含义 |
| --- | --- |
| `[playlist].merge_ttl_secs` | 单个源的抓取缓存时长（秒，默认 300） |
| `[playlist].merge_position` | `top` 或 `bottom`（默认 `bottom`） |
| `[playlist].global_exclude` | 对所有源生效的过滤词 |
| `[playlist].name_rules` | 全局名称规则；源级未命中时生效 |
| `[[playlist.sources]].enabled` | `false` 时跳过 |
| `[[playlist.sources]].include` / `.exclude` | 源级过滤词；`include` 为空表示全收 |
| `[[playlist.sources]].group_include` | 上游原分组名 → 组内白名单；只收窄，不绕过源级过滤 |

过滤词规则：

| 写法 | 匹配对象 |
| --- | --- |
| `group:<文本>` | `group-title` 包含文本；同时匹配映射后的目标组 |
| `id:<文本>` | `tvg-id` 完全相等 |
| `idname:<id>\u{1f}<名称>` | `tvg-id` 与名称都精确相等 |
| `url:<文本>` | URL 完全相等（区分大小写） |
| `name:<文本>` | 上游原名完全相等（不区分大小写，两边 trim） |
| `key:<文本>` | 频道稳定键完全相等；用于精确锁定 |
| 其它 | 频道名包含文本 |
| 含 `*` 或 `?` | 裸词、`group:`、`id:` 按整串通配符匹配 |

通配符：`*` 匹配任意长度（含空），`?` 匹配一个字符。`\*`、`\?`、`\\` 表示字面字符。`idname:`、`url:`、`name:` 与 `key:` 始终精确匹配。

规则与限制：

| 项 | 规则 |
| --- | --- |
| 大小写 | 频道名、分组名、`id:`、`name:` 不区分；`url:`、`key:` 区分 |
| 优先级 | 分组丢弃 → 全局排除 → 源级只保留 → 源级排除 → 组内白名单 → 频道动作 |
| 组内白名单 | 只进一步的约束；源级过滤仍生效。频道级 `keep` 可救回源级与组内过滤 |
| 地址 | 保留上游原始 URL；**不改写**，也不加本服务 Token |
| 失败 | 单个源超时或非 2xx → 跳过并记日志；本地订阅照常返回 `200` |
| 正则 | `/…/` 形式未实现（P2） |

## 6. 面板接口契约

### 6.1 已实现（M0）

| 方法 | 路径 | 请求 | 响应 |
| --- | --- | --- | --- |
| POST | `/api/panel/login` | `{"username","password"}` | `{"token":"<uuid>"}`；错 → `401`；失败过多 → `429`（`locked_for_secs`） |
| POST | `/api/panel/logout` | — | `{"ok":true}` |
| GET | `/api/panel/status` | — | 目标字段：`uptime_secs, active_sessions, online_viewers, group_count, channel_count, version, mem_rss_mb, cpu_seconds, disk_cache_mb, recording_mb, low_resource_mode, poll_interval_secs, traffic_in_bytes, traffic_out_bytes, whole_file_{committed,budget,peak,hits,fallbacks}, entry_exts{gid → ext}, cpu_cores`。附加字段：`name, bind, log_level, timezone_offset_hours, cache_disk_path, host_cpu_percent, mem_total_mb, load_avg, disk_total_mb, disk_free_mb, host_net_rx_bytes, host_net_tx_bytes, group_modes, channel_modes`。`channel_modes` 按频道有效模式计数。`traffic_in_bytes` 恒 0（S-BUG-01）。附加的主机指标只读 `/proc` 与 `statvfs`，读不到时输出 0。缓存只有磁盘后端，响应不含后端字段 |
| GET | `/api/panel/config` | — | 全量配置 JSON |
| PUT | `/api/panel/config` | 全量配置 | `{"ok":true,"revision":<n>}`；非法 → `400`；缺 `revision` 或版本不符 → `409 stale_revision` |
| POST | `/api/panel/reload` | — | `{"ok":true}`；读取或保存失败 → `500`（保留当前快照） |

登录锁：窗口内失败数达到 `auth_fail_free_per_window + auth_fail_ban_threshold` 后，后续登录返回 `429`。默认窗口 600 秒、免费 3 次、阈值 2、首次锁定 600 秒（10 分钟内第 5 次失败后锁定）。既有 Bearer 会话不受影响。

### 6.2 M1 落地

| 方法 | 路径 | 请求 | 响应 | 依据 |
| --- | --- | --- | --- | --- |
| POST | `/api/panel/groups` | `{"id":"<gid>", …}` | `{"ok":true}`；重复 → `409` `Group id already exists` | F-013 §5 |
| PUT | `/api/panel/groups/{gid}` | **局部**字段 | `{"ok":true}`；缺组 → `404` `Group not found` | F-005、F-013 §5 |
| DELETE | `/api/panel/groups/{gid}` | — | `{"ok":true}`；缺组 → `404` | F-013 §5 |
| PUT | `/api/panel/groups/{gid}/sort-view` | `{"items":[{"key","name","zone?":"top\|bottom"}]}` | `{"ok":true}`；空 `items` 清除视图；字段不合法 → `400`；缺组 → `404` | 本实现扩展 |
| DELETE | `/api/panel/groups/{gid}/sort-view` | — | `{"ok":true}`；缺组 → `404` | 本实现扩展 |
| GET | `/api/panel/groups/{gid}/same-name` | — | `{"ok":true,"same_name":{…}\|null}`；缺组 → `404` | 本实现扩展 |
| PUT | `/api/panel/groups/{gid}/same-name` | `{"order":"base\|speed\|resolution","limit":0,"overrides":[{"key","name","order?","limit?"}]}` | `{"ok":true,"same_name":{…}\|null}`；空规则清除；字段不合法 → `400`；缺组 → `404` | 本实现扩展 |
| DELETE | `/api/panel/groups/{gid}/same-name` | — | `{"ok":true,"same_name":null}`；缺组 → `404` | 本实现扩展 |
| GET | `/api/panel/groups/{gid}/output` | 管理员；`user_id`（缺省当前用户）、`included_offset`、`included_limit`、`excluded_offset`、`excluded_limit`（默认 100，最大 200） | `{"ok":true,"group","user","config_revision","calculated_at","decision_fingerprint","archived","group_visible","included_total","excluded_total","reason_counts","included":[{…}],"excluded":[{…}],"metrics_requested","metrics_found","metrics_warning"}`；不返回地址、头、代理或令牌 | 本实现扩展 |
| POST | `/api/panel/groups/{gid}/channels` | `{"id","name","url", …}` | `{"ok":true}` | F-004 |
| PUT | `/api/panel/groups/{gid}/channels/{cid}` | 局部字段 | `{"ok":true}` | F-004 |
| DELETE | `/api/panel/groups/{gid}/channels/{cid}` | — | `{"ok":true}`；缺 → `404` `Channel not found` | F-013 §5 |
| POST | `/api/panel/subs/{id}/backfill-mode` | — | `{"ok":true,"updated":n,"modes":{"<模式>":n}}`；只回填未设置模式且 `mode_source != "manual"` 的同步频道 | 本实现扩展 |
| GET | `/api/panel/groups` | 可选筛选由前端处理分组织；无组级请求参数 | `{"meta":{"quality_enabled","health_enabled","last_quality_run_id","revision","play_token","sources":[{"id","name","enabled"}]},"items":[{分组配置（不含 `channels` 与原始 `same_name`）,"channel_total","quality_summary":{"tested","valid","exempt","exempt_layers"},"view_summary":{"has_view","item_count","matched_channels","remainder_channels","total_channels","unmatched_items"},"same_name_summary":{"configured","order","limit","override_count","matched_overrides","unmatched_overrides"},"mode_summary":{"explicit"}}]}`；供分组管理页首屏 | 本实现扩展 |
| GET | `/api/panel/channels` | `gid`、`q`、`probe`（`ok\|error\|exempt\|none`）、`source_id`、`access`（`public\|archived`）、`order`（`effective` 默认或 `base`）、`offset`（默认 0）、`limit`（默认 200，最大 500） | `{"items":[{"gid","id","cid","name","source_name","url","play_url","source_id","sync_follow","livestream","effective_mode","mode_differs","all_tracks","has_tvg_id","has_logo","prefetch","view_role","probe":{"state","source","exempt_layer","offline","quality","health"}}],"total","offset","limit","has_more","order","facets":{"groups":[{"id","matched"}],"total_groups"}}`；列表不返回完整编辑字段；`total` 是全部匹配数，不暗中截断 | 本实现扩展 |
| GET | `/api/panel/groups/{gid}/channels/{cid}` | — | `{"channel":{完整频道配置},"effective":{生效质量设置}}`；仅编辑弹窗打开时调用 | 本实现扩展 |
| POST | `/api/panel/groups/{gid}/order` | `{"action":"top\|up\|down\|before\|after","anchor":"<gid>"}`；`before`/`after` 需 `anchor` | `{"ok":true}`；缺组 → `404`；缺锚点 → `400` | 本实现扩展 |
| POST | `/api/panel/groups/{gid}/channels/{cid}/order` | 同上，`anchor` 为频道 id | `{"ok":true}`；缺组或频道 → `404`；缺锚点 → `400`；分组有排序视图 → `409` | 本实现扩展 |
| GET | `/api/panel/groups/export` | — | 顶层**数组**（完整分组对象） | F-013 §1 |
| POST | `/api/panel/groups/import` | — | 体为分组数组；id 已存在则跳过；`{"ok":true,"imported":n,"skipped":m}` | F-013 |
| POST | `/api/panel/groups/import/force` | — | 同上，但同 id 覆盖 | F-013 |
| POST | `/api/panel/groups/import/m3u` | — | 体 `{text,mode,group_mode}`；解析后落库 | F-013 §2 |
| GET | `/api/panel/logo/list` | — | 同 `/logo/api/list` | F-012 |
| POST | `/api/panel/logo/upload` | — | 体 `{"items":[{"name","ext","data"}]}`（`data` 可带 `data:image/…;base64,` 前缀）；返回 `{"ok":true,"added":[…],"failed":[…]}` | F-012 |
| POST | `/api/panel/logo/delete` | — | 体 `{"file"}`；成功 `{"ok":true,"removed":1}`；缺文件 → `404` | F-012 |
| POST | `/api/panel/logo/rename` | — | 体 `{"file","name"}`；保留扩展名；`{"ok":true,"logo":{…}}`；缺文件 → `404`，目标已存在 → `400` | F-012（形状自定） |
| POST | `/api/panel/logo/restore` | — | 体 `{"file"}`；用 `<cache>/logos/.orig/` 备份覆盖当前文件；`{"ok":true}`；无备份 → `400` | F-012 |

频道字段 `mode` 可设为六种模式或 `null`。`null` 表示继承分组。同步频道与其他频道使用同一模式规则，可以显式设置 `passthrough`，也可以继承直通分组。
| POST | `/api/panel/logo/animate` | — | 体 `{"file","effect","quality":"<1..100>"}`；`effect` ∈ `diagonal/vertical/bounce/spot/glow/breathe`；返回 `{"ok":true,"frames":10,"width","height","total_ms":2220,"bytes_before","bytes_after","dirty_ratio"}`；输出动画 WebP（扩展名不变）；PNG/WebP 纯 Rust 解码，其他格式回退 `ffmpeg`；已动画源图 → `400` | F-012 |
| GET | `/api/panel/logo/match-report` | — | `{"channels","missing","broken","unused","missing_channels":[…],"broken_logos":[…],"unused_logos":[…]}` | F-012（形状自定） |
| POST | `/api/panel/logo/apply` | — | 体 `{"gid","cid","file"}`；把 `/static/logo/<file>` 写入频道 `logo`；`404` 用于缺文件或未知分组/频道 | F-012（形状自定） |
| POST | `/api/panel/logo/suggest` | — | 体 `{"threshold","limit"}`；按名称相似度推荐，`{"threshold","count","channels":[{"gid","cid","name","suggest":[{"file","score"}]}]}` | F-012（形状自定） |
| GET | `/api/panel/groups/{gid}/export` | — | 单个分组对象 | F-013 §1 |

写入语义：分组与频道改动**立即写入数据库**；`PUT /config` 是**全量替换**（F-013 §6）。

分组管理页读模型只用于页面展示：`/groups` 返回分组头与运行汇总，`/channels` 按展开/筛选分页读取频道。导入导出仍走下方独立端点，导出内容仍是纯配置。排序接口只改基础数组顺序，不读写整份配置。

排序视图（`Group.sort_view`）语义：

- `items` 最多 5000 项。`name` 按匹配键规则非空。`zone` 缺省为 `top`，只允许 `top` 或 `bottom`。同一分组内 `key` 唯一。
- `key` 必须与显示名一致。生成规则：只修剪并折叠 ASCII 空格、`\t`、`\r`、`\n`，只把 ASCII `A-Z` 转小写，其他码位逐字符比较。不做 Unicode 归一化或 locale 折叠。
- 视图只保存名称项。匹配显示名相同的全部频道。有效顺序只在播放输出与面板显示时派生。`Group.channels` 始终是基础顺序。
- 配置、分组导出、备份、同步、EPG 与质量规划都使用基础顺序。视图不改变 `plan_hash`、EPG 按输出 ID 去重顺序与排除列表顺序。
- `PUT /api/panel/groups/{gid}` 省略 `sort_view` 时保留原视图；`sort_view: null` 清除视图。`POST /groups`、`PUT /groups/{gid}`、`PUT /config` 与 JSON 导入都校验 `sort_view`。非法时返回 `400`，不改配置版本。
- `PUT /config` 先校验原始输入。加载时的 `normalize` 只作为安全网：非法视图整体丢弃，重复项保留先出现的项。修复不改基础频道数组。
- `/groups/export` 与 `/groups/{gid}/export` 保留基础频道顺序与 `sort_view`。JSON `force` 导入按请求体重置视图。M3U `replace` 用新组重建，视图清空；`merge` 保留目标组视图，新频道追加到基础顺序末尾。

同名规则（`Group.same_name`）语义：

- 可选对象：`order` 为 `base`（默认）、`speed` 或 `resolution`；`limit` 为 0（默认，不限）到 10000；`overrides` 最多 5000 项。
- 覆盖项按 `key` 匹配，`key` 必须等于 `name` 的匹配键（规则同排序视图）。覆盖项缺省字段继承默认；显式 `limit: 0` 表示不限制；每项至少设置 `order` 或 `limit`。
- 所有写路径（新建/更新分组、分组导入、专用接口、全量保存）在归一前校验；非法字段返回 `400`。`PUT /groups/{gid}` 省略该字段时保留事务内当前规则，`null` 清除。
- 加载归一按字段修复：未知排序回落 `base`/继承，超限上限收敛到 10000，空键补键，重复键保留首个，无显式字段的覆盖项丢弃；未匹配项保留。默认空规则归一为 `null`。
- 规则只在订阅输出与「实际输出」派生。`Group.channels`、排序视图预览与面板管理列表不变。规则不进入质量规划投影，不改变 `plan_hash`。
- 输出顺序：先按排序视图/基础顺序排列槽位并执行现有过滤；同名候选再按规则排序并写回候选槽位；上限只保留前 N 个候选。过滤先于计数，后续可用副本自动补位。测速与分辨率取 `quality_results` 中最新且地址匹配的有效值；无测量、探测失败、质量关闭或免检按无测量排后。
- `GET .../output` 的 `included` 项带 `position`、`channel_id`、`name`、`upstream_name`、`source`、`same_name`、`metric`；`excluded` 项带 `reason`（`group_archived`、`group_not_visible`、`channel_not_visible`、`hidden_from_output`、`offline`、`manual_hidden`、`same_name_limit`）等。`decision_fingerprint` 变化时前端重置分页。
- 分组导出保留规则；M3U `merge` 保留目标组规则，`replace` 重建并清空（与排序视图一致）。全量订阅的聚合源去重不把仅因同名上限裁掉的本地 URL 当作已存在。

### 6.2.1 M3U 导入语义

请求体是 JSON（不是 multipart）：`{"text":"#EXTM3U…","mode":"append","group_mode":"auto"}`。

| 项 | 规则 |
| --- | --- |
| `mode` | `append`（默认，同名分组跳过）｜`merge`（同名分组补新频道）｜`replace`（同名分组整体替换）。其它值 → `400` |
| `group_mode` | `auto`（默认）或 `proxy`/`remux`/`dash`/`redirect`/`rewrite`/`passthrough`。其它值 → `400` |
| `target_group` | 可选目标分组 id。非空时必须存在（否则 `404`）；所有频道归入该分组并忽略 `group-title`。`append` 与 `merge` 都只补入 id 不存在的频道；`replace` 保留目标组 id 与名称，替换频道并应用 `group_mode`；同步分组 `replace` 默认跳过。此时 `parsed_groups` 为 1 |
| `auto` 判定 | 分组内有 `.mpd` 地址 → `mode=dash`、`format=mpd`；否则 `mode=rewrite`、`format=hls`（与 F-013 观测一致） |
| 分组 id | `group-title` 去掉非 ASCII 字母数字与 `_`/`-`；结果为空 → `g-<6hex>` |
| 频道 id | 有 `tvg-id` 用 `tvg-id`；否则 `g-<6hex>`（不幂等，与目标一致）。组内重复时追加 `-2`、`-3` |
| 无 `group-title` | 落到分组 `Default` |
| 属性保留 | `tvg_id`/`tvg_name`/`tvg_logo`/`group_title` 存入频道 `extra`；订阅渲染时 `logo` 优先、回退 `tvg_logo`；`#EXTVLCOPT`、`#EXTHTTP` 与行内 `http-user-agent`/`http-referer` 转为 `channel.headers` 的 `{name,value}` 对象 |
| 排序视图 | 新组没有视图。`merge` 保留目标组视图，新频道追加到基础顺序末尾。`replace` 重建分组，视图清空 |
| 响应 | `{"ok":true,"parsed_groups","parsed_channels","added_groups","merged_channels","replaced_groups","skipped_groups","group_mode"}` |

> `channel.headers` 在**代理/改写/串流（dash、remux）取上游清单与切片**时附加。302 模式（redirect、passthrough）由客户端直连上游，无法附加。空 `text` 或未解析到频道 → `400`。

### 6.3 后续里程碑（登记存在性）

| 组 | 路径 | 阶段 |
| --- | --- | --- |
| 缓存 | `POST /api/panel/cache/flush`、`GET /api/panel/cache/stats` | ✅ M4 |
| 素材 | `/api/panel/assets/{list,convert,remove,ffmpeg-status}`、`GET /static/assets/*path`（本地 HLS） | ✅ P2 |
| 录制 | `/api/panel/schedule`、`/schedule/from-epg`、`/schedule/{idx}`、`/schedule/{idx}/stop`、`/schedule/download/{filename}` | P1 |
| 推流 | `/api/panel/livestream`、`/livestream/{gid}/{cid}/{start,stop}` | P1 |
| DASH | `/api/panel/dash/{status,scan-url,tracks/:gid/:cid}`、`/dash-timeshift/status` | P2 |
| EPG | `/api/panel/epg/{status,refresh,regenerate,mappings,mapping,extra,match-report,scripts,script,script-delete,cron-preview,programmes/:channel,suggest/:gid/:cid,search,viewer-channels,source-channels/:id,tz-preview/:id}` | ✅ P1 |
| 安全 | `/api/panel/security/{token,token/rotate,ip/stats,ip/ban,ip/unban,ip/unban-batch}` | ✅ P1（见 §6.7） |
| 指标 | `/api/panel/{stats,logs,health}` | ✅ M4（`health` 在 M0） |
| 备份 | `GET /api/panel/backup?include=all\|epg-scripts\|resolver`、`POST /api/panel/restore` | ✅ P1（见 §6.6） |
| 导入 | `POST /api/panel/groups/import/m3u` | ✅ P1（见 §6.2） |
| 导入 | `/groups/{import,import/force}`（JSON 分组数组） | ✅ P1（`/groups/import/m3u` 相邻） |
| 订阅聚合 | `POST /api/panel/subs/{groups,preview}` | P2 |
| 翻译 | `/api/panel/epg/translate/{run,status,clear,clear-engine,probe,models,mtran/test}`、`/api/panel/subtitle/{translate/clear,mtran/test}` | ✅ P2 |
| 分享 | `GET /api/share/pull?key=`（仅 GET/HEAD） | P2 |
| 解析脚本 | `/api/panel/resolver/{scripts,script-delete}` | P2 |

### 6.4 运维接口（M4 已实现）

响应形状为本实现自定；目标只登记了存在性与用途（F-010），未逐字段采证。

| 方法 | 路径 | 响应 |
| --- | --- | --- |
| `GET` | `/api/panel/cache/stats` | 目标字段：`disk_bytes, m3u8_entries, segment_entries, segment_url_entries, sub_url_entries, dash_disk_bytes, timeshift_disk_bytes, recording_disk_bytes, livestream_disk_bytes`。附加字段：`disk_path, cdn_enabled, entries, bytes, playlist_cache_entries, segment_body_bytes, segment_index_bytes, segment_cache_bytes, recommend`。只有磁盘后端，响应不含后端字段；`recommend` 字段见 `04-config-and-storage.md` §11.4 |
| `POST` | `/api/panel/cache/flush` | `{"ok":true,"removed":<文件数>}`；清 `m3u8`/`seg_url`/`seg_bytes`/`sub_url`，**保留 `dash`**（S-CACHE-06）；同时丢弃进程内索引、清单缓存、订阅源缓存与预检快照 |
| `GET` | `/api/panel/stats` | `{"version","uptime_secs","requests","playlists","segments","segment_hits","upstream_failures","online_window_secs","groups":[{"id","requests"}]}`。`groups` 只含配置中存在的分组；统计键有上限（分组 1024、频道 16384），未知路径只增加总请求数 |
| `GET` | `/api/panel/metrics/history?range=5m` | `{"range","points":[{"ts","net_rx","net_tx","cpu_host","cpu_proc"}]}`。窗口：`5m`、`10m`、`1h`、`24h`、`7d`；未知值按 `5m`。原始采样 10 秒一行，SQLite 保留 7 天，查询时按窗口聚合 |
| `GET` | `/api/panel/logs?limit=n` | `{"total","lines":[…]}`；`limit` 上限 500，默认 200；来源为进程内环形缓冲（500 行） |
| `POST` | `/api/panel/reload` | 立即重读配置；返回 `{"ok":true}`；读取或保存失败返回 `500` |

热重载：只监视配置文件本身；解析失败保留当前快照并记 `error` 日志（`design/04` §2）。冷却中的频道在配置重载后立即解除冷却（S-MODE-17）。

### 6.5 EPG（P1 已实现）

证据：F-008、F-010（S-EP-05、S-EP-12、S-EPG-07）。本实现覆盖用户节目单、状态/刷新、手工映射与匹配报告。

| 方法 | 路径 | 鉴权 | 行为 |
| --- | --- | --- | --- |
| `GET` | `/epg.xml` | — | 已删除公开路由，`404`。用户节目单为 `/sub/<令牌>/epg.xml` |
| `GET` | `/epg.xml.gz` | — | 已删除公开路由，`404`。用户节目单为 `/sub/<令牌>/epg.xml.gz` |
| `GET` | `/epg` | — | 已删除公开页面，`404`。改用面板「节目指南」 |
| `GET` | `/api/panel/epg/status` | Bearer | `{"enabled","running","sources","channels","programmes","kept","keep_days","future_days","last_success","last_error"}` |
| `POST` | `/api/panel/epg/refresh` | Bearer | 同步采集一次；`{"ok":true,"msg":"采集完成","channels","programmes"}`；失败 → `500` + 原因 |
| `POST` | `/api/panel/epg/regenerate` | Bearer | 只读 `<cache>/epg/raw/` 重新匹配并生成，不重新下载；`{"ok":true,"channels","programmes"}` |
| `GET` | `/api/panel/epg/mappings` | Bearer | `{"mappings":{"gid/cid":{"source_id","source_channel_id","source_name","source_display_name"}},"extra":[{"source_id","source_channel_id","out_id","out_name"}]}` |
| `POST` | `/api/panel/epg/mapping` | Bearer | `{"gid","cid","source_id","source_channel_id"}`；两者留空 → 清除。写 `manual` 绑定 |
| `GET` | `/api/panel/epg/sources` | Bearer | 源数组。每项含配置与运行时状态：`last_fetch_*`、`channels`、`programmes`、`coverage_*`、`url_statuses` |
| `POST` | `/api/panel/epg/sources` | Bearer | 新增或更新源。`id` 为空表示新增 |
| `DELETE` | `/api/panel/epg/sources/{id}` | Bearer | 删除源及其绑定 |
| `POST` | `/api/panel/epg/sources/{id}/refresh` | Bearer | 只采集一个源 |
| `GET` | `/api/panel/epg/bindings` | Bearer | `{"items":[{gid,cid,name,group_name,out_id,source_id,source_name,raw_channel_id,upstream_display_name,origin,match_via,programmes}],"bound","total"}` |
| `PUT` | `/api/panel/epg/bindings/{gid}/{cid}` | Bearer | `{"source_id","raw_channel_id"}`；写 `manual` 绑定 |
| `DELETE` | `/api/panel/epg/bindings/{gid}/{cid}` | Bearer | 清除绑定并重新匹配 |
| `POST` | `/api/panel/epg/bindings/{gid}/{cid}/copy` | Bearer | `{"from_gid","from_cid"}`；复制另一频道的绑定 |
| `GET` | `/api/panel/epg/rules` | Bearer | `[{rule,group_name,channel_name}]` |
| `POST` | `/api/panel/epg/rules` | Bearer | 新增或更新规则。`id` 为空表示新增 |
| `POST` | `/api/panel/epg/rules/preview` | Bearer | 同规则对象；返回 `lookahead_secs` 与节目单未来窗口内的命中节目（最多 48 小时） |
| `DELETE` | `/api/panel/epg/rules/{id}` | Bearer | 删除规则与它生成的待执行任务 |
| `POST` | `/api/panel/epg/extra` | Bearer | `{"action":"add","source_id","source_channel_id","out_id","out_name"}`；`{"action":"remove","source_id","source_channel_id"}`；批量 `items[]` |
| `GET` | `/api/panel/epg/match-report` | Bearer | 默认 `text/plain`：`matched_count=… empty_count=… extra_count=…` + 表格；`?format=json` 返回 `{"summary":{"matched","empty","extra"},"items":[{gid,cid,name,out_id,via,source_id,programmes}]}` |
| `GET` | `/api/panel/epg/scripts` | Bearer | `{"python":<版本或 null>,"scripts":[{"name","size"}]}` |
| `POST` | `/api/panel/epg/script` | Bearer | `{"name","content"}`；只接受 `.py`；`{"ok":true,"script":{…}}` |
| `POST` | `/api/panel/epg/script-delete` | Bearer | `{"name"}`；`{"ok":true,"removed":<bool>}` |
| `POST` | `/api/panel/epg/cron-preview` | Bearer | `{"expr"}`；`{"ok":true,"next":[epoch…]}` 或 `{"ok":false,"error"}` |
| `GET` | `/api/panel/epg/programmes/{channel}` | Bearer | `{"now","pad_before","pad_after","programmes":[{"disp_start","disp_end","stop_epoch","rec_start","rec_end","live","title","desc"}]}` |
| `GET` | `/api/panel/epg/suggest/{gid}/{cid}` | Bearer | `{"suggestions":[{"source_id","source_channel_id","source_name","display_name","score"}]}` |
| `GET` | `/api/panel/epg/search?q=` | Bearer | 同公开搜索 |
| `GET` | `/api/panel/epg/viewer-channels` | Bearer | `{"channels":[…]}`；频道对象同公开表，无 `generated_at`/`total`/`tz_offset_hours` |
| `GET` | `/api/panel/epg/source-channels/{id}?q=&offset=&limit=` | Bearer | `{"items":[{"id","display_names","source_id","source_name"}],"total"}`；`id=__all__` 跨源 |
| `GET` | `/api/panel/epg/tz-preview/{id}?shift=` | Bearer | `{"ok":true,"items":[{"raw","current","shifted"}]}`；`shift` 单位为分钟 |
| `GET` | `/epg/api/channels` | — | 已删除公开路由，`404`。改用 `/api/panel/epg/viewer-channels` |
| `GET` | `/epg/api/programmes/{channel}` | — | 已删除公开路由，`404`。改用 `/api/panel/epg/programmes/{channel}` |
| `GET` | `/epg/api/search?q=` | — | 已删除公开路由，`404`。改用 `/api/panel/epg/search?q=` |

采集规则（F-008 观测值）：

| 项 | 规则 |
| --- | --- |
| 源类型 | `kind = "xml"`：按 `url` 拉 XMLTV。`kind = "script"`：执行 `<cache>/epg/scripts/<script>`（`python_bin`，默认 `python3`；cwd 为脚本目录，stdout 即 XMLTV；为空时读 `output_files`）。`allow_scripts = false` 时拒绝脚本源 |
| 源缓存 | 每次抓取/执行后写 `<cache>/epg/raw/<source_id>.xml`；`regenerate` 与单源定时任务只读该缓存 |
| 定时 | `[epg].cron` 控制全局采集；源 `refresh_secs > 0` 时按自己的间隔刷新，`0` 表示随全局采集。源按最近一次开始时间判定。非法全局表达式回退 4 小时 |
| 超时 | 源级 `timeout_secs > 0` 优先，否则用 `[epg].script_timeout_secs`；均限制在 5–3600 秒 |
| 时间偏移 | `source.tz_shift_mins` 在解析后平移 `start`/`stop`，单位分钟，正数向后 |
| 时间窗 | 保留 `stop >= 现在 - keep_days` 且 `start <= 现在 + future_days`；`keep_yesterday = true` 时下界不晚于昨天 0 点 |
| 输出标识 | `out_id = (tvg_id \|\| channel.id).to_ascii_lowercase()`；XMLTV 的 `channel/@id`、节目 `channel`、公开 API 与面板报告均使用小写 `out_id` |
| 额外频道 | `extra.json` 持久化；`out_id` 为空时用源频道 ID；与输出 ID 冲突时跳过 |
| 频道匹配 | 手工映射优先；源停用、采集失败或上游频道不存在时回退自动匹配。自动匹配顺序：`tvg_id`（大小写不敏感）→ 名称。名称取频道「EPG 频道名称」（`tvg_name`）；未设置时按命名规则取上游原名或显示名；改名且跟随同步时用显示名。`[epg].aliases` 可将本地频道名映射为 EPG 频道名。删全部空白含 U+3000、转小写、完全相等，不做子串；`match_by_name=false` 时只保留 `tvg_id` |
| 冲突 | 同一源频道可同时供多个本地频道使用；按输出 ID 去重，重复 `out_id` 时配置基础顺序第一个保留，其余标为 `duplicate` |
| 输出 | `<cache>/epg/epg.xml` 与 `epg.xml.gz`；根节点 `generator-info-name="tv-buddy"`；保留 `programme` 的 `start`/`stop`/`channel` |
| 语言 | 文本节点缺 `xml:lang` 时补 `lang="zh"`；显式语言保留 |
| 原样保留 | `icon`、`credits` 等未建模子节点按原片段输出 |
| 手工映射 | 存 `epg_bindings` 表（`origin = manual`）。自动匹配写 `origin = auto`，手工映射优先 |
| 调度 | 启动即采集一次；之后每分钟检查 `[epg].cron` 与源 `refresh_secs`。全局到期只抓 `refresh_secs = 0` 的源；单源到期只刷新该源再用 raw 缓存重生成。源改动遇到采集进行中时等待结束再重生成 |

> `/epg/api/*` 形状按目标 v0.8.2 抓包对齐（F-023）。这些公开端点已在 v2026.16 删除，返回 `404`。面板接口保留同等数据。
> 额外频道不进入公开频道表；只有已匹配本地频道可出现，且允许 `programme_count=0`。
>
| 翻译 | 读 `[epg.translate]`：`enabled`、`url`（或 `engine="mtran"` 时的 `mtran_url`）、`token`/`mtran_token`、`source`/`mtran_source`、`target`/`targets`、`translation_first`、`mtran_batch`。采集后把节目文本批量发到 MTranServer v5 `/translate/batch`（`{from,to,texts}` → `{results}`）；`/translate/batch` 不可用时回退单条 `/translate`。译文按目标语言追加为 `lang="<target>"` 的文本节点；`translation_first = true` 时排在原文前。结果缓存在 `<cache>/epg/.translate/cache.json`，命中不发请求 |
| 翻译接口 | `GET /api/panel/epg/translate/{status,models}` 报告引擎与目标语言；`POST /api/panel/epg/translate/{run,probe,mtran/test,clear,clear-engine}`。`run/probe` 需面板会话；未启用或未配地址 → `400`。`clear*` 清空缓存 |

### 6.6 备份与恢复（P1 已实现）

| 项 | 规则 |
| --- | --- |
| 备份请求 | `GET /api/panel/backup?include=all\|epg-scripts\|resolver`；其它值回退 `all` |
| 备份响应 | `200 application/gzip`；`Content-Disposition: attachment; filename="tv-buddy-backup-YYYYmmdd-HHMMSS.tar.gz"`（UTC） |
| 包内布局 | `tv-buddy-backup/config.json`、`tv-buddy-backup/epg.json`、`logos/*`、`epg/scripts/*.py`、`epg/epg_map.json`、`resolvers/*.py`、`manifest.json`（`generator`/`version`/`created`/`scope`）。`config.json` 与 `epg.json` 只在 `scope=all` 时写入 |
| 恢复请求 | `POST /api/panel/restore`，`Content-Type: application/gzip`，体为 tar.gz 原文；上限 64 MiB |
| 恢复步骤 | 解包 → 解析并**校验** `config.json` 与 `epg.json` → 恢复台标 → 当前配置另存 `tv-buddy.db.bak.json` 与 `tv-buddy.db.bak.epg.json` → 写库 → 替换配置与 EPG 快照（立即解除看门狗冷却） |
| 恢复响应 | `{"ok":true,"config_reloaded":true,"report":{"files":[…],"skipped":[…]},"groups":N}` |
| 失败 | 无 `config.json`、无 `epg.json`、配置或 EPG 不合法、非 gzip → `400`；未登录 → `401` |

> 台标以外的脚本类文件（`epg/scripts`、`resolvers`）只备份，不在恢复时执行。

### 6.7 安全面（P1 已实现）

响应形状为本实现自定（目标只登记了路由存在性，F-010）。

| 方法 | 路径 | 响应 |
| --- | --- | --- |
| `GET` | `/api/panel/link-info` | `{"aliases":{},"random_id_enabled":false,"token":"","token_enabled":false,"use_alias":false}`；形状与目标一致（S-GAP-04）；Token 关闭时 `token` 为空串 |
| `GET` | `/api/panel/security/token` | 目标字段：`{current_value, enabled, status{current{remaining_secs,valid,value}, old, ttl_hours}, ttl_hours}`；`status` 里的 `value` 是掩码（前 4 + `****` + 后 4）。附加字段：`current`、`old` |
| `POST` | `/api/panel/security/token/rotate` | `{ok, new_token, expires_in_hours}`；附加字段 `token`。旧值保留 1 小时宽限（S-AUTH-09） |
| `GET` | `/api/panel/security/ip/stats?limit=&offset=` | `{"count","banned","limit","offset","entries":[{"ip","requests","failures","banned","remaining_secs","idle_secs"}]}`。封禁中的地址在前，其余按请求数降序。`limit` 默认 50，上限 500。`idle_secs` 为距最近一次活动的秒数 |
| `POST` | `/api/panel/security/ip/ban` | 目标字段：`{"ips":[…],"secs":N}` → `{ok, results[{ip,ok}], secs}`；也接受单数 `{"ip"}` 与 `seconds`。`0` 用默认 3600，上限 30 天 |
| `POST` | `/api/panel/security/ip/unban`<br>`POST …/ip/unban-batch` | `{"ip"}` 或 `{"ips":[…]}`；`{"ok":true,"removed":n,"requested":n}`；两个路径同义。空请求 → `400 Missing ip` |

执行规则：

| 项 | 规则 |
| --- | --- |
| 记账 | `/page/panel`、`/page/*`、`/static/panel/*`、`/api/panel/*`、`/api/unban/*` 不记账。其余路径按 `X-Forwarded-For` 末项或 `X-Real-IP` 记账；都没有时记 `unknown` 并忽略。地址文本统一归一化：IPv4 映射的 IPv6（`::ffff:a.b.c.d`）转为 IPv4，封禁与查询用同一形式 |
| 写法 | 精确地址按归一化文本匹配。IPv6 使用压缩写法。白名单与分享信任列表同样处理。IPv4 与 IPv6 是不同地址，同一客户端可能同时出现两种地址，需要分别封禁 |
| 拦截 | 封禁期内 → `403` 纯文本 `banned`；上述豁免路径不拦截（避免管理员或用户自锁） |
| 容量 | 最多保留 10 000 个地址，超出后忽略新地址 |
| 清理 | 每 60 秒执行。封禁到期的记录立即移除。超过 `[auth].ip_stats_ttl_days` 没有活动的记录移除。`0` = 不按时间清理。封禁中的记录始终保留 |
| 未实现 | 按 IP 的会话上限与自动限流 |

### 6.8 面板分区（前端）

| 分区 | 数据来源 | 状态 |
| --- | --- | --- |
| 概览 | `GET /api/panel/status`、`GET/PUT /api/panel/config` | ✅ |
| 分组管理 | `/api/panel/{groups,channels}` 与导入 | ✅ |
| 安全管控 | `/api/panel/security/{token,token/rotate,ip/stats,ip/ban,ip/unban}` | ✅ |
| 缓存状态 | `GET /api/panel/cache/stats`、`POST /api/panel/cache/flush`（二次确认） | ✅ |
| 频道热度 | `GET /api/panel/stats`（总请求、切片、上游失败、分组排行） | ✅ |
| 节目指南 | `GET /api/panel/epg/status`、`POST /api/panel/epg/refresh`；面板分区 `#/epg`（公开 `/epg` 页已删除） | ✅ |
| 运行日志 | `GET /api/panel/logs?limit=`（5 秒轮询） | ✅ |
| 备份恢复 | `GET /api/panel/backup`、`POST /api/panel/restore`（浏览器内下载/上传） | ✅ |
| 素材 | `/api/panel/{assets,subtitle}/*`、`/api/panel/assets/ffmpeg-status`、`/api/panel/tools/ffmpeg/{install,remove}` | ✅ |
| 录制与回看 | `/api/panel/schedule*`、`/api/panel/livestream*`、`GET /api/panel/dash-timeshift/status` | ✅ |
| 订阅聚合 | `GET/PUT /api/panel/playlist`（源、过滤、缓存与合并位置）；条目追加到 `/sub/<令牌>/playlist.m3u` | ✅ |
| 系统状态 | `GET /api/panel/health`、`/api/panel/assets/ffmpeg-status`、`/api/panel/resolver/scripts`、`/api/panel/dash-timeshift/status` | ✅ |
| 台标 | 面板「台标管理」（`/api/panel/logo/*`） | ✅ |
| 其它（系统设置） | 概览页已支持 `GET/PUT /api/panel/config` 全量编辑 | ✅ |

### 6.9 素材与脚本（P1 已实现）

目标只登记了路由存在性（F-011、S-EP-16），响应形状为本实现自定。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/api/panel/assets/list` | `{"kind","count","files":[…],"items":[{"url","converted","local_path"}],"ffmpeg_installed","ffmpeg_path"}`；`items` 来自配置中的非 HLS URL |
| `POST` | `/api/panel/assets/convert` | `{"url"}`；下载后调用 `ffmpeg` 转 HLS，写 `[assets].map`，返回 `{"ok":true,"url","local_path","bytes"}` |
| `POST` | `/api/panel/assets/upload` | `{"items":[{"name","ext","data"}]}`；`data` 可带 `data:` 前缀 |
| `POST` | `/api/panel/assets/remove` | `{"file"}` 或 `{"url"}`；按 URL 删除时同时清 `[assets].map` 与本地目录 |
| `GET` | `/api/panel/assets/raw/<file>` | 面板内下载（`private, max-age=0`） |
| `GET` | `/static/assets/*path` | 公开读取 `<cache>/assets/` 下的 HLS 清单与切片 |
| `GET` | `/api/panel/assets/ffmpeg-status` | `{"installed","version","source","path","managed_installed","system_installed","job","remux_ready","note"}`；`source` ∈ `managed/system/null`；`job` 为当前或最近一次安装任务 |
| `POST` | `/api/panel/tools/ffmpeg/install` | 仅管理员；启动单实例安装任务，立即返回 `{ok,job}`；不支持平台 `400`；任务运行中 `409` |
| `POST` | `/api/panel/tools/ffmpeg/remove` | 仅管理员；删除 `<数据库目录>/tools/ffmpeg` 与临时文件；任务运行中 `409`；系统版本不受影响 |
| `GET` | `/api/panel/subtitle/list`、`…/upload`、`…/remove`、`…/raw/<file>` | 与视频同形；扩展名 `srt/ass/ssa/vtt` |
| `GET` | `/api/panel/subtitle/translate/status` | `{enabled,engine,url,source,targets,translation_first,formats,converts_ass,cached}` |
| `POST` | `/api/panel/subtitle/translate` | `{"file","target"}`：翻译 SRT/VTT/ASS/SSA，返回 `{ok,file,target,format,cached,lines?,bytes,download}`；ASS/SSA 转 VTT 后翻译；未启用/无地址/非 UTF-8 → `400` |
| `GET` | `/api/panel/subtitle/translate/raw/<name>` | 下载译文；名称须为 32 位十六进制 + `.srt`/`.vtt` |
| `GET` | `/api/panel/resolver/scripts` | `{"count","scripts":[{"name","bytes"}]}`（`<cache>/resolvers/*.py`） |
| `POST` | `/api/panel/resolver/script` | `{"name","content"}`；写 `<name>.py`；空内容 → `400` |
| `POST` | `/api/panel/resolver/remove` | `{"name"}`；缺文件 → `404` |

规则：

| 项 | 规则 |
| --- | --- |
| 目录 | `<cache>/assets/`、`<cache>/subtitles/`、`<cache>/resolvers/` |
| 文件名 | 与台标同规则（去路径、允许中文、拒 `..`） |
| 视频扩展 | `mp4/mkv/ts/mov/webm/m4v`；其它进 `failed`，不落盘 |
| 上传上限 | 每个请求 64 MiB（与恢复一致） |
| 脚本执行 | 只保存与列出；**不执行**（P2） |
| 字幕翻译 | 只翻字幕块正文；时间行、序号、`NOTE`/`STYLE` 块与 WebVTT 设置行原样保留 |
| ASS/SSA | 读 `[Events]` 的 `Format:` 与 `Dialogue:`；去 `{\…}` 标签，`\N` 转换行；输出 WebVTT |
| 字幕译法 | 每个正文行单独翻译并按 `batch`/`mtran_batch` 分批（默认 40）；按 `translation_first` 输出「原文 + 译文」或「译文 + 原文」 |
| 字幕缓存 | `<cache>/subtitles/.translate/<sha256(file,target,order,format)[..32]>.<ext>`；ASS/SSA 输出 `.vtt`；命中不发请求；`clear` 清空 |
| ffmpeg 安装位置 | `<数据库目录>/tools/ffmpeg`。权限 `0755`。备份不包含该目录 |
| ffmpeg 解析顺序 | 面板版本 → 系统 `PATH`。面板版本存在但损坏时不回退；状态接口报告 `installed=false` |
| ffmpeg 安装限制 | 仅管理员。固定 SHA-256。只允许 `https`；回环地址允许 `http` 供测试。单实例任务 |

### 6.10 多 VPS 分享（P1 已实现）

证据：F-013。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/api/share/pull?key=<share.key>` | 返回 `{"token","token_old","bans":[],"unbans":[]}` |
| `POST` | `/api/share/pull` | `405`，`Allow: GET,HEAD` |

门禁与规则：

| 项 | 规则 |
| --- | --- |
| 未启用 | `[share].enabled = false` → `404`（形状自定） |
| 密钥 | `key` 必须等于 `[share].key`；空 key 拒绝 |
| 源 IP | 必须在 `[share].trust_ips`；支持精确地址、CIDR 与 `*`；不匹配 → `403` + 日志 |
| 源 IP 取值 | `X-Forwarded-For` 末项 → `X-Real-IP` → TCP 对端 |
| 载荷 | `token` 为当前播放 Token；`token_old` 为宽限期旧值；`bans` 为封禁中地址；`unbans` 为最近两个周期内解封的地址 |
| 角色 | `master` 每周期拉取 `follower_urls` 汇总；`follower` 从 `master_url` 采用 Token |
| 周期 | `[share].poll_secs`，最小 5 秒 |
| follower 轮换 | `POST /api/panel/security/token/rotate` → `409`（`token 由主机接管`） |
| 封禁同步 | 对端封禁按 30 天写入本机；解封立即生效 |

> 差异：目标启动后立即同步；本实现延迟 5 秒，避开启动竞态。

### 6.11 健康与 DASH 探测（P1 已实现）

目标只登记了路由存在性（F-011、F-013），响应形状为本实现自定。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/api/panel/health` | 目标字段：`{enabled, entries{"<gid>/<cid>": {checked_at, consecutive_fails, error, http_status, latency_ms, ok}}}`。附加字段：`{ok, version, uptime_secs, time, bind, groups, channels, sessions, cache, epg, security, share}` |
| `GET` | `/api/panel/dash/status` | 运行中的 DASH 会话数组；`stream_key`、`source_url`、`phase`、`segment_count`、`active_tracks` 等 |
| `GET` | `/api/panel/dash/tracks/:gid/:cid` | 抓频道 MPD 并列出轨道；未知频道 → `404 Channel not found` |
| `POST` | `/api/panel/dash/scan-url` | `{"url"}`；只解析，不改配置；非 HTTP(S) → `400` |
| `GET` | `/api/panel/dash-timeshift/status` | `{ok,enabled,ready,channels[{group_id,channel_id,hours,segments,mode}],note}`；代理频道直接缓冲，DASH 频道按轨道录制 MPD 切片。DASH 频道另带 `tracks`、`bytes`、`oldest_age_secs`、`running`、`last_error`、`max_gb`、`target_duration` |

轨道对象：`{id, kind, codecs, bandwidth, lang, width, height}`。
`kind` 取 `video`/`audio`/`text`/`unknown`。
`tracks`/`scan-url` 只读取 `AdaptationSet` 与 `Representation` 属性，不下载媒体；播放链路的 `dash` 模式按需解析完整 MPD 并代理 init/切片。

### 6.12 上游解析脚本（P1 已实现）

证据：F-009 §5（S-RES-01）。

频道在 `[groups.channels]` 中用三个键开启脚本解析：

| 键 | 默认 | 说明 |
| --- | --- | --- |
| `resolver_script` | 空 | 脚本文件名，位于 `<cache>/resolvers/<name>.py`；空表示关闭 |
| `resolver_arg` | 空 | 作为 `argv[1]` 传入 |
| `resolver_ttl` | `30` | 结果缓存秒数 |

执行规则：

| 项 | 规则 |
| --- | --- |
| 命令 | `python3 <cache>/resolvers/<脚本> <arg>` |
| 工作目录 | 脚本所在目录 |
| 输出 | stdout 最后一个非空行；必须是 `http://` 或 `https://` |
| 超时 | 30 秒 |
| 覆盖 | 解析成功时忽略频道 `url` |
| 缓存 | TTL 内直接返回；过期先返回旧值并后台刷新（SWR） |
| 失败 | 冷启动失败、超时或输出非法 → `302 error_url` |
| 回看 | `playseek` 追加到解析后的地址 |

### 6.13 Remux（P1 已实现）

证据：F-009 §1。

| 项 | 值 |
| --- | --- |
| 输入 | 连续 TS（HTTP 裸流）；HLS 上游不会产出切片 |
| 输出 | `#EXT-X-VERSION:3`、`#EXT-X-TARGETDURATION:5`、`#EXT-X-MEDIA-SEQUENCE`，窗口 4 条 |
| 切片 | 按视频关键帧切分（PTS 计时，5 秒）；扩展名轮换 `png/gif/bmp/jpg/webp` |
| 路径 | `/media/{gid}/{cid}/seg_<12 位序号>.<ext>` |
| 字节 | **上游 TS 的连续字节切片**；不重封装、不改 PID、不插 SDT/水印 |
| 首片 | 从源流第一个 TS 包开始（保留源流 SDT/PAT/PMT） |
| 后续片 | 从关键帧前的最近一组 PAT/PMT 开始复制，再进入关键帧 |
| PID | 保留上游 PID；实测 PMT `0x1000`、视频 `0x100`、音频 `0x101`（随源） |
| Content-Type | 与扩展名一致的图片类型 |
| Cache-Control | 切片 `public, max-age=30`；清单 `no-cache, must-revalidate` |
| 预热 | 未产出首片 → `503` + `Retry-After: 2` + `remux warming up` |
| 会话 | 键 `gid/cid`；上游断开后每 500 ms 重连；空闲 90 秒回收并删目录 |
| 上游头 | 附加分组/频道合并头 |

> 目标按关键帧对齐；本实现用 PES PTS 与 H264/HEVC 关键帧 NAL 判定。2026-10-24 实测首两片与目标逐字节一致。

### 6.14 定时录制与直播开关（P1 已实现）

证据：F-009 §2。`{idx}` 是列表下标，不是任务 ID。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/api/panel/schedule` | 任务数组 |
| `POST` | `/api/panel/schedule` | 新增，返回 `{"ok":true,"id"}`；未知分组/频道 → `404` |
| `PUT` | `/api/panel/schedule/:idx` | 更新字段 |
| `DELETE` | `/api/panel/schedule/:idx` | `{"ok":true,"was_running"}` |
| `POST` | `/api/panel/schedule/:idx/stop` | 停止录制 |
| `GET` | `/api/panel/schedule/download/:filename` | 下载产物 |
| `POST` | `/api/panel/schedule/from-epg` | 批量建任务：`{"items":[…]}` → `{ok,created,ids,failed}` |
| `GET` | `/api/panel/livestream` | 已点亮频道 |
| `POST` | `/api/panel/livestream/:gid/:cid/{start,stop}` | 改写频道 `livestream` 并落盘 |
| `POST` | `/api/panel/subtitle/mtran/test` | 机翻自检：未配 `[subtitle.translate].url` → `400`；否则调 MTranServer，返回 `{ok,result,...}`。地址可写根地址或 `/translate`；`token` 以 Bearer 发送 |
| `POST` | `/api/panel/subtitle/translate/clear` | 清空 `<cache>/subtitles/.translate/`，返回 `{ok,cleared}` |

任务字段：`id,name,group_id,channel_id,start_time,end_time,format,status,output_file,extra_files,note,error,created_at,file_size,record_secs`。
时间格式 `YYYY-MM-DDTHH:MM:SS`（按 `[server].timezone_offset_hours` 解释）。

录制规则：

| 项 | 规则 |
| --- | --- |
| 调度 | 每 10 秒扫描；开始时间已到 → `recording` |
| 取材（HLS） | 抓媒体清单，增量下载切片并合并；主清单取最高码率。上游正文不是 HLS 清单时记失败原因并重试 |
| 取材（DASH） | 确认 `type=dynamic` 后，增量抓取各轨 init/切片；静态 MPD 直接失败 |
| 产物（HLS） | `<cache>/recordings/<name>_<unix>.ts`；`format=mkv` 且有 ffmpeg 时转封装为 MKV |
| 产物（DASH） | `<cache>/recordings/<name>_<unix>.mkv`；`ffmpeg -c copy` 并轨视频与音频 |
| 状态 | `pending` / `recording` / `finished` / `failed` |
| 失败 | 无切片（如静态 MPD）→ `failed`，`error` 记录原因；DASH 缺 ffmpeg → `failed` |
| 时移 | 未实现（P2） |

### 6.15 直播回看（P1 已实现，代理频道）

证据：F-009 §1.8。

| 项 | 规则 |
| --- | --- |
| 启用 | 频道 `livestream = true`（代理）。DASH 频道走 `/dash-timeshift/…`，见 §6.19 |
| 缓冲 | 抓上游媒体清单，增量下载切片；主清单取最高码率；窗口 `timeshift_hours`，容量 `timeshift_max_gb`（0 = 不限）。上游正文不是 HLS 清单时跳过本轮 |
| 参数 | `?start=<unix>&end=<unix>` 或 `?playseek=<本地 yyyymmddHHMMSS-yyyymmddHHMMSS>` |
| 清单 | `#EXT-X-PLAYLIST-TYPE:VOD`、`#EXT-X-TARGETDURATION`、`#EXT-X-ENDLIST`；`Cache-Control: no-cache, must-revalidate` |
| 切片 | `/media/{gid}/{cid}/timeshift/<16hex>.<png\|gif\|bmp\|jpg\|webp>`；图片 Content-Type；`Cache-Control: private, max-age=3600` |
| 越界 | 缓冲区无交集 → 落回实时清单，不报错 |
| 会话 | 键 `gid/cid`；15 分钟无访问回收；索引在内存，重启后从空开始 |
| 范围 | 代理频道；DASH 频道设 `dash_timeshift = true` 时，用 ffmpeg 转本地 HLS 后缓冲（需 ffmpeg 含 DASH 解复用器） |

## 6.16 订阅源预检（P3 已实现；F-020 对拍）

证据：S-GAP-07、F-020。

| 方法 | 路径 | 请求 | 响应 |
| --- | --- | --- | --- |
| GET | `/api/panel/subs/status` | — | `{"sources":[{"id","name","url","enabled","mode","error","channels","groups","last_ok","last_try","last_sync","added","updated","removed","skipped_removals","needs_review","zero_blocked","shrink_permille","duration_ms","syncing","queued","next_sync","ttl"}],"sync":{"enabled","schedule","interval_secs","daily_times"}}` |
| POST | `/api/panel/subs/groups` | `{"url":"<m3u>"}` | `{"groups":[{"name","count"}],"total":<n>}` |
| POST | `/api/panel/subs/preview` | `{"source":{"id"?,"url"?,"mode"?,"group_map":{…},"group_mode"?,"merge_group"?,"merge_into":{…}?,"merge_new":{…}?,"unlisted_groups"?,"include"?,"exclude"?,"group_include"?,"name_rules"?:[…],"channel_overrides"?:{…},"headers"?,"proxy"?},"snapshot_id"?,"original_group"?,"want_channels"?}` | `{"kept","members","visible","output_excluded","kept_rescued","sample":[…],"name_sample":[…],"snapshot":{…}\|null,"groups":[…],"rule_stats":[…],"global_rule_stats":[…],"counts":{…},"warnings":[…],"channel_total","channels_truncated","channels_scope_total","channels_scope_truncated","channels"?:[…],"sync"?,"trace":{…}}` |

规则：

- `source.id` 命中 `[playlist].sources` 时，未提供的字段用配置补齐。
- `group_map` 是选择集：键命中即选中；未列出的分组按 `unlisted_groups` 处理：`drop` 或 `keep`（默认）。
- `group_mode`：`keep`（默认/未知值）保留原名；`map` 使用映射值，空值保留原名；`merge` 在 `merge_group` 非空时统一分组。
- `merge_into`：上游分组名 → 已有分组 id。它优先于 `merge_new`，且命中的分组不参与「映射外丢弃」。
- `merge_new`：上游分组名 → 新组名。命中的分组不参与「映射外丢弃」；新组名参与 `group:` 过滤。只有 `mode=sync` 时使用；聚合预检忽略这两个字段，与聚合清单一致。
- 未带 `group-title` 的条目分组名为 `(无分组)`。
- 顺序固定：分组选择/改名 → `global_exclude` → 源 `include` → 源 `exclude` → `group_include` → 频道动作。
- `group_include` 是上游原分组名 → 组内白名单。它只收窄，不绕过源级过滤。未配置的组等于全收。上游分组改名后键会失配，预检的 `warnings` 给出提示。
- `name_rules` 是源级名称规则。按顺序匹配上游原名，首条命中生效。源级未命中时才使用 `[playlist].name_rules`。
  - 每条规则有 `replacement` 与一个或多个匹配值。单值规则用 `kind` + `pattern`；多值规则用 `values: [{kind, pattern}, ...]`。读取同时接受两种形态；同时出现时以 `values` 为准。写出时单值用 `kind` + `pattern`，其他数量用 `values`。
  - 每个匹配值有自己的类型与模式。规则内按值顺序匹配，首个命中的值生效，用该值的类型与捕获组展开 `replacement`。后续值不再尝试。
  - 全局规则只由服务端配置填充；请求里的同名字段被忽略。
  - 源级规则命中（包括结果为空回退原名）后，不再尝试全局规则。
  - 匹配值的 `kind` 为 `literal`、`contains`、`wildcard` 或 `regex`。空值按 `literal`。
  - `literal` 整名匹配，不区分大小写。替换为完整新名；不展开 `$1`。
  - `contains` 匹配子串，只替换第一处；不展开 `$1`。
  - `wildcard` 整名匹配。`*` 匹配任意长度，`?` 匹配一个字符。替换可用 `$1..$n`。
  - `regex` 使用 fancy-regex，支持 lookaround 与反向引用，默认不区分大小写。替换可用 `$1` 或 `${name}`。回溯超限时按该值不命中处理，继续尝试下一个值。
  - 命中后结果为空时回退上游原名，并停止。规则结果按字符截断到 200。
- `channel_overrides` 是规则键 → 频道级设置。频道级 `new_name` 优先于源级与全局规则。
  - 动作 `keep` 可越过源 `include`、源 `exclude` 与 `group_include`。动作 `exclude` 只隐藏播放列表与 EPG，频道仍参与同步与质量检测。
  - `keep` 与 `exclude` 都不能越过 `global_exclude` 与分组丢弃。
  - `target_group` 是频道单独目标：`{mode, value}`。`mode` 为 `map`（目标组名）、`existing`（已有分组 id）或 `new`（新组名）。`existing` 与 `new` 只在托管源可用。有单独目标的频道不受原分组丢弃与 `group_include` 影响，仍受 `global_exclude`、源级过滤与频道动作影响。频道目标优先于分组目标。只有目标的覆盖项计入频道单独目标配额；`map` 不切换 `group_mode`。
  - 规则键：`id:<tvg-id>#<8 hex>`、`name:<分组>\u{1f}<名称>#<8 hex>`，或 `url:<64 hex>`。后缀取自 URL 的 SHA-256。
  - 匹配顺序：精确规则键 → URL 唯一回退 → `tvg-id` + 原名 → 原名 + 原分组。歧义时不应用。
- `kept` 与 `members` 是管理集成员数。`visible` 是输出可见数。`output_excluded` 是输出排除数。`kept_rescued` 是被保留救回的条目数。无覆盖时 `kept == members == visible`。
- `sample` 与 `out_groups` 只统计输出可见成员。`sample` 最多 5 条。
- `name_sample` 最多 20 条。字段为 `name`、`final_name`、`rule`（0 起）、`value_index`（匹配值下标，0 起；无规则命中时为 `null`）、`rule_scope`、`group`、`tvg_id`、`from_override`。
- `counts` 含阶段计数、`members`、`visible`、`output_excluded`、`kept_rescued`、`group_not_in_include`、`name_changed`、`rule_name_changed`、`global_rule_name_changed`、`channel_name_changed`、`empty_name`、`ambiguous`、`orphan`、`rule_hits[]`、`global_rule_hits[]`。`name_changed` 是三类改名数之和。`orphan` 只统计完全未命中的覆盖；歧义覆盖计入 `ambiguous`，不重复计入 `orphan`。
- `warnings` 列出孤立覆盖、歧义覆盖、空名称回退与行截断。scope 下的截断文案使用 `channels_scope_total`。
- `channels` 只在 `want_channels=true` 时返回，最多 5000 行。行字段：`key`、`raw_name`、`base_name`、`final_name`、`group`、`original_group`、`tvg_id`、`url`、`url_hash`、`base_state`、`state`、`action`、`rule`、`value_index`、`rule_scope`、`name_from_channel`、`empty_name`、`fixed`、`current_name`、`channel_target`、`override_key`。`group` 是有效目标显示名（不含前缀）；`existing` 解析为已有分组名。`channel_target` 为 `{mode,value}` 或 `null`。`url` 是上游频道地址。接口需要管理员会话。
- `groups` 是上游原分组的完整汇总。字段：`original`、`target`、`target_kind`、`total`、`members`、`visible`、`output_excluded`、`kept_rescued`、`group_dropped`、`global_excluded`、`not_in_include`、`source_excluded`、`group_not_in_include`、`after_group_include`、`filtered`、`ambiguous`、`channel_targets`、`channel_target_groups`。`target_kind` 为 `keep`、`map`、`merge`、`merge_new`、`merge_existing` 或 `drop`。`merge_existing` 的 `target` 是目标分组 id。`merge_new` 与 `merge` 的 `target` 是组名。`target` 不含 `group_prefix`。`channel_targets` 是生效的单独目标频道数；`channel_target_groups` 是该组内按目标显示名聚合的 `{name,mode,inherit,count}` 数组，名称不含前缀。`override_key` 是命中的覆盖键；回退匹配时与行键不同。
- `rule_stats` 与源级 `name_rules` 顺序对齐；`global_rule_stats` 与全局规则顺序对齐。字段：`index`、`hits`、`changed`、`empty`、`value_stats`、`samples`。`value_stats` 与该规则配置的匹配值按下标对齐，字段为 `index`、`hits`、`changed`、`empty`。`hits` 只统计输出可见行；`changed` 只统计规则实际生效（不含频道改名优先）。`samples` 最多 3 条，字段为 `raw_name`、`final_name`、`group`、`from_override`、`value_index`。
- `channels_scope_total` 是当前 `original_group` 范围的原始行数。无 scope 时等于 `channel_total`。`channels_scope_truncated` 表示当前范围是否超过 5000 行。`channels_truncated` 保持全源语义。
- `state` 为 `visible`、`excluded`、`kept`、`filtered` 或 `group_filtered`。`base_state` 为 `kept`、`not_in_include`、`source_excluded`、`group_not_in_include`、`global_excluded` 或 `group_dropped`。
- 上限：名称规则 64 条/源与 64 条全局；匹配值合计 256 个/源与 256 个全局（不限制单条规则的值数）；频道覆盖 5000 条/源；频道单独目标 5000 条/源（独立计数）；组内白名单合计 5000 条/源；单个匹配模式与组名 512 字节；`replacement` 1024 字节；最终名 200 字符。
- 聚合源没有本地 EPG。输出排除无法过滤上游 EPG。客户端可能仍显示被排除频道的节目。
- `trace` 的 `after_group` 只计分组阶段；`after_global_exclude`、`after_include`、`after_exclude`、`after_group_include` 均在分组与全局排除之后，按各自阶段累计。`after_group_include` 是源级与组白名单都通过、进入频道动作前的数量。
- 过滤词：频道名包含；`group:<文本>` 同时匹配原分组、映射分组、`merge_new` 新组名与频道有效目标名；`id:<tvg-id>`、`url:<完整地址>`、`idname:`、`name:`、`key:` 按精确匹配；`name:` 与 `id:` 不区分大小写，`url:` 与 `key:` 区分。
- 过滤词含 `*` 或 `?` 时，裸词、`group:`、`id:` 改为整串通配符匹配。`*` 匹配任意长度，`?` 匹配一个字符。`idname:`、`url:`、`name:` 与 `key:` 仍精确匹配。
- 所有处理器需要管理员会话。
- `POST /api/panel/subs/groups` 保留兼容。新工作台用预览快照的 `groups`，不调用它。
- 抓取超时 25 秒，正文上限 16 MiB。托管源预检使用草稿源的请求头与代理。
- `ttl_secs=0` 按 3600 秒；状态 `channels` 为去重后并入条数。
- 聚合按 URL 去重，范围覆盖同一源与多个源。
- 源是 `mode=sync` 时，预览增加 `sync` 差异。字段见 [`11-subscription-sync.md`](11-subscription-sync.md) §8.3。

### 6.16.1 预检快照与 scope

- 首次读取：不带 `snapshot_id`，且 `want_channels=true`。服务端抓取、解析并保存上游正文。响应 `snapshot` 为 `{id,fetched_at,expires_at}`。
- 重算：带 `snapshot_id`，同时提交完整 `source`。服务端校验抓取参数指纹与源 id，然后从快照正文解析。上游请求数为 0。
- `snapshot_id` 失效：未知、过期或已淘汰 → `409`，`code=snapshot_expired`。抓取参数或源 id 不符 → `409`，`code=snapshot_stale`。两者都不自动回源。
- 生命周期：只存内存。30 分钟滑动 TTL。最多 4 个快照。单个正文上限 8 MiB，总量上限 32 MiB。超限按最后使用时间淘汰。
- 正文超过 8 MiB：本次仍返回行与汇总，但 `snapshot=null`。此后不能重算，修改规则后需重新读取。
- 同一 `(fingerprint, source_id)` 再次读取时复用原 id。新源快照初始未绑定源；保存后第一次带 id 的重算认领该快照。
- 清理：`POST /api/panel/cache/flush` 清空全部。删除源时清空该源。更新源时，若 URL、请求头、代理或模式变化，只清掉该源下与新参数不符的快照。这样，先读取新参数再保存时，新快照仍可重算。
- `original_group`：只过滤响应的 `channels` 行。`groups`、`rule_stats`、`trace` 与顶层计数仍按全源计算。这样组内行被截断时，分组列表仍完整。
- 行上限仍为 5000。每个 scope 单独计算 `channels_scope_total` 与 `channels_scope_truncated`。

### 6.17 自助解封（P3 已实现）

证据：S-EP-07、S-AUTH-07。

| 项 | 规则 |
| --- | --- |
| 入口 | `GET /page/unban` 免登录；封禁期也可访问。`GET /unban` 已移除，返回 `404` |
| 提交 | `POST /api/unban` 需要登录会话；未登录 `401`。只解封调用方地址 |
| 配额 | 每个 IP 每月最多 3 次；成功解封才消耗 |
| 未封禁 | `200` `{"msg":"你的 IP 当前未被封禁","ok":false,"remaining":<剩余>}` |
| 成功 | `200` `{"msg":"解封成功","ok":true,"remaining":<剩余>}` |
| 配额用完 | `200` `{"msg":"本月自助解封次数已用完（每月最多3次）","ok":false,"remaining":0}` |
| IP 管控关闭 | `200` `{"msg":"IP 管控未启用","ok":false}` |
| 查询 | `GET /api/unban/whoami`；开启时带 `banned/used/remaining/max_per_month` |
| 计数 | 保存在内存；进程重启后清零 |

### 6.18 上游代理覆盖（P3 已实现）

证据：S-GAP-05、F-010 §3.2、F-002 §2.1。

| 项 | 规则 |
| --- | --- |
| 字段 | `[[groups]]` 或 `[[groups.channels]]` 的 `proxy{kind,addr,username,password}` |
| 地址 | `addr` 可省略协议；按 `kind` 补 `http://`、`https://`、`socks5://` |
| 优先级 | 频道级 > 分组级 > 直连；频道 `addr=""` 时直连，不回退分组 |
| 支持 | `http`、`https`、`socks4`、`socks4a`、`socks5`、`socks5h`；有用户名时 basic auth |
| 失败 | 已配置代理不可用时**不回退**分组或直连；由上层转 `error_url` |
| 头合并 | 分组 `headers` + 频道 `headers`；同名（忽略大小写）频道覆盖分组 |
| 头形状 | `headers` 的每项是 `{name,value}` 对象 |
| UA | 默认 Chrome/124；`user_agent` 频道覆盖分组；分组显式 `User-Agent` 头优先 |
| 生效范围 | 清单、切片、回看、Remux、录制、DASH 回看 |
| 客户端缓存 | 键为规范化 URL + `username` + `password`，配置热重载后按新键重建 |

### 6.19 DASH 时移（P3.5 已实现）

证据：F-016 §5.1（2026-10-26 目标实测）。

| 项 | 规则 |
| --- | --- |
| 启用 | `mode = "dash"` 的分组，频道 `dash_timeshift = true` |
| 清单 | `GET /api/play/{gid}/{cid}/dash-timeshift/{track}` 或 `…/{playlist,playlist.txt,playlist.m3u8}` |
| 参数 | `?playseek=<本地 yyyymmddHHMMSS>-<本地 yyyymmddHHMMSS>`；缺或格式错 → `400 missing playseek` |
| 空区间 | 不重叠、反向、起止相等 → `404 no segments in range` |
| 未知轨道 | `404 no segments in range`（与空区间同串） |
| 切片 | `GET /media/{gid}/{cid}/dash-timeshift/{track}/{段号}.{ext}`；`ext` 取 5 项图片扩展名或磁盘原名 `m4s` |
| init | `GET …/{track}/init.{ext}`；`ext` 取 5 项图片扩展名或 `mp4` |
| 未命中 | `404 segment not found`（全小写） |
| 清单头 | `text/plain; charset=utf-8`；`public, max-age=3600, s-maxage=3600` |
| 切片头 | 图片类型或 `video/mp4`；`private, max-age=3600` |
| 清单正文 | `#EXT-X-VERSION:7`、`#EXT-X-PLAYLIST-TYPE:VOD`、`#EXT-X-TARGETDURATION`、`#EXT-X-MEDIA-SEQUENCE`（首条上游段号）、`#EXT-X-PROGRAM-DATE-TIME`（到达本机，UTC）、可选 `#EXT-X-MAP`、`#EXTINF`、`#EXT-X-ENDLIST` |
| 非 `dash` 组 / 未知 `gid` / 未开时移 | 同样返回上面两种 `404`，**不跳 302** |
| 落盘 | `cache/dash_timeshift/{gid}_{cid}/{index.json, init/<track>.mp4, segments/<track>/<段号>.m4s}` |
| 保留 | `dash_timeshift_hours` 时长 + `dash_timeshift_max_gb` 容量，二者取先到者 |

### 6.20 订阅同步与托管（v2026.16 已实现）

证据：自有功能。设计见 [`11-subscription-sync.md`](11-subscription-sync.md)。

| 方法 | 路径 | 请求 | 响应 |
| --- | --- | --- | --- |
| POST | `/api/panel/subs/sync` | `{"id"?,"force"?}` | `202 {"ok":true,"queued":<n>}`。同步串行执行，已有任务时排队等待，不返回 `409`；同一源已在队列中时 `queued=0` |
| DELETE | `/api/panel/subs/:id/content` | `?to_manual=1`（默认）或 `0` | `{"ok":true,"channels":<n>,"to_manual":<bool>}` |
| PUT | `/api/panel/playlist/settings` | 全局字段 | `{"ok":true}`。保留源列表 |
| POST | `/api/panel/playlist/sources` | 一个源；空 `id` 生成 UUID | `{"ok":true,"source":{…}}` |
| PUT | `/api/panel/playlist/sources/:id` | 一个源；`?keep_content=0` | `409 content_exists` 或 `{"ok":true}` |
| DELETE | `/api/panel/playlist/sources/:id` | `?keep_content=0` | 默认保留为手工；`409 content_exists` 或 `{"ok":true}` |
| POST | `/api/panel/groups/:gid/detach` | — | 分组转为手工 |
| POST | `/api/panel/groups/:gid/channels/:cid/detach` | — | 频道转为手工 |

规则：

- 所有路径需要管理员会话。
- `PUT /api/panel/config` 校验 `revision`。不一致时 `409`，响应带 `code=stale_revision` 与当前 `revision`。
- 导入分组默认跳过 `source_id` 非空的分组。`include_synced=true` 才覆盖。
- 删除同步频道或分组时，自动写入源 `exclude`。有 `tvg-id` 用 `id:`，否则用 `url:`。
- 编辑同步频道的上游字段且未显式传 `sync_follow` 时，自动置 `false`。
- 分组与频道可设 `offline_on_fail`。订阅渲染按 `/api/panel/health` 的最近结果隐藏探测失败的频道；接口形状不变。

### 6.21 订阅源配置档案导入导出（v2026.102 已实现）

证据：自有功能。设计见 [`../superpowers/specs/2027-01-01-source-profile-import-export-design.md`](../superpowers/specs/2027-01-01-source-profile-import-export-design.md)。

| 方法 | 路径 | 请求 | 响应 |
| --- | --- | --- | --- |
| GET | `/api/panel/playlist/profile/export` | 查询参数 `ids` 可重复；省略时导出全部源 | 配置档案 JSON：`{format, version, exported_at, app_version, sources, playlist, group_refs}` |
| POST | `/api/panel/playlist/profile/inspect` | 配置档案 JSON | `{format, version, sources:[{index,id,name,url,mode,enabled,conflict,existing?}], profile?, group_refs, missing_source_refs}` |
| POST | `/api/panel/playlist/profile/import` | `{profile, decisions, apply_profile?, group_map?}` | `{ok, imported, overwritten, skipped, new_ids, applied_profile, disabled_rules, mapped_groups, detached_channels}` |

规则：

- 档案 `format` 必须为 `tv-buddy-source-profile`，`version` 必须为 `1`。不合法返回 `400`。
- 未知导出 `id` 返回 `404`。`inspect` 不依赖导入决策；`import` 在校验失败时返回 `400`，id 冲突或源已变化返回 `409`。
- `decisions` 与档案 `sources` 下标对齐。`action`：`create`、`skip`、`overwrite`、`new_id`。省略时全部 `create`。`new_id` 重新分配 UUID，并改写档案全局规则 `sources` 中的旧 id。
- `apply_profile` 缺省为 `true`。档案 `playlist` 覆盖当前全局字段；改写后的规则目标不存在或不是手工分组时，规则停用并写入 `disabled_rules`。
- `group_map` 的值为本地分组 id。目标不存在返回 `400`。它作用于导入源的 `merge_into`、`channel_overrides` 中 `existing` 目标与档案全局规则 `target_group`。
- 覆盖复用单源保存的副作用。整次导入在一次配置写入内完成。
- 不脱敏。导出包含请求头、代理密码与源地址。

## 7. 错误串对照

面板错误体保留目标原文，便于前端与外部脚本匹配（F-012 §3、F-013 §5）：

| 串 | 场景 |
| --- | --- |
| `Group not found` | 分组不存在 |
| `Group id already exists` | 建组 id 重复 |
| `Group archived` | 归档组播放 |
| `Channel not found` | 频道不存在 |
| `Invalid channel` | 频道 id 不合法 |
| `Segment not found` | 切片未知 |
| `Rate Limited` | 限流 |
| `Upstream Error` | 上游失败 |
| `Master M3U8` | 主清单相关 |

> 面板提示文案（登录失败、保存成功）与目标**不逐字对齐**：目标面板是闭源前端，我们自研 UI（`spec/05` 纪律：不复制目标前端代码与文案）。

## 8. 已知差异（登记在案，不重复实现）

| 差异 | 处理 | 依据 |
| --- | --- | --- |
| `<P>` 生成算法未解 | 自研 `sha256("rea-iptv/segment-v1\0"‖len‖gid‖len‖cid)[:16]` + 严格校验；客户端从清单取值 | F-017 §5.2 |
| `rewrite` + MPD 正文损坏 | 不复刻该缺陷 | D-005 |
| `/epg/api/*` 仅 v0.8.8 | P0 不实现 | S-GAP-02 |
| 缓存上限未生效（目标缺陷） | P0 不实现上限 | F-015 |
| `/status`、`/status/metrics` 非路由 | 保持 `302` 假路由 | S-EP-08 |

## 9. M1 实施清单

> 状态：**已实现**（`src/http/routes/groups.rs`、`src/playlist.rs`、`src/auth/play_token.rs`、`frontend/src/groups.tsx`；验证见 `scripts/smoke-m1.sh`）。`x-tvg-url` 在 EPG 开启时输出（见 `src/playlist.rs` `header()`）。

1. 分组 CRUD + 频道 CRUD（§6.2），改后原子写盘并替换内存快照。
2. 订阅渲染（§5）：总订阅与分组订阅、`access` 过滤、Token 附加、`m3u_header_lines`、`x-tvg-url`（EPG 开启时输出）。
3. 分组导出（§6.2 两个 `export`）。
4. 冒烟脚本扩展：分组/频道增删改、订阅形状断言、`access` 矩阵断言。

## 7. 质量免检接口

### 7.1 `GET /api/panel/quality/effective`

参数：`source_id`、`gid`、`cid`，全部可选。

响应字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `rules` | object | 有效阈值。 |
| `rules.enabled` | bool | 是否实际参与检测。 |
| `source_layer` | string | 阈值来源层。 |
| `exempt` | bool / null | 是否免检。只有 `gid + cid` 有值。 |
| `exempt_layer` | string / null | 免检来源层。 |

三态约定：

- `gid + cid` 命中：`exempt` 与 `exempt_layer` 有值。
- 只有 `gid`：`exempt = null`。`rules.enabled` 是分组层结论。
- 缺参或未命中：`exempt = null`。`rules` 为全局值。

### 7.2 `GET /api/panel/quality/exemptions`

响应：

```json
{ "items": [{ "gid": "...", "cid": "...", "layer": "source_channel" }] }
```

- 只含免检频道。
- `layer` 取值：`channel`、`source_channel`、`group`、`source_group`、`source`。
- 跳过归档分组。
- 全局关闭时仍返回。

### 7.3 `GET /api/panel/quality/status`

`counts` 新增 `exempt`。

- 类型：number。
- 口径与 exemptions 一致。
- 只计显式免检频道。
- `schedule` 含 `mode`（`interval` / `cron` / `daily`）、`interval_hours`、`cron`、`daily_times`、`next_run_at`。

`POST /api/panel/quality/schedule/preview` 接受 `mode: "daily"` 与 `daily_times`，返回未来 3 次运行时间。`daily_times` 为 1–24 个 `HH:MM`。

### 7.4 `POST /api/panel/quality/run`

新增 400 条件。

- 指定的频道、分组、源或全部范围中，没有参与检测的频道。
- 响应：400「范围内频道已全部免检」。
- 不启动空运行。

### 7.5 源 PUT

`PUT /api/panel/playlist/sources/{id}` 接受：

- `quality`：三态与阈值。
- `quality_groups`：上游分组映射。
- `quality_channels`：频道规则键映射。

保存后清理由参与变为免检的频道结果。
