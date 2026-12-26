//! 预览目标解析：把频道或上游地址转成取数上下文。

use std::{collections::BTreeMap, sync::Arc};

use serde::Deserialize;
use url::Url;

use crate::{
    config::{
        model::{Channel, Group, ProxyCfg},
        Config,
    },
    state::AppState,
};

/// 面板提交的预览目标。
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionTarget {
    Channel {
        gid: String,
        cid: String,
    },
    Url {
        url: String,
        #[serde(default)]
        source_id: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

/// 解析后的上游取数上下文。
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub proxy: Option<ProxyCfg>,
}

/// 目标解析失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    BadRequest(&'static str, String),
    NotFound(String),
    Archived,
}

impl ResolveError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::BadRequest(reason, _) => reason,
            Self::NotFound(_) => "not_found",
            Self::Archived => "archived",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::BadRequest(_, message) => message.clone(),
            Self::NotFound(message) => message.clone(),
            Self::Archived => "归档分组已停播".to_string(),
        }
    }
}

/// 解析会话目标，得到上游地址、请求头与代理。
pub async fn resolve_target(
    state: &Arc<AppState>,
    target: &SessionTarget,
) -> Result<ResolvedTarget, ResolveError> {
    match target {
        SessionTarget::Channel { gid, cid } => {
            let config = state.snapshot();
            let (_group, channel) = resolve_channel_config(&config, gid, cid)?;
            let url = match crate::resolver::resolve(state, gid, cid, channel).await {
                Ok(Some(url)) => url,
                Ok(None) => channel.url.clone(),
                Err(error) => {
                    return Err(ResolveError::BadRequest(
                        "resolver_failed",
                        format!("解析脚本失败：{error:#}"),
                    ))
                }
            };
            let url = validate_http_url(&url)?.to_string();
            let headers = crate::http::routes::stream::channel_headers(state, gid, cid);
            let proxy = config.proxy_for(gid, cid).cloned();
            Ok(ResolvedTarget {
                url,
                headers,
                proxy,
            })
        }
        SessionTarget::Url {
            url,
            source_id,
            headers,
        } => {
            let config = state.snapshot();
            let (parsed, headers, proxy) =
                resolve_url_config(&config, url, source_id.as_deref(), headers)?;
            Ok(ResolvedTarget {
                url: parsed.to_string(),
                headers,
                proxy,
            })
        }
    }
}

/// 校验并解析 HTTP(S) 地址。
pub fn validate_http_url(raw: &str) -> Result<Url, ResolveError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(ResolveError::BadRequest(
            "missing_url",
            "缺少地址".to_string(),
        ));
    }
    let url = Url::parse(text)
        .map_err(|_| ResolveError::BadRequest("invalid_url", "地址格式不正确".to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ResolveError::BadRequest(
            "unsupported_scheme",
            "只支持 http 与 https 地址".to_string(),
        ));
    }
    if url.host_str().is_none() {
        return Err(ResolveError::BadRequest(
            "invalid_url",
            "地址缺少主机名".to_string(),
        ));
    }
    Ok(url)
}

/// 解析源配置里的 `名称: 值` 请求头行。
pub fn parse_header_lines(lines: &[String]) -> Vec<(String, String)> {
    lines
        .iter()
        .filter_map(|raw| {
            let (name, value) = raw.split_once(':')?;
            let name = name.trim();
            let value = value.trim();
            (!name.is_empty() && !value.is_empty()).then(|| (name.to_string(), value.to_string()))
        })
        .collect()
}

/// 用覆盖项替换同名请求头（名称不区分大小写）。
pub fn merge_headers(
    base: Vec<(String, String)>,
    overrides: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = base
        .into_iter()
        .filter(|(name, _)| {
            !overrides
                .keys()
                .any(|key| key.eq_ignore_ascii_case(name.trim()))
        })
        .collect();
    for (name, value) in overrides {
        let name = name.trim();
        let value = value.trim();
        if !name.is_empty() && !value.is_empty() {
            out.push((name.to_string(), value.to_string()));
        }
    }
    out
}

/// 从配置查找频道目标；归档分组返回 `Archived`。
pub fn resolve_channel_config<'a>(
    config: &'a Config,
    gid: &str,
    cid: &str,
) -> Result<(&'a Group, &'a Channel), ResolveError> {
    let group = config
        .group(gid)
        .ok_or_else(|| ResolveError::NotFound("分组不存在".to_string()))?;
    if group.access == "archived" {
        return Err(ResolveError::Archived);
    }
    let channel = group
        .channels
        .iter()
        .find(|channel| channel.id == cid)
        .ok_or_else(|| ResolveError::NotFound("频道不存在".to_string()))?;
    Ok((group, channel))
}

/// 从配置查找 URL 目标的源并合并请求头。
pub fn resolve_url_config(
    config: &Config,
    url: &str,
    source_id: Option<&str>,
    overrides: &BTreeMap<String, String>,
) -> Result<(Url, Vec<(String, String)>, Option<ProxyCfg>), ResolveError> {
    let parsed = validate_http_url(url)?;
    let Some(source_id) = source_id.filter(|value| !value.is_empty()) else {
        return Ok((parsed, merge_headers(Vec::new(), overrides), None));
    };
    let source = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == source_id)
        .ok_or_else(|| ResolveError::NotFound("订阅源不存在".to_string()))?;
    let mut headers = parse_header_lines(&source.headers);
    headers = merge_headers(headers, overrides);
    Ok((parsed, headers, source.proxy.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config() -> Config {
        serde_json::from_value(json!({
            "groups": [
                {
                    "id": "g",
                    "name": "组",
                    "access": "open",
                    "channels": [{"id": "c", "name": "频道", "url": "http://up/a.m3u8"}]
                },
                {
                    "id": "arch",
                    "name": "归档",
                    "access": "archived",
                    "channels": [{"id": "c", "name": "频道", "url": "http://up/a.m3u8"}]
                }
            ],
            "playlist": {
                "sources": [{
                    "id": "s1",
                    "name": "源",
                    "url": "http://up/source.m3u",
                    "headers": ["X-A: 1", "bad", "X-B: "]
                }]
            }
        }))
        .expect("配置")
    }

    #[test]
    fn validates_http_urls_only() {
        assert!(validate_http_url("https://example.com/a.m3u8").is_ok());
        assert!(validate_http_url("http://example.com/a.mpd").is_ok());
        for raw in [
            "",
            "   ",
            "ftp://example.com/a",
            "file:///etc/passwd",
            "not a url",
        ] {
            let error = validate_http_url(raw).unwrap_err();
            assert!(
                matches!(error, ResolveError::BadRequest(_, _)),
                "{raw}: {error:?}"
            );
        }
    }

    #[test]
    fn parses_header_lines_and_ignores_invalid() {
        let parsed = parse_header_lines(&[
            "X-A: 1".to_string(),
            "bad".to_string(),
            "X-B: ".to_string(),
            ": v".to_string(),
        ]);
        assert_eq!(parsed, vec![("X-A".to_string(), "1".to_string())]);
    }

    #[test]
    fn merges_headers_case_insensitively() {
        let base = vec![("X-Token".to_string(), "old".to_string())];
        let mut overrides = BTreeMap::new();
        overrides.insert("x-token".to_string(), "new".to_string());
        overrides.insert("X-Extra".to_string(), "1".to_string());
        let merged = merge_headers(base, &overrides);
        assert_eq!(merged.len(), 2);
        assert!(merged.contains(&("x-token".to_string(), "new".to_string())));
        assert!(merged.contains(&("X-Extra".to_string(), "1".to_string())));
        assert!(!merged.iter().any(|(_, value)| value == "old"));
    }

    #[test]
    fn resolves_channel_target_and_rejects_missing_or_archived() {
        let config = config();
        let (_, channel) = resolve_channel_config(&config, "g", "c").unwrap();
        assert_eq!(channel.url, "http://up/a.m3u8");
        assert!(matches!(
            resolve_channel_config(&config, "missing", "c").unwrap_err(),
            ResolveError::NotFound(_)
        ));
        assert_eq!(
            resolve_channel_config(&config, "g", "missing").unwrap_err(),
            ResolveError::NotFound("频道不存在".to_string())
        );
        assert_eq!(
            resolve_channel_config(&config, "arch", "c").unwrap_err(),
            ResolveError::Archived
        );
    }

    #[test]
    fn resolves_url_target_with_source_headers_and_override() {
        let config = config();
        let mut overrides = BTreeMap::new();
        overrides.insert("x-a".to_string(), "2".to_string());
        let (url, headers, _) =
            resolve_url_config(&config, "https://up/live.m3u8", Some("s1"), &overrides).unwrap();
        assert_eq!(url.as_str(), "https://up/live.m3u8");
        assert_eq!(headers, vec![("x-a".to_string(), "2".to_string())]);
        assert!(matches!(
            resolve_url_config(&config, "https://up/live.m3u8", Some("missing"), &overrides)
                .unwrap_err(),
            ResolveError::NotFound(_)
        ));
    }
}
