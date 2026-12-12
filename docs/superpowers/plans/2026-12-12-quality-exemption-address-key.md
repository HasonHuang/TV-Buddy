# 源频道质量免检地址键 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让订阅源频道级质量免检按地址生效。地址不变时设置保留；地址变化时新地址重新检测。

**Architecture:** 后端先查 `url:<SHA-256>` 键，再查旧规则键。前端读写 `url:` 键，打开源时把旧键迁移为地址键。旧键继续可读。

**Tech Stack:** Rust axum + SQLite JSON 配置；React 18 + TypeScript + Vite。

**Spec:** `docs/superpowers/specs/2026-12-12-quality-exemption-address-key-design.md`

## Global Constraints

- 地址键格式：`url:` + 64 位小写十六进制 SHA-256。
- 旧规则键必须继续可读。不得强制迁移。
- 地址键与旧键同时存在时，地址键优先。
- 不改 `source_key`、同步配对、`channel_overrides`、`Channel.quality`、`quality_groups`。
- 注释与文档使用中文，风格接近 ASD-STE100：短句，明确对象与动作。
- Rust 检查：`cargo test`、`cargo fmt --check`、`cargo clippy --all-targets`。
- 前端检查：`pnpm -C frontend build`。

## Review Focus

- 上游地址变化后，旧免检不得作用于新地址。测试放在 Task 1 与 Task 3。
- 地址不变、`tvg-id` 变化后，免检必须保留。测试放在 Task 1。
- 地址键与旧规则键冲突时，地址键必须胜出。测试放在 Task 1 与 Task 2。
- 预检行被截断时，迁移不得把键搬到错误行。手工验证放在 Task 4。
- `url_hash` 为空时不得生成 `url:` 空键。代码回退放在 Task 3。
- 同一地址对应多行时，免检作用于地址，不重复计数。手工验证放在 Task 3。

---

### Task 1: 物化频道先查地址键

**Files:**
- Modify: `src/quality/exempt.rs:85-99`
- Test: `src/quality/exempt.rs` 的 `mod tests`

**Interfaces:**
- Consumes: `naming::channel_quality_keys(channel) -> (String, String, String)`
- Produces: 无新函数。只改查找顺序。

- [ ] **Step 1: 写失败测试**

在 `src/quality/exempt.rs` 的 `mod tests` 增加：

```rust
#[test]
fn url_key_wins_over_rule_key() {
    let mut config = Config::default();
    config.quality.enabled = true;
    let mut source = source(None);
    let item = build_channel("s1");
    let (primary, _, url_key) = naming::channel_quality_keys(&item);
    source.quality_channels.insert(primary, true);
    source.quality_channels.insert(url_key, false);
    config.playlist.sources.push(source);
    let mut group = Group::default();
    group.channels.push(item);
    config.groups.push(group);
    let group = &config.groups[0];
    assert_eq!(
        channel(&config, group, &group.channels[0]),
        Some(Layer::SourceChannel)
    );
}

#[test]
fn url_key_survives_tvg_id_change() {
    let mut config = Config::default();
    config.quality.enabled = true;
    let mut source = source(None);
    let item = build_channel("s1");
    let (_, _, url_key) = naming::channel_quality_keys(&item);
    source.quality_channels.insert(url_key, false);
    config.playlist.sources.push(source);
    let mut changed = build_channel("s1");
    changed
        .extra
        .insert("tvg_id".into(), Value::String("new-id".into()));
    let mut group = Group::default();
    group.channels.push(changed);
    config.groups.push(group);
    let group = &config.groups[0];
    assert_eq!(
        channel(&config, group, &group.channels[0]),
        Some(Layer::SourceChannel)
    );
}

#[test]
fn url_key_does_not_apply_to_new_url() {
    let mut config = Config::default();
    config.quality.enabled = true;
    let mut source = source(None);
    let item = build_channel("s1");
    let (_, _, url_key) = naming::channel_quality_keys(&item);
    source.quality_channels.insert(url_key, false);
    config.playlist.sources.push(source);
    let mut changed = build_channel("s1");
    changed.url = "https://example/new.m3u8".into();
    let mut group = Group::default();
    group.channels.push(changed);
    config.groups.push(group);
    let group = &config.groups[0];
    assert_eq!(channel(&config, group, &group.channels[0]), None);
}
```

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test url_key_wins_over_rule_key url_key_survives_tvg_id_change url_key_does_not_apply_to_new_url`

Expected: `url_key_wins_over_rule_key` 失败，返回 `None`。`url_key_does_not_apply_to_new_url` 通过。`url_key_survives_tvg_id_change` 通过。第一个失败即可。

- [ ] **Step 3: 改查找顺序**

在 `src/quality/exempt.rs` 的 `channel_with_source` 中，把：

```rust
let value = source
    .quality_channels
    .get(&primary)
    .or_else(|| source.quality_channels.get(&fallback))
    .or_else(|| source.quality_channels.get(&url_key));
```

改为：

```rust
let value = source
    .quality_channels
    .get(&url_key)
    .or_else(|| source.quality_channels.get(&primary))
    .or_else(|| source.quality_channels.get(&fallback));
```

- [ ] **Step 4: 运行测试**

Run: `cargo test url_key_wins_over_rule_key url_key_survives_tvg_id_change url_key_does_not_apply_to_new_url`

Expected: 3 passed。

- [ ] **Step 5: 提交**

```bash
git add src/quality/exempt.rs
git commit -m "fix(quality): 物化频道优先按地址键判定免检"
```

---

### Task 2: 新候选按地址键判定

**Files:**
- Modify: `src/quality/exempt.rs:133-167`（`candidate`）
- Modify: `src/quality/gate.rs:130-140`（调用点）
- Test: `src/quality/exempt.rs`、`src/quality/gate.rs` 的 `mod tests`

**Interfaces:**
- Produces: `exempt::candidate(source: &PlaylistSource, target: Option<&Group>, source_group: &str, rule_key: &str, url: &str) -> Option<Layer>`
- Gate 使用 `planned.url` 传入。

- [ ] **Step 1: 写失败测试**

在 `src/quality/exempt.rs` 的 `mod tests` 增加：

```rust
#[test]
fn candidate_url_key_exempts() {
    let mut source = source(None);
    let url = "https://example/1.m3u8";
    source
        .quality_channels
        .insert(format!("url:{}", naming::url_hash(url)), false);
    assert_eq!(
        candidate(&source, None, "央视", "id:cctv1#abcd1234", url),
        Some(Layer::SourceChannel)
    );
}

#[test]
fn candidate_url_key_participate_overrides_rule_exempt() {
    let mut source = source(None);
    let url = "https://example/1.m3u8";
    source
        .quality_channels
        .insert(format!("url:{}", naming::url_hash(url)), true);
    source
        .quality_channels
        .insert("id:cctv1#abcd1234".into(), false);
    assert_eq!(
        candidate(&source, None, "央视", "id:cctv1#abcd1234", url),
        None
    );
}
```

同时给已有调用补第 5 个参数：

```rust
candidate(&source, None, "央视", "id:cctv1#abcd1234", "https://example/1.m3u8")
candidate(&source, Some(&target), "央视", "id:x#abcd1234", "https://example/1.m3u8")
```

在 `src/quality/gate.rs` 的 `mod tests` 增加：

```rust
#[test]
fn gate_new_candidate_exempt_by_url_key_stays_kept() {
    let mut config = config_with_existing(&[]);
    let url = "http://up/live.m3u8";
    config.playlist.sources[0]
        .quality_channels
        .insert(format!("url:{}", crate::naming::url_hash(url)), false);
    let plan = plan_with(&["c1"]);
    let targets = select_targets(&config, &config.playlist.sources[0], &plan, None, 10);
    assert_eq!(targets.new.len(), 0, "地址键免检的新候选不得探测");
    assert_eq!(targets.kept.len(), 1);
    assert_eq!(targets.kept[0].key, "c1");
}
```

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test candidate_url_key gate_new_candidate_exempt_by_url_key_stays_kept`

Expected: 编译失败，`candidate` 参数数量不匹配。

- [ ] **Step 3: 增加 `url` 参数并先查地址键**

在 `src/quality/exempt.rs` 中，把签名改为：

```rust
pub fn candidate(
    source: &PlaylistSource,
    target: Option<&Group>,
    source_group: &str,
    rule_key: &str,
    url: &str,
) -> Option<Layer> {
```

在函数开头、查 `rule_key` 之前加入：

```rust
if !source.quality_channels.is_empty() {
    let url_key = format!("url:{}", crate::naming::url_hash(url));
    match decision(source.quality_channels.get(&url_key).copied()) {
        Decision::Exempt => return Some(Layer::SourceChannel),
        Decision::Participate => return None,
        Decision::Inherit => {}
    }
}
```

在 `src/quality/gate.rs` 的调用点补参数：

```rust
crate::quality::exempt::candidate(
    source,
    target,
    &planned.source_group,
    &planned.rule_key,
    &planned.url,
)
```

- [ ] **Step 4: 运行测试**

Run: `cargo test`

Expected: 全部通过。

- [ ] **Step 5: 提交**

```bash
git add src/quality/exempt.rs src/quality/gate.rs
git commit -m "fix(quality): 新候选优先按地址键判定免检"
```

---

### Task 3: 前端单行与批量写地址键

**Files:**
- Modify: `frontend/src/source/model.ts`（新增 `qualityKeyOf`）
- Modify: `frontend/src/source/channel-table.tsx:225-269`、`:466`、`:538-556`
- Test: `pnpm -C frontend build` 与浏览器手工验证

**Interfaces:**
- Produces: `qualityKeyOf(row: { key: string; url_hash: string }): string`
- 读取顺序：地址键 → 行规则键。
- 写入：地址键；删除同行旧键。
- 同时把 `qualityChannels` 的注释改为「地址键或旧规则键 → 参与 / 免检」。

- [ ] **Step 1: 加键函数**

在 `frontend/src/source/model.ts` 增加：

```ts
/** 源频道质量键：按地址。`url_hash` 为空时回退规则键。 */
export function qualityKeyOf(row: { key: string; url_hash: string }): string {
  const hash = row.url_hash.trim();
  return hash ? `url:${hash}` : row.key;
}
```

- [ ] **Step 2: 单行读取与写入**

在 `frontend/src/source/channel-table.tsx` 中，先补导入：

```ts
import { qualityKeyOf, setQualityToggle } from './model';
```

把 `qualityOf(key: string)` 改为 `qualityOf(row: PreviewChannel)`：

```ts
const qualityOf = (row: PreviewChannel): boolean | undefined => {
  const urlKey = qualityKeyOf(row);
  if (Object.prototype.hasOwnProperty.call(qualityChannels, urlKey)) {
    return qualityChannels[urlKey];
  }
  return Object.prototype.hasOwnProperty.call(qualityChannels, row.key)
    ? qualityChannels[row.key]
    : undefined;
};
```

把 `setRowQuality(key, raw)` 改为 `setRowQuality(row: PreviewChannel, raw: string)`：

```ts
const setRowQuality = (row: PreviewChannel, raw: string) => {
  if (qualityReadOnly) {
    onError('聚合源不使用质量检测；切换到托管后生效。');
    return;
  }
  const value = raw === '' ? null : raw === 'on';
  const urlKey = qualityKeyOf(row);
  let next = { ...qualityChannels };
  if (urlKey !== row.key) delete next[row.key];
  next = setQualityToggle(next, urlKey, value);
  if (value !== null && Object.keys(next).length > MAX_QUALITY_CHANNELS) {
    onError(`源频道质量设置将超过 ${MAX_QUALITY_CHANNELS} 条，已取消。`);
    return;
  }
  onQualityChannels(next);
};
```

渲染处改为：

```tsx
const quality = qualityOf(row);
...
onChange={(next) => setRowQuality(row, next)}
```

- [ ] **Step 3: 批量写地址键**

在 `applyQuality` 中建立行索引，并按键写入：

```ts
const rowByKey = new Map(rows.map((row) => [row.key, row]));
let next = { ...qualityChannels };
for (const key of selected) {
  const row = rowByKey.get(key);
  const urlKey = row ? qualityKeyOf(row) : key;
  if (urlKey !== key) delete next[key];
  next = setQualityToggle(next, urlKey, value);
}
if (value !== null && Object.keys(next).length > MAX_QUALITY_CHANNELS) {
  onError(`源频道质量设置将超过 ${MAX_QUALITY_CHANNELS} 条，已取消。请减少选择。`);
  return;
}
onQualityChannels(next);
```

删除旧的 `projected` 预检块。

- [ ] **Step 4: 构建**

Run: `pnpm -C frontend build`

Expected: 通过。

- [ ] **Step 5: 手工验证**

1. 打开订阅源「分组与频道」。
2. 给一个频道设「免检」。
3. 读取配置，键应为 `url:<64 hex>`。
4. 勾选两个频道，批量设「必检」。两个键都应为 `url:`。
5. 同址换 `tvg-id` 的源重新预检，免检仍显示在对应行。

- [ ] **Step 6: 提交**

```bash
git add frontend/src/source/model.ts frontend/src/source/channel-table.tsx
git commit -m "feat(ui): 源频道质量设置改用地址键"
```

---

### Task 4: 旧键迁移与孤儿提示

**Files:**
- Modify: `frontend/src/source/model.ts:162-195`（替换迁移函数）
- Modify: `frontend/src/source/workspace.tsx:505-541`
- Test: `pnpm -C frontend build` 与浏览器手工验证

**Interfaces:**
- Produces: `migrateQualityKeysToUrl(map: Record<string, boolean>, rows: { key: string; url_hash: string }[]): { next: Record<string, boolean>; changed: boolean }`
- 孤儿已知键包含：`row.key`、`qualityKeyOf(row)`、去 `\u001f` 的 `row.key`。

- [ ] **Step 1: 替换迁移函数**

在 `frontend/src/source/model.ts` 中删除 `migrateChannelQualityKeys`，增加：

```ts
/**
 * 把旧规则键迁移为地址键。
 *
 * 只迁移当前行能唯一匹配的键。`url:` 键保留。
 */
export function migrateQualityKeysToUrl(
  map: Record<string, boolean>,
  rows: { key: string; url_hash: string }[],
): { next: Record<string, boolean>; changed: boolean } {
  const byRule = new Map<string, string[]>();
  const byStripped = new Map<string, string[]>();
  const push = (index: Map<string, string[]>, key: string, target: string) => {
    const list = index.get(key) ?? [];
    list.push(target);
    index.set(key, list);
  };
  for (const row of rows) {
    const target = qualityKeyOf(row);
    push(byRule, row.key, target);
    push(byStripped, row.key.replace(/\u001f/g, ''), target);
  }
  const next = { ...map };
  let changed = false;
  for (const [key, value] of Object.entries(map)) {
    if (key.startsWith('url:')) continue;
    const candidates = byRule.get(key) ?? byStripped.get(key);
    if (!candidates || new Set(candidates).size !== 1) continue;
    const target = candidates[0];
    delete next[key];
    if (!Object.prototype.hasOwnProperty.call(next, target)) next[target] = value;
    changed = true;
  }
  return { next, changed };
}
```

- [ ] **Step 2: 更新工作台迁移**

在 `frontend/src/source/workspace.tsx` 中：

- 导入 `migrateQualityKeysToUrl` 与 `qualityKeyOf`，删除旧迁移函数导入。
- 效果改为：

```tsx
const { next, changed } = migrateQualityKeysToUrl(
  draft.quality_channels ?? {},
  allScope?.rows ?? [],
);
if (!changed) return;
patch({ quality_channels: next });
if (!migratedRef.current) {
  migratedRef.current = true;
  ok('已迁移频道质量设置到地址键，保存后生效');
}
```

- [ ] **Step 3: 更新孤儿判断**

把 `orphanChannels` 的已知集合改为：

```ts
const known = new Set<string>();
for (const row of allScope?.rows ?? []) {
  known.add(row.key);
  known.add(qualityKeyOf(row));
  known.add(row.key.replace(/\u001f/g, ''));
}
```

- [ ] **Step 4: 构建**

Run: `pnpm -C frontend build`

Expected: 通过。

- [ ] **Step 5: 手工验证**

1. 用 API 写入旧键 `id:...#<hash>`，移除对应地址键。
2. 打开源「分组与频道」。下拉显示旧值。提示「已迁移…」。
3. 保存。配置只剩 `url:<64 hex>`。
4. 写入一个不存在的旧键。孤儿提示显示该键。
5. 预检截断时不把旧键迁到同名行。可在大源上检查。

- [ ] **Step 6: 提交**

```bash
git add frontend/src/source/model.ts frontend/src/source/workspace.tsx
git commit -m "feat(ui): 迁移旧频道质量键到地址键"
```

---

### Task 5: 质量页显示地址键

**Files:**
- Modify: `frontend/src/quality-page.tsx:1105-1117`
- Test: `pnpm -C frontend build`

**Interfaces:**
- Produces: 局部函数 `sourceChannelLabel(key: string): string`。

- [ ] **Step 1: 加显示函数**

在 `frontend/src/quality-page.tsx` 的组件外增加：

```ts
/** 源频道键的显示文本。地址键只显示摘要。 */
function sourceChannelLabel(key: string): string {
  return key.startsWith('url:') ? `地址 ${key.slice(4, 12)}` : key;
}
```

- [ ] **Step 2: 替换目标文本**

把：

```tsx
target: `${name} / ${channel}`,
```

改为：

```tsx
target: `${name} / ${sourceChannelLabel(channel)}`,
```

- [ ] **Step 3: 补说明**

在覆盖表说明中加入一句：

```text
源频道免检按地址生效；地址变化后需要重新设置。
```

- [ ] **Step 4: 构建**

Run: `pnpm -C frontend build`

Expected: 通过。

- [ ] **Step 5: 提交**

```bash
git add frontend/src/quality-page.tsx
git commit -m "feat(ui): 质量页显示源频道地址键"
```

---

### Task 6: 文档与整体验证

**Files:**
- Modify: `docs/design/04-config-and-storage.md`
- Modify: `docs/design/11-subscription-sync.md`
- Modify: `docs/design/15-quality-admission-function.md`
- Modify: `docs/design/16-quality-admission-system.md`
- Test: 全量命令

**Interfaces:**
- 无代码接口。

- [ ] **Step 1: 更新文档**

每处提到 `quality_channels` 键的地方写明：

```text
键为地址键 `url:<SHA-256>`。旧规则键继续可读。
地址不变时，tvg-id、名称、分组变化不影响免检。
地址变化时，新地址重新检测。
```

同时写明：物化频道、分组、频道层不变。

- [ ] **Step 2: 运行全量检查**

```bash
cargo test
cargo fmt --check
cargo clippy --all-targets
pnpm -C frontend build
```

Expected: 全部通过。

- [ ] **Step 3: 容器或本机端到端验证**

1. 源频道设免检，键为 `url:`。
2. 只改 `tvg-id`，同步后免检保留。
3. 改地址，旧键进入失效项，新地址参与检测。
4. 旧规则键打开源后迁移，保存后写回地址键。
5. 质量页显示地址摘要。
6. 批量操作与单行操作结果一致。

- [ ] **Step 4: 提交**

```bash
git add docs/design/04-config-and-storage.md docs/design/11-subscription-sync.md docs/design/15-quality-admission-function.md docs/design/16-quality-admission-system.md
git commit -m "docs: 说明源频道质量免检地址键"
```
