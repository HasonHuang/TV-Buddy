/** 质量三态与覆盖对象。工作台与分组页共用。 */

import type { QualityOverrideLike } from './api';

/** `''` = 继承；`on` = 参与检测；`off` = 免检。 */
export type QualityMode = '' | 'on' | 'off';

export function qualityModeOf(
  value: QualityOverrideLike | null | undefined,
): QualityMode {
  if (value?.enabled === true) return 'on';
  if (value?.enabled === false) return 'off';
  return '';
}

/**
 * 只改 `enabled`。保留阈值字段与未知键。全部为空时返回 `null`。
 *
 * 返回新对象，不修改入参。
 */
export function qualityWithEnabled(
  existing: QualityOverrideLike | null | undefined,
  mode: QualityMode,
): QualityOverrideLike | null {
  const next: Record<string, unknown> = { ...(existing ?? {}) };
  if (mode === '') delete next.enabled;
  else next.enabled = mode === 'on';
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(next)) {
    if (value === null || value === undefined) continue;
    if (typeof value === 'string' && value.trim() === '') continue;
    out[key] = value;
  }
  return Object.keys(out).length > 0 ? out : null;
}

/** 全局质量开关。`unknown` = 读取失败。 */
export type GlobalQuality = 'loading' | 'on' | 'off' | 'unknown';

/** 源级继承时的文案。 */
export function inheritQualityLabel(global: GlobalQuality): string {
  if (global === 'loading') return '继承全局（正在读取状态…）';
  if (global === 'unknown') return '继承全局（状态未知）';
  if (global === 'off') return '继承全局（全局已关闭）';
  return '继承全局（全局已开启）';
}
