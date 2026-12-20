/**
 * 分组排序视图的纯投影逻辑。
 *
 * 规则必须与 `src/sort_view.rs` 保持一致；两边共用
 * `tests/fixtures/sort-view-vectors.json` 的测试向量。
 */

/**
 * 生成可移植的匹配键：只折叠 ASCII 空白（空格、制表、回车、换行），
 * 只把 ASCII `A-Z` 转小写；其他码位逐字节比较。
 *
 * @param {string} name
 * @returns {string}
 */
export function sortKey(name) {
  if (!name) return '';
  let out = '';
  let pendingSpace = false;
  for (const ch of name) {
    if (ch === ' ' || ch === '\t' || ch === '\r' || ch === '\n') {
      if (out !== '') pendingSpace = true;
      continue;
    }
    if (pendingSpace) {
      out += ' ';
      pendingSpace = false;
    }
    const code = ch.charCodeAt(0);
    out += ch.length === 1 && code >= 65 && code <= 90 ? String.fromCharCode(code + 32) : ch;
  }
  return out;
}

/**
 * @param {string} zone
 * @returns {'top' | 'bottom'}
 */
export function zoneOf(zone) {
  return zone === 'bottom' ? 'bottom' : 'top';
}

/**
 * 用显示名和区构造视图项。
 *
 * @param {string} name
 * @param {'top' | 'bottom'} [zone]
 * @returns {{ key: string, name: string, zone: 'top' | 'bottom' }}
 */
export function makeViewItem(name, zone = 'top') {
  return { key: sortKey(name), name, zone: zoneOf(zone) };
}

/**
 * 分组是否有有效的排序视图。
 *
 * @param {{ sort_view?: { items?: unknown[] } | null } | null | undefined} group
 * @returns {{ items: SortViewItem[] } | null}
 */
export function activeView(group) {
  const items = group?.sort_view?.items;
  return Array.isArray(items) && items.length > 0 ? { items: /** @type {SortViewItem[]} */ (items) } : null;
}

/**
 * 按排序视图投影频道。输入必须始终是基础频道数组。
 *
 * @template {{ id: string, name: string }}
 * @param {T[]} channels
 * @param {{ items?: SortViewItem[] } | SortViewItem[] | null | undefined} view
 * @returns {{
 *   ordered: { channel: T, originalIndex: number, role: 'top' | 'remainder' | 'bottom', itemIndex: number | null, itemKey: string | null }[],
 *   matchedKeys: Set<string>
 * }}
 */
export function projectChannels(channels, view) {
  const items = Array.isArray(view) ? view : view?.items;
  /** @type {Map<string, { rank: number, bottom: boolean }>} */
  const ranks = new Map();
  if (Array.isArray(items)) {
    for (let index = 0; index < items.length; index += 1) {
      const item = items[index];
      if (!item || typeof item.key !== 'string' || item.key === '') continue;
      if (!ranks.has(item.key)) {
        ranks.set(item.key, { rank: index, bottom: zoneOf(item.zone) === 'bottom' });
      }
    }
  }

  /** @type {{ rank: number, originalIndex: number, itemKey: string }[]} */
  const top = [];
  /** @type {{ rank: number, originalIndex: number, itemKey: string }[]} */
  const bottom = [];
  /** @type {number[]} */
  const rest = [];
  const matchedKeys = new Set();

  for (let originalIndex = 0; originalIndex < channels.length; originalIndex += 1) {
    const channel = channels[originalIndex];
    const key = sortKey(channel?.name ?? '');
    const match = key !== '' ? ranks.get(key) : undefined;
    if (!match) {
      rest.push(originalIndex);
      continue;
    }
    matchedKeys.add(key);
    if (match.bottom) {
      bottom.push({ rank: match.rank, originalIndex, itemKey: key });
    } else {
      top.push({ rank: match.rank, originalIndex, itemKey: key });
    }
  }

  const byPlacement = (left, right) => left.rank - right.rank || left.originalIndex - right.originalIndex;
  top.sort(byPlacement);
  bottom.sort(byPlacement);

  const ordered = [];
  for (const entry of top) {
    ordered.push({
      channel: channels[entry.originalIndex],
      originalIndex: entry.originalIndex,
      role: /** @type {'top'} */ ('top'),
      itemIndex: entry.rank,
      itemKey: entry.itemKey,
    });
  }
  for (const originalIndex of rest) {
    ordered.push({
      channel: channels[originalIndex],
      originalIndex,
      role: /** @type {'remainder'} */ ('remainder'),
      itemIndex: null,
      itemKey: null,
    });
  }
  for (const entry of bottom) {
    ordered.push({
      channel: channels[entry.originalIndex],
      originalIndex: entry.originalIndex,
      role: /** @type {'bottom'} */ ('bottom'),
      itemIndex: entry.rank,
      itemKey: entry.itemKey,
    });
  }
  return { ordered, matchedKeys };
}

/**
 * 汇总每个视图项的匹配数量与未匹配项。
 *
 * @template {{ id: string, name: string }}
 * @param {T[]} channels
 * @param {{ items?: SortViewItem[] } | SortViewItem[] | null | undefined} view
 * @returns {{
 *   items: { item: SortViewItem, zone: 'top' | 'bottom', count: number }[],
 *   unmatchedItems: number,
 *   matchedChannels: number,
 *   remainderChannels: number,
 *   totalChannels: number
 * }}
 */
export function summarizeView(channels, view) {
  const items = Array.isArray(view) ? view : view?.items ?? [];
  /** @type {Map<string, number>} */
  const counts = new Map();
  let matchedChannels = 0;
  for (const channel of channels) {
    const key = sortKey(channel?.name ?? '');
    if (key === '') continue;
    const count = counts.get(key) ?? 0;
    counts.set(key, count + 1);
  }
  let matched = 0;
  let unmatchedItems = 0;
  const rows = [];
  for (const item of items) {
    const count = item?.key ? counts.get(item.key) ?? 0 : 0;
    if (count === 0) unmatchedItems += 1;
    matched += count;
    rows.push({ item, zone: zoneOf(item?.zone), count });
  }
  return {
    items: rows,
    unmatchedItems,
    matchedChannels: matched,
    remainderChannels: Math.max(0, channels.length - matched),
    totalChannels: channels.length,
  };
}

/**
 * 按唯一匹配键分组频道名称，保留分组首次出现顺序。空名称不进入选择器。
 *
 * @template {{ id: string, name: string }}
 * @param {T[]} channels
 * @returns {{ key: string, name: string, channels: T[] }[]}
 */
export function uniqueNameGroups(channels) {
  /** @type {Map<string, { key: string, name: string, channels: T[] }>} */
  const groups = new Map();
  for (const channel of channels) {
    const key = sortKey(channel?.name ?? '');
    if (key === '') continue;
    const existing = groups.get(key);
    if (existing) {
      existing.channels.push(channel);
    } else {
      groups.set(key, { key, name: channel.name, channels: [channel] });
    }
  }
  return [...groups.values()];
}

/**
 * 校验视图项（前端草稿调用，规则与后端相同）。
 *
 * @param {{ items?: SortViewItem[] }} view
 * @returns {string}
 */
export function validateView(view) {
  const items = view?.items ?? [];
  if (items.length > 5000) return '最多 5000 项';
  const seen = new Set();
  /** @type {{ top: number, bottom: number }} */
  const counts = { top: 0, bottom: 0 };
  for (let index = 0; index < items.length; index += 1) {
    const item = items[index];
    const zone = item?.zone;
    let label = `第 ${index + 1} 项`;
    if (zone === 'top' || zone === 'bottom') {
      counts[zone] += 1;
      label = `${zone === 'top' ? '置顶区' : '置底区'}第 ${counts[zone]} 项`;
    }
    if (!item || typeof item.name !== 'string') return `${label}的显示名不能为空`;
    const expected = sortKey(item.name);
    if (expected === '') return `${label}的显示名不能为空`;
    if (item.zone !== 'top' && item.zone !== 'bottom') return `${label}的区必须是 top 或 bottom`;
    if (item.key !== expected) return `${label}的匹配键与显示名不一致`;
    if (seen.has(item.key)) return `${label}的匹配键重复: ${item.key}`;
    seen.add(item.key);
  }
  return '';
}

/**
 * @typedef {Object} SortViewItem
 * @property {string} key
 * @property {string} name
 * @property {'top' | 'bottom' | undefined} [zone]
 */
