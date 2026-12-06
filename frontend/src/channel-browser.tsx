import { useEffect, useMemo, useRef, useState } from 'react';

import type { ChannelOverride, PreviewChannel } from './api';
import { Icon } from './icons';
import { Badge, Loading, Modal, Select } from './ui';

const PAGE_SIZE = 200;

type StateFilter = 'all' | 'visible' | 'excluded' | 'kept' | 'filtered';

type RowView = {
  row: PreviewChannel;
  override?: ChannelOverride;
  action: 'default' | 'keep' | 'exclude';
  state: 'visible' | 'excluded' | 'kept' | 'filtered';
  name: string;
};

const STATE_OPTIONS: { value: StateFilter; label: string; desc?: string }[] = [
  { value: 'all', label: '全部' },
  { value: 'visible', label: '输出可见' },
  { value: 'excluded', label: '已排除' },
  { value: 'kept', label: '保留救回' },
  { value: 'filtered', label: '被过滤' },
];

function actionOf(override?: ChannelOverride): 'default' | 'keep' | 'exclude' {
  return override?.action === 'keep' || override?.action === 'exclude'
    ? override.action
    : 'default';
}

function viewOf(row: PreviewChannel, overrides: Record<string, ChannelOverride>): RowView {
  const override = overrides[row.key];
  const action = actionOf(override);
  const base = row.base_state;
  const name = override?.new_name?.trim() ? override.new_name : row.base_name || row.raw_name;
  let state: RowView['state'] = 'visible';
  if (base === 'group_dropped' || base === 'global_excluded') {
    state = 'filtered';
  } else if (action === 'exclude') {
    state = base === 'kept' ? 'excluded' : 'filtered';
  } else if (action === 'keep') {
    state = base === 'kept' ? 'visible' : 'kept';
  } else {
    state = base === 'kept' ? 'visible' : 'filtered';
  }
  return { row, override, action, state, name };
}

function canKeep(view: RowView): boolean {
  return (
    view.row.base_state !== 'group_dropped' &&
    view.row.base_state !== 'global_excluded'
  );
}

function canExclude(view: RowView): boolean {
  return view.row.base_state === 'kept';
}

function canRename(view: RowView): boolean {
  return (
    !view.row.fixed &&
    view.row.base_state !== 'group_dropped' &&
    view.row.base_state !== 'global_excluded'
  );
}

function baseOverride(row: PreviewChannel, current?: ChannelOverride): ChannelOverride {
  return {
    tvg_id: current?.tvg_id ?? row.tvg_id,
    name: current?.name ?? row.raw_name,
    group: current?.group ?? row.original_group,
    url_hash: current?.url_hash ?? row.url_hash,
    new_name: current?.new_name ?? null,
    action: current?.action ?? '',
  };
}

function stateLabel(state: RowView['state'], base: string): string {
  if (state === 'excluded') return '已排除';
  if (state === 'kept') return '保留救回';
  if (state === 'visible') return '输出可见';
  if (base === 'group_dropped') return '分组丢弃';
  if (base === 'global_excluded') return '全局排除';
  if (base === 'not_in_include') return '未命中只保留';
  if (base === 'source_excluded') return '源排除';
  return '被过滤';
}

function stateTone(state: RowView['state'], base: string): string {
  if (state === 'excluded') return 'warn';
  if (state === 'kept') return 'ok';
  if (state === 'visible') return 'info';
  if (base === 'global_excluded' || base === 'group_dropped') return 'danger';
  return 'muted';
}

/** 频道保留与排除浏览器。 */
export function ChannelBrowser({
  title,
  channels,
  total,
  truncated,
  warnings,
  overrides,
  busy,
  error,
  onChange,
  onRefresh,
  onClose,
}: {
  title: string;
  channels: PreviewChannel[];
  total: number;
  truncated: boolean;
  warnings: string[];
  overrides: Record<string, ChannelOverride>;
  busy?: boolean;
  error?: string;
  onChange: (next: Record<string, ChannelOverride>) => void;
  onRefresh: () => void;
  onClose: () => void;
}) {
  const [keyword, setKeyword] = useState('');
  const [filter, setFilter] = useState<StateFilter>('all');
  const [page, setPage] = useState(1);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [editingKey, setEditingKey] = useState('');
  const [editingName, setEditingName] = useState('');
  const searchRef = useRef<HTMLInputElement>(null);
  const selectAllRef = useRef<HTMLInputElement>(null);

  const views = useMemo(
    () => channels.map((row) => viewOf(row, overrides)),
    [channels, overrides],
  );
  const viewByKey = useMemo(
    () => new Map(views.map((view) => [view.row.key, view])),
    [views],
  );
  const counts = useMemo(() => {
    const next = { visible: 0, excluded: 0, kept: 0, filtered: 0 };
    for (const view of views) next[view.state] += 1;
    return next;
  }, [views]);

  const filtered = useMemo(() => {
    const needle = keyword.trim().toLowerCase();
    return views.filter((view) => {
      if (filter !== 'all' && view.state !== filter) return false;
      if (!needle) return true;
      const { row } = view;
      return [row.raw_name, view.name, row.group, row.tvg_id, row.current_name ?? '']
        .join(' ')
        .toLowerCase()
        .includes(needle);
    });
  }, [views, filter, keyword]);

  const pageCount = Math.max(1, Math.ceil(filtered.length / PAGE_SIZE));
  const safePage = Math.min(page, pageCount);
  const pageRows = filtered.slice((safePage - 1) * PAGE_SIZE, safePage * PAGE_SIZE);
  const selectable = filtered.filter((view) => canKeep(view) || canExclude(view));
  const allSelected =
    selectable.length > 0 && selectable.every((view) => selected.has(view.row.key));
  const someSelected = selectable.some((view) => selected.has(view.row.key));

  useEffect(() => {
    setPage(1);
  }, [keyword, filter]);

  useEffect(() => {
    if (selectAllRef.current) selectAllRef.current.indeterminate = someSelected && !allSelected;
  }, [someSelected, allSelected]);

  useEffect(() => {
    searchRef.current?.focus();
  }, []);

  const toggleSelected = (key: string) => {
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const toggleAll = () => {
    setSelected((current) => {
      const next = new Set(current);
      if (allSelected) {
        for (const view of selectable) next.delete(view.row.key);
      } else {
        for (const view of selectable) next.add(view.row.key);
      }
      return next;
    });
  };

  const setAction = (view: RowView, action: 'default' | 'keep' | 'exclude') => {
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
    onChange(next);
  };

  const applyBulk = (action: 'default' | 'keep' | 'exclude') => {
    const next = { ...overrides };
    for (const key of selected) {
      const view = viewByKey.get(key);
      if (!view) continue;
      if (action === 'keep' && !canKeep(view)) continue;
      if (action === 'exclude' && !canExclude(view)) continue;
      if (action === 'default') {
        const current = next[key];
        if (current?.new_name?.trim()) next[key] = { ...current, action: '' };
        else delete next[key];
      } else {
        next[key] = { ...baseOverride(view.row, next[key]), action };
      }
    }
    onChange(next);
  };

  const commitRename = (view: RowView) => {
    const next = { ...overrides };
    const current = next[view.row.key];
    const name = editingName.trim();
    if (name && name !== view.row.base_name) {
      next[view.row.key] = {
        ...baseOverride(view.row, current),
        new_name: name,
      };
    } else if (current) {
      const copy = { ...current, new_name: null };
      if (copy.action) next[view.row.key] = copy;
      else delete next[view.row.key];
    }
    onChange(next);
    setEditingKey('');
  };

  const footer = (
    <>
      <button className="ghost" disabled={busy} onClick={onRefresh}>
        重新抓取
      </button>
      <button onClick={onClose}>完成</button>
    </>
  );

  return (
    <Modal title={title} onClose={onClose} footer={footer} className="modal-wide channel-browser">
      <div className="channel-browser-summary">
        <span>
          源里共 {total} 个频道；当前返回 {channels.length} 个。
        </span>
        <div className="row">
          <Badge tone="info">输出可见 {counts.visible}</Badge>
          <Badge tone="warn">已排除 {counts.excluded}</Badge>
          <Badge tone="ok">保留救回 {counts.kept}</Badge>
          <Badge tone="muted">被过滤 {counts.filtered}</Badge>
        </div>
      </div>

      {truncated && (
        <p className="msg warn">
          源里共 {total} 条频道，只显示前 {channels.length} 条；请用分组或文本过滤缩小范围。
        </p>
      )}
      {warnings.map((warning) => (
        <p className="msg warn" key={warning}>
          {warning}
        </p>
      ))}
      {error && (
        <p className="msg danger" role="alert">
          {error}
        </p>
      )}

      <div className="filter-bar channel-browser-filter">
        <input
          ref={searchRef}
          type="search"
          aria-label="搜索频道"
          placeholder="搜索原名、新名、分组或 tvg-id"
          value={keyword}
          onChange={(event) => setKeyword(event.target.value)}
        />
        <Select
          ariaLabel="状态筛选"
          value={filter}
          options={STATE_OPTIONS}
          onChange={(next) => setFilter(next as StateFilter)}
          compact
        />
        <button className="chip" disabled={busy} onClick={onRefresh}>
          <Icon name="refresh" size={12} />
          刷新
        </button>
      </div>

      {busy && channels.length === 0 && <Loading text="正在读取频道…" compact />}

      {!busy && channels.length === 0 && !error && (
        <div className="ch-empty">源里没有频道。</div>
      )}

      {channels.length > 0 && filtered.length === 0 && (
        <div className="ch-empty">
          没有匹配的频道。
          <button
            className="ghost"
            onClick={() => {
              setKeyword('');
              setFilter('all');
            }}
          >
            清除搜索与筛选
          </button>
        </div>
      )}

      {pageRows.length > 0 && (
        <div className="table-wrap channel-browser-table">
          <table className="table" aria-label="源频道列表">
            <thead>
              <tr>
                <th className="channel-check">
                  <input
                    ref={selectAllRef}
                    type="checkbox"
                    aria-label="全选当前筛选结果"
                    checked={allSelected}
                    onChange={toggleAll}
                  />
                </th>
                <th>原名</th>
                <th>新名</th>
                <th className="channel-group-col">分组</th>
                <th className="channel-id-col">标识</th>
                <th>状态</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              {pageRows.map((view) => {
                const { row } = view;
                const disabled = !canKeep(view) && !canExclude(view);
                const editing = editingKey === row.key;
                return (
                  <tr key={row.key} className={selected.has(row.key) ? 'selected' : ''}>
                    <td className="channel-check">
                      <input
                        type="checkbox"
                        aria-label={`选择频道 ${row.raw_name || row.tvg_id || row.key}`}
                        checked={selected.has(row.key)}
                        disabled={disabled}
                        onChange={() => toggleSelected(row.key)}
                      />
                    </td>
                    <td>
                      <div className="channel-name">
                        {row.raw_name || '（未命名）'}
                        {row.fixed && (
                          <span className="badge muted" title="来源频道已固定，名称由分组页管理">
                            固定
                          </span>
                        )}
                      </div>
                    </td>
                    <td>
                      {editing ? (
                        <input
                          className="channel-rename-input"
                          aria-label="新的频道名称"
                          value={editingName}
                          autoFocus
                          onChange={(event) => setEditingName(event.target.value)}
                          onBlur={() => commitRename(view)}
                          onKeyDown={(event) => {
                            if (event.key === 'Enter') commitRename(view);
                            if (event.key === 'Escape') setEditingKey('');
                          }}
                        />
                      ) : (
                        <span className={view.name !== row.raw_name ? 'channel-renamed' : ''}>
                          {view.name || '—'}
                        </span>
                      )}
                    </td>
                    <td className="channel-group-col">{row.group || '—'}</td>
                    <td className="channel-id-col mono" title={row.key}>
                      {row.tvg_id || '—'}
                    </td>
                    <td>
                      <Badge tone={stateTone(view.state, row.base_state)}>
                        {stateLabel(view.state, row.base_state)}
                      </Badge>
                    </td>
                    <td>
                      <div className="channel-row-actions">
                        <button
                          className="chip"
                          aria-pressed={view.action === 'keep'}
                          disabled={!canKeep(view)}
                          onClick={() => setAction(view, 'keep')}
                        >
                          保留
                        </button>
                        <button
                          className="chip"
                          aria-pressed={view.action === 'exclude'}
                          disabled={!canExclude(view)}
                          onClick={() => setAction(view, 'exclude')}
                        >
                          排除
                        </button>
                        <button
                          className="chip"
                          disabled={view.action === 'default' && !view.override?.new_name}
                          onClick={() => setAction(view, 'default')}
                        >
                          默认
                        </button>
                        <button
                          className="chip"
                          disabled={!canRename(view)}
                          onClick={() => {
                            setEditingKey(row.key);
                            setEditingName(view.name);
                          }}
                        >
                          改名
                        </button>
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      {filtered.length > PAGE_SIZE && (
        <div className="row channel-browser-pager">
          <button
            className="chip"
            disabled={safePage <= 1}
            onClick={() => setPage(safePage - 1)}
          >
            上一页
          </button>
          <span>
            第 {safePage} / {pageCount} 页
          </span>
          <button
            className="chip"
            disabled={safePage >= pageCount}
            onClick={() => setPage(safePage + 1)}
          >
            下一页
          </button>
        </div>
      )}

      {selected.size > 0 && (
        <div className="batch-bar" role="region" aria-label="频道批量操作">
          <div className="batch-info">
            <Icon name="check" size={14} />
            <span aria-live="polite">已选 {selected.size} 条</span>
          </div>
          <div className="row">
            <button className="chip" onClick={() => applyBulk('keep')}>
              保留所选
            </button>
            <button className="chip" onClick={() => applyBulk('exclude')}>
              排除所选
            </button>
            <button className="chip" onClick={() => applyBulk('default')}>
              恢复默认
            </button>
            <button className="chip" onClick={() => setSelected(new Set())}>
              清除选择
            </button>
          </div>
        </div>
      )}

      <p className="hint">
        排除只影响播放列表与 EPG；被排除频道仍参与质量检测。保留可越过源级只保留/排除，
        不能越过全局排除与分组丢弃。删除频道请用分组页。
      </p>
    </Modal>
  );
}
