# 托管订阅直通与质量检测统一实施计划

> **给自动执行代理：** 必须使用子技能 `superpowers:subagent-driven-development`（推荐）或 `superpowers:executing-plans`，按任务逐项执行本计划。步骤使用 `- [ ]` 复选框跟踪。

**目标：** 托管订阅源支持直通；质量检测不再按工作模式跳过频道，直通频道与其他频道使用同一套质量开关与免检规则。

**架构：** 删除「同步来源禁止直通」的校验、加载修复、前端限制，以及「直通按模式跳过质量检测」的三处判断。保留现有 `mode_source` 标记，新增 `sync:passthrough`。`quality.probe_passthrough` 保留字段但停止读取。

**技术栈：** Rust（axum、serde、SQLite）、React 18 + Vite、自绘 UI 组件。

**规格：** `docs/superpowers/specs/2026-12-27-sync-passthrough-and-quality-design.md`

## 全局约束

- 模式值只有六种：`proxy`、`remux`、`dash`、`redirect`、`rewrite`、`passthrough`。
- 频道缺省模式表示继承分组。不要写 `"inherit"` 字符串。
- `mode_source` 允许 `sync:auto`、`sync:<模式>`、`manual`。本次新增 `sync:passthrough`。
- 质量参与只看 `quality.enabled` 与免检层，不看工作模式。
- `quality.probe_passthrough` 保留字段，不再读取。
- 不新增 Rust 或前端依赖。
- 注释与文档使用中文。错误与提示文案遵循 `AGENTS.md`。
- 提交信息沿用仓库的 Conventional Commits 风格。

## 审查重点

- 源默认直通但频道已有显式模式：后续同步不改写频道模式。见任务 2。
- 直通分组中的同步频道没有显式模式：加载、保存、同步后都保持继承，不再被改写。见任务 1、任务 2。
- 直通频道命中各级免检：不探测、不隐藏、不移出；没有免检时进入探测。见任务 3。
- 手工直通频道开启 `offline_on_fail` 时失败会隐藏；关闭时仍由 `ManualOffline` 免检。见任务 3。（已被 2027-01 解耦变更取代：失败处理不再影响检测参与）
- 旧配置 `probe_passthrough=false` 仍探测直通频道；`mode_summary` 不再返回旧字段。见任务 3、任务 4。

---

## 文件结构

| 文件 | 职责 |
| --- | --- |
| `src/config/model.rs` | `source_mode_marker`、`Config::normalize`、`probe_passthrough` 注释 |
| `src/config.rs` | 配置校验 |
| `src/http/routes/playlist.rs` | 保存源接口校验 |
| `src/subscription.rs` | 同步创建、回填与模式来源测试 |
| `src/quality/engine.rs` | 到期目标、安全阀基数 |
| `src/playlist.rs` | 手工频道失败隐藏 |
| `src/quality/schedule.rs` | 工作项构建测试 |
| `src/http/routes/channels.rs` | 分组读模型 `mode_summary` |
| `frontend/src/modes.ts` | 模式选项 |
| `frontend/src/source/workspace.tsx` | 源默认模式选择与切换 |
| `frontend/src/groups.tsx` | 分组/频道表单与批量修改 |
| `frontend/src/ops.tsx` | 安全页直通提示文案 |
| `tests/http_contract.rs` | 接口契约测试 |
| `docs/design/*`、`docs/tests/*` | 设计与验收文档 |

---

### Task 1: 开放后端校验与加载兼容

**文件：**
- Modify: `src/config/model.rs`
- Modify: `src/config.rs`
- Modify: `src/http/routes/playlist.rs`
- Test: 上述 Rust 文件内的 `#[cfg(test)]` 模块
- Test: `tests/http_contract.rs`

**接口：**
- `Config::normalize` 不再修改同步频道的直通模式。
- `validate_channel_mode`、`validate_group_mode`、`validate_playlist` 接受托管源与同步频道的 `passthrough`。
- 产出：`PlaylistSource` 保存接口接受 `playback_mode = "passthrough"`。

- [ ] **步骤 1: 修改加载修复测试**

在 `src/config/model.rs` 测试模块，把两个修复测试改为保留测试：

```rust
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
```

- [ ] **步骤 2: 修改配置校验测试**

在 `src/config.rs` 测试模块替换三个拒绝测试：

```rust
#[test]
fn validate_allows_sync_channel_passthrough() {
    let config = group_with_channel("proxy", Some("passthrough"), "s1");
    validate(&config).expect("同步频道允许直通");
}

#[test]
fn validate_allows_passthrough_group_with_unset_sync_channel() {
    let config = group_with_channel("passthrough", None, "s1");
    validate(&config).expect("直通分组允许继承的同步频道");
}

#[test]
fn sync_source_allows_passthrough() {
    let mut source = source("sync");
    source.playback_mode = "passthrough".into();
    validate(&config_with_source(source)).expect("托管源允许直通");
}
```

- [ ] **步骤 3: 修改接口契约测试并新增源保存测试**

在 `tests/http_contract.rs` 把 `invalid_and_sync_passthrough_modes_are_rejected` 改为：

```rust
#[tokio::test]
async fn invalid_channel_mode_is_rejected_and_sync_passthrough_is_allowed() {
    let fixture = fixture_with_extra(
        r#"{
            "playlist": {"sources": [{"id":"s1","name":"源","url":"http://up/a.m3u","mode":"sync","playback_mode":"redirect"}]},
            "groups": [{"id":"sg","name":"同步组","mode":"proxy","access":"public","channels":[
                {"id":"c1","name":"同步频道","url":"http://up/c1.m3u8","source_id":"s1","sync_follow":true}
            ]}]
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let put = |path: &str, body: serde_json::Value| {
        fixture
            .client
            .put(format!("{}{path}", fixture.base))
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };

    let response = put("/api/panel/groups/sg/channels/c1", json!({ "mode": "magic" }))
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = put("/api/panel/groups/sg/channels/c1", json!({ "mode": "passthrough" }))
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let response = put("/api/panel/groups/sg", json!({ "mode": "passthrough" }))
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);

    let response = put("/api/panel/groups/sg/channels/c1", json!({ "mode": null }))
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK, "允许继承直通分组");
}
```

在同一文件新增源保存测试：

```rust
#[tokio::test]
async fn sync_source_accepts_passthrough_playback_mode() {
    let fixture = fixture().await;
    let session = login(&fixture).await;
    let auth = format!("Bearer {session}");
    let source = json!({
        "id": "s-pass",
        "name": "直通源",
        "url": "http://up/a.m3u",
        "mode": "sync",
        "playback_mode": "passthrough"
    });
    let response = fixture
        .client
        .post(format!("{}/api/panel/playlist/sources", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(source.to_string())
        .send()
        .await
        .expect("创建源");
    assert_eq!(response.status(), StatusCode::OK);
}
```

把 `put_config_rejects_unsafe_repair_with_400` 改为期待成功：

```rust
#[tokio::test]
async fn put_config_accepts_sync_channel_in_passthrough_group() {
    // 保留原测试的准备代码。
    // 只把请求后的断言改为：
    let response = fixture
        .client
        .put(format!("{}/api/panel/config", fixture.base))
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(config.to_string())
        .send()
        .await
        .expect("保存配置");
    assert_eq!(response.status(), StatusCode::OK);
}
```

- [ ] **步骤 4: 运行测试确认失败**

Run: `cargo test config::model::tests::normalize_keeps config::tests::sync_source_allows_passthrough -- --nocapture`
Run: `cargo test --test http_contract sync_source_accepts_passthrough_playback_mode -- --nocapture`

预期：测试失败。旧代码仍拒绝直通，并在加载时改写频道。

- [ ] **步骤 5: 实现后端放开**

1. `src/config/model.rs`：
   - 删除 `Config::normalize` 中从 `let source_modes = ...` 到修复循环结束的整段直通修复逻辑。
   - `QualityCfg.probe_passthrough` 注释标为：`/// 已废弃；保留字段以兼容旧配置。质量参与只看全局开关与免检。`
2. `src/config.rs`：
   - `validate_channel_mode` 只保留 `valid_mode` 检查。
   - `validate_group_mode` 只保留 `valid_mode` 检查。
   - `validate_playlist` 的 `playback_mode` 允许值加入 `"passthrough"`，删除同步源拒绝分支。
3. `src/http/routes/playlist.rs`：
   - 删除 `normalize_source` 中 `source.mode == "sync" && source.playback_mode == "passthrough"` 的拒绝分支。

- [ ] **步骤 6: 运行测试确认通过**

Run: `cargo test config::model::tests::normalize -- --nocapture`
Run: `cargo test config::tests -- --nocapture`
Run: `cargo test --test http_contract invalid_channel_mode_is_rejected_and_sync_passthrough_is_allowed -- --nocapture`
Run: `cargo test --test http_contract sync_source_accepts_passthrough_playback_mode -- --nocapture`
Run: `cargo test --test http_contract put_config_accepts_sync_channel_in_passthrough_group -- --nocapture`

预期：全部通过。

- [ ] **步骤 7: 提交**

```bash
git add src/config/model.rs src/config.rs src/http/routes/playlist.rs tests/http_contract.rs
git commit -m "feat(subs): 允许托管订阅与同步频道使用直通"
```

---

### Task 2: 同步默认、回填与来源标记支持直通

**文件：**
- Modify: `src/config/model.rs`
- Test: `src/config/model.rs` 内的 `#[cfg(test)]`
- Test: `src/subscription.rs` 内的 `#[cfg(test)]`

**接口：**
- `pub fn source_mode_marker(source_mode: &str) -> String` 对 `"passthrough"` 返回 `"sync:passthrough"`。
- 回填 `backfill_modes` 对直通源写入 `mode = Some("passthrough")` 与 `mode_source = "sync:passthrough"`。

- [ ] **步骤 1: 写来源标记与同步失败测试**

在 `src/config/model.rs` 测试模块新增：

```rust
#[test]
fn source_mode_marker_accepts_passthrough() {
    assert_eq!(source_mode_marker("passthrough"), "sync:passthrough");
}
```

在 `src/subscription.rs` 测试模块新增：

```rust
#[test]
fn sync_creates_passthrough_channel_and_group() {
    let mut config = config_with_source();
    let mut source = source();
    source.playback_mode = "passthrough".into();
    let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
    run(&mut config, &source, &entries);

    assert_eq!(config.groups[0].mode, "passthrough");
    let channel = &config.groups[0].channels[0];
    assert_eq!(channel.mode.as_deref(), Some("passthrough"));
    assert_eq!(channel.mode_source(), "sync:passthrough");
}

#[test]
fn passthrough_source_does_not_rewrite_existing_channel_mode() {
    let mut config = config_with_source();
    let mut source = source();
    run(
        &mut config,
        &source,
        &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
    );
    assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("proxy"));

    source.playback_mode = "passthrough".into();
    run(
        &mut config,
        &source,
        &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
    );
    let channel = &config.groups[0].channels[0];
    assert_eq!(channel.mode.as_deref(), Some("proxy"));
    assert_eq!(channel.mode_source(), "sync:auto");
}

#[test]
fn backfill_passthrough_stamps_unset_channels() {
    let mut config = config_with_source();
    let mut source = source();
    source.playback_mode = "passthrough".into();
    config.playlist.sources = vec![source];
    config.groups.push(Group {
        id: "g".into(),
        mode: "rewrite".into(),
        channels: vec![Channel {
            id: "unset".into(),
            url: "http://up/a.m3u8".into(),
            source_id: "s1".into(),
            sync_follow: true,
            ..Channel::default()
        }],
        ..Group::default()
    });

    let (updated, modes) = backfill_modes(&mut config, "s1");

    assert_eq!(updated, 1);
    assert_eq!(modes.get("passthrough"), Some(&1));
    let channel = &config.groups[0].channels[0];
    assert_eq!(channel.mode.as_deref(), Some("passthrough"));
    assert_eq!(channel.mode_source(), "sync:passthrough");
}
```

- [ ] **步骤 2: 运行测试确认失败**

Run: `cargo test config::model::tests::source_mode_marker_accepts_passthrough -- --nocapture`
Run: `cargo test subscription::tests::sync_creates_passthrough_channel_and_group subscription::tests::backfill_passthrough_stamps_unset_channels -- --nocapture`

预期：`source_mode_marker` 返回 `manual`；同步创建频道标记为 `manual`；回填标记也不是 `sync:passthrough`。

- [ ] **步骤 3: 实现来源标记**

在 `src/config/model.rs` 的 `source_mode_marker` 中，把显式模式列表加入 `"passthrough"`：

```rust
value if matches!(
    value,
    "proxy" | "remux" | "dash" | "redirect" | "rewrite" | "passthrough"
) => format!("sync:{value}"),
```

- [ ] **步骤 4: 运行测试确认通过**

Run: `cargo test config::model::tests::source_mode_marker_accepts_passthrough -- --nocapture`
Run: `cargo test subscription::tests::sync_creates_passthrough_channel_and_group subscription::tests::passthrough_source_does_not_rewrite_existing_channel_mode subscription::tests::backfill_passthrough_stamps_unset_channels -- --nocapture`

预期：全部通过。

- [ ] **步骤 5: 提交**

```bash
git add src/config/model.rs src/subscription.rs
git commit -m "feat(subs): 同步与回填写入 sync:passthrough 标记"
```

---

### Task 3: 质量检测统一，不再按模式跳过

**文件：**
- Modify: `src/quality/engine.rs`
- Modify: `src/playlist.rs`
- Test: `src/quality/engine.rs`、`src/playlist.rs` 内的 `#[cfg(test)]`
- Test: `src/quality/schedule.rs` 内的 `#[cfg(test)]`

**接口：**
- `due_targets` 不再判断 `group.effective_mode(channel) == "passthrough"`。
- `guard_base_channels` 统计所有参与检测且跟随来源的同步频道。
- `manual_hidden` 不再判断 `passthrough`。

- [ ] **步骤 1: 修改安全阀与到期目标测试**

在 `src/quality/engine.rs` 测试模块，把 `guard_base_channels_uses_channel_effective_mode` 的断言改为：

```rust
assert_eq!(guard_base_channels(&config, &RunScope::All), 2);
```

新增到期目标与源级免检测试：

```rust
#[test]
fn due_targets_includes_passthrough_and_respects_source_exemption() {
    let dir = std::env::temp_dir().join(format!("tvb-engine-{}", uuid::Uuid::new_v4()));
    let conn = crate::db::connect(&dir.join("tvb.db")).expect("db");
    let store = QualityStore::new(conn.clone());
    let tasks = TaskStore::new(conn);
    let mut config = config_with_sync_channel();
    config.quality.probe_passthrough = false;
    config.groups[0].mode = "passthrough".into();

    let due = due_targets(
        &config,
        &store,
        &tasks,
        &RunScope::All,
        100,
        0,
        false,
        false,
        &ProbeSignature::from_config(&config, false),
    )
    .expect("到期目标")
    .items;
    assert_eq!(due.len(), 1, "直通同步频道必须进入质量检测");
    assert_eq!(due[0].cid, "c");

    config.playlist.sources[0].quality =
        Some(crate::config::model::QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
    let due = due_targets(
        &config,
        &store,
        &tasks,
        &RunScope::All,
        100,
        0,
        false,
        false,
        &ProbeSignature::from_config(&config, false),
    )
    .expect("到期目标")
    .items;
    assert!(due.is_empty(), "源级免检必须跳过直通频道");
    let _ = std::fs::remove_dir_all(dir);
}
```

- [ ] **步骤 2: 修改订阅清单隐藏测试**

在 `src/playlist.rs` 测试模块，把 `passthrough_without_probe_stays_visible` 改为：

```rust
#[test]
fn passthrough_manual_channel_failure_is_hidden() {
    let mut config = config_with(vec![group("g1", "public", "passthrough")]);
    config.quality.enabled = true;
    config.groups[0].offline_on_fail = true;
    let now = crate::schedule::now_epoch();
    let state = quality_with(Reason::Unreachable, now, Some(now - 3600));
    let body = render_user(
        &config,
        &admin(),
        "http://host",
        "tok",
        Some(&Health::new()),
        Some(&state),
    );
    assert!(!body.contains("C1"), "直通频道失败后应隐藏: {body}");
}
```

- [ ] **步骤 3: 修改工作项测试**

在 `src/quality/schedule.rs` 的 `build_detect_work_filters_and_skips_pending_url_change_old_channels` 中，把直通手动频道的断言改为：

```rust
let pass_work = all_slots
    .get(&SlotKey::ManualChannel {
        gid: "g_pass".into(),
        cid: "m_pass".into(),
    })
    .map_or(0, Vec::len);
assert_eq!(pass_work, 1, "直通手动频道必须产生工作项");
```

- [ ] **步骤 4: 运行测试确认失败**

Run: `cargo test quality::engine::tests::due_targets_includes_passthrough_and_respects_source_exemption -- --nocapture`
Run: `cargo test quality::engine::tests::guard_base_channels_uses_channel_effective_mode -- --nocapture`
Run: `cargo test playlist::tests::passthrough_manual_channel_failure_is_hidden -- --nocapture`
Run: `cargo test quality::schedule::tests::build_detect_work_filters_and_skips_pending_url_change_old_channels -- --nocapture`

预期：这些测试失败。旧代码在 `probe_passthrough=false` 时跳过直通频道。

- [ ] **步骤 5: 删除三处模式跳过**

1. `src/quality/engine.rs` 的 `due_targets`：删除
   ```rust
   if group.effective_mode(channel) == "passthrough" && !config.quality.probe_passthrough {
       continue;
   }
   ```
2. `src/quality/engine.rs` 的 `guard_base_channels`：删除 `.filter(move |channel| group.effective_mode(channel) != "passthrough" || config.quality.probe_passthrough)`。
3. `src/playlist.rs` 的 `manual_hidden`：删除
   ```rust
   if group.effective_mode(channel) == "passthrough" && !config.quality.probe_passthrough {
       return false;
   }
   ```

不要修改免检层、规则判定或同步失败移出逻辑。

- [ ] **步骤 6: 运行测试确认通过**

Run: `cargo test quality::engine::tests -- --nocapture`
Run: `cargo test playlist::tests -- --nocapture`
Run: `cargo test quality::schedule::tests::build_detect_work_filters_and_skips_pending_url_change_old_channels -- --nocapture`

预期：全部通过。

- [ ] **步骤 7: 提交**

```bash
git add src/quality/engine.rs src/playlist.rs src/quality/schedule.rs
git commit -m "fix(quality): 直通频道统一参与质量检测"
```

---

### Task 4: 面板读模型与前端放开直通

**文件：**
- Modify: `src/http/routes/channels.rs`
- Test: `tests/http_contract.rs`
- Modify: `frontend/src/modes.ts`
- Modify: `frontend/src/source/workspace.tsx`
- Modify: `frontend/src/groups.tsx`
- Modify: `frontend/src/ops.tsx`

**接口：**
- `mode_summary` 只返回 `{ "explicit": number }`。
- `frontend/src/modes.ts` 删除 `aggregateOnly` 与 `syncModeOptions`。
- `channelModeOptions(groupMode: string): ModeOption[]` 始终包含「跟随分组」。

- [ ] **步骤 1: 写读模型契约测试**

在 `tests/http_contract.rs` 新增：

```rust
#[tokio::test]
async fn groups_mode_summary_only_reports_explicit_count() {
    let fixture = fixture_with_extra(
        r#"{
            "groups": [{
                "id": "g",
                "name": "G",
                "mode": "proxy",
                "access": "public",
                "channels": [
                    {"id": "c1", "name": "C1", "url": "http://up/1.m3u8"},
                    {"id": "c2", "name": "C2", "url": "http://up/2.m3u8", "mode": "redirect"}
                ]
            }]
        }"#,
    )
    .await;
    let session = login(&fixture).await;
    let body: serde_json::Value = fixture
        .client
        .get(format!("{}/api/panel/groups", fixture.base))
        .header("authorization", format!("Bearer {session}"))
        .send()
        .await
        .expect("请求")
        .json()
        .await
        .expect("JSON");
    let summary = &body["items"][0]["mode_summary"];
    assert_eq!(summary["explicit"], 1);
    assert!(summary.get("unsafe_channels").is_none());
    assert!(summary.get("unsafe_manual").is_none());
    assert!(summary.get("unsafe_backfill").is_none());
}
```

- [ ] **步骤 2: 运行测试确认失败**

Run: `cargo test --test http_contract groups_mode_summary_only_reports_explicit_count -- --nocapture`

预期：失败。当前返回三个 `unsafe_*` 字段。

- [ ] **步骤 3: 修改读模型**

在 `src/http/routes/channels.rs` 的 `mode_summary_json` 中删除 `unsafe_count`、`unsafe_manual` 计算，只返回：

```rust
json!({ "explicit": explicit })
```

- [ ] **步骤 4: 修改前端模式选项**

1. `frontend/src/modes.ts`：
   - 删除 `Mode` 的 `aggregateOnly` 字段与 `passthrough` 项上的 `aggregateOnly: true`。
   - 删除 `syncModeOptions`。
   - `channelModeOptions` 改为：
     ```ts
     export function channelModeOptions(groupMode: string): ModeOption[] {
       return [
         {
           value: '',
           label: `跟随分组（${modeText(groupMode)}）`,
           desc: '使用分组的工作模式。',
         },
         ...modeOptions(),
       ];
     }
     ```
2. `frontend/src/source/workspace.tsx`：
   - 导入从 `syncModeOptions` 改为 `modeOptions`。
   - `modePatch` 只返回 `{ mode: next }`，删除切换托管时把 `passthrough` 重置为 `auto` 的逻辑。
   - 「新分组与频道默认」下拉框展开 `...modeOptions()`。
3. `frontend/src/groups.tsx`：
   - 删除 `syncModeOptions` 导入。
   - 删除 `batchChannelItems`、`batchChannelHasSync`、`batchUnsafeGroups`、`batchGroupPassthroughBlocked`。
   - `batchChannelOptions` 始终展开 `...modeOptions()`。
   - 频道表单调用 `channelModeOptions(groupMode)`，删除「直通分组中隐藏跟随分组」的参数。
   - 删除分组弹窗中基于 `unsafeChannels` / `unsafeManual` / `unsafeBackfill` 的警告块。
   - 删除批量修改弹窗中两条与同步频道直通有关的阻止/提示块。
   - `Group.mode_summary` 类型只保留 `explicit: number`。
4. `frontend/src/ops.tsx`：
   - 安全页直通提示改为事实说明：
     `有 N 个频道使用「原样直通」（…）。订阅清单会直接给出上游地址，不带播放凭证。改动或停用频道只影响之后的清单。`

- [ ] **步骤 5: 运行检查**

Run: `cargo test --test http_contract groups_mode_summary_only_reports_explicit_count -- --nocapture`
Run: `cd frontend && npm test`
Run: `cd frontend && npm run build`

预期：契约测试通过；前端测试与构建通过。

- [ ] **步骤 6: 提交**

```bash
git add src/http/routes/channels.rs tests/http_contract.rs frontend/src/modes.ts frontend/src/source/workspace.tsx frontend/src/groups.tsx frontend/src/ops.tsx
git commit -m "feat(ui): 托管源与同步频道开放直通选项"
```

---

### Task 5: 更新设计文档与整体回归

**文件：**
- Modify: `docs/design/03-http-contract.md`
- Modify: `docs/design/04-config-and-storage.md`
- Modify: `docs/design/11-subscription-sync.md`
- Modify: `docs/design/13-availability-and-speedtest.md`
- Modify: `docs/tests/02-panel-acceptance.md`

- [ ] **步骤 1: 更新设计文档**

1. `docs/design/03-http-contract.md`：
   - 删除「同步频道的有效模式不能是 `passthrough`」说明，改为同步频道与其他频道使用同一模式规则。
   - `mode_summary` 只保留 `explicit`。
2. `docs/design/04-config-and-storage.md`：
   - `playback_mode` 含义改为 `auto / proxy / remux / dash / redirect / rewrite / passthrough`，删除托管源禁止说明。
   - 删除「同步频道的有效模式不能是 `passthrough`」。
   - 说明加载时不再改写直通同步频道；`probe_passthrough` 已废弃。
3. `docs/design/11-subscription-sync.md`：
   - `playback_mode` 列表加入 `passthrough`，删除托管源禁止说明。
   - 新建频道模式表加入 `passthrough` → `passthrough`，来源标记为 `sync:passthrough`。
   - 校验说明改为托管源允许直通。
4. `docs/design/13-availability-and-speedtest.md`：
   - `probe_passthrough` 字段改为已废弃、不再生效。
   - 删除订阅隐藏与调度轮次中「直通跳过」的条件，说明质量参与只看开关与免检。
5. `docs/tests/02-panel-acceptance.md`：
   - 更新「同步频道的模式选项没有 `passthrough`」与「直通分组里的同步频道没有跟随分组」两条验收。
   - 新验收：托管源默认模式、频道模式与批量修改都可选择直通；直通频道开启质量且不免检时进入检测。

- [ ] **步骤 2: 运行整体验证**

Run: `cargo test`
Run: `cd frontend && npm test`
Run: `cd frontend && npm run build`

预期：全部通过。

- [ ] **步骤 3: 检查残留引用**

Run: `grep -rn "probe_passthrough" src frontend/src`
Run: `grep -rn "unsafe_channels\\|unsafe_manual\\|unsafe_backfill\\|aggregateOnly\\|syncModeOptions" src frontend/src`

预期：`src` 中只剩 `QualityCfg` 字段定义、默认值与兼容注释；`frontend/src` 无输出。

- [ ] **步骤 4: 提交**

```bash
git add docs/design docs/tests
git commit -m "docs: 更新直通与质量检测说明"
```
