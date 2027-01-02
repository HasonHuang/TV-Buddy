/**
 * M3U / TXT 导入预览的纯解析逻辑。
 *
 * 解析规则与 `src/m3u.rs` 的 `parse_auto` 保持一致：统计分组与频道、
 * 判断 DASH 地址，并按当前策略给出每个分组的预计动作。这里不改写配置。
 */

import { sortKey } from './sortViewCore.js';

const DEFAULT_GROUP = 'Default';

/** 去掉 UTF-8 BOM。 */
function stripBom(text) {
  return text.charCodeAt(0) === 0xfeff ? text.slice(1) : text;
}

/** 只折叠 ASCII 大小写，与后端 `to_ascii_lowercase` 一致。 */
function asciiLower(value) {
  return value.replace(/[A-Z]/g, (ch) => String.fromCharCode(ch.charCodeAt(0) + 32));
}

function splitLines(text) {
  return stripBom(text).split(/\r?\n/);
}

/** 是否像 M3U 清单。 */
export function looksLikeM3u(text) {
  return splitLines(text).some((raw) => {
    const line = raw.trimStart();
    return (
      line.startsWith('#EXTM3U') ||
      line.startsWith('#EXTINF:') ||
      line.startsWith('#EXT-X-')
    );
  });
}

/** 是否像 TXT（tvlist）列表。 */
export function looksLikeTvlist(text) {
  for (const raw of splitLines(text)) {
    const line = raw.trim();
    if (!line || line.startsWith('#')) continue;
    const comma = line.indexOf(',');
    if (comma === -1) continue;
    const name = line.slice(0, comma).trim();
    const right = line.slice(comma + 1).trim();
    if (asciiLower(right) === '#genre#') return true;
    if (name && splitTvlistAddresses(right).some(looksLikeUrl)) return true;
  }
  return false;
}

function looksLikeUrl(value) {
  return value.length > 0 && value.includes('://') && !/\s/.test(value);
}

function looksLikeUrlPrefix(value) {
  const index = value.indexOf('://');
  if (index <= 0) return false;
  const scheme = value.slice(0, index);
  return /^[A-Za-z0-9+.-]+$/.test(scheme);
}

/** 按 `#` 后紧跟新协议前缀拆分 TXT 多地址；普通 URL 片段保留。 */
function splitTvlistAddresses(value) {
  const parts = [];
  let start = 0;
  for (let index = 0; index < value.length; index += 1) {
    if (value[index] !== '#') continue;
    const rest = value.slice(index + 1).trimStart();
    if (looksLikeUrlPrefix(rest)) {
      parts.push(value.slice(start, index).trim());
      start = index + 1;
    }
  }
  parts.push(value.slice(start).trim());
  return parts.filter((part) => part.length > 0);
}

function parseAttributes(attrs) {
  const chars = Array.from(attrs);
  const pairs = [];
  let index = 0;
  while (index < chars.length) {
    while (index < chars.length && /\s/.test(chars[index])) index += 1;
    const keyStart = index;
    while (index < chars.length && chars[index] !== '=' && !/\s/.test(chars[index])) {
      index += 1;
    }
    const key = chars.slice(keyStart, index).join('');
    if (index >= chars.length || chars[index] !== '=') {
      if (key === '') index += 1;
      continue;
    }
    index += 1;
    const quoted = index < chars.length && chars[index] === '"';
    if (quoted) index += 1;
    const valueStart = index;
    while (index < chars.length) {
      if (quoted && chars[index] === '"') break;
      if (!quoted && /\s/.test(chars[index])) break;
      index += 1;
    }
    const value = chars.slice(valueStart, index).join('');
    if (quoted) index += 1;
    if (key !== '') pairs.push([asciiLower(key), value]);
  }
  return pairs;
}

function parseExtinf(rest) {
  const comma = rest.lastIndexOf(',');
  const attrs = comma === -1 ? rest : rest.slice(0, comma);
  let groupTitle = null;
  for (const [key, value] of parseAttributes(attrs)) {
    if (key === 'group-title') groupTitle = value;
  }
  return { groupTitle };
}

function parseM3uEntries(text) {
  const entries = [];
  let current = null;
  for (const raw of splitLines(text)) {
    const line = raw.trim();
    if (!line) continue;
    if (line.startsWith('#EXTINF:')) {
      current = parseExtinf(line.slice('#EXTINF:'.length));
      continue;
    }
    if (line.startsWith('#EXTVLCOPT:') || line.startsWith('#EXTHTTP:')) continue;
    if (line.startsWith('#')) continue;
    if (current) {
      entries.push({ groupTitle: current.groupTitle, url: line });
      current = null;
    }
  }
  return entries;
}

function parseTvlistEntries(text) {
  const entries = [];
  let group = null;
  for (const raw of splitLines(text)) {
    const line = raw.trim();
    if (!line || line.startsWith('#')) continue;
    const comma = line.indexOf(',');
    if (comma === -1) continue;
    const name = line.slice(0, comma).trim();
    const right = line.slice(comma + 1).trim();
    if (asciiLower(right) === '#genre#') {
      group = name === '' ? null : name;
      continue;
    }
    if (name === '') continue;
    for (const address of splitTvlistAddresses(right)) {
      if (!looksLikeUrl(address)) continue;
      entries.push({ groupTitle: group, url: address });
    }
  }
  return entries;
}

/** 与后端 `is_dash_url` 一致：去掉查询与片段后以 `.mpd` 结尾。 */
export function isDashUrl(url) {
  const path = url.split(/[?#]/)[0];
  return asciiLower(path).endsWith('.mpd');
}

/**
 * @typedef {'add' | 'merge' | 'replace' | 'skip' | 'skip-synced'} GroupAction
 * @typedef {{
 *   format: 'empty' | 'm3u' | 'txt' | 'unknown',
 *   formatLabel: string,
 *   channels: number,
 *   groups: {
 *     name: string,
 *     count: number,
 *     dashCount: number,
 *     exists: boolean,
 *     synced: boolean,
 *     action: GroupAction,
 *   }[],
 *   hasDash: boolean,
 *   hasHls: boolean,
 *   counts: { add: number, skip: number, merge: number, replace: number },
 *   warnings: string[],
 * }} ImportPreview
 */

/** @returns {ImportPreview} */
function emptyPreview() {
  return {
    format: 'empty',
    formatLabel: '',
    channels: 0,
    groups: [],
    hasDash: false,
    hasHls: false,
    counts: { add: 0, skip: 0, merge: 0, replace: 0 },
    warnings: [],
  };
}

/**
 * 生成导入预览。
 *
 * @param {string} text
 * @param {{ id?: string, name: string, source_id?: string, origin?: string }[]} existingGroups
 * @param {'append' | 'merge' | 'replace'} mode
 * @param {string} [targetGroupId] 指定目标分组 id；为空时按 group-title 分组
 * @returns {ImportPreview}
 */
export function previewImport(text, existingGroups = [], mode = 'append', targetGroupId = '') {
  const preview = emptyPreview();
  const source = typeof text === 'string' ? text : '';
  if (source.trim() === '') return preview;

  let entries = [];
  if (looksLikeM3u(source)) {
    preview.format = 'm3u';
    preview.formatLabel = 'M3U 清单';
    entries = parseM3uEntries(source);
  } else if (looksLikeTvlist(source)) {
    preview.format = 'txt';
    preview.formatLabel = 'TXT 列表';
    entries = parseTvlistEntries(source);
  } else {
    preview.format = 'unknown';
    preview.warnings.push('未识别到 M3U 或 TXT 频道列表。');
    return preview;
  }

  const groupsByKey = new Map();
  for (const entry of entries) {
    const rawTitle = entry.groupTitle;
    const title = rawTitle && rawTitle.trim() ? rawTitle : DEFAULT_GROUP;
    const groupKey = sortKey(title) || title;
    let group = groupsByKey.get(groupKey);
    if (!group) {
      group = { name: title, count: 0, dashCount: 0 };
      groupsByKey.set(groupKey, group);
    }
    group.count += 1;
    preview.channels += 1;
    if (isDashUrl(entry.url)) {
      group.dashCount += 1;
      preview.hasDash = true;
    } else {
      preview.hasHls = true;
    }
  }

  if (preview.channels === 0) {
    preview.warnings.push(
      preview.format === 'm3u'
        ? '没有解析到频道。请检查 #EXTINF 与地址行。'
        : '没有解析到频道。请检查「频道名,地址」格式。',
    );
    return preview;
  }

  if (targetGroupId) {
    const target = existingGroups.find(
      (group) => group && typeof group.id === 'string' && group.id === targetGroupId,
    );
    if (target) {
      let dashCount = 0;
      for (const group of groupsByKey.values()) dashCount += group.dashCount;
      const synced = Boolean(target.source_id);
      let action;
      if (mode === 'replace') {
        action = synced ? 'skip-synced' : 'replace';
      } else {
        action = 'merge';
      }
      preview.groups.push({
        name: target.name,
        count: preview.channels,
        dashCount,
        exists: true,
        synced,
        action,
      });
      const countKey = action === 'skip-synced' ? 'skip' : action;
      preview.counts[countKey] += 1;
      if (action === 'replace') {
        preview.warnings.push(
          `将整体替换目标分组「${target.name}」，旧频道会被移除。`,
        );
      } else if (action === 'skip-synced') {
        preview.warnings.push(`目标分组「${target.name}」来自同步，替换会被跳过。`);
      }
      return preview;
    }
    preview.warnings.push('指定的目标分组不存在，将按 group-title 分组。');
  }

  const exact = new Map();
  const keyed = new Map();
  for (const group of existingGroups) {
    if (!group || typeof group.name !== 'string') continue;
    if (!exact.has(group.name)) exact.set(group.name, group);
    const key = sortKey(group.name);
    if (key && !keyed.has(key)) keyed.set(key, group);
  }

  const strategy = mode === 'merge' || mode === 'replace' ? mode : 'append';
  for (const group of groupsByKey.values()) {
    const key = sortKey(group.name);
    const match = exact.get(group.name) ?? (key ? keyed.get(key) : undefined);
    const exists = Boolean(match);
    const synced = Boolean(match && match.source_id);
    let action;
    if (!exists) {
      action = 'add';
    } else if (strategy === 'append') {
      action = 'skip';
    } else if (strategy === 'merge') {
      action = 'merge';
    } else {
      action = synced ? 'skip-synced' : 'replace';
    }
    const countKey = action === 'skip-synced' ? 'skip' : action;
    preview.counts[countKey] += 1;
    preview.groups.push({ ...group, exists, synced, action });
  }

  if (strategy === 'replace' && preview.counts.replace > 0) {
    preview.warnings.push(
      `将整体替换 ${preview.counts.replace} 个同名分组，旧频道会被移除。`,
    );
  }

  return preview;
}

/** 把预计动作拼成一句话。 @param {ImportPreview} preview */
export function planSentence(preview) {
  const parts = [];
  if (preview.counts.add > 0) parts.push(`新建 ${preview.counts.add} 组`);
  if (preview.counts.merge > 0) parts.push(`并入 ${preview.counts.merge} 组`);
  if (preview.counts.replace > 0) parts.push(`替换 ${preview.counts.replace} 组`);
  if (preview.counts.skip > 0) parts.push(`跳过 ${preview.counts.skip} 组`);
  return parts.length > 0 ? `按当前策略将${parts.join('、')}。` : '';
}
