/** 同名规则与订阅输出的纯辅助函数。 */

import { uniqueNameGroups } from './sortViewCore.js';

export const ORDER_BASE = 'base';
export const ORDER_SPEED = 'speed';
export const ORDER_RESOLUTION = 'resolution';
export const ORDER_VALUES = [ORDER_BASE, ORDER_SPEED, ORDER_RESOLUTION];
export const MAX_LIMIT = 10000;

export const ORDER_LABELS = {
  base: '保持原顺序',
  speed: '测速从快到慢',
  resolution: '分辨率从高到低',
};

export const ORDER_SHORT = {
  base: '原顺序',
  speed: '测速',
  resolution: '分辨率',
};

/**
 * 归一排序值。未知或缺失按 base。
 *
 * @param {unknown} value
 * @returns {'base' | 'speed' | 'resolution'}
 */
export function normalizeOrder(value) {
  return value === ORDER_SPEED || value === ORDER_RESOLUTION ? value : ORDER_BASE;
}

/**
 * 归一上限。只接受有限数字，限制在 0..10000。
 *
 * @param {unknown} value
 * @returns {number}
 */
export function normalizeLimit(value) {
  if (typeof value !== 'number' || !Number.isFinite(value)) return 0;
  return Math.max(0, Math.min(MAX_LIMIT, Math.trunc(value)));
}

/**
 * 覆盖项的上限编辑模式。
 *
 * @param {{ limit?: number | null }} item
 * @returns {'inherit' | 'unlimited' | 'custom'}
 */
export function limitMode(item) {
  if (item?.limit === undefined || item?.limit === null) return 'inherit';
  return item.limit === 0 ? 'unlimited' : 'custom';
}

/**
 * 把规则归一成提交给服务端的形状。空规则返回 null。
 *
 * @param {any} policy
 * @returns {{ order: string, limit: number, overrides: any[] } | null}
 */
export function normalizePolicy(policy) {
  if (!policy || typeof policy !== 'object') return null;
  const order = normalizeOrder(policy.order);
  const limit = normalizeLimit(policy.limit ?? 0);
  const overrides = [];
  for (const item of Array.isArray(policy.overrides) ? policy.overrides : []) {
    if (!item || typeof item !== 'object') continue;
    const key = typeof item.key === 'string' ? item.key : '';
    const name = typeof item.name === 'string' ? item.name : '';
    if (key === '' || name === '') continue;
    const next = { key, name };
    if (item.order !== undefined && item.order !== null && item.order !== '') {
      next.order = normalizeOrder(item.order);
    }
    if (item.limit !== undefined && item.limit !== null) {
      next.limit = normalizeLimit(item.limit);
    }
    if (next.order === undefined && next.limit === undefined) continue;
    overrides.push(next);
  }
  if (order === ORDER_BASE && limit === 0 && overrides.length === 0) return null;
  return { order, limit, overrides };
}

/**
 * 规则签名，用于判断是否有未保存修改。
 *
 * @param {any} policy
 * @returns {string}
 */
export function policySignature(policy) {
  return JSON.stringify(normalizePolicy(policy));
}

/**
 * 解析某个频道名键的有效规则。
 *
 * @param {any} policy
 * @param {string} key
 * @returns {{ order: string, limit: number, inheritedOrder: boolean, inheritedLimit: boolean }}
 */
export function resolvePolicy(policy, key) {
  const normalized = normalizePolicy(policy);
  const defaultOrder = normalized?.order ?? ORDER_BASE;
  const defaultLimit = normalized?.limit ?? 0;
  const item = normalized?.overrides.find((entry) => entry.key === key);
  return {
    order: item?.order ?? defaultOrder,
    limit: item?.limit ?? defaultLimit,
    inheritedOrder: item?.order === undefined,
    inheritedLimit: item?.limit === undefined,
  };
}

/**
 * 找出当前分组不再存在的覆盖项。
 *
 * @param {any} policy
 * @param {{ key: string }[]} groups
 * @returns {{ key: string, name: string, order?: string, limit?: number }[]}
 */
export function unmatchedOverrides(policy, groups) {
  const normalized = normalizePolicy(policy);
  if (!normalized) return [];
  const keys = new Set(groups.map((group) => group.key));
  return normalized.overrides.filter((item) => !keys.has(item.key));
}

/**
 * 可供添加覆盖的频道名分组，排除已有键，多副本排前。
 *
 * @param {{ id: string, name: string, source_id?: string }[]} channels
 * @param {Set<string>} existingKeys
 * @returns {{ key: string, name: string, channels: any[] }[]}
 */
export function addableNameGroups(channels, existingKeys) {
  return uniqueNameGroups(channels)
    .filter((group) => !existingKeys.has(group.key))
    .sort((left, right) => {
      if (right.channels.length !== left.channels.length) {
        return right.channels.length - left.channels.length;
      }
      if (left.name < right.name) return -1;
      if (left.name > right.name) return 1;
      return 0;
    });
}

/**
 * 分组头的规则摘要文字。
 *
 * @param {{ configured: boolean, order: string, limit: number, override_count?: number } | undefined} summary
 * @returns {string}
 */
export function sameNameBadge(summary) {
  if (!summary?.configured) return '';
  const parts = [];
  const order = normalizeOrder(summary.order);
  if (order !== ORDER_BASE) parts.push(ORDER_SHORT[order]);
  if (summary.limit > 0) parts.push(`最多 ${summary.limit} 条`);
  if ((summary.override_count ?? 0) > 0) {
    parts.push(`${summary.override_count} 项覆盖`);
  }
  if (parts.length === 0) parts.push('已设置');
  return `同名规则：${parts.join(' · ')}`;
}

/** 排除原因文案。 */
export const REASON_LABELS = {
  group_archived: '分组已归档',
  group_not_visible: '该用户看不到此分组',
  channel_not_visible: '该用户看不到此频道',
  hidden_from_output: '订阅源已排除',
  offline: '离线',
  manual_hidden: '质量失败已隐藏',
  same_name_limit: '同名上限',
};

/**
 * 排除原因说明。
 *
 * @param {{ reason: string, same_name?: any }} entry
 * @returns {string}
 */
export function reasonDetail(entry) {
  const info = entry?.same_name;
  switch (entry?.reason) {
    case 'group_archived':
      return '分组已停播，不会出现在订阅里。';
    case 'group_not_visible':
      return '该用户没有这个分组的访问权限。';
    case 'channel_not_visible':
      return '该用户的频道过滤没有包含这个频道。';
    case 'hidden_from_output':
      return '订阅源设置已排除这个频道。';
    case 'offline':
      return '最近健康探测失败。';
    case 'manual_hidden':
      return '手工频道质量校验失败，已从订阅隐藏。';
    case 'same_name_limit':
      return info
        ? `只保留前 ${info.limit} 条；本条排第 ${info.rank} / ${info.candidates} 条。`
        : '同名副本超过上限。';
    default:
      return '';
  }
}

/**
 * 测速显示。与质量徽章一致，单位 MiB/s。
 *
 * @param {number | null | undefined} speedKib
 */
export function speedText(speedKib) {
  if (!speedKib || speedKib <= 0) return '';
  return `${(speedKib / 1024).toFixed(1)} MiB/s`;
}

/**
 * 分辨率显示。
 *
 * @param {{ width?: number | null, height?: number | null } | null | undefined} metric
 */
export function resolutionText(metric) {
  if (!metric?.width || !metric?.height) return '';
  return `${metric.width}×${metric.height}`;
}

/**
 * 同名指标徽章文案。
 *
 * @param {{ order: string, limit: number, rank: number, candidates: number } | null | undefined} info
 */
export function sameNameInfoText(info) {
  if (!info) return '';
  const parts = [`同名 ${info.rank} / ${info.candidates}`];
  if (info.order !== ORDER_BASE) parts.push(ORDER_SHORT[info.order] ?? info.order);
  if (info.limit > 0) parts.push(`最多 ${info.limit} 条`);
  return parts.join(' · ');
}

export { uniqueNameGroups };
