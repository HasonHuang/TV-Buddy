# 低配置 + 多 CDN 优化设计

> 场景：1–5 个用户自用。1 vCPU / 64–128 MB 内存 / 1 GB 磁盘 / 大带宽。
> VPS 与源站同在美国西部。
> 链路：大陆用户 → 4 家 CDN（同一控制面板）→ VPS → HLS 源站（4–9 Mbps）。
>
> 状态：代码侧已实施。T0（CDN 控制台配置）未完成，见 §2。
> 最后更新：2026-11-22。
> 部署与运维步骤：[`18-low-spec-deployment.md`](18-low-spec-deployment.md)。

本设计修三处缺陷：

1. 四家 CDN 全部返回 `BYPASS`。边缘缓存未生效。
2. 源站切片带 `Set-Cookie`。多数 CDN 因此拒绝共享缓存。
3. 切片正文（`<cache>/seg_bytes/`）与磁盘索引（`<cache>/seg_url/`）只写不删。
   1 GB 磁盘会被占满。

范围外：切片 URL、伪装扩展名轮换、清单响应头、路由表。这些不改。
本设计只保留磁盘后端，不引入嵌入式数据库，也不新增环境变量。

---

## 0. 三级缓存与名词

```
用户 → ① CDN 边缘缓存 → ② VPS 磁盘缓存（L1）→ ③ 源站
       命中：就近返回       命中：本地磁盘读      同机房，快
```

| 名字 | 是什么 | 设计 |
| --- | --- | --- |
| ① CDN 边缘 | 每家 CDN 的缓存。用户就近命中 | 打开。TTL 用自动推荐值 |
| ② L1（磁盘） | 每次拉清单时，把窗口内的切片抓到 VPS 磁盘。已存在则跳过 | 保持。增加分组与频道粒度覆盖 |

L2（内存滚动预热）取消。它只把 L1 的数据再存一份进内存，收益接近 0。

**磁盘上限**：VPS 本地 `<cache>/seg_bytes` 与 `seg_url` 的总量上限。
配置键为 `[cache].limit_mb`。`0` 表示自动，非 0 表示手动且优先。
自动值由**可用磁盘空间**与片源工作集算出（§3.3）。
例：1 GB 磁盘、可用 800 MB、片源 4.26 MB/片 × 7 片 × 3 频道 → 上限约 **140 MB**。

---

## 1. 现状与目标

| 现象 | 目标 |
| --- | --- |
| 清单、切片、面板路径全部返回 `x-cache: BYPASS` 与 `cache-control: no-cache` | 切片走边缘缓存；清单与面板保持不缓存 |
| 每个响应都注入新的 `set-cookie` | 媒体路径不注入 Cookie |
| 源站切片 MIME 伪装为图片，两次请求字节相同 | 不转码、不改写字节 |
| 清单中的切片地址是 `http://` | 下发 `X-Forwarded-Proto: https`，或配 `public_base` |

样本参数：`TARGETDURATION:8`，窗口 7 片 × 8s = **56s**，单片约 **4.26 MB**。
下文样本值都用这组参数。

---

## 2. CDN 缓存配置（T0，人工）

> 四家 CDN 用同一个控制面板。面板支持「应用到全部域名」时，配置一次。否则逐域重复。
> 四家的规则内容完全相同。

### 2.1 要改的五处

| # | 设置项 | 设成什么 | 为什么 |
| --- | --- | --- | --- |
| 1 | 缓存过期时间 / 缓存规则 | 媒体路径用**自动推荐 TTL** | 覆盖窗口加两次重试余量。更长的值只多占边缘存储 |
| 2 | 是否遵循源站缓存头 | **关闭**（强制 TTL） | 四家能力不一致。强制 TTL 最容易移植 |
| 3 | Set-Cookie | 媒体路径**关闭 Cookie 注入**，或勾选「忽略 Set-Cookie」，或「缓存带 Cookie 的响应」 | 现在的每个响应都带新 Cookie，CDN 会跳过缓存 |
| 4 | 图片优化 / 自动 WebP / 内容压缩改写 | **全部关闭**，至少对媒体路径关闭 | 切片是 TS 字节，只做 MIME 伪装。转码后「命中但播不动」 |
| 5 | 回源请求头 | 下发 `X-Forwarded-Proto: https` | 否则清单一直给 `http://` |

另外两项必须确认：**不缓存 3xx**（`redirect` 模式会 302 到带时效的上游地址）；
**不缓存非 200**。

### 2.2 规则表

顺序很重要。命中即止。

**不缓存**（放在最前）

`/api/*`、`/page*`

**规则 B：缓存**（放在规则 A 之后）

`/media/*`、`/static/panel/*`、`/static/logo/*`、`/static/assets/*`

**不设兜底规则。**

`/api/*` 覆盖面板 API、订阅、清单、解封接口、健康检查与分享接口。`/media/*` 只包含切片、初始化段、时移切片、DASH 切片与 MPD 代理数据。`/static/*` 包含台标、面板构建产物与本地素材。

`/page*` 覆盖 `/page/panel` 与 `/page/unban`，含裸 `/page/panel`。不要写成 `/page/*`。部分控制台不会用 `/page/*` 匹配裸 `/page/panel`。

不要颠倒顺序。缓存规则放在不缓存规则之前时，`/api/*` 与 `/page*` 会被缓存。

根路径 `/` 默认 `302` 到 `/page/panel`。不缓存 3xx 与非 200，所以 `/` 与未知路径不入缓存。不要把 `/` 写成前缀规则。部分控制台会把它当成全部路径。

完整规则与验收命令见 [`../deploy/04-cdn.md`](../deploy/04-cdn.md) §6。

**新增规则：不缓存**

`/api/*`、`/sub/*`、`/page/*`、`/logo/api/*`、`/__assets/*`、`/subtitle/*`、`/l/*`、
与旧清单形状补丁（`/*/*/*/index.txt` 等）。这些规则必须排在规则 B 之前。

**新增规则：缓存**

`/media/*`、`/static/panel/*`、`/static/logo/*`、`/static/assets/*`。

**兜底：不缓存** `/*`。兜底必须放在最后。

迁移期同时保留 A、B 两层旧规则与新增规则。一个主版本后删除旧规则。完整顺序、路径补丁与验收命令见 [`../deploy/04-cdn.md`](../deploy/04-cdn.md) §6。

**不要按扩展名写规则**。伪装扩展名在 jpg/png/gif/bmp/webp 之间轮换。关闭伪装时又是 ts。
控制台只支持扩展名时，改用路径前缀 `/media/` 或 `/static/assets/`。旧路径逐分组用 `/{gid}/{cid}/` 前缀。

### 2.3 操作步骤

1. 打开统一面板，选中全部 4 个域名。
2. 加入**规则 A**。
3. 加入**规则 B**。强制 TTL，忽略源站头，忽略 Set-Cookie。
4. 在规则 B 之前加入新增不缓存规则；在兜底之前加入 `/media/*` 与 `/static/*` 缓存规则。
5. 加入兜底不缓存规则 `/*`，放在最后。
6. 在回源配置中加请求头 `X-Forwarded-Proto: https`。
7. 关闭图片处理、页面优化、智能压缩。
8. 保存，然后**刷新全部缓存**（Purge All）。
9. 按 §2.4 验证。四个域名各做一遍。

### 2.4 验收命令

```bash
# 0) 播放凭证。token_enabled=true 且分组不是 open 时必须带
PLAY='<播放令牌>'
MANIFEST="https://<域名>/api/play/token/$PLAY/<分组>/<变体>.m3u8"

# 1) 清单必须不缓存
curl -s -o /dev/null -D - "$MANIFEST" | grep -iE 'x-cache|cache-control'

# 2) 切片必须缓存。连续两次，第二次应为 HIT 且出现 Age
SEG="https://<域名>/media/<分组>/<变体>/<从清单复制的切片路径>"
for i in 1 2; do curl -s -o /dev/null -D - "$SEG" | grep -iE '^(x-cache|age|cache-control|content-length)'; done

# 3) 字节未被改写：CDN 两次 + 源站一次
hash_stdin() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi
}
CDN1=$(curl -s "$SEG" | hash_stdin | awk '{print $1}')
CDN2=$(curl -s "$SEG" | hash_stdin | awk '{print $1}')
ORIGIN=$(curl -s "http://127.0.0.1:9900/media/<分组>/<变体>/<切片路径>" | hash_stdin | awk '{print $1}')
printf 'cdn1=%s\ncdn2=%s\norigin=%s\n' "$CDN1" "$CDN2" "$ORIGIN"

# 4) 面板与 API 不被缓存
curl -s -o /dev/null -D - "https://<域名>/api/panel/status" | grep -iE 'x-cache|cache-control'
```

期望结果：清单、面板页与 API 返回 `BYPASS`。`/page/panel` 请求验证 `/page*` 覆盖裸 `/page/panel`。切片第二次返回 `HIT` 并带 `Age`。三个哈希一致（CDN 两次 + 源站一次）。切片地址不带 token；只有清单入口需要 token。

### 2.5 常见失败对照

| 现象 | 原因 | 处理 |
| --- | --- | --- |
| 切片仍 `BYPASS` | 规则未生效 / 未刷新缓存 / Set-Cookie 未关 | 检查 §2.1 第 1、3 项 |
| `MISS` 不转 `HIT` | 缓存键包含 Cookie 或请求头，或 TTL 太短 | 缓存键去掉 Cookie。TTL 用推荐值 |
| `HIT` 但花屏或卡住 | 图片优化改写了字节 | 关闭图片处理。比对哈希 |
| 清单被缓存 | 规则顺序颠倒 | 把 A 调到最前 |
| 换台 404 | 302 被缓存 | 关闭 3xx 缓存 |
| 清单仍给 `http://` | 未下发 XFP | 加请求头，或配服务端 `public_base` |

### 2.6 可勾选清单（T0 照做）

四个域名各做一遍。面板支持「应用到全部域名」时，步骤 1–3 只做一次。
细则见 §2.1、§2.2、§2.3。TTL 数值从面板「缓存状态」页复制。

- [ ] 1. 打开统一面板，勾选全部域名。
- [ ] 2. 加不缓存规则 `/api/*`、`/page*`（§2.2），放在最前。
- [ ] 3. 加缓存规则 `/media/*`、`/static/panel/*`、`/static/logo/*`、`/static/assets/*`（§2.2）。
- [ ] 4. 确认未加兜底 `/*`；确认「不缓存 3xx」与「不缓存非 200」。
- [ ] 5. 媒体路径 TTL = 自动推荐值（§2.1 第 1 项）。
- [ ] 6. 关闭「遵循源站缓存头」（第 2 项）。
- [ ] 7. 关闭媒体路径的 Set-Cookie 注入（第 3 项）。
- [ ] 8. 关闭图片优化、自动 WebP、内容压缩改写（第 4 项）。
- [ ] 9. 回源加请求头 `X-Forwarded-Proto: https`（第 5 项）。
- [ ] 10. 保存。
- [ ] 11. 刷新全部缓存（Purge All）。
- [ ] 12. 按 §2.4 跑验收命令，逐域名记录。

| 域名 | 清单 `BYPASS` | 切片第 2 次 `HIT` + `Age` | 三个哈希一致 | 面板 `BYPASS` |
| --- | --- | --- | --- | --- |
| | [ ] | [ ] | [ ] | [ ] |
| | [ ] | [ ] | [ ] | [ ] |
| | [ ] | [ ] | [ ] | [ ] |
| | [ ] | [ ] | [ ] | [ ] |

任一项不过 → 查 §2.5 对照表。

---

## 3. 推荐值

### 3.1 为什么不能写死

片源参数不同：窗口 48–100s，单片 1.1–9 MB。
固定 TTL 会在窗口内过期，或长期多占边缘存储（24 小时可堆到几十 GB/频道）。
固定磁盘上限同理：按 4.26 MB/片配 150 MB 合理，按 1.1 MB/片浪费，按 9 MB/片不够。
所以 TTL 与磁盘上限必须来自**当前片源的参数**。

### 3.2 取数方式

默认用**被动实测**。不额外请求。清单解析得到 T/N/W，切片响应头得到
`Content-Length`，按分组滑动统计。代价是首次播放前没有数据。

首次安装、还没有播放时用回退值：**TTL 600s / 磁盘 150 MB**。
想装完立刻拿数字去配 CDN 时，点一次「立即估算」。它探测最多 3 个分组，
每组 1 个频道，只做一次。

### 3.3 公式

**TTL**

```
T      = #EXT-X-TARGETDURATION
N      = 清单中 #EXTINF 的条数
W      = Σ #EXTINF 的时长
seg_mb = 最近切片的 Content-Length / 1 MB（滑动平均）

TTL = clamp( ceil60(W + 2T), 300, 900 )
```

样本：T=8、N=7、W=56s → `ceil60(72) = 120` → clamp 后为 **300s**。

- `W + 2T` 是窗口加两片余量。结果低于 300s 时取 300s，覆盖重连与回退。
- 全局值取各分组的最大值。
- 「最佳」的定义：不产生过期重取前提下的最小值。更长的 TTL 不增加命中，只增加边缘存储。

**磁盘上限**

```
working_channels = max(3, 最近一个在线窗口内活动的频道数)
working  = round10( working_channels × N × seg_mb × 1.5 )  # 加 50% 余量
free     = statvfs(cache_dir).available                   # 每轮扫描重新取
budget   = free × 0.8 − 100 MB                            # 占比 0.8，预留 100 MB
cap      = clamp( min(working, budget), 50 MB, total × 0.7 )
```

`N` 与 `seg_mb` 取各分组的最大值。多分组时偏保守。

样本（1 GB 磁盘）：

| 场景 | free | budget | working | cap |
| --- | --- | --- | --- | --- |
| 空闲 800 MB，3 个频道 | 800 | 540 | 140 | **140 MB**（受工作集限制） |
| 空闲 300 MB，3 个频道 | 300 | 140 | 140 | **140 MB** |
| 空闲 120 MB，3 个频道 | 120 | 负值 | 140 | **50 MB**（取下限），同时触发清理 |
| 9 Mbps × 12 片 × 3 频道 | 800 | 540 | 490 | **490 MB**（受工作集限制） |

- 不用固定 250 MB。1 GB 磁盘上 250 MB 可能超过剩余空间的一半。
- `total × 0.7` 只是防呆上限（1 GB 磁盘为 716 MB）。实际起作用的是工作集与可用空间。
- `working` 列是取整到 10 MB 后的值。`seg_mb` 与 `cap` 按十进制 MB（10⁶）计算。
- 每次 GC 扫描都重算 `cap`。扫描周期固定 60 秒。
- `statvfs` 失败时上限 = `max(50 MB, 实测工作集)`；无工作集用 150 MB。
  不进入紧急模式；`recommend.limited_by = space_unknown`。
- 其它缓存目录（`sub_url`、EPG raw、DASH、timeshift/remux）由固定的 100 MB 预留覆盖。
- 磁盘索引 `seg_url` 占上限的 10% 子预算；正文至少保留 90%。
- 进程内索引按 600 秒活动窗口淘汰。配置里没有索引总量键。

### 3.4 生效方式与开关

| 消费方 | 用法 |
| --- | --- |
| CDN 控制台 | 应用不能写第三方面板。缓存状态页显示推荐 TTL，附「复制」按钮。你复制后填入统一面板 |
| `[cache.ttl].segment_secs = 0` | 运行时取实测值，无实测用 600 秒回退。填数则覆盖；CDN 开/关都生效 |
| `[cache].limit_mb = 0` | 运行时取 §3.3 的公式值。填数则覆盖 |
| `[cache].auto_tune = false` | 停止新采样，不冻结上限 |

索引预算由 `[cache].limit_mb` 推导：磁盘索引占 10%；进程内索引按 600 秒活动窗口淘汰。
配置里没有索引总量键。

- 统计按分组存在内存，重启后清零并重新累积。同时落盘 `<cache>/cache_estimate.json`，重启后可延续。
- 更新节流：每 5 分钟最多刷新一次推荐值。GC 上限在下个扫描周期生效。
- 无数据时用回退值，面板标注「回退值」。

`[cache].auto_tune = false` 停止被动采样：

- 不再累计统计，不再周期写盘。只沿用上次落盘的值。没有则用回退值。
- 上限不冻结：仍按当前 `statvfs` 计算 `budget` 与 `ceiling`。
- 代价：片源变化后推荐值不跟随。需要点「立即估算」或手填。
- GC 不受影响。`limit_mb = 0` 时用旧估算值或回退值。

---

## 4. 切片缓存的实际用途

直播播放器只取**当前窗口**内的新切片。缓存服务的是**重复请求**：重连、seek back、
多 CDN 多 POP 扇出、同频道多设备。回看与时移走 `timeshift` 路径，才复用过去的切片。

---

## 5. 多 CDN 注意点

1. **规则逐家一致**。按「强制 TTL + 忽略源站头 + 忽略 Cookie」这套最低要求配置。
   做不到的用服务端开关兜底（§6）。
2. **切片地址跟随 Host**。`self_base` 由请求的 Host 推导。每个 CDN 用自己的域名访问时，
   切片指向该域名，缓存不会串。
3. **边缘位置**。对大陆用户，SG/JP 通常优于 US/RU。建议 DNS 优先 SG/JP。
4. **多 POP 放大**。每个新切片在每个活跃 POP 各 Miss 一次。
   L1 落盘后，第 2 到第 N 个 POP 不再打源站。

---

## 6. 服务端兜底

### 6.1 `[cdn]`（默认关）

| 开关 | 作用 | 何时需要 |
| --- | --- | --- |
| `shared_cache_hits` | 命中路径的 `private` 改为 `public` | 某家只能用「遵循源站头」时 |
| `dont_cache_empty` | 空体加 `no-store` | CDN 跟随源站头时 |
| `empty_status = 502` | 上游失败时返回 502 | **强制 TTL 时必开**。`no-store` 会被忽略 |
| `public_base` | 固定的对外基址 | CDN 不下发 XFP 时 |

切片头 TTL 由 `[cache.ttl].segment_secs` 控制，不由 `[cdn]` 控制。

`empty_status` 只在取 4xx 或 5xx 时改状态码。填 `0` 或 2xx 时状态码仍为 200，
只有 `dont_cache_empty` 生效。

取舍：强制 TTL 会把「200 + 空体」也缓存一个 TTL 周期。用 502 让它不被缓存。
播放器收到 5xx 会重试。这比收到坏片 5 分钟更好。

### 6.2 磁盘回收（1 GB 磁盘的硬前提）

```json
{ "cache": {
  "limit_mb": 0,
  "gc": { "max_age_secs": 1800 },
  "ttl": { "segment_secs": 0 }
} }
```

磁盘回收常开，没有开关。`limit_mb = 0` 表示按 §3.3 自动；非 0 时手动值优先。
`max_age_secs = 0` 关闭超龄删除；`1..=59` 拒绝。
扫描周期固定 60 秒；单轮扫描数按上限推导（`clamp(上限 MB / 4, 500, 5000)`），避免 1 vCPU 抖动。
磁盘索引占上限的 10% 子预算；进程内索引 600 秒无活动即淘汰。

实现：按 mtime 删旧文件。顺序是超龄 → 索引子预算（上限 10%）→ 超量 LRU → 磁盘见底时紧急清理。
紧急模式忽略 `max_age_secs`，删到 `cap / 2`。

**不用「按频道整组淘汰」**。`segment_path` 的文件名经过 `slug()`。标识超过 48 字符时
会被替换为 SHA-256，无法反解回 gid/cid。而直播切片的 mtime 本身就是热度信号，
LRU 等价且更简单。

磁盘索引 `seg_url/*.json` 同样要有上限。`[cache.segments].per_channel_max = 0` 时用内置
**4096** 条，大于 0 时按配置。超出后按 `Entry.at`（登记时间）丢最旧。条目缺少 `at`
时按 0 处理，优先淘汰。

不要用文件名后缀判断新旧。该后缀是 `sha256(上游 URL)` 的前 32 位十六进制，是哈希不是序号。

### 6.3 预检快照内存

面板预检使用内存快照，避免每次改规则都回源。上限固定，不进配置：

| 项 | 上限 |
| --- | --- |
| 同时快照数 | 4 |
| 单快照正文 | 8 MiB |
| 全部正文 | 32 MiB |
| TTL | 30 分钟，滑动续期 |

- 只存上游 M3U 正文。重算时解析。解析结果不常驻。
- 超出上限时按最后使用时间淘汰。
- 正文超过 8 MiB 时不缓存。本次读取仍返回行与汇总。
- 缓存清理与删除源会清空对应快照。抓取参数变化时，只清掉与新参数不符的快照。这样，先读取新参数再保存时，快照仍可重算。
- 前端另存最多 3 个源的快照副本，TTL 30 分钟。

---

## 7. 预取：只保留 L1

L1 的默认值不变：`enabled=true`、`concurrency=4`、`prefetch_limit=0`、`skip_tail=1`。

`limit=0` 的代价不高：已存在的文件会跳过。稳态下每次清单刷新只多抓 1–2 片。
只有开播与切台时抓满整个窗口（约 30–70 MB）。低配 profile 只把 `concurrency` 降到 2。

分组与频道可以覆盖：

```json
{ "groups": [ { "id": "hot", "prefetch": {
  "enabled": true,
  "prefetch_limit": 6,
  "concurrency": 2
} } ] }
```

`prefetch` 缺省即继承全局。`enabled` 是三态：未设置 / `true` / `false`。

合并顺序：**频道 > 分组 > 全局**。实现与 `Config::proxy_for` 相同。

---

## 8. 配置与面板

缓存状态页只读，显示推荐值。系统设置页可编辑三段配置。字段旁显示「自动（实测 300s）」，
也可以改为手动值。

```json
{ "cache": {
  "limit_mb": 0,
  "auto_tune": true,
  "ttl": { "segment_secs": 0 }
},
"cdn": {
  "enabled": true,
  "shared_cache_hits": false,
  "dont_cache_empty": false,
  "empty_status": 502
} }
```

`auto_tune = false` 停止新采样，不冻结上限。`segment_secs = 0` 用自动推荐值；
手动值在 CDN 开/关下都生效。
四家 CDN 都能忽略源站头时，`shared_cache_hits` 不需要打开。
强制 TTL 下 `dont_cache_empty` 无效，用 `empty_status = 502` 代替。
CDN 不下发 `X-Forwarded-Proto` 时补 `public_base`。

| 配置 | 面板位置 | 接口 |
| --- | --- | --- |
| 推荐值展示（只读） | **缓存状态页** →「CDN 推荐值」卡片 | 扩展 `GET /api/panel/cache/stats` |
| `[cdn]` 编辑 | **系统设置页** →「CDN 兜底」卡片 | `GET/PUT /api/panel/config` |
| `[cache]` 上限与过期删除 | **系统设置页** →「缓存容量与回收」卡片 | 同上 |
| `[cache.prefetch]` 编辑 | **系统设置页** →「预载配置」卡片 | 同上 |
| 分组与频道 `prefetch` | 分组 / 频道编辑对话框 | `PUT /groups/{gid}`、`POST` 或 `PUT /channels[/{cid}]` |
| 「立即估算」按钮 | 缓存状态页 →「CDN 推荐值」卡片右上角 | `POST /api/panel/cdn/estimate` |

`PUT /api/panel/config` 整份替换。前端必须先 GET，再改，再 PUT。

「立即估算」只运行一次。第二个并发请求返回 409，不排队等待。

---

## 9. 实施落点

| 模块 | 内容 |
| --- | --- |
| `src/config/model.rs` | `CdnCfg`、`CacheGcCfg`、`PrefetchOverrideCfg`；`Group` 与 `Channel` 的 `prefetch`；`prefetch_for(gid, cid)` 三级合并 |
| `src/cache_estimate.rs`（新） | 被动统计（清单 T/N/W、切片体积滑动平均）、公式、`cache_estimate.json`、「立即估算」 |
| `src/cache_gc.rs`（新） | `statvfs` 取空间、算上限、扫描与淘汰、紧急模式、推荐值输出 |
| `src/http/routes/stream.rs` | CDN 模式的响应头与空体状态码；`self_base` 优先 `public_base`；预取改用 `prefetch_for`；切片体积采样 |
| `src/http/routes/cdn.rs`（新） | `POST /api/panel/cdn/estimate` |
| `src/proxy/segments.rs` | 磁盘索引落盘上限（超量丢最旧） |
| `src/http/routes/admin.rs` | `cache/stats` 附带推荐值 |
| `frontend/src/{lowcfg,cache,panel,groups}.tsx` | 推荐卡片、三张表单、分组与频道的四态选择 |
| `tests/http_contract.rs` | 默认关闭时行为不变的回归测试 |

---

## 10. 实施与验收

| 阶段 | 内容 | 状态 |
| --- | --- | --- |
| S0 | §2 的五处改动 | **未做**（人工） |
| S1 | 配置层与面板（默认关） | 已完成。默认配置序列化不变 |
| S2 | `[cdn]` 兜底与 502 | 已完成 |
| S3 | 自动推荐（实测 / 公式 / 回退） | 已完成。失败回退 600/150 |
| S4 | 磁盘回收 | 已完成（单测）。待真机：造 200 MB 后回落到上限；`free < reserve` 时进入紧急清理；1 vCPU 不抖动 |
| S5 | 分组与频道预取覆盖 | 已完成 |
| S6 | 低配 profile | 待真机：64 MB 实例运行 24h，无 OOM，磁盘不涨 |

本地已跑：`cargo fmt --check`；`cargo clippy --all-targets` 无 error；
`cargo test` 共 **283 项**（201 单元 + 82 契约）；`pnpm build`；六个冒烟脚本。
`[cdn].enabled = false` 时，既有契约断言一行未改。

S4 与 S6 需要目标 VPS。本地只覆盖公式与淘汰逻辑：单测复现 §3.3 的四行取值，
并覆盖超龄、超量、紧急与单轮扫描数四类路径。

回滚：`cache.segments.per_channel_max` 改回 `0`，`cache.prefetch.concurrency` 改回 `4`；
不再使用 CDN 兜底时再把 `[cdn].enabled` 改回 `false`。磁盘回收常开，没有开关。
`config set` 直接写库；重启服务或调用 `POST /api/panel/reload` 后生效。

---

## 11. 风险

| 风险 | 缓解 |
| --- | --- |
| 某家 CDN 关不掉 Set-Cookie | 只把它当路由加速，其余三家负责缓存 |
| 强制 TTL 缓存空片 | `empty_status = 502` |
| 图片优化改写切片 | 关闭图片处理，并用哈希验收 |
| 采样期间源站不可用 | 回退 600/150，面板标注，可手动重采 |
| 参数随片源漂移 | 7 天自动重采，或手动重采 |
| 磁盘无回收被占满 | §6.2 的 GC |
| 清单给 `http://` | 下发 XFP，或配 `public_base` |
| 规则误伤清单 | 把 A 规则排在 B 规则前 |

---

## 12. 哈希选型（2026-10-25 定案）

低配场景下有人会问：既然 1 vCPU，为什么伪装前缀 `<P>` 和切片后缀 `<S>` 还用 SHA-256，
不换 xxh3 之类的非加密哈希？结论是**保持 SHA-256**，理由如下。

### 12.1 调用频率与单次开销

`<P>` 每次渲染媒体清单时按频道算一次（input ≈ 30 B）；
`<S>` 每个切片算一次（input = 上游绝对 URL，通常 60–200 B）。

本机 arm64 实测（`sha2` crate，release，20 万次循环取均值）：

| 输入 | 单次耗时 | 吞吐 |
| --- | --- | --- |
| `<P>`（`g2`‖`c1` 长度前缀拼接，约 30 B） | 0.23 µs | 4.3 M/s |
| `<S>`（典型上游 URL，约 60 B） | 0.21 µs | 4.7 M/s |
| `<S>`（长 URL，约 200 B） | 0.73 µs | 1.4 M/s |

（1 vCPU x86 上 SHA-256 通常还有 SHA-NI 硬件加速，这些数字只会更好。）

一个频道刷新一次清单要算的哈希数 = 1 个 `<P>` + 窗口内切片数（7–20）个 `<S>`，
合计约 **2–15 µs**。清单刷新间隔是 `#EXT-X-TARGETDURATION`（通常 4–8 秒）。
也就是说哈希占用的 CPU 是这个量级：

```
每频道每秒 ≈ 15 µs / 8 s ≈ 0.0002 % vCPU
```

即使 20 个频道同时在刷，也不到 0.005 %。切片命中路径**根本不计算哈希**
（`<S>` 从 URL 里直接取，索引按字符串查）。所以「换更快的哈希」在这个负载下
无法观测到任何差别，属于没有收益的优化。

### 12.2 换哈希的代价

| 代价 | 说明 |
| --- | --- |
| 与目标进一步偏离 | 目标的排除清单已证伪 `xxh3`/`xxh64`/`fnv1a`/`siphash` 等（F-017 §4）——说明目标**不是**这些算法。主动换成它们，等于把「可能碰巧一致」变成「确定不一致」 |
| 新依赖 | `twox-hash` 等不在现有依赖里；`sha2` 已在（口令、字幕缓存、订阅缓存都用它） |
| 读代码的人要问「为什么」 | 一个性能上不可观测、兼容性上更差的选型，需要额外文档解释 |

### 12.3 唯一被考虑过的替代点

`segment_path` 的 `slug()` 在标识超过 48 字符时用 SHA-256 兜底截 16 位
（`src/proxy/segments.rs`）。它的输入是 `gid`/`cid`/扩展名，长度 ≤ 几十字节、
调用频率与 `<P>` 同级，同理不构成瓶颈。**同样保持 SHA-256**：
换成其它哈希会改变既有缓存文件名，让升级后的第一次播放全部 MISS 一轮。

### 12.4 结论

- `<P>`、`<S>`、`slug()` 兜底、清单缓存键、字幕缓存键、订阅源缓存键**全部保持 SHA-256**。
- 不做「非加密哈希替换」。若将来真出现哈希热点（例如把某处分组统计改成按切片哈希聚合），
  先按 §12.1 的方法量化，再谈替换。
