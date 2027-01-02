//! TV Buddy 库根：自托管 IPTV 代理服务。
//!
//! 模块划分见 [`docs/design/02-architecture.md`](../docs/design/02-architecture.md)。
//! 可执行入口在 `src/main.rs`，只负责启动。

/// 程序版本，不含前导 `v`。
///
/// 由 `build.rs` 写入：优先取环境变量 `TV_BUDDY_VERSION`，其次取 git 标签，
/// 最后取 `Cargo.toml` 的版本。面板显示时自己加 `v` 前缀。
pub const VERSION: &str = env!("TV_BUDDY_VERSION");

pub mod assets;
pub mod auth;
pub mod backup;
pub mod cache_estimate;
pub mod cache_gc;
pub mod cli;
pub mod config;
pub mod cron;
pub mod dash;
pub mod dash_hls;
pub mod dash_timeshift;
pub mod db;
pub mod epg;
pub mod epg_rules;
pub mod epg_store;
pub mod health;
pub mod http;
pub mod logging;
pub mod logo;
pub mod logo_anim;
pub mod m3u;
pub mod metrics;
pub mod metrics_store;
pub mod naming;
pub mod output;
pub mod paths;
pub mod playlist;
pub mod preview;
pub mod preview_snapshot;
pub mod proxy;
pub mod quality;
pub mod reload;
pub mod remux;
pub mod resolver;
pub mod same_name;
pub mod schedule;
pub mod share;
pub mod sign;
pub mod sort_view;
pub mod source_cache;
pub mod source_profile;
pub mod state;
pub mod stats;
pub mod subs;
pub mod subscription;
pub mod subtitle;
pub mod timeshift;
pub mod tools;
pub mod translate;
pub mod update;
pub mod users;
pub mod watchdog;
