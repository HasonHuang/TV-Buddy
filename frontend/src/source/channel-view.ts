/** 频道行的本地派生。与服务端返回的 base_state 保持一致。 */

import type { ChannelOverride, PreviewChannel } from '../api';

export type RowAction = 'default' | 'keep' | 'exclude';
export type RowState = 'visible' | 'excluded' | 'kept' | 'filtered' | 'group_filtered';

export type RowView = {
  row: PreviewChannel;
  override?: ChannelOverride;
  action: RowAction;
  state: RowState;
  name: string;
  renamed: boolean;
};

export function actionOf(override?: ChannelOverride): RowAction {
  return override?.action === 'keep' || override?.action === 'exclude'
    ? override.action
    : 'default';
}

export function viewOf(
  row: PreviewChannel,
  overrides: Record<string, ChannelOverride>,
): RowView {
  const override = overrides[row.key];
  const action = actionOf(override);
  const base = row.base_state;
  const name = override?.new_name?.trim() ? override.new_name : row.base_name || row.raw_name;
  let state: RowState = 'visible';
  if (base === 'group_dropped' || base === 'global_excluded') {
    state = 'filtered';
  } else if (action === 'exclude') {
    state = base === 'kept' ? 'excluded' : base === 'group_not_in_include' ? 'group_filtered' : 'filtered';
  } else if (action === 'keep') {
    state = base === 'kept' ? 'visible' : 'kept';
  } else if (base === 'group_not_in_include') {
    state = 'group_filtered';
  } else {
    state = base === 'kept' ? 'visible' : 'filtered';
  }
  return {
    row,
    override,
    action,
    state,
    name,
    renamed: Boolean(override?.new_name?.trim()),
  };
}

export function canKeep(view: RowView): boolean {
  return (
    view.row.base_state !== 'group_dropped' &&
    view.row.base_state !== 'global_excluded'
  );
}

export function canExclude(view: RowView): boolean {
  return view.row.base_state === 'kept';
}

export function canRename(view: RowView): boolean {
  return (
    !view.row.fixed &&
    view.row.base_state !== 'group_dropped' &&
    view.row.base_state !== 'global_excluded'
  );
}

export function baseOverride(row: PreviewChannel, current?: ChannelOverride): ChannelOverride {
  return {
    tvg_id: current?.tvg_id ?? row.tvg_id,
    name: current?.name ?? row.raw_name,
    group: current?.group ?? row.original_group,
    url_hash: current?.url_hash ?? row.url_hash,
    new_name: current?.new_name ?? null,
    action: current?.action ?? '',
  };
}

export function stateLabel(state: RowState, base: string): string {
  if (state === 'excluded') return '已排除';
  if (state === 'kept') return '保留救回';
  if (state === 'visible') return '输出可见';
  if (state === 'group_filtered') return '组内未保留';
  if (base === 'group_dropped') return '分组丢弃';
  if (base === 'global_excluded') return '全局排除';
  if (base === 'not_in_include') return '未命中只保留';
  if (base === 'source_excluded') return '源排除';
  return '被过滤';
}

export function stateTone(state: RowState, base: string): string {
  if (state === 'excluded') return 'warn';
  if (state === 'kept') return 'ok';
  if (state === 'visible') return 'info';
  if (base === 'global_excluded' || base === 'group_dropped') return 'danger';
  return 'muted';
}

export function setAction(
  overrides: Record<string, ChannelOverride>,
  view: RowView,
  action: RowAction,
): Record<string, ChannelOverride> {
  const next = { ...overrides };
  if (action === 'default') {
    const current = next[view.row.key];
    if (current?.new_name?.trim()) next[view.row.key] = { ...current, action: '' };
    else delete next[view.row.key];
  } else {
    next[view.row.key] = {
      ...baseOverride(view.row, next[view.row.key]),
      action,
    };
  }
  return next;
}

export function clearRename(
  overrides: Record<string, ChannelOverride>,
  view: RowView,
): Record<string, ChannelOverride> {
  const next = { ...overrides };
  const current = next[view.row.key];
  if (!current) return next;
  const copy: ChannelOverride = { ...current, new_name: null };
  if (copy.action) next[view.row.key] = copy;
  else delete next[view.row.key];
  return next;
}

export function commitRename(
  overrides: Record<string, ChannelOverride>,
  view: RowView,
  value: string,
): Record<string, ChannelOverride> {
  const next = { ...overrides };
  const current = next[view.row.key];
  const name = value.trim();
  // 输入与原名相同时通常表示“清除覆盖”；但若源级规则已经改了名，
  // 用户输入当前显示名就是要把结果固定下来。
  const shouldStore = renameWouldStore(view, name);
  if (shouldStore) {
    next[view.row.key] = {
      ...baseOverride(view.row, current),
      new_name: name,
    };
  } else if (current) {
    const copy: ChannelOverride = { ...current, new_name: null };
    if (copy.action) next[view.row.key] = copy;
    else delete next[view.row.key];
  }
  return next;
}

/** 这次输入是否会新增/更新频道改名覆盖。 */
export function renameWouldStore(view: RowView, value: string): boolean {
  const name = value.trim();
  if (!name) return false;
  return name !== view.row.raw_name || view.row.base_name !== view.row.raw_name;
}

export function bulkAction(
  overrides: Record<string, ChannelOverride>,
  views: Map<string, RowView>,
  keys: Iterable<string>,
  action: RowAction,
): { next: Record<string, ChannelOverride>; done: number; skipped: number } {
  const next = { ...overrides };
  let done = 0;
  let skipped = 0;
  for (const key of keys) {
    const view = views.get(key);
    if (!view) {
      skipped += 1;
      continue;
    }
    if (action === 'keep' && !canKeep(view)) {
      skipped += 1;
      continue;
    }
    if (action === 'exclude' && !canExclude(view)) {
      skipped += 1;
      continue;
    }
    if (action === 'default') {
      const current = next[key];
      if (current?.new_name?.trim()) next[key] = { ...current, action: '' };
      else delete next[key];
    } else {
      next[key] = { ...baseOverride(view.row, next[key]), action };
    }
    done += 1;
  }
  return { next, done, skipped };
}

export function bulkClearRename(
  overrides: Record<string, ChannelOverride>,
  views: Map<string, RowView>,
  keys: Iterable<string>,
): { next: Record<string, ChannelOverride>; done: number } {
  const next = { ...overrides };
  let done = 0;
  for (const key of keys) {
    const view = views.get(key);
    if (!view) continue;
    const current = next[key];
    if (!current?.new_name?.trim()) continue;
    next[key] = { ...current, new_name: null };
    if (!next[key].action) delete next[key];
    done += 1;
  }
  return { next, done };
}

export function summarize(views: RowView[]): {
  visible: number;
  excluded: number;
  kept: number;
  filtered: number;
  groupFiltered: number;
  renamed: number;
} {
  const counts = {
    visible: 0,
    excluded: 0,
    kept: 0,
    filtered: 0,
    groupFiltered: 0,
    renamed: 0,
  };
  for (const view of views) {
    if (view.state === 'group_filtered') counts.groupFiltered += 1;
    else counts[view.state] += 1;
    if (view.renamed) counts.renamed += 1;
  }
  return counts;
}

/** 新增覆盖键的预计数量，用于 5000/源上限。 */
export function projectedOverrides(
  overrides: Record<string, ChannelOverride>,
  keys: Iterable<string>,
): number {
  const existing = new Set(Object.keys(overrides));
  for (const key of keys) existing.add(key);
  return existing.size;
}
