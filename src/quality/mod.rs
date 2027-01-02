//! 可用性校验与测速筛选。
//!
//! 设计见 `docs/design/13-availability-and-speedtest.md`。

pub mod admission;
pub mod cache;
pub mod commit;
pub mod engine;
pub mod exempt;
pub mod gate;
pub mod hooks;
pub mod identity;
pub mod manual;
pub mod metrics;
pub mod probe;
pub mod queue;
pub mod rules;
pub mod store;

pub mod schedule;
pub mod state;
pub mod task_store;
pub mod worker;

/// `quality_meta` 键：最近一次触发安全阀的来源。
pub const GUARD_TRIPPED_KIND: &str = "guard_tripped_kind";
/// [`GUARD_TRIPPED_KIND`] 的取值：周期校验触发。
pub const GUARD_TRIPPED_QUALITY: &str = "quality";
