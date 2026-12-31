/** 质量校验徽章。用于分组页频道行与分组标题。
 *
 * 数据来自 `GET /api/panel/quality/results`。分组页按全局质量开关只显示
 * 一条生效状态：质量开启时显示这些徽章，关闭时显示健康探测状态。
 */

import type { QualityReason, QualityResult } from './api';
import { Badge, HoverTip } from './ui';

const REASON_LABEL: Record<QualityReason, string> = {
  pass: '合格',
  unreachable: '不可达',
  speed_low: '速率低',
  resolution_low: '分辨率低',
  resolution_high: '分辨率高',
  delay_high: '延迟高',
  probe_error: '探测错误',
  url_duplicate: '地址重复',
  target_missing: '目标分组缺失',
  source_removed: '源已移除',
  source_disabled: '源已停用',
  source_changed: '源已变更',
  budget: '预算跳过',
  cancelled: '已取消',
  guard: '安全阀暂停',
  unknown: '未校验',
};

const ACTION_LABEL: Record<string, string> = {
  admitted: '准入',
  rejected: '拒绝',
  removed: '移出',
  kept: '保留',
  hidden: '失败隐藏',
  source_removed: '源移除',
  held: '暂停准入',
  removal_paused: '暂停移出',
  skipped: '跳过',
};

function actionTone(action: string): string {
  switch (action) {
    case 'admitted':
      return 'ok';
    case 'removed':
    case 'rejected':
      return 'danger';
    case 'hidden':
      return 'warn';
    case 'held':
    case 'removal_paused':
      return 'warn';
    default:
      return 'muted';
  }
}

function resultTone(reason: QualityReason): string {
  switch (reason) {
    case 'pass':
      return 'ok';
    case 'unreachable':
    case 'speed_low':
    case 'resolution_low':
    case 'resolution_high':
    case 'delay_high':
      return 'warn';
    default:
      return 'muted';
  }
}

function checkedText(epoch: number): string {
  if (!Number.isFinite(epoch) || epoch <= 0) return '未知时间';
  return new Date(epoch * 1000).toLocaleString('zh-CN', { hour12: false });
}

/** 频道质量徽章：延迟、速率、分辨率、结果。无结果时不渲染。
 *
 * 传入 `onClick` 时整组徽章可点击，用于跳到质量结果页。
 */
export function QualityBadges({
  result,
  latestRunId,
  onClick,
}: {
  result?: QualityResult;
  /** 最近一次校验任务 ID。结果来自更早任务时显示「上次结果」。 */
  latestRunId?: string;
  onClick?: () => void;
}) {
  if (!result) return null;
  const hidden = result.hidden === true || result.action === 'hidden';
  const staleRun =
    result.run_id !== undefined &&
    result.run_id !== '' &&
    latestRunId !== undefined &&
    latestRunId !== '' &&
    result.run_id !== latestRunId;
  const label = hidden ? '已隐藏' : REASON_LABEL[result.reason] ?? result.reason;
  const tone = hidden ? 'danger' : resultTone(result.reason);
  const resolution = result.resolution.split('x')[1] ?? '';
  const speed = result.speed_mib ?? 0;
  const tip = [
    `最近校验：${checkedText(result.checked_at)}`,
    `原因：${REASON_LABEL[result.reason] ?? result.reason}`,
    hidden ? '当前规则下会从订阅清单隐藏' : '',
    staleRun ? '结果来自上一轮校验，本轮未覆盖该频道' : '',
    result.stale ? '结果已超过两个周期未更新' : '',
  ]
    .filter((line) => line !== '')
    .join('；');
  const content = (
    <>
      {result.delay_ms && result.delay_ms > 0 ? (
        <Badge tone="muted">{result.delay_ms}ms</Badge>
      ) : null}
      {speed > 0 ? <Badge tone="muted">{speed.toFixed(1)} MiB/s</Badge> : null}
      {resolution !== '' ? <Badge tone="muted">{resolution}p</Badge> : null}
      {result.action ? (
        <Badge tone={actionTone(result.action)}>
          {ACTION_LABEL[result.action] ?? result.action}
        </Badge>
      ) : null}
      {staleRun ? <Badge tone="muted">上次结果</Badge> : null}
      <HoverTip text={tip}>
        <Badge tone={tone}>{label}</Badge>
      </HoverTip>
    </>
  );
  if (!onClick) return content;
  return (
    <button type="button" className="quality-jump" title="查看质量结果" onClick={onClick}>
      {content}
    </button>
  );
}

/** 分组标题的合格统计。只统计已有结果的频道。 */
export function qualityCounts(
  channels: { id: string }[],
  results: Record<string, QualityResult>,
  gid: string,
): { valid: number; tested: number } {
  let valid = 0;
  let tested = 0;
  for (const channel of channels) {
    const result = results[`${gid}/${channel.id}`];
    if (!result) continue;
    tested += 1;
    if (result.ok && !result.hidden && result.action !== 'hidden') valid += 1;
  }
  return { valid, tested };
}
