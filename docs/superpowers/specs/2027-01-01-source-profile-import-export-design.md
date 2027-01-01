# 订阅源配置档案导入导出设计

> 状态：已实施 ｜ 日期：2027-01-01
> 目标版本：下一次主版本。具体版本号由发布计划决定。
> 相关：[`../../design/03-http-contract.md`](../../design/03-http-contract.md)、[`../../design/11-subscription-sync.md`](../../design/11-subscription-sync.md)、[`../../design/04-config-and-storage.md`](../../design/04-config-and-storage.md)、[`../../design/05-frontend.md`](../../design/05-frontend.md)

## 1 意图

管理员需要在实例之间迁移订阅源配置。当前只能在面板逐字段重填，或用整份配置备份/恢复。备份包含频道、用户与全部设置，粒度太粗。

本文新增**订阅源配置档案**的导入与导出。档案包含所选订阅源与全局 `[playlist]` 设置。导入使用向导逐步确认冲突与分组引用。

## 2 目标

1. 列表页选择多个订阅源，导出为一个 JSON 配置档案。
2. 档案包含所选源与当前全局 `[playlist]` 设置（配置档案）。
3. 导入向导显示档案摘要，并逐源选择冲突处理：跳过、覆盖或新建 ID。
4. 可逐项选择是否应用档案中的全局设置。
5. 导入向导显示缺失的本地分组引用，并允许映射到本地已有分组。
6. 覆盖源时复用单源保存的副作用（内容保留、模式切换、状态与质量清理）。
7. 整次导入在一次配置写入内完成。校验失败时不改配置。
8. 不脱敏。界面明示文件包含密钥。

## 3 非目标

- 不导出分组、频道、质量结果、用户、EPG 与其它配置段。
- 不导出配置档案为 zip 或加密格式。JSON 文件由用户自行保管。
- 不修改源配置模型、同步算法与过滤语义。
- 不导入源正文。托管源导入后按现有调度重新同步。
- 不提供 CLI 子命令。接口供面板与脚本直接调用。
- 不自动修复缺失的分组引用。不映射时按第 6.4 节降级。

## 4 档案格式

```json
{
  "format": "tv-buddy-source-profile",
  "version": 1,
  "exported_at": 1767254400,
  "app_version": "2026.101",
  "sources": [ { "...PlaylistSource..." } ],
  "playlist": { "...PlaylistCfg 的全局字段，不含 sources..." },
  "group_refs": {
    "g1": { "name": "央视", "origin": "manual" }
  }
}
```

- `format` 必须等于 `tv-buddy-source-profile`。
- `version` 必须等于 `1`。其它版本拒绝并提示当前支持版本。
- `sources` 是 `PlaylistSource` 数组。沿用源配置的 `serde(default)` 与 `extra`。
- `playlist` 是当前的 `PlaylistCfg`，清空 `sources`。序列化时省略空 `sources`。
- `playlist` 缺失或为 `null` 时，导入只处理源。
- `playlist` 中 `sources` 非空时拒绝。
- `group_refs` 是引用分组的元信息，仅用于向导显示。导出只写导出侧存在的分组。
- `app_version` 与 `exported_at` 只用于显示。

## 5 接口

### 5.1 导出

`GET /api/panel/playlist/profile/export`

- 查询参数 `ids` 可重复：`?ids=s1&ids=s2`。省略时导出全部源。
- 未知 `id` → `404`。
- 响应：第 4 节的档案 JSON。
- 需要管理员会话。

### 5.2 预检

`POST /api/panel/playlist/profile/inspect`

- 请求体：档案 JSON。
- 服务端解析、归一、校验档案，然后对比当前配置。
- 响应形状：

```json
{
  "format": "tv-buddy-source-profile",
  "version": 1,
  "app_version": "2026.101",
  "exported_at": 1767254400,
  "sources": [{
    "index": 0,
    "id": "s1",
    "name": "源",
    "url": "http://up/a.m3u",
    "mode": "sync",
    "enabled": true,
    "conflict": true,
    "existing": {
      "id": "s1",
      "name": "旧源",
      "mode": "sync",
      "enabled": true,
      "channels": 12,
      "leaves_sync": true,
      "keep_content_required": true
    }
  }],
  "profile": {
    "name_rules": 2,
    "group_matches": 1,
    "global_exclude": 3,
    "sync_enabled": true,
    "sync_schedule": "interval",
    "sync_interval_secs": 21600,
    "sync_daily_times": ["03:30"],
    "merge_position": "bottom",
    "merge_ttl_secs": 300
  },
  "group_refs": [{
    "group_id": "g1",
    "bundle": { "name": "央视", "origin": "manual" },
    "local": null,
    "refs": [{
      "kind": "merge_into",
      "source_id": "s1",
      "source_name": "源",
      "label": "央视"
    }]
  }],
  "missing_source_refs": []
}
```

- `conflict` 只在源 id 非空且与当前源 id 相同时为 `true`。
- `existing.channels` 是当前源物化频道数。`leaves_sync` 表示覆盖会把源从 `sync` 改成其它模式。`keep_content_required` 表示覆盖前必须选择是否保留内容。
- `group_refs` 列出档案引用的全部分组，含合并目标、频道 `existing` 目标与启用规则的 `target_group`。引用方 `kind` 为 `merge_into`、`channel_target` 或 `group_match`。
- `local` 为空表示本地没有该分组。
- `missing_source_refs` 列出档案全局匹配规则 `source_scope=selected` 引用的未知源 id。它只作提示。
- 档案格式、版本或配置校验失败 → `400`，响应 `{"error":"…"}`。

### 5.3 导入

`POST /api/panel/playlist/profile/import`

```json
{
  "profile": { "...档案 JSON..." },
  "decisions": [
    { "action": "skip", "keep_content": true },
    { "action": "overwrite", "keep_content": true },
    { "action": "new_id" },
    { "action": "create" }
  ],
  "apply_profile": true,
  "group_map": { "g1": "local-g1" }
}
```

- `decisions` 与档案 `sources` 下标对齐。省略或空数组时全部为 `create`。数量不符 → `400`。
- `action`：
  - `create`：按原 id 新增。id 为空时生成 UUID。id 已存在 → `409`，要求重新预检。
  - `skip`：不改本机配置。
  - `overwrite`：按 id 覆盖已有源。id 不存在 → `409`。
  - `new_id`：分配新 UUID。档案全局规则的 `sources` 中旧 id 改为新 id。
- `keep_content` 缺省为 `true`。
- `apply_profile` 缺省为 `true`。档案没有 `playlist` 时忽略。
- `group_map` 将档案中的旧分组 id 映射到本地分组 id。目标分组必须存在，否则 `400`。

成功响应：

```json
{
  "ok": true,
  "imported": 1,
  "overwritten": 1,
  "skipped": 1,
  "new_ids": [{ "old_id": "s2", "new_id": "<uuid>", "name": "源二" }],
  "applied_profile": true,
  "disabled_rules": ["rule-id"],
  "mapped_groups": 1,
  "detached_channels": 0
}
```

## 6 导入语义

### 6.1 原子性与校验

- 导入在一个 `admission_lock` 与一次 `mutate_admission_full_locked` 内完成。
- 先按当前配置解析档案、执行决策、构造候选配置并运行 `Config::normalize` 与 `config::validate`。
- 校验失败返回 `400`，不改配置、不更新状态。
- 保存路径继续执行配置归一、名称重应用与质量钩子。
- 档案内重复的源 id → `400`。空 id 允许，按新增处理。

### 6.2 覆盖副作用

覆盖源复用单源保存（`PUT /api/panel/playlist/sources/:id`）的核心逻辑。

- 源从 `sync` 改成其它模式且已有内容时，按 `keep_content` 保留为手工或一并删除。
- 模式变化时重置源状态。进入 `sync` 时清计时，调度器下一轮补跑。
- 旧参数下的质量结果与免检标记按现有规则清理。
- URL、请求头、代理或模式变化时清理不匹配的预览快照。
- 有新频道免检时调用 `state.quality.forget`。

### 6.3 全局设置

- `apply_profile=true` 时，用档案 `playlist` 覆盖当前全局 `[playlist]` 字段（源列表除外）。
- 全局设置覆盖后，全局名称规则与全局匹配规则通过现有钩子重新规划。
- 档案规则的 `sources` 按 `new_id` 重映射并去重。
- 档案规则的 `target_group` 按 `group_map` 改写。
- 改写后的目标不存在或不是手工分组时，规则置为 `enabled=false` 并写入 `disabled_rules`。
- `apply_profile=false` 时，不读取档案全局设置，不改本机全局规则。

### 6.4 分组引用

- `group_map` 作用于导入源的 `merge_into` 值与 `channel_overrides` 中 `mode=existing` 的目标。
- `apply_profile=true` 时，`group_map` 也作用于档案全局匹配规则的 `target_group`。
- 未映射且本地不存在的引用保持原样。
  - 源级 `merge_into`：同步时按上游原分组名新建分组。
  - 频道 `existing` 目标：同步时按上游原分组名新建分组。
  - 全局匹配规则：目标无效时规则停用。
- 本地存在同 id 分组且为手工分组时，无需映射。
- 本地存在同 id 分组但为同步分组时：源级引用保持有效；全局匹配规则停用，除非映射到手工分组。

### 6.5 源状态

- 新增的源不写状态。调度器按默认状态判定到期。
- 覆盖的源按第 6.2 节更新状态。
- 跳过的源不变。

## 7 面板

### 7.1 列表页

- 页头新增「导入」与「导出」按钮。没有源时禁用「导出」。
- 「导出」打开选择弹窗：
  - 源多选列表，支持全选与全不选。默认全选。
  - 显示档案内容说明：包含全局配置档案。
  - 显示密钥提示：档案包含请求头、代理密码与源地址。
  - 确认后下载 `tv-buddy-sources.json`。
- 「导入」打开向导弹窗。步骤：
  1. 选择档案：粘贴 JSON 或选择文件。
  2. 源与全局：显示每个源为新增或冲突。冲突项逐源选择跳过、覆盖或新建 ID。可批量设置。覆盖且需要选择内容处理时，显示保留为手工或一并删除。档案有全局设置时，显示「应用档案中的全局配置」开关与覆盖提示。
  3. 分组引用：只在有缺失引用时显示。逐分组选择映射到本地分组或不映射。
  4. 确认：显示操作汇总。
  5. 完成：显示导入结果、新 ID 与停用规则。
- 默认冲突动作为「跳过」。冲突项默认不覆盖。
- 应用全局设置时，未保存的全局设置修改会丢失。向导显示提示。
- 导入成功后刷新列表与全局设置。
- 不脱敏。导出与导入弹窗都显示密钥提示。

## 8 数据与兼容

- 不新增配置字段。
- 旧配置、旧接口与现有导入导出接口不变。
- 档案格式版本为 `1`。后续不兼容变化递增 `version`。
- 新版本字段写入档案后，旧版本按 `extra` 读取或忽略未知顶层字段。
