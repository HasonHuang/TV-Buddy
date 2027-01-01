//! 手工频道质量结果对账。
//!
//! 检测参与由 quality 三态链决定。失败处理只控制订阅隐藏。
//! 配置变更与启动水合共用本模块，保持结果表、内存状态与当前配置一致。

use std::collections::HashSet;

use rusqlite::{params, Transaction};

use crate::{
    config::model::{Channel, Config, Group, ProxyCfg},
    quality::{
        admission::{url_hash_hex, Candidate},
        engine::candidate_headers,
        gate::proxy_identity,
        identity::{encode_length_prefixed, sha256_hex},
        rules::manual_hide_allowed,
        worker::headers_digest,
    },
};

/// 对账副作用。内存清理与任务取消由调用方提交后执行。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconcile {
    pub forget: Vec<(String, String)>,
    pub cancel: Vec<(String, String)>,
}

fn locate<'a>(config: &'a Config, gid: &str, cid: &str) -> Option<(&'a Group, &'a Channel)> {
    let group = config.group(gid)?;
    let channel = group.channels.iter().find(|channel| channel.id == cid)?;
    Some((group, channel))
}

fn input_fingerprint(
    url: &str,
    script: &str,
    arg: &str,
    headers: &[(String, String)],
    proxy: Option<&ProxyCfg>,
) -> String {
    let headers = headers_digest(headers);
    let proxy = proxy_identity(proxy);
    let url_hash = url_hash_hex(url);
    let payload = encode_length_prefixed(&[
        b"tvb-manual-upstream-v1",
        url_hash.as_bytes(),
        script.as_bytes(),
        arg.as_bytes(),
        headers.as_bytes(),
        proxy.as_bytes(),
    ]);
    sha256_hex(&payload)
}

/// 影响手工频道探测的上游输入指纹。
///
/// 包含清理后的地址、解析脚本与参数、合并后的请求头、有效代理。
/// 不含描述后缀、解析脚本 TTL 与失败处理设置。
pub fn upstream_fingerprint(config: &Config, group: &Group, channel: &Channel) -> String {
    let setting = crate::resolver::Setting::from_channel(channel);
    let script = setting
        .as_ref()
        .map(|value| value.script.as_str())
        .unwrap_or("");
    let arg = setting
        .as_ref()
        .map(|value| value.arg.as_str())
        .unwrap_or("");
    input_fingerprint(
        &channel.url,
        script,
        arg,
        &candidate_headers(group, channel),
        config.proxy_for(&group.id, &channel.id),
    )
}

/// 按采样候选计算上游输入指纹。
///
/// 请求头与代理取候选快照，解析设置取当前配置。
pub fn sample_fingerprint(config: &Config, candidate: &Candidate) -> String {
    let setting = locate(config, &candidate.gid, &candidate.cid)
        .and_then(|(_, channel)| crate::resolver::Setting::from_channel(channel));
    let script = setting
        .as_ref()
        .map(|value| value.script.as_str())
        .unwrap_or("");
    let arg = setting
        .as_ref()
        .map(|value| value.arg.as_str())
        .unwrap_or("");
    input_fingerprint(
        &candidate.url,
        script,
        arg,
        &candidate.headers,
        candidate.proxy.as_ref(),
    )
}

/// 按频道 id 计算上游输入指纹。频道不存在时返回 `None`。
pub fn upstream_fingerprint_for(config: &Config, gid: &str, cid: &str) -> Option<String> {
    let (group, channel) = locate(config, gid, cid)?;
    Some(upstream_fingerprint(config, group, channel))
}

fn valid_hidden(action: &str, ok: bool, reason: &str) -> bool {
    action == "hidden" && !ok && !matches!(reason, "probe_error" | "unknown")
}

/// 在配置事务内对账手工结果。
///
/// 先对账结果表，再按配置计算内存清理集合与待取消的手工任务。
/// `old` 与 `new` 相同表示启动水合，不产生取消项。
pub fn reconcile_tx(
    tx: &Transaction<'_>,
    old: &Config,
    new: &Config,
    now: i64,
) -> anyhow::Result<Reconcile> {
    let mut forget: HashSet<(String, String)> = HashSet::new();
    let mut cancel: HashSet<(String, String)> = HashSet::new();

    // 结果表对账：清理失效行，归一化不允许隐藏的 hidden。
    let rows: Vec<(String, String, String, String, String, bool, String)> = {
        let mut statement = tx.prepare(
            "SELECT key, gid, cid, url_hash, action, ok, reason \
             FROM quality_results WHERE scope = 'manual'",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)? != 0,
                row.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in mapped {
            out.push(row?);
        }
        out
    };
    for (key, gid, cid, hash, action, ok, reason) in rows {
        let Some((new_group, new_channel)) =
            locate(new, &gid, &cid).filter(|(_, channel)| channel.source_id.is_empty())
        else {
            tx.execute(
                "DELETE FROM quality_results WHERE key = ?1",
                params![key.as_str()],
            )?;
            forget.insert((gid, cid));
            continue;
        };
        if crate::quality::exempt::channel(new, new_group, new_channel).is_some() {
            tx.execute(
                "DELETE FROM quality_results WHERE key = ?1",
                params![key.as_str()],
            )?;
            forget.insert((gid, cid));
            continue;
        }
        if hash != url_hash_hex(&new_channel.url) {
            tx.execute(
                "DELETE FROM quality_results WHERE key = ?1",
                params![key.as_str()],
            )?;
            forget.insert((gid, cid));
            continue;
        }
        let old_channel =
            locate(old, &gid, &cid).filter(|(_, channel)| channel.source_id.is_empty());
        let unchanged = old_channel.is_some_and(|(old_group, old_channel)| {
            url_hash_hex(&old_channel.url) == hash
                && upstream_fingerprint(old, old_group, old_channel)
                    == upstream_fingerprint(new, new_group, new_channel)
        });
        if !unchanged {
            tx.execute(
                "DELETE FROM quality_results WHERE key = ?1",
                params![key.as_str()],
            )?;
            forget.insert((gid, cid));
            continue;
        }
        let old_allowed = old_channel.is_some_and(|(group, channel)| {
            url_hash_hex(&channel.url) == hash && manual_hide_allowed(old, group, channel)
        });
        let new_allowed = manual_hide_allowed(new, new_group, new_channel);
        if action == "hidden" && !(old_allowed && new_allowed && valid_hidden(&action, ok, &reason))
        {
            tx.execute(
                "UPDATE quality_results \
                 SET action = 'kept', first_fail_at = NULL, updated_at_ms = ?2 \
                 WHERE key = ?1",
                params![key.as_str(), now.saturating_mul(1000)],
            )?;
            forget.insert((gid, cid));
        }
    }

    // 内存清理与任务取消：按旧/新配置的频道集合计算。
    let mut keys: HashSet<(String, String)> = HashSet::new();
    for config in [old, new] {
        for group in &config.groups {
            for channel in &group.channels {
                if channel.source_id.is_empty() {
                    keys.insert((group.id.clone(), channel.id.clone()));
                }
            }
        }
    }
    for key in keys {
        let (gid, cid) = key;
        let old_info = locate(old, &gid, &cid)
            .filter(|(_, channel)| channel.source_id.is_empty())
            .map(|(group, channel)| (group, channel, manual_hide_allowed(old, group, channel)));
        let new_info = locate(new, &gid, &cid)
            .filter(|(_, channel)| channel.source_id.is_empty())
            .map(|(group, channel)| (group, channel, manual_hide_allowed(new, group, channel)));
        let old_keep = old_info.as_ref().is_some_and(|(_, _, allowed)| *allowed);
        let new_keep = new_info.as_ref().is_some_and(|(_, _, allowed)| *allowed);
        let unchanged = match (&old_info, &new_info) {
            (Some((old_group, old_channel, _)), Some((new_group, new_channel, _))) => {
                upstream_fingerprint(old, old_group, old_channel)
                    == upstream_fingerprint(new, new_group, new_channel)
            }
            _ => false,
        };
        if !(unchanged && old_keep && new_keep) && (old_keep || new_keep) {
            forget.insert((gid.clone(), cid.clone()));
        }
        if old_info.is_some() && !unchanged {
            cancel.insert((gid, cid));
        }
    }

    let mut forget: Vec<_> = forget.into_iter().collect();
    forget.sort();
    let mut cancel: Vec<_> = cancel.into_iter().collect();
    cancel.sort();
    Ok(Reconcile { forget, cancel })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::model::{Channel, Group, QualityCfg},
        db,
        quality::{admission::url_hash_hex, store::QualityResult, store::QualityStore},
    };

    fn config(offline: bool, url: &str) -> Config {
        Config {
            quality: QualityCfg {
                enabled: true,
                ..QualityCfg::default()
            },
            groups: vec![Group {
                id: "g1".into(),
                offline_on_fail: offline,
                channels: vec![Channel {
                    id: "c1".into(),
                    name: "频道".into(),
                    url: url.into(),
                    ..Channel::default()
                }],
                ..Group::default()
            }],
            ..Config::default()
        }
    }

    fn hidden(url: &str) -> QualityResult {
        QualityResult {
            key: "channel:g1/c1".into(),
            scope: "manual".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            url_hash: url_hash_hex(url),
            action: "hidden".into(),
            reason: "unreachable".into(),
            ok: false,
            first_fail_at: Some(10),
            checked_at: 20,
            measured_at: 20,
            ..QualityResult::default()
        }
    }

    fn reconcile(
        name: &str,
        old: &Config,
        new: &Config,
    ) -> (Reconcile, QualityStore, QualityResult) {
        let dir = std::env::temp_dir().join(format!("tvb-manual-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store.upsert(&hidden("http://up/a.m3u8")).unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, old, new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        let row = store.get("channel:g1/c1").unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (out, store, row)
    }

    #[test]
    fn hidden_stays_when_old_and_new_allow_hide() {
        let old = config(true, "http://up/a.m3u8");
        let new = old.clone();
        let dir = std::env::temp_dir().join(format!("tvb-manual-keep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store.upsert(&hidden("http://up/a.m3u8")).unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, &old, &new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        assert!(out.forget.is_empty());
        assert!(out.cancel.is_empty());
        assert_eq!(
            store.get("channel:g1/c1").unwrap().unwrap().action,
            "hidden"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn turning_off_hide_normalizes_to_kept() {
        let old = config(true, "http://up/a.m3u8");
        let new = config(false, "http://up/a.m3u8");
        let (out, _store, row) = reconcile("off", &old, &new);
        assert_eq!(out.forget, vec![("g1".into(), "c1".into())]);
        assert_eq!(row.action, "kept");
        assert_eq!(row.first_fail_at, None);
        assert!(!row.ok);
    }

    #[test]
    fn description_suffix_change_keeps_hidden_and_task() {
        let old = config(true, "http://up/a.m3u8$高清");
        let new = config(true, "http://up/a.m3u8$超清");
        let dir = std::env::temp_dir().join(format!("tvb-manual-desc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store.upsert(&hidden("http://up/a.m3u8$高清")).unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, &old, &new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        assert!(out.forget.is_empty());
        assert!(out.cancel.is_empty());
        assert_eq!(
            store.get("channel:g1/c1").unwrap().unwrap().action,
            "hidden"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn url_change_deletes_result_and_cancels_task() {
        let old = config(true, "http://up/a.m3u8");
        let new = config(true, "http://up/b.m3u8");
        let dir = std::env::temp_dir().join(format!("tvb-manual-url-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store.upsert(&hidden("http://up/a.m3u8")).unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, &old, &new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        assert_eq!(out.forget, vec![("g1".into(), "c1".into())]);
        assert_eq!(out.cancel, vec![("g1".into(), "c1".into())]);
        assert!(store.get("channel:g1/c1").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn previously_disallowed_hidden_is_not_revived() {
        let old = config(false, "http://up/a.m3u8");
        let new = config(true, "http://up/a.m3u8");
        let (out, _store, row) = reconcile("revive", &old, &new);
        assert_eq!(out.forget, vec![("g1".into(), "c1".into())]);
        assert_eq!(row.action, "kept");
    }

    #[test]
    fn fingerprint_tracks_probe_inputs_and_ignores_ttl_and_description() {
        let base = config(true, "http://up/a.m3u8");
        let group = &base.groups[0];
        let channel = &group.channels[0];
        let original = upstream_fingerprint(&base, group, channel);

        let mut described = base.clone();
        described.groups[0].channels[0].url = "http://up/a.m3u8$高清".into();
        let group = &described.groups[0];
        assert_eq!(
            original,
            upstream_fingerprint(&described, group, &group.channels[0])
        );

        let mut ttl = base.clone();
        ttl.groups[0].channels[0]
            .extra
            .insert("resolver_script".into(), serde_json::json!("resolve.py"));
        ttl.groups[0].channels[0]
            .extra
            .insert("resolver_arg".into(), serde_json::json!("a"));
        ttl.groups[0].channels[0]
            .extra
            .insert("resolver_ttl".into(), serde_json::json!(30));
        let group = &ttl.groups[0];
        let with_resolver = upstream_fingerprint(&ttl, group, &group.channels[0]);
        assert_ne!(original, with_resolver);
        ttl.groups[0].channels[0]
            .extra
            .insert("resolver_ttl".into(), serde_json::json!(60));
        let group = &ttl.groups[0];
        assert_eq!(
            with_resolver,
            upstream_fingerprint(&ttl, group, &group.channels[0])
        );

        let mut headers = base.clone();
        headers.groups[0].channels[0].headers =
            vec![serde_json::json!({ "name": "X-Test", "value": "1" })];
        let group = &headers.groups[0];
        assert_ne!(
            original,
            upstream_fingerprint(&headers, group, &group.channels[0])
        );

        let mut group_headers = base.clone();
        group_headers.groups[0].headers =
            vec![serde_json::json!({ "name": "Referer", "value": "http://ref/" })];
        let group = &group_headers.groups[0];
        assert_ne!(
            original,
            upstream_fingerprint(&group_headers, group, &group.channels[0])
        );

        let mut proxy = base.clone();
        proxy.groups[0].proxy = Some(crate::config::model::ProxyCfg {
            addr: "127.0.0.1:8080".into(),
            ..crate::config::model::ProxyCfg::default()
        });
        let group = &proxy.groups[0];
        assert_ne!(
            original,
            upstream_fingerprint(&proxy, group, &group.channels[0])
        );
    }

    #[test]
    fn resolver_ttl_change_keeps_hidden_and_task() {
        let base = config(true, "http://up/a.m3u8");
        let mut old = base.clone();
        old.groups[0].channels[0]
            .extra
            .insert("resolver_script".into(), serde_json::json!("resolve.py"));
        old.groups[0].channels[0]
            .extra
            .insert("resolver_arg".into(), serde_json::json!("a"));
        old.groups[0].channels[0]
            .extra
            .insert("resolver_ttl".into(), serde_json::json!(30));
        let mut new = old.clone();
        new.groups[0].channels[0]
            .extra
            .insert("resolver_ttl".into(), serde_json::json!(60));
        let dir = std::env::temp_dir().join(format!("tvb-manual-ttl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store.upsert(&hidden("http://up/a.m3u8")).unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, &old, &new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        assert!(out.forget.is_empty());
        assert!(out.cancel.is_empty());
        assert_eq!(
            store.get("channel:g1/c1").unwrap().unwrap().action,
            "hidden"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn headers_change_deletes_hidden_and_cancels_task() {
        let old = config(true, "http://up/a.m3u8");
        let mut new = old.clone();
        new.groups[0].channels[0].headers =
            vec![serde_json::json!({ "name": "X-Test", "value": "1" })];
        let dir = std::env::temp_dir().join(format!("tvb-manual-header-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store.upsert(&hidden("http://up/a.m3u8")).unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, &old, &new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        assert_eq!(out.forget, vec![("g1".into(), "c1".into())]);
        assert_eq!(out.cancel, vec![("g1".into(), "c1".into())]);
        assert!(store.get("channel:g1/c1").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn explicit_exempt_channel_deletes_kept_result() {
        let old = config(true, "http://up/a.m3u8");
        let mut new = old.clone();
        new.groups[0].channels[0].quality = Some(crate::config::model::QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
        let dir = std::env::temp_dir().join(format!("tvb-manual-exempt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store
            .upsert(&QualityResult {
                key: "channel:g1/c1".into(),
                scope: "manual".into(),
                gid: "g1".into(),
                cid: "c1".into(),
                url_hash: url_hash_hex("http://up/a.m3u8"),
                action: "kept".into(),
                reason: "unreachable".into(),
                ok: false,
                first_fail_at: Some(10),
                checked_at: 20,
                measured_at: 20,
                ..QualityResult::default()
            })
            .unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, &old, &new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        assert_eq!(out.forget, vec![("g1".into(), "c1".into())]);
        assert!(store.get("channel:g1/c1").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deleted_channel_removes_result() {
        let old = config(true, "http://up/a.m3u8");
        let mut new = config(true, "http://up/a.m3u8");
        new.groups[0].channels.clear();
        let dir = std::env::temp_dir().join(format!("tvb-manual-del-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
        let store = QualityStore::new(conn.clone());
        store.upsert(&hidden("http://up/a.m3u8")).unwrap();
        let mut guard = conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = guard.transaction().expect("开启事务");
        let out = reconcile_tx(&tx, &old, &new, 100).unwrap();
        tx.commit().expect("提交");
        drop(guard);
        assert_eq!(out.forget, vec![("g1".into(), "c1".into())]);
        assert_eq!(out.cancel, vec![("g1".into(), "c1".into())]);
        assert!(store.get("channel:g1/c1").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
