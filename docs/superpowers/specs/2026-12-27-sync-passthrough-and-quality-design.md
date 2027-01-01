# 托管订阅直通与质量检测统一设计

> 状态：已批准 ｜ 日期：2026-12-27
> 目标版本：下一次主版本。具体版本号由发布计划决定。
> 相关：[`../../design/03-http-contract.md`](../../design/03-http-contract.md)、[`../../design/04-config-and-storage.md`](../../design/04-config-and-storage.md)、[`../../design/11-subscription-sync.md`](../../design/11-subscription-sync.md)、[`../../design/13-availability-and-speedtest.md`](../../design/13-availability-and-speedtest.md)、[`2026-11-22-channel-level-mode-design.md`](2026-11-22-channel-level-mode-design.md)

## 1. 意图

管理员用托管订阅源同步上游清单。部分频道需要原样直通，供其他 TV Buddy 实例读取统一订阅后直接播放。这样播放端直接访问上游地址，不经过本机代理。

当前策略把直通当作安全例外：

- 托管源不能选择直通。
- 同步频道不能显式设置直通，也不能继承直通分组。
- 加载配置时，直通同步频道会被自动改写为其他模式。
- 质量检测默认跳过直通频道。

本次改动取消这些例外。质量检测只看质量开关与免检层，不看工作模式。托管源和其他源一样支持直通。

## 2. 目标

1. 托管源 `playback_mode` 支持六种模式，包含 `passthrough`。
2. 托管分组可以使用 `passthrough`。同步频道可以显式设置直通，也可以继承直通分组。
3. 质量检测不再按工作模式跳过频道。开启 `quality.enabled` 后，没有免检的直通频道照常检测。
4. 免检层的判定顺序和语义不变。
5. 同步创建、回填、手动覆盖、固定频道、失败移出与复制上游字段的语义不变。
6. 旧配置可以加载。旧配置中的直通同步频道保持原值，不再自动改写。
7. 前端不再隐藏直通选项，也不再阻止同步频道或分组使用直通。

## 3. 非目标

- 不新增按上游分组或名称规则自动选择直通的能力。
- 不改六种工作模式的播放语义。
- 不改免检层的优先级、三态语义与现有覆盖键。
- 不改质量探测档位、规则、失败宽限与安全阀参数。
- 不改聚合源的渲染路径。
- 不改非直通频道的令牌、切片签名与访问控制。
- 不撤销已经导出的上游地址。
- 不为 DASH 探测增加新能力。

## 4. 反目标

- 质量检测仍按工作模式跳过频道。
- 托管源、同步频道或继承直通分组被校验拒绝。
- 加载配置时悄悄改写直通同步频道。
- 已免检的频道仍被探测或隐藏。
- 非直通频道的行为发生变化。
- 旧配置因为缺少字段或包含新标记而加载失败。
- 同步创建直通频道后，后续同步覆盖它的模式。

## 5. 方案比较

### 5.1 质量参与范围

| 方案 | 内容 | 结论 |
| --- | --- | --- |
| A 全部取消模式例外 | 质量参与只看全局开关与免检层。手工与同步直通频道都按规则检测。 | **已选** |
| B 只取消托管频道例外 | 托管直通频道参与检测；手工直通仍受 `probe_passthrough` 控制。 | 不选。两套规则不一致，排障要区分来源。 |

选择 A。管理员要求「无论工作模式是什么」都使用同一套质量机制。免检配置已经能表达例外，不需要再按模式设置开关。

### 5.2 托管直通入口

统一支持三层入口：

- 源 `playback_mode`：影响之后新建的分组与频道。
- 分组 `mode`：同步频道未设置模式时继承。
- 频道 `mode`：显式覆盖分组，可由频道编辑或批量修改设置。

不采用「只支持频道」或「只支持源」的方案。三层复用现有模型和同步规则，增量小，也符合「托管订阅源需要支持直通」。

### 5.3 `probe_passthrough` 配置字段

| 方案 | 内容 | 结论 |
| --- | --- | --- |
| A 保留字段并废弃 | 字段可以加载与保存，但所有代码不再读取它。旧配置不报错。 | **已选** |
| B 删除字段 | 旧配置中的键进入 `extra` 或不写入。 | 不选。增加配置兼容与回归风险。 |
| C 继续生效 | 保留按模式跳过的能力。 | 不选。与本次需求冲突。 |

选择 A。`quality.probe_passthrough` 不再影响探测、隐藏或安全阀统计。

## 6. 质量参与规则

### 6.1 统一判定

质量参与只由以下条件决定，顺序保持不变：

1. 分组已归档时跳过。
2. 全局质量检测关闭时，只测量，不改变状态。手动运行可进入测量模式。
3. 频道地址为空时跳过。
4. 频道不在运行范围内时跳过。
5. 存在待提交的地址变更时跳过旧频道。
6. 频道命中免检层时跳过。
7. 其余频道进入探测。

「工作模式是否为 `passthrough`」不再参与判定。

同步准入候选使用同一套规则。新候选按 `exempt::candidate` 判定免检；已物化频道按 `exempt::channel` 判定。

### 6.2 删除的跳过点

以下三处要删除模式判断：

| 位置 | 当前行为 | 新行为 |
| --- | --- | --- |
| `src/quality/engine.rs` 的 `due_targets` | 直通且 `probe_passthrough=false` 时跳过 | 不按模式跳过 |
| `src/quality/engine.rs` 的 `guard_base_channels` | 直通且 `probe_passthrough=false` 时不计入基数 | 所有参与检测且跟随来源的同步频道都计入 |
| `src/playlist.rs` 的 `manual_hidden` | 直通且 `probe_passthrough=false` 时不隐藏 | 按现有失败隐藏条件判断，不看模式 |

`src/quality/schedule.rs` 的工作项构建、`scope_has_active` 与候选收集已经只按开关和免检判定。它们不需要增加模式判断。

### 6.3 免检层保持不变

免检优先级不变：

```text
频道 > 源频道 > 分组 > 源分组 > 源
```

补充规则不变：

- 手工频道关闭 `offline_on_fail` 时，继续由 `Layer::ManualOffline` 直接免检。（已被 2027-01 解耦变更取代：失败处理不再影响检测参与）
- 源频道层按地址键与规则键匹配。
- 免检频道不探测、不隐藏、不移出、不参与安全阀基数。
- 直通频道没有额外免检层，也没有额外必检层。

### 6.4 同步频道失败行为不变

- 同步频道探测通过：记为 `admitted`。
- 同步频道探测失败：按现有规则移出分组。固定频道（`sync_follow=false`）保留。
- 探测错误：记为 `skipped`，不视为失败。
- 手工频道：按现有规则与宽限期隐藏或保留。
- 达到安全阀阈值时暂停移出。直通频道现在也参与基数和移出计数。

已经导出到订阅的上游地址无法撤回。质量失败只能阻止之后导出该频道。

## 7. 托管直通规则

### 7.1 三层入口

| 层级 | 字段 | 生效方式 |
| --- | --- | --- |
| 源默认 | `PlaylistSource.playback_mode` | 新建同步分组与频道时使用。已有分组与频道不变 |
| 分组 | `Group.mode` | 频道没有显式模式时继承。作用于手工与同步频道 |
| 频道 | `Channel.mode` | 显式优先于分组；`null` 表示继承分组 |

托管源三层都可以使用 `passthrough`。手工分组和手工频道的现有行为不变。

### 7.2 同步创建与更新

- 源 `playback_mode = passthrough` 时，新建频道写入 `mode = Some("passthrough")` 和 `mode_source = "sync:passthrough"`。
- 同一源新建分组时，分组模式写入 `passthrough`。
- 频道显式模式优先。管理员之后修改频道模式时写入 `mode_source = "manual"`，同步不覆盖。
- 源后续修改 `playback_mode` 只影响新建频道。存量频道保持原值。
- `playback_mode = auto` 的行为不变：按 URL 解析为 `dash` 或 `proxy`，不会解析为直通。
- 手动修改上游 URL、转为手工或固定频道时，现有规则继续写入 `manual`。

### 7.3 来源标记

`mode_source` 允许三种形状：

```text
sync:auto
sync:<模式>
manual
```

`<模式>` 包含 `passthrough`。新增允许值：

```text
sync:passthrough
```

自动重算只作用于 `sync:auto` 且源仍为 `auto` 的频道。`sync:passthrough` 不自动重算。

### 7.4 存量回填

回填入口与范围不变。符合以下条件的频道会按源默认回填：

- `source_id` 等于当前源。
- `mode` 为空。
- `sync_follow = true`。
- `mode_source != "manual"`。

源 `playback_mode = passthrough` 时，回填写入 `mode = "passthrough"` 与 `mode_source = "sync:passthrough"`。源为 `auto` 时，仍按 URL 解析为 `dash` 或 `proxy`。

### 7.5 加载修复

删除 `Config::normalize` 中「同步频道直通自动修复」分支。删除后：

- 同步频道显式 `passthrough` 保持原值。
- 直通分组中未设置模式的同步频道保持继承，有效模式为 `passthrough`。
- 未知模式仍按现有规则修复为分组默认、频道继承。

这是升级后的行为变化：旧配置中符合上述条件的频道不再被改写为 `proxy`、`redirect` 或源模式。管理员可以主动改回其他模式。

## 8. 校验与接口

### 8.1 配置校验

| 校验 | 当前 | 新行为 |
| --- | --- | --- |
| 频道模式值 | 必须在六种模式内；同步频道禁止 `passthrough` | 必须在六种模式内，不按来源拒绝 |
| 分组模式值 | 必须在六种模式内；直通分组不能含未设置模式的同步频道 | 必须在六种模式内，不限制同步频道 |
| 源 `playback_mode` | 七种值；托管源禁止 `passthrough` | 七种值，不按源模式拒绝 |
| 源保存接口 | 托管源 `playback_mode=passthrough` 返回 `400` | 接受保存 |

`valid_mode` 和错误文案保留。非法模式值仍返回 `400`。

### 8.2 面板读模型

`mode_summary` 只保留 `explicit`。删除以下字段：

- `unsafe_channels`
- `unsafe_manual`
- `unsafe_backfill`

这些字段只用于旧的「直通会绕过凭证」提示。改动后没有读者，也不在新契约中保留。

### 8.3 前端行为

- `modes.ts` 删除 `aggregateOnly` 标记与过滤。同步源、同步频道、批量修改都显示全部六种模式。
- `channelModeOptions` 始终提供「跟随分组」。直通分组里的同步频道也可以选择继承。
- 切换源模式为托管时，不再把 `playback_mode = passthrough` 自动改为 `auto`。
- 分组编辑弹窗、批量修改弹窗删除直通阻止与警告逻辑。
- 分组与频道表单保留现有事实提示。例如：直通不运行解析脚本；直通导出上游原始地址。提示不阻止保存。
- 「安全」页继续显示直通频道数量与上游地址暴露提示。文案改为事实说明，不再建议必须改成其他模式。

## 9. 数据模型与兼容

本次不新增配置字段。

| 字段 | 变化 |
| --- | --- |
| `PlaylistSource.playback_mode` | 托管源允许 `passthrough` |
| `Group.mode` | 允许与同步频道组合为直通 |
| `Channel.mode` | 同步频道允许 `passthrough` 与继承直通分组 |
| `Channel.extra.mode_source` | 新增允许值 `sync:passthrough` |
| `QualityCfg.probe_passthrough` | 保留字段，停止读取；注释标为已废弃 |

兼容规则：

- 旧配置包含 `probe_passthrough = false` 时，直通频道仍参与质量检测。
- 旧配置包含直通同步频道时，加载后保持原值。
- 旧配置包含 `mode_source = "sync:passthrough"` 时，可以作为有效标记加载。
- 没有新字段时按默认值加载。

## 10. 测试与验收

### 10.1 校验与模型

- 托管源 `playback_mode = passthrough` 通过校验。
- 同步频道显式 `passthrough` 通过校验。
- 直通分组包含未设置模式的同步频道时通过校验。
- 非法模式值仍被拒绝。
- 加载配置不再改写直通同步频道。
- `Config::normalize` 仍修复未知模式。
- `source_mode_marker("passthrough")` 返回 `sync:passthrough`。

### 10.2 同步

- 托管源 `playback_mode = passthrough` 新建频道时写入显式直通与 `sync:passthrough`。
- 新建同步分组模式为 `passthrough`。
- 后续同步不覆盖管理员设置的频道模式。
- 源从 `passthrough` 改为其他模式时，存量频道保持直通。
- 回填把符合条件的空模式同步频道写为直通。
- 回填跳过 `mode_source = "manual"` 与 `sync_follow = false` 的频道。

### 10.3 质量检测

- 质量开启且没有免检时，直通同步频道进入到期目标并执行探测。
- 直通手工频道在 `offline_on_fail = true` 时也进入检测；失败超过宽限后隐藏。
- 免检层对直通频道照常生效，包括源级、源分组、源频道、分组与频道。
- 源级免检时，直通同步频道不进入候选、不探测、不移出。
- `probe_passthrough = false` 不再跳过直通频道。
- 安全阀基数统计包含参与检测的同步直通频道。
- 同步直通频道探测失败时按现有规则移出；固定频道保留。
- 非直通频道的现有质量测试全部保持通过。

### 10.4 接口与前端

- 保存托管源 `playback_mode = passthrough` 返回成功。
- 同步频道设置或清空模式时继续写 `manual` 标记。
- 分组 `mode_summary` 不再返回旧的不安全计数字段。
- 源与频道下拉框显示直通选项。
- 批量修改模式允许把同步频道设为直通或跟随分组。
- 分组与频道保存不再因同步来源拒绝直通。

## 11. 文档更新

实现时同步更新：

- `docs/design/03-http-contract.md`：删除同步频道禁止直通的说明；更新 `mode_summary`。
- `docs/design/04-config-and-storage.md`：允许托管源 `playback_mode=passthrough`；标注 `probe_passthrough` 废弃；更新加载修复说明。
- `docs/design/11-subscription-sync.md`：`playback_mode` 列表、校验列表与新建频道模式表加入 `passthrough`。
- `docs/design/13-availability-and-speedtest.md`：删除 `probe_passthrough=false` 跳过规则；说明质量参与只看开关与免检。
- `docs/tests/02-panel-acceptance.md`：更新同步频道模式选项、直通分组提示与质量检测验收步骤。

## 12. 待实施确认

以下细节交给实施者按现有代码风格处理：

- 删除跳过逻辑后，旧测试中只验证「直通不检测」的断言改为验证「直通照常检测」。
- 前端提示文案按 `AGENTS.md` 的设计规范处理，不新增页面或组件。
- 是否在后续版本彻底删除 `probe_passthrough` 字段，留给以后的配置迁移决定。
