/** 订阅源工作台的编辑模型与纯函数。 */

import type { ChannelGroupTarget, ChannelOverride, NameRule } from '../api';
import type { Source } from '../playlist';
import { buildWireRule, cleanWireRule, stripControls, wireRuleValues } from './nameRulesCore.js';

/** 规则里的一个匹配值。`id` 只在前端存在。 */
export type EditableValue = {
  id: string;
  kind: string;
  pattern: string;
};

export type EditableRule = {
  uid: string;
  values: EditableValue[];
  replacement: string;
};

/** 工作台草稿。`uid` 与值 `id` 只在前端存在，保存前剥掉。 */
export type EditableSource = Omit<Source, 'name_rules'> & {
  name_rules: EditableRule[];
};

export type WorkspaceTab =
  | 'basic'
  | 'channels'
  | 'names'
  | 'sync'
  | 'advanced'
  | 'preview';

export type ExistingGroupOption = { id: string; name: string };

/** 每源频道改名/保留/排除覆盖上限。 */
export const MAX_CHANNEL_OVERRIDES = 5000;
/** 每源频道单独目标上限。 */
export const MAX_CHANNEL_TARGET_GROUPS = 5000;

/** 归一后的频道单独目标。无效值返回 null。 */
export function channelTargetOf(override?: ChannelOverride): ChannelGroupTarget | null {
  const raw = override?.target_group;
  if (!raw) return null;
  const mode = String(raw.mode ?? '').trim().toLowerCase();
  const clean = String(raw.value ?? '')
    .replace(/[\u0000-\u001f\u007f-\u009f]/g, '')
    .trim();
  if (!clean || !['map', 'existing', 'new'].includes(mode)) return null;
  return { mode, value: clean };
}

/** 从预检行取生效的频道单独目标。 */
export function channelTargetFromRow(
  value?: { mode?: string; value?: string } | null,
): ChannelGroupTarget | null {
  if (!value) return null;
  const mode = String(value.mode ?? '').trim().toLowerCase();
  const clean = String(value.value ?? '')
    .replace(/[\u0000-\u001f\u007f-\u009f]/g, '')
    .trim();
  if (!clean || !['map', 'existing', 'new'].includes(mode)) return null;
  return { mode, value: clean };
}

/** 覆盖项是否包含名称或有效非默认动作。 */
export function hasNameOrAction(override: ChannelOverride): boolean {
  const action = String(override.action ?? '').trim().toLowerCase();
  const name = String(override.new_name ?? '').trim();
  return Boolean(name) || (action !== '' && action !== 'default');
}

/** 当前覆盖表里的覆盖条数（不含只有目标的项）。 */
export function overrideCount(overrides: Record<string, ChannelOverride>): number {
  return Object.values(overrides).filter((item) => hasNameOrAction(item)).length;
}

/** 当前覆盖表里的单独目标条数。 */
export function targetCount(overrides: Record<string, ChannelOverride>): number {
  return Object.values(overrides).filter((item) => channelTargetOf(item) !== null).length;
}

export type ScopeView = {
  rows: import('../api').PreviewChannel[];
  total: number;
  truncated: boolean;
};

/** 快照 scope 的缓存键。分组名可以是 `all`，所以不能直接用字面量。 */
export const ALL_SCOPE_KEY = '';

export function scopeKey(scope: string | null): string {
  return scope === null ? ALL_SCOPE_KEY : `g:${scope}`;
}

export type SnapshotStatus =
  | 'none'
  | 'reading'
  | 'ready'
  | 'stale'
  | 'expired'
  | 'uncached'
  | 'error';

/** 前端缓存的一份预检快照。 */
export type StoredSnapshot = {
  serverId: string | null;
  fetchedAt: number;
  expiresAt: number;
  fetchSignature: string;
  dataSignature: string;
  rowsSignature: string;
  groups: import('../api').PreviewGroup[];
  counts: import('../api').PreviewCounts;
  ruleStats: import('../api').PreviewRuleStat[];
  globalRuleStats: import('../api').PreviewRuleStat[];
  nameSample: import('../api').PreviewNameSample[];
  sample: import('../api').SubsPreview['sample'];
  trace: import('../api').SubsPreview['trace'];
  warnings: string[];
  sync: import('../api').PreviewSync | null;
  scopes: Map<string, ScopeView>;
  /** 已加载过的频道行。只用于名称建议，行规则变化时不清空。 */
  nameRows: import('../api').PreviewChannel[];
  channelTotal: number;
};

let uidCounter = 0;

export function newUid(): string {
  uidCounter += 1;
  if (typeof crypto !== 'undefined' && 'randomUUID' in crypto) {
    return crypto.randomUUID();
  }
  return `r${Date.now().toString(36)}-${uidCounter}`;
}

export function editableRuleFromWire(rule: NameRule): EditableRule {
  const values = wireRuleValues(rule) as { kind: string; pattern: string }[];
  const shown = values.length > 0 ? values : [{ kind: 'literal', pattern: '' }];
  return {
    uid: newUid(),
    values: shown.map((value) => ({
      id: newUid(),
      kind: value.kind,
      pattern: value.pattern,
    })),
    replacement: stripControls(rule?.replacement),
  };
}

export function editableRulesFromWire(rules?: NameRule[]): EditableRule[] {
  return (rules ?? []).map(editableRuleFromWire);
}

export function wireRuleFromEditable(rule: EditableRule): NameRule {
  return buildWireRule(
    rule.values.map(({ kind, pattern }) => ({ kind, pattern })),
    rule.replacement,
  );
}

export function wireRulesFromEditable(rules: EditableRule[]): NameRule[] {
  return rules.map(wireRuleFromEditable);
}

export function toEditable(source: Source): EditableSource {
  const copy = JSON.parse(JSON.stringify(source)) as Source;
  return {
    ...copy,
    name_rules: editableRulesFromWire(copy.name_rules),
  };
}

export function toSource(editable: EditableSource): Source {
  const rules = wireRulesFromEditable(editable.name_rules);
  return cleanSource({ ...editable, name_rules: rules });
}

function cleanTargets(map: Record<string, string>): Record<string, string> {
  return Object.fromEntries(
    Object.entries(map ?? {})
      .map(([from, to]) => [from.trim(), String(to ?? '').trim()] as const)
      .filter(([from, to]) => from !== '' && to !== ''),
  );
}

/** 逐组白名单：trim、去空、去重、稳定排序。 */
export function cleanGroupInclude(
  map: Record<string, string[]> | undefined,
): Record<string, string[]> {
  const out: Record<string, string[]> = {};
  const entries = Object.entries(map ?? {}).sort(([a], [b]) => a.localeCompare(b));
  for (const [rawKey, values] of entries) {
    const key = rawKey.trim();
    if (!key || /[\u0000-\u001f\u007f]/.test(key)) continue;
    const patterns = [...new Set((values ?? []).map((value) => value.trim()).filter(Boolean))];
    patterns.sort();
    if (patterns.length > 0) out[key] = patterns;
  }
  return out;
}

/** 质量三态映射：去控制字符、trim、去空、按键序确定性去重。
 *
 * `keepUnitSeparator` 用于频道规则键：`name:` 键用 `\u001f` 分隔分组与名称。
 */
export function cleanQualityMap(
  map: Record<string, boolean> | undefined,
  keepUnitSeparator = false,
): Record<string, boolean> {
  const out: Record<string, boolean> = {};
  const entries = Object.entries(map ?? {}).sort(([a], [b]) => a.localeCompare(b));
  const strip = keepUnitSeparator
    ? /[\u0000-\u001e\u007f]/g
    : /[\u0000-\u001f\u007f]/g;
  for (const [rawKey, value] of entries) {
    const key = rawKey.replace(strip, '').trim();
    if (!key) continue;
    out[key] = value;
  }
  return out;
}

/** 质量覆盖：浅拷贝后删除空值，保留阈值与未知键。全空返回 null。 */
export function cleanQuality(
  value: Source['quality'] | undefined,
): Source['quality'] {
  if (!value) return null;
  const out: Record<string, unknown> = {};
  for (const [key, item] of Object.entries(value)) {
    if (item === null || item === undefined) continue;
    if (typeof item === 'string' && item.trim() === '') continue;
    out[key] = item;
  }
  return Object.keys(out).length > 0 ? (out as Source['quality']) : null;
}

/** 质量三态写入。`null` 表示继承，删除键。 */
export function setQualityToggle(
  map: Record<string, boolean> | undefined,
  key: string,
  value: boolean | null,
): Record<string, boolean> {
  const next = { ...(map ?? {}) };
  if (value === null) delete next[key];
  else next[key] = value;
  return next;
}

/** 源频道质量键：按地址。`address_hash` 缺失时回退完整 URL 哈希。 */
export function qualityKeyOf(row: {
  key: string;
  url_hash: string;
  address_hash?: string;
}): string {
  const hash = (row.address_hash ?? row.url_hash).trim();
  return hash ? `url:${hash}` : row.key;
}

/**
 * 把旧规则键迁移为地址键。
 *
 * 只迁移当前行能唯一匹配的键。`url:` 键保留。
 */
export function migrateQualityKeysToUrl(
  map: Record<string, boolean>,
  rows: { key: string; url_hash: string; address_hash?: string }[],
): { next: Record<string, boolean>; changed: boolean } {
  const byRule = new Map<string, string[]>();
  const byStripped = new Map<string, string[]>();
  const byUrl = new Map<string, string[]>();
  const push = (index: Map<string, string[]>, key: string, target: string) => {
    const list = index.get(key) ?? [];
    list.push(target);
    index.set(key, list);
  };
  for (const row of rows) {
    const target = qualityKeyOf(row);
    push(byRule, row.key, target);
    push(byStripped, row.key.replace(/\u001f/g, ''), target);
    push(byUrl, `url:${row.url_hash}`, target);
  }
  const next = { ...map };
  let changed = false;
  for (const [key, value] of Object.entries(map)) {
    const urlTarget = byUrl.get(key);
    if (key.startsWith('url:') && !urlTarget) continue;
    const candidates = urlTarget ?? byRule.get(key) ?? byStripped.get(key);
    if (!candidates || new Set(candidates).size !== 1) continue;
    const target = candidates[0];
    if (target === key) continue;
    delete next[key];
    if (!Object.prototype.hasOwnProperty.call(next, target)) next[target] = value;
    changed = true;
  }
  return { next, changed };
}

/** 每天时间：trim、去空、排序、去重；格式由保存前校验。 */
export function cleanDailyTimes(times: string[] | undefined): string[] {
  return [...new Set((times ?? []).map((value) => value.trim()).filter(Boolean))].sort();
}

/** 保存前的归一。剥掉空动作、空覆盖与前端 uid。 */
export function cleanSource(source: Source): Source {
  const proxy = source.proxy?.addr.trim() ? source.proxy : null;
  const mode = source.mode.trim() || 'aggregate';
  const sync = mode === 'sync';
  const overrides: [string, ChannelOverride][] = [];
  const stripControls = (value: string) => value.replace(/[\u0000-\u001f\u007f-\u009f]/g, '');
  for (const [rawKey, value] of Object.entries(source.channel_overrides ?? {})) {
    const key = rawKey.trim();
    if (!key) continue;
    const next: ChannelOverride = { ...value };
    if (next.tvg_id !== undefined) next.tvg_id = next.tvg_id.trim().toLowerCase();
    if (next.name !== undefined) next.name = next.name.trim();
    if (next.group !== undefined) next.group = next.group.trim();
    if (next.url_hash !== undefined) next.url_hash = next.url_hash.trim().toLowerCase();
    if (next.action !== undefined) next.action = next.action.trim().toLowerCase();
    const name = next.new_name ? stripControls(next.new_name).trim() : '';
    if (name) next.new_name = name;
    else delete next.new_name;
    if (!next.action || next.action === 'default') delete next.action;
    const target = next.target_group;
    if (target) {
      const targetControls = /[\u0000-\u001f\u007f-\u009f]/g;
      const mode = String(target.mode ?? '')
        .replace(targetControls, '')
        .trim()
        .toLowerCase();
      const value = String(target.value ?? '')
        .replace(targetControls, '')
        .trim();
      if (mode || value) next.target_group = { mode, value };
      else delete next.target_group;
    } else {
      delete next.target_group;
    }
    if (next.new_name || next.action || next.target_group) overrides.push([key, next]);
  }
  return {
    ...source,
    name: source.name.trim(),
    url: source.url.trim(),
    mode,
    schedule: source.schedule.trim() || 'inherit',
    playback_mode: source.playback_mode.trim() || 'auto',
    format: source.format.trim() || 'auto',
    unlisted_groups: source.unlisted_groups.trim() || 'keep',
    group_prefix: stripControls(source.group_prefix),
    proxy,
    merge_into: sync ? cleanTargets(source.merge_into) : {},
    merge_new: sync ? cleanTargets(source.merge_new) : {},
    group_include: cleanGroupInclude(source.group_include),
    sync_daily_times: cleanDailyTimes(source.sync_daily_times),
    name_rules: (source.name_rules ?? []).map(cleanWireRule),
    channel_overrides: Object.fromEntries(overrides),
    quality: cleanQuality(source.quality),
    quality_groups: cleanQualityMap(source.quality_groups),
    quality_channels: cleanQualityMap(source.quality_channels, true),
  };
}

/** 稳定序列化：对象键排序，避免映射顺序造成假脏。 */
export function stableStringify(value: unknown): string {
  if (Array.isArray(value)) {
    return `[${value.map((item) => stableStringify(item)).join(',')}]`;
  }
  if (value && typeof value === 'object') {
    const object = value as Record<string, unknown>;
    return `{${Object.keys(object)
      .sort()
      .map((key) => `${JSON.stringify(key)}:${stableStringify(object[key])}`)
      .join(',')}}`;
  }
  return JSON.stringify(value) ?? 'null';
}

export function isDirty(draft: EditableSource, baseline: Source): boolean {
  return stableStringify(toSource(draft)) !== stableStringify(cleanSource(baseline));
}

/** 只读自有键。分组名可能撞上 `constructor` 等原型属性。 */
export function ownValue(map: Record<string, string>, key: string): string {
  return Object.prototype.hasOwnProperty.call(map, key) ? map[key] ?? '' : '';
}

/** 每一行的目标方式。已选已有组时优先，与后端一致。 */
export function targetModeOf(
  source: Source,
  name: string,
): 'default' | 'new' | 'existing' {
  if (Object.prototype.hasOwnProperty.call(source.merge_into, name)) return 'existing';
  if (Object.prototype.hasOwnProperty.call(source.merge_new, name)) return 'new';
  return 'default';
}

/** 后端未知的分组方式按 `keep`。 */
export function groupModeOf(source: Source): 'keep' | 'map' | 'merge' {
  const mode = source.group_mode.trim();
  return mode === 'map' || mode === 'merge' ? mode : 'keep';
}

/** 有键的项。后端 `map.is_empty()` 只看键，值可以为空。 */
export function mapHasKeys(map: Record<string, string>): boolean {
  return Object.keys(map).some((key) => key.trim() !== '');
}

/** 有非空值的项。逐行目标保存前会清掉空值。 */
export function mapHasValues(map: Record<string, string>): boolean {
  return Object.keys(cleanTargets(map)).length > 0;
}

/** `unlisted_groups` 原样读取。`drop` 是有效配置，不做归一。 */
export function unlistedModeOf(source: Source): 'keep' | 'drop' {
  return source.unlisted_groups.trim() === 'drop' ? 'drop' : 'keep';
}

/**
 * 一个源分组的最终分组名。`null` 表示丢弃。
 *
 * 规则与 `src/subs.rs` 的 `GroupRules::target` 一致：
 * 逐行目标 → 分组方式 → 改名表 → 映射外分组。
 */
export function finalGroupOf(
  source: Source,
  original: string,
  resolveExisting: (id: string) => string,
  unlistedDrop: boolean,
): string | null {
  const sync = source.mode === 'sync';
  const existing = sync ? ownValue(source.merge_into, original).trim() : '';
  const fresh = sync ? ownValue(source.merge_new, original).trim() : '';
  if (existing) return resolveExisting(existing);
  if (fresh) return fresh;
  const mode = groupModeOf(source);
  const merge = source.merge_group.trim();
  const listed = Object.prototype.hasOwnProperty.call(source.group_map, original);
  const mapped = listed ? ownValue(source.group_map, original).trim() : '';
  if (!listed) {
    if (unlistedDrop) return null;
    return mode === 'merge' && merge ? merge : original;
  }
  if (mode === 'merge' && merge) return merge;
  if (mode === 'map' && mapped) return mapped;
  return original;
}

export function prefixFor(value: string): string {
  const prefix = value.replace(/[\u0000-\u001f\u007f-\u009f]/g, '');
  return prefix.trim() === '' ? '' : prefix;
}

/** 显示用最终分组：托管且非并入已有组时加前缀。 */
export function displayGroupOf(
  source: Source,
  original: string,
  resolveExisting: (id: string) => string,
  unlistedDrop: boolean,
): string | null {
  const target = finalGroupOf(source, original, resolveExisting, unlistedDrop);
  if (target === null) return null;
  const prefix =
    source.mode === 'sync' && targetModeOf(source, original) !== 'existing'
      ? prefixFor(source.group_prefix)
      : '';
  return `${prefix}${target}`;
}

/** 频道单独目标的显示分组。继承分组目标时返回 null。 */
export function channelTargetDisplay(
  source: Source,
  target: ChannelGroupTarget,
  resolveExisting: (id: string) => string,
): string {
  if (target.mode === 'existing') return resolveExisting(target.value);
  const prefix = source.mode === 'sync' ? prefixFor(source.group_prefix) : '';
  return `${prefix}${target.value}`;
}

/** 结合原分组默认目标解析频道目标显示名。 */
export function channelTargetDisplayInGroup(
  source: Source,
  original: string,
  target: ChannelGroupTarget,
  resolveExisting: (id: string) => string,
  unlistedDrop: boolean,
): string {
  if (target.mode === 'map') {
    const rawDefault = finalGroupOf(source, original, resolveExisting, unlistedDrop);
    if (rawDefault === target.value) {
      return (
        displayGroupOf(source, original, resolveExisting, unlistedDrop) ?? target.value
      );
    }
  }
  return channelTargetDisplay(source, target, resolveExisting);
}

/** 有效频道最终分组。返回 `null` 表示丢弃。 */
export function channelFinalGroupOf(
  source: Source,
  original: string,
  override: ChannelOverride | undefined,
  resolveExisting: (id: string) => string,
  unlistedDrop: boolean,
  rowTarget?: ChannelGroupTarget | null,
): string | null {
  const target =
    override === undefined ? rowTarget ?? null : channelTargetOf(override);
  if (target) {
    return channelTargetDisplayInGroup(
      source,
      original,
      target,
      resolveExisting,
      unlistedDrop,
    );
  }
  return displayGroupOf(source, original, resolveExisting, unlistedDrop);
}

/**
 * 切到聚合时清理不支持的频道目标。返回新覆盖表与被清除的目标条数。
 * `map` 目标保留；清理后没有字段的项删除。
 */
export function stripAggregateTargets(
  overrides: Record<string, ChannelOverride>,
): { next: Record<string, ChannelOverride>; cleared: number } {
  const next: Record<string, ChannelOverride> = {};
  let cleared = 0;
  for (const [key, value] of Object.entries(overrides)) {
    const target = value.target_group;
    const mode = String(target?.mode ?? '').trim().toLowerCase();
    if (target && (mode === 'existing' || mode === 'new')) {
      const copy: ChannelOverride = { ...value };
      delete copy.target_group;
      if (hasNameOrAction(copy)) next[key] = copy;
      cleared += 1;
    } else {
      next[key] = value;
    }
  }
  return { next, cleared };
}

export function lines(value: string): string[] {
  return value
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean);
}

export function mapText(map: Record<string, string>): string {
  return Object.entries(map)
    .map(([from, to]) => `${from}=${to}`)
    .join('\n');
}

export function parseMap(text: string): Record<string, string> {
  const map: Record<string, string> = {};
  for (const line of lines(text)) {
    const index = line.indexOf('=');
    if (index <= 0) continue;
    const key = line.slice(0, index).trim();
    const value = line.slice(index + 1).trim();
    if (key) map[key] = value;
  }
  return map;
}
