/** 预检快照的前端缓存与请求。一次读取，多处重算。 */

import { api, ApiError, UNAUTHORIZED_EVENT } from '../api';
import type { ChannelOverride, SubsPreview } from '../api';
import {
  ALL_SCOPE_KEY,
  cleanSource,
  scopeKey,
  stableStringify,
  toSource,
  type EditableSource,
  type StoredSnapshot,
} from './model';

const CACHE_TTL_MS = 30 * 60 * 1000;
const CACHE_MAX = 3;
const SCOPE_MAX = 3;

type CacheEntry = StoredSnapshot & { cachedAt: number };

const cache = new Map<string, CacheEntry>();

/** 行基础状态受频道目标影响，改名/动作由本地派生。 */
function targetOverridesSignature(
  overrides: Record<string, ChannelOverride> | undefined,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [key, item] of Object.entries(overrides ?? {})) {
    const target = item.target_group;
    if (!target) continue;
    const mode = String(target.mode ?? '').trim().toLowerCase();
    const value = String(target.value ?? '').trim();
    if (mode || value) out[key] = { mode, value };
  }
  return out;
}

function signatures(source: EditableSource) {
  const plain = cleanSource(toSource(source));
  const {
    quality: _quality,
    quality_groups: _groups,
    quality_channels: _channels,
    ...withoutQuality
  } = plain;
  const { channel_overrides: _overrides, ...withoutOverrides } = withoutQuality;
  return {
    fetch: stableStringify({
      url: plain.url,
      headers: plain.headers,
      proxy: plain.proxy?.addr.trim() ? plain.proxy : null,
      mode: plain.mode,
    }),
    // 数据签名保留频道覆盖：改名、保留与排除都要触发预检重算。
    data: stableStringify(withoutQuality),
    // 行签名只跟随单独目标：目标会改变分组过滤结果，改名与动作由本地派生。
    rows: stableStringify({
      ...withoutOverrides,
      channel_targets: targetOverridesSignature(plain.channel_overrides),
    }),
  };
}

function fromPreview(data: SubsPreview, sigs: { fetch: string; data: string; rows: string }): StoredSnapshot {
  const scopes = new Map<string, import('./model').ScopeView>();
  if (data.channels) {
    scopes.set(scopeKey(null), {
      rows: data.channels,
      total: data.channels_scope_total,
      truncated: data.channels_scope_truncated,
    });
  }
  return {
    serverId: data.snapshot?.id ?? null,
    fetchedAt: data.snapshot?.fetched_at ?? 0,
    expiresAt: data.snapshot?.expires_at ?? 0,
    fetchSignature: sigs.fetch,
    dataSignature: sigs.data,
    rowsSignature: sigs.rows,
    groups: data.groups ?? [],
    counts: data.counts,
    ruleStats: data.rule_stats ?? [],
    globalRuleStats: data.global_rule_stats ?? [],
    nameSample: data.name_sample ?? [],
    sample: data.sample ?? [],
    trace: data.trace,
    warnings: data.warnings ?? [],
    sync: data.sync ?? null,
    scopes,
    nameRows: data.channels ?? [],
    channelTotal: data.channel_total,
  };
}

function put(key: string, snapshot: StoredSnapshot): void {
  cache.delete(key);
  if (cache.size >= CACHE_MAX) {
    const oldest = cache.keys().next().value;
    if (oldest) cache.delete(oldest);
  }
  cache.set(key, { ...snapshot, cachedAt: Date.now() });
}

export function cacheSnapshot(key: string, snapshot: StoredSnapshot): void {
  put(key, snapshot);
}

export function getCachedSnapshot(key: string): StoredSnapshot | null {
  const entry = cache.get(key);
  if (!entry) return null;
  if (Date.now() - entry.cachedAt > CACHE_TTL_MS) {
    cache.delete(key);
    return null;
  }
  // 访问即续期 LRU。
  cache.delete(key);
  cache.set(key, entry);
  return entry;
}

export function dropSnapshot(key: string): void {
  cache.delete(key);
}

export function moveSnapshotKey(from: string, to: string): void {
  if (from === to) return;
  const entry = cache.get(from);
  if (!entry) return;
  cache.delete(from);
  cache.delete(to);
  cache.set(to, { ...entry, cachedAt: Date.now() });
}

export function clearSnapshots(): void {
  cache.clear();
}

if (typeof window !== 'undefined') {
  window.addEventListener(UNAUTHORIZED_EVENT, clearSnapshots);
}

function trimScopes(
  scopes: Map<string, import('./model').ScopeView>,
  keep: string,
): Map<string, import('./model').ScopeView> {
  if (scopes.size <= SCOPE_MAX) return scopes;
  const all = scopes.get(ALL_SCOPE_KEY);
  const others = [...scopes.keys()].filter((key) => key !== ALL_SCOPE_KEY && key !== keep);
  const room = SCOPE_MAX - (all ? 1 : 0) - (keep !== ALL_SCOPE_KEY ? 1 : 0);
  const next = new Map<string, import('./model').ScopeView>();
  if (all) next.set(ALL_SCOPE_KEY, all);
  const recent = room > 0 ? others.slice(-room) : [];
  for (const key of recent) {
    const value = scopes.get(key);
    if (value) next.set(key, value);
  }
  const current = scopes.get(keep);
  if (current) next.set(keep, current);
  return next;
}

/** 合并已加载行，保留名称建议所需的原名与分组。 */
function mergeNameRows(
  existing: import('../api').PreviewChannel[],
  incoming: import('../api').PreviewChannel[] | undefined,
): import('../api').PreviewChannel[] {
  if (!incoming || incoming.length === 0) return existing;
  const map = new Map(existing.map((row) => [row.key, row]));
  for (const row of incoming) map.set(row.key, row);
  const rows = [...map.values()];
  return rows.length > 12000 ? rows.slice(rows.length - 12000) : rows;
}

/** 首次手动读取。无 snapshot_id，服务端抓取并保存。 */
export async function readSnapshot(source: EditableSource): Promise<StoredSnapshot> {
  const sigs = signatures(source);
  const data = await api<SubsPreview>('POST', '/subs/preview', {
    source: cleanSource(toSource(source)),
    want_channels: true,
  });
  return fromPreview(data, sigs);
}

/** 从已有快照重算。`withRows` 时才请求当前 scope 的频道行。 */
export async function recalcSnapshot(
  source: EditableSource,
  snapshot: StoredSnapshot,
  options: { withRows: boolean; originalGroup: string | null },
): Promise<StoredSnapshot> {
  if (!snapshot.serverId) {
    throw new ApiError(409, '频道快照不可用，请重新读取', 'snapshot_expired');
  }
  const sigs = signatures(source);
  const data = await api<SubsPreview>('POST', '/subs/preview', {
    source: cleanSource(toSource(source)),
    snapshot_id: snapshot.serverId,
    original_group: options.originalGroup ?? undefined,
    want_channels: options.withRows,
  });
  const next: StoredSnapshot = {
    ...snapshot,
    serverId: data.snapshot?.id ?? snapshot.serverId,
    fetchedAt: data.snapshot?.fetched_at ?? snapshot.fetchedAt,
    expiresAt: data.snapshot?.expires_at ?? snapshot.expiresAt,
    fetchSignature: sigs.fetch,
    dataSignature: sigs.data,
    groups: data.groups ?? snapshot.groups,
    counts: data.counts,
    ruleStats: data.rule_stats ?? snapshot.ruleStats,
    globalRuleStats: data.global_rule_stats ?? snapshot.globalRuleStats,
    nameSample: data.name_sample ?? snapshot.nameSample,
    sample: data.sample ?? snapshot.sample,
    trace: data.trace ?? snapshot.trace,
    warnings: data.warnings ?? snapshot.warnings,
    sync: data.sync ?? null,
    channelTotal: data.channel_total,
    nameRows: mergeNameRows(snapshot.nameRows, options.withRows ? data.channels : undefined),
  };
  if (options.withRows) {
    const scope = scopeKey(options.originalGroup);
    const scopes =
      sigs.rows === snapshot.rowsSignature
        ? new Map(snapshot.scopes)
        : new Map<string, import('./model').ScopeView>();
    scopes.delete(scope);
    scopes.set(scope, {
      rows: data.channels ?? [],
      total: data.channels_scope_total,
      truncated: data.channels_scope_truncated,
    });
    next.scopes = trimScopes(scopes, scope);
    next.rowsSignature = sigs.rows;
  }
  return next;
}

export function snapshotSignatures(source: EditableSource) {
  return signatures(source);
}
