/** 分组排序视图编辑弹窗与频道名称选择器。 */

import { type DragEvent, useEffect, useId, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';

import { api } from './api';
import type { Channel, Group } from './groups';
import { Icon } from './icons';
import {
  makeViewItem,
  projectChannels,
  sortKey,
  summarizeView,
  uniqueNameGroups,
  validateView,
  zoneOf,
} from './sortViewCore.js';
import { Badge, Confirm, HoverTip, Modal, useDialogFocus, useTopmostEscape } from './ui';

type Zone = 'top' | 'bottom';
type DraftItem = { uid: string; key: string; name: string; zone: Zone };
type CleanItem = { key: string; name: string; zone: Zone };

const PREVIEW_PAGE_SIZE = 200;
const PICKER_RENDER_LIMIT = 200;
let uidSeq = 0;
const nextUid = () => `sv-${++uidSeq}`;

/**
 * 拖动影像显示整行内容，避免只显示拖动把手的小图标。
 *
 * 克隆当前行并移除操作按钮，按原行宽度和高度渲染；光标保留在抓取点。
 * 影像由浏览器截取，追加后下一轮事件循环即可移除。
 */
function setRowDragImage(event: DragEvent<HTMLElement>) {
  const row = event.currentTarget.closest<HTMLElement>('.sort-view-item');
  if (!row) return;
  const rect = row.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return;
  const ghost = row.cloneNode(true) as HTMLElement;
  ghost.classList.add('sort-view-drag-ghost');
  ghost.classList.remove('dragging');
  ghost.querySelectorAll('.sort-view-item-actions').forEach((node) => node.remove());
  ghost.setAttribute('aria-hidden', 'true');
  ghost.style.width = `${rect.width}px`;
  ghost.style.height = `${rect.height}px`;
  document.body.append(ghost);
  // 强制完成布局后再设置影像。部分浏览器不会在 setDragImage 内同步布局。
  const ghostRect = ghost.getBoundingClientRect();
  const offsetX = Math.min(
    ghostRect.width,
    Math.max(0, event.clientX - rect.left),
  );
  const offsetY = Math.min(
    ghostRect.height,
    Math.max(0, event.clientY - rect.top),
  );
  event.dataTransfer.setDragImage(ghost, Math.round(offsetX), Math.round(offsetY));
  window.setTimeout(() => ghost.remove(), 0);
}

function cleanItems(items: DraftItem[]): CleanItem[] {
  return items.map(({ key, name, zone }) => ({ key, name, zone }));
}

function signature(items: CleanItem[]): string {
  return JSON.stringify(items);
}

function initialDraft(group: Group): DraftItem[] {
  const raw = Array.isArray(group.sort_view?.items) ? group.sort_view.items : [];
  const top: DraftItem[] = [];
  const bottom: DraftItem[] = [];
  for (const item of raw) {
    if (!item || typeof item.key !== 'string' || item.key === '') continue;
    const zone: Zone = zoneOf(item.zone ?? '') === 'bottom' ? 'bottom' : 'top';
    const draft = {
      uid: nextUid(),
      key: item.key,
      name: typeof item.name === 'string' && item.name !== '' ? item.name : item.key,
      zone,
    };
    (zone === 'top' ? top : bottom).push(draft);
  }
  return [...top, ...bottom];
}

/** 保持置顶项在前、置底项在后的数组顺序，方便区序号与拖放计算。 */
function orderByZone(items: DraftItem[]): DraftItem[] {
  return [
    ...items.filter((item) => item.zone === 'top'),
    ...items.filter((item) => item.zone === 'bottom'),
  ];
}

function sameDraftOrder(left: DraftItem[], right: DraftItem[]): boolean {
  return (
    left.length === right.length &&
    left.every(
      (item, index) =>
        item.uid === right[index].uid && item.zone === right[index].zone,
    )
  );
}

/** 把拖动项移入目标项所在的区，并插到目标项前或后。顺序不变时返回原数组。 */
function moveItemNear(
  current: DraftItem[],
  draggedUid: string,
  targetUid: string,
  after: boolean,
): DraftItem[] {
  if (draggedUid === targetUid) return current;
  const dragged = current.find((entry) => entry.uid === draggedUid);
  const target = current.find((entry) => entry.uid === targetUid);
  if (!dragged || !target) return current;
  const remaining = current.filter((entry) => entry.uid !== draggedUid);
  const targetIndex = remaining.findIndex((entry) => entry.uid === targetUid);
  const moved = { ...dragged, zone: target.zone };
  const next = [...remaining];
  next.splice(targetIndex + (after ? 1 : 0), 0, moved);
  const ordered = orderByZone(next);
  return sameDraftOrder(ordered, current) ? current : ordered;
}

/** 把拖动项移到目标区末尾。顺序不变时返回原数组。 */
function moveItemToZoneEnd(
  current: DraftItem[],
  draggedUid: string,
  zone: Zone,
): DraftItem[] {
  const dragged = current.find((entry) => entry.uid === draggedUid);
  if (!dragged) return current;
  const remaining = current.filter((entry) => entry.uid !== draggedUid);
  const moved = { ...dragged, zone };
  const targetZone = remaining.filter((entry) => entry.zone === zone);
  const other = remaining.filter((entry) => entry.zone !== zone);
  const ordered = orderByZone(
    zone === 'top' ? [...targetZone, moved, ...other] : [...other, ...targetZone, moved],
  );
  return sameDraftOrder(ordered, current) ? current : ordered;
}

function sourceSummary(channels: Channel[], sourceNames: Record<string, string>): string {
  const labels = [
    ...new Set(
      channels.map((channel) =>
        channel.source_id ? sourceNames[channel.source_id] ?? channel.source_id : '本地',
      ),
    ),
  ];
  if (labels.length === 0) return '';
  if (labels.length <= 2) return labels.join('、');
  return `${labels.slice(0, 2).join('、')} +${labels.length - 2}`;
}

function viewZoneLabel(zone: Zone): string {
  return zone === 'top' ? '置顶区' : '置底区';
}

function PickerModal({
  channels,
  existingKeys,
  sourceNames,
  defaultZone,
  onAdd,
  onClose,
}: {
  channels: Channel[];
  existingKeys: Set<string>;
  sourceNames: Record<string, string>;
  defaultZone: Zone;
  onAdd: (items: CleanItem[], zone: Zone) => void;
  onClose: () => void;
}) {
  const overlayRef = useRef<HTMLDivElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const allRef = useRef<HTMLInputElement>(null);
  const id = useId();
  const [query, setQuery] = useState('');
  const [zone, setZone] = useState<Zone>(defaultZone);
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  useTopmostEscape(overlayRef, onClose);
  useDialogFocus(overlayRef, dialogRef);

  const allGroups = useMemo(() => uniqueNameGroups(channels), [channels]);
  const groups = useMemo(
    () => allGroups.filter((group) => !existingKeys.has(group.key)),
    [allGroups, existingKeys],
  );
  const needle = query.trim().toLowerCase();
  const filtered = useMemo(() => {
    if (needle === '') return groups;
    return groups.filter((group) => {
      if (
        group.name.toLowerCase().includes(needle) ||
        group.key.includes(needle)
      ) {
        return true;
      }
      return group.channels.some(
        (channel) =>
          channel.id.toLowerCase().includes(needle) ||
          (channel.source_name ?? '').toLowerCase().includes(needle) ||
          (channel.source_id
            ? (sourceNames[channel.source_id] ?? channel.source_id)
                .toLowerCase()
                .includes(needle)
            : '本地'.includes(needle)),
      );
    });
  }, [groups, needle, sourceNames]);
  const displayed = filtered.slice(0, PICKER_RENDER_LIMIT);
  const allSelected = filtered.length > 0 && filtered.every((group) => selected.has(group.key));
  const someSelected = !allSelected && filtered.some((group) => selected.has(group.key));
  const chosen = groups.filter((group) => selected.has(group.key));

  useEffect(() => {
    if (allRef.current) allRef.current.indeterminate = someSelected;
  }, [someSelected]);

  const toggle = (key: string) => {
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const toggleAllFiltered = () => {
    setSelected((current) => {
      const next = new Set(current);
      if (allSelected) {
        for (const group of filtered) next.delete(group.key);
      } else {
        for (const group of filtered) next.add(group.key);
      }
      return next;
    });
  };

  const confirm = () => {
    if (chosen.length === 0) return;
    onAdd(
      chosen.map((group) => {
        const item = makeViewItem(group.name, zone);
        return { key: item.key, name: item.name, zone: item.zone as Zone };
      }),
      zone,
    );
  };

  return (
    <div
      ref={overlayRef}
      className="modal-overlay sort-view-picker-overlay"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        ref={dialogRef}
        className="modal sort-view-picker"
        role="dialog"
        aria-modal="true"
        aria-label="添加频道到排序视图"
      >
        <div className="modal-head">
          <h3>添加频道到排序视图</h3>
          <button
            className="icon-btn"
            type="button"
            onClick={onClose}
            title="关闭选择器"
            aria-label="关闭选择器"
          >
            <Icon name="close" size={15} />
          </button>
        </div>
        <div className="modal-body">
          <input
            className="search sort-view-picker-search"
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="搜索频道名称、ID 或来源"
            aria-label="搜索频道名称、ID 或来源"
            spellCheck={false}
          />
          <div className="sort-view-picker-tools">
            <label className="sort-view-check">
              <input
                ref={allRef}
                type="checkbox"
                checked={allSelected}
                onChange={toggleAllFiltered}
                disabled={filtered.length === 0}
              />
              <span>全选当前筛选结果</span>
            </label>
            <span className="muted" aria-live="polite">
              已选 {selected.size} 项
            </span>
          </div>
          <div className="sort-view-picker-list" role="group" aria-label="可添加的频道名称">
            {allGroups.length === 0 ? (
              <div className="ch-empty">分组没有可添加的频道名称。</div>
            ) : groups.length === 0 ? (
              <div className="ch-empty">所有频道名称都已在视图中。</div>
            ) : filtered.length === 0 ? (
              <div className="ch-empty">
                <p>没有匹配的频道名称。</p>
                <button className="ghost" type="button" onClick={() => setQuery('')}>
                  清除搜索
                </button>
              </div>
            ) : (
              displayed.map((group) => {
                const checked = selected.has(group.key);
                const meta = `${group.channels.length} 个频道 · ${sourceSummary(group.channels, sourceNames)}`;
                return (
                  <label key={group.key} className={`sort-view-pick-row${checked ? ' selected' : ''}`}>
                    <input
                      type="checkbox"
                      checked={checked}
                      onChange={() => toggle(group.key)}
                      aria-label={`${checked ? '取消选择' : '选择'} ${group.name}`}
                    />
                    <span className="sort-view-pick-main">
                      <span className="sort-view-pick-name" dir="auto" title={group.name}>
                        {group.name}
                      </span>
                      <span className="sort-view-pick-meta">{meta}</span>
                    </span>
                  </label>
                );
              })
            )}
          </div>
          {filtered.length > PICKER_RENDER_LIMIT ? (
            <p className="hint">
              当前筛选共 {filtered.length} 项，仅显示前 {PICKER_RENDER_LIMIT} 项；搜索可缩小范围。全选仍作用于全部筛选结果。
            </p>
          ) : null}
        </div>
        <div className="modal-foot sort-view-picker-foot">
          <fieldset className="sort-view-placement">
            <legend className="sr-only">放置位置</legend>
            <label className="sort-view-radio">
              <input
                type="radio"
                name={`${id}-zone`}
                checked={zone === 'top'}
                onChange={() => setZone('top')}
              />
              <span>置顶区</span>
            </label>
            <label className="sort-view-radio">
              <input
                type="radio"
                name={`${id}-zone`}
                checked={zone === 'bottom'}
                onChange={() => setZone('bottom')}
              />
              <span>置底区</span>
            </label>
          </fieldset>
          <span className="sort-view-picker-hint muted">按分组当前顺序追加到区尾</span>
          <button className="ghost" type="button" onClick={onClose}>
            取消
          </button>
          <button type="button" onClick={confirm} disabled={chosen.length === 0}>
            添加 {chosen.length} 项
          </button>
        </div>
      </div>
    </div>
  );
}

export function SortViewDialog({
  group,
  sourceNames,
  onClose,
  onSaved,
  onError,
  onDirtyChange,
}: {
  group: Group;
  sourceNames: Record<string, string>;
  onClose: () => void;
  onSaved: (message: string) => Promise<void> | void;
  onError: (message: string) => void;
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const channels = group.channels ?? [];
  const [draft, setDraft] = useState<DraftItem[]>(() => initialDraft(group));
  const [baseline] = useState(() => signature(cleanItems(initialDraft(group))));
  const [picker, setPicker] = useState<{ zone: Zone } | null>(null);
  const [draggingUid, setDraggingUid] = useState('');
  const [previewPage, setPreviewPage] = useState(0);
  const [confirmDiscard, setConfirmDiscard] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState('');
  const dragStartDraftRef = useRef<DraftItem[] | null>(null);
  const dropCommittedRef = useRef(false);
  const hasStoredView = baseline !== '[]';
  const clean = useMemo(() => cleanItems(draft), [draft]);
  const dirty = signature(clean) !== baseline;

  const viewItems = useMemo(
    () => clean.map(({ key, name, zone }) => ({ key, name, zone })),
    [clean],
  );
  const summary = useMemo(() => summarizeView(channels, { items: viewItems }), [channels, viewItems]);
  const countByKey = useMemo(
    () => new Map(summary.items.map((row) => [row.item.key, row.count])),
    [summary],
  );
  const projection = useMemo(
    () => projectChannels(channels, { items: viewItems }),
    [channels, viewItems],
  );
  const ordered = projection.ordered;
  const existingKeys = useMemo(() => new Set(draft.map((item) => item.key)), [draft]);
  const pageCount = Math.max(1, Math.ceil(ordered.length / PREVIEW_PAGE_SIZE));
  const page = Math.min(previewPage, pageCount - 1);
  const pageRows = ordered.slice(page * PREVIEW_PAGE_SIZE, (page + 1) * PREVIEW_PAGE_SIZE);
  const topItems = draft.filter((item) => item.zone === 'top');
  const bottomItems = draft.filter((item) => item.zone === 'bottom');
  const matchesByKey = useMemo(() => {
    const map = new Map<string, Channel[]>();
    for (const channel of channels) {
      const key = sortKey(channel.name ?? '');
      if (key === '') continue;
      const list = map.get(key);
      if (list) list.push(channel);
      else map.set(key, [channel]);
    }
    return map;
  }, [channels]);
  const indexByUid = useMemo(
    () => new Map(draft.map((item, index) => [item.uid, index])),
    [draft],
  );

  useEffect(() => {
    setPreviewPage(0);
  }, [draft]);

  useEffect(() => {
    if (!dirty) return;
    const onBeforeUnload = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', onBeforeUnload);
    return () => window.removeEventListener('beforeunload', onBeforeUnload);
  }, [dirty]);

  useEffect(() => {
    onDirtyChange?.(dirty);
    return () => onDirtyChange?.(false);
  }, [dirty, onDirtyChange]);

  const requestClose = () => {
    if (busy) return;
    if (dirty) setConfirmDiscard(true);
    else onClose();
  };

  const moveWithinZone = (uid: string, delta: number) => {
    if (busy) return;
    setDraft((current) => {
      const item = current.find((entry) => entry.uid === uid);
      if (!item) return current;
      const zoneItems = current.filter((entry) => entry.zone === item.zone);
      const index = zoneItems.findIndex((entry) => entry.uid === uid);
      const target = index + delta;
      if (index < 0 || target < 0 || target >= zoneItems.length) return current;
      const nextZone = [...zoneItems];
      const [moved] = nextZone.splice(index, 1);
      nextZone.splice(target, 0, moved);
      const other = current.filter((entry) => entry.zone !== item.zone);
      return orderByZone(item.zone === 'top' ? [...nextZone, ...other] : [...other, ...nextZone]);
    });
  };

  const moveToZone = (uid: string, zone: Zone) => {
    if (busy) return;
    setDraft((current) => {
      const item = current.find((entry) => entry.uid === uid);
      if (!item || item.zone === zone) return current;
      const remaining = current.filter((entry) => entry.uid !== uid);
      const targetZone = remaining.filter((entry) => entry.zone === zone);
      const other = remaining.filter((entry) => entry.zone !== zone);
      const moved = { ...item, zone };
      return orderByZone(
        zone === 'top' ? [...targetZone, moved, ...other] : [...other, ...targetZone, moved],
      );
    });
  };

  /** 拖动经过时实时重排草稿，列表直接显示落点腾位结果。 */
  const previewOnItem = (draggedUid: string, targetUid: string, after: boolean) => {
    if (busy || draggedUid === targetUid) return;
    setDraft((current) => moveItemNear(current, draggedUid, targetUid, after));
  };

  /** 拖动经过区头或空区时实时移到该区末尾。 */
  const previewOnZone = (draggedUid: string, zone: Zone) => {
    if (busy) return;
    setDraft((current) => moveItemToZoneEnd(current, draggedUid, zone));
  };

  const removeItem = (uid: string) => {
    if (busy) return;
    setDraft((current) => current.filter((entry) => entry.uid !== uid));
  };

  const addPicked = (items: CleanItem[], zone: Zone) => {
    if (busy) return;
    setDraft((current) => {
      const additions = items.map((item) => ({ ...item, uid: nextUid() }));
      const zoneItems = current.filter((entry) => entry.zone === zone);
      const other = current.filter((entry) => entry.zone !== zone);
      return orderByZone(
        zone === 'top' ? [...zoneItems, ...additions, ...other] : [...other, ...zoneItems, ...additions],
      );
    });
    setPicker(null);
    setNotice(`已添加 ${items.length} 个名称到${viewZoneLabel(zone)}`);
  };

  const removeUnmatched = () => {
    if (busy) return;
    const kept = draft.filter((item) => (countByKey.get(item.key) ?? 0) > 0);
    setDraft(kept);
    setNotice('已移除未匹配项');
  };

  const save = async () => {
    if (busy || !dirty) return;
    const items = clean.map(({ key, name, zone }) => ({ key, name, zone }));
    const invalid = validateView({ items });
    if (invalid !== '') {
      onError(invalid);
      return;
    }
    setBusy(true);
    try {
      await api('PUT', `/groups/${encodeURIComponent(group.id)}/sort-view`, { items });
      await onSaved(items.length === 0 ? '排序视图已删除' : '排序视图已保存');
    } catch (error) {
      onError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };

  const removeView = async () => {
    setBusy(true);
    try {
      await api('DELETE', `/groups/${encodeURIComponent(group.id)}/sort-view`);
      await onSaved('排序视图已删除');
    } catch (error) {
      onError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
      setConfirmDelete(false);
    }
  };

  const renderZone = (zone: Zone, items: DraftItem[]) => {
    const label = zone === 'top' ? '置顶区' : '置底区';
    const hint =
      zone === 'top'
        ? '按视图顺序排在其余频道之前。'
        : '按视图顺序排在其余频道之后。';
    return (
      <section
        className="sort-view-zone"
        aria-label={label}
        onDragOver={(event) => {
          if (busy || draggingUid === '') return;
          event.preventDefault();
          event.dataTransfer.dropEffect = 'move';
          const target = event.target as Element | null;
          if (target?.closest('.sort-view-items')) return;
          previewOnZone(draggingUid, zone);
        }}
        onDrop={(event) => {
          if (busy || draggingUid === '') return;
          event.preventDefault();
          event.stopPropagation();
          dropCommittedRef.current = true;
          previewOnZone(draggingUid, zone);
          setDraggingUid('');
        }}
      >
        <div className="sort-view-zone-head">
          <div>
            <strong>{label}</strong>
            <span className="hint sort-view-zone-hint">{hint}</span>
          </div>
          <div className="sort-view-zone-actions">
            <span className="muted">{items.length} 项</span>
            <button
              type="button"
              className="ghost"
              disabled={busy}
              title={`添加频道到${label}`}
              aria-label={`添加频道到${label}`}
              onClick={() => setPicker({ zone })}
            >
              <Icon name="plus" size={12} />
              添加
            </button>
          </div>
        </div>
        {items.length === 0 ? (
          <div className="sort-view-zone-empty">拖动这里，或点「添加」选择频道名称。</div>
        ) : (
          <ul className="sort-view-items">
            {items.map((item, index) => {
              const itemIndex = indexByUid.get(item.uid) ?? 0;
              const count = countByKey.get(item.key) ?? 0;
              const matches = matchesByKey.get(item.key) ?? [];
              const matchTip =
                count === 0
                  ? '没有匹配的频道。频道改名或删除后会保留此占位。'
                  : matches
                      .map(
                        (channel) =>
                          `${channel.name || channel.id} [${channel.id}] · ${
                            channel.source_id
                              ? sourceNames[channel.source_id] ?? channel.source_id
                              : '本地'
                          }`,
                      )
                      .join('\n');
              return (
                <li
                  key={item.uid}
                  className={`sort-view-item${draggingUid === item.uid ? ' dragging' : ''}`}
                  onDragOver={(event) => {
                    if (busy || draggingUid === '') return;
                    event.preventDefault();
                    event.stopPropagation();
                    event.dataTransfer.dropEffect = 'move';
                    if (draggingUid === item.uid) return;
                    const rect = event.currentTarget.getBoundingClientRect();
                    previewOnItem(
                      draggingUid,
                      item.uid,
                      event.clientY > rect.top + rect.height / 2,
                    );
                  }}
                  onDrop={(event) => {
                    if (busy || draggingUid === '') return;
                    event.preventDefault();
                    event.stopPropagation();
                    dropCommittedRef.current = true;
                    if (draggingUid !== item.uid) {
                      const rect = event.currentTarget.getBoundingClientRect();
                      previewOnItem(
                        draggingUid,
                        item.uid,
                        event.clientY > rect.top + rect.height / 2,
                      );
                    }
                    setDraggingUid('');
                  }}
                >
                  <span
                    className="grip"
                    draggable={!busy}
                    title="拖动排序"
                    onDragStart={(event) => {
                      if (busy) {
                        event.preventDefault();
                        return;
                      }
                      dragStartDraftRef.current = draft;
                      dropCommittedRef.current = false;
                      setDraggingUid(item.uid);
                      event.dataTransfer.effectAllowed = 'move';
                      event.dataTransfer.setData('text/plain', item.uid);
                      setRowDragImage(event);
                    }}
                    onDragEnd={() => {
                      if (!dropCommittedRef.current && dragStartDraftRef.current) {
                        setDraft(dragStartDraftRef.current);
                      }
                      dragStartDraftRef.current = null;
                      dropCommittedRef.current = false;
                      setDraggingUid('');
                    }}
                  >
                    <Icon name="grip" size={13} />
                  </span>
                  <span className="sort-view-item-index mono">{index + 1}</span>
                  <div className="sort-view-item-main">
                    <span className="sort-view-item-name" dir="auto" title={item.name}>
                      {item.name}
                    </span>
                    <HoverTip text={matchTip}>
                      {count === 0 ? (
                        <Badge tone="warn">未匹配</Badge>
                      ) : (
                        <span className="muted sort-view-item-count">{count} 个频道</span>
                      )}
                    </HoverTip>
                  </div>
                  <div className="sort-view-item-actions">
                    <div className="sort-group" role="group" aria-label={`调整 ${item.name} 顺序`}>
                      <button
                        type="button"
                        className="icon-btn"
                        disabled={busy || index === 0}
                        title="上移"
                        aria-label={`上移 ${item.name}`}
                        onClick={() => moveWithinZone(item.uid, -1)}
                      >
                        <Icon name="up" size={12} />
                      </button>
                      <button
                        type="button"
                        className="icon-btn"
                        disabled={busy || index === items.length - 1}
                        title="下移"
                        aria-label={`下移 ${item.name}`}
                        onClick={() => moveWithinZone(item.uid, 1)}
                      >
                        <Icon name="down" size={12} />
                      </button>
                    </div>
                    <button
                      type="button"
                      className="chip"
                      disabled={busy || zone === 'top'}
                      title="移到置顶区"
                      aria-label={`${item.name} 移到置顶区`}
                      onClick={() => moveToZone(item.uid, 'top')}
                    >
                      置顶区
                    </button>
                    <button
                      type="button"
                      className="chip"
                      disabled={busy || zone === 'bottom'}
                      title="移到置底区"
                      aria-label={`${item.name} 移到置底区`}
                      onClick={() => moveToZone(item.uid, 'bottom')}
                    >
                      置底区
                    </button>
                    <button
                      type="button"
                      className="chip icon-only danger-text"
                      disabled={busy}
                      title={`移除 ${item.name}`}
                      aria-label={`移除 ${item.name}`}
                      onClick={() => removeItem(item.uid)}
                    >
                      <Icon name="trash" size={12} />
                    </button>
                  </div>
                  <span className="sr-only">第 {itemIndex + 1} 项</span>
                </li>
              );
            })}
          </ul>
        )}
      </section>
    );
  };

  const footer = (
    <>
      <button
        type="button"
        className="ghost danger-text sort-view-delete"
        disabled={busy || !hasStoredView}
        onClick={() => setConfirmDelete(true)}
      >
        删除视图
      </button>
      <button type="button" className="ghost" disabled={busy} onClick={requestClose}>
        取消
      </button>
      <button type="button" disabled={busy || !dirty} onClick={() => void save()}>
        {busy ? '保存中…' : '保存'}
      </button>
    </>
  );

  return (
    <>
      <Modal
        title={`排序视图 · ${group.name || group.id}`}
        onClose={requestClose}
        className="modal-wide sort-view-modal"
        footer={footer}
      >
        <div className="sort-view-summary">
          <span>
            显式排序 {summary.matchedChannels} 个频道 · 自动顺延 {summary.remainderChannels} 个
          </span>
          {summary.unmatchedItems > 0 ? (
            <span className="sort-view-warning">
              <Badge tone="warn">未匹配 {summary.unmatchedItems} 项</Badge>
              <button
                type="button"
                className="ghost"
                disabled={busy}
                onClick={removeUnmatched}
              >
                移除未匹配项
              </button>
            </span>
          ) : null}
        </div>
        <p className="hint sort-view-desc">
          视图只调整列出的名称。同名频道一起移动；未列出的频道保持基础顺序，排在置顶项之后、置底项之前。同名副本在订阅里的顺序和数量由「订阅输出」中的同名规则决定。保存后只修改视图，不改写频道的基础顺序。
        </p>
        <div className="sort-view-grid">
          <div className="sort-view-editor">
            {renderZone('top', topItems)}
            <div className="sort-view-auto">
              <div className="sort-view-auto-head">
                <strong>其余频道（自动）</strong>
                <span className="muted">{summary.remainderChannels} 个 · 保持基础顺序</span>
              </div>
              <p className="hint">未列入视图项的频道自动排列在这里；新增频道也会自动归入。</p>
            </div>
            {renderZone('bottom', bottomItems)}
            <div className="sort-view-add-row">
              <button
                type="button"
                className="ghost"
                disabled={busy}
                onClick={() => setPicker({ zone: 'top' })}
              >
                <Icon name="plus" size={13} />
                添加频道
              </button>
              <span className="hint">从分组现有频道名称勾选，不手写名称。批量添加按分组当前顺序追加到区尾。</span>
            </div>
          </div>
          <div className="sort-view-preview" aria-label="应用后的频道顺序预览">
            <div className="sort-view-preview-head">
              <strong>应用后的频道顺序</strong>
              <span className="muted">
                {ordered.length} 个频道 · 第 {page + 1} / {pageCount} 页
              </span>
            </div>
            {ordered.length === 0 ? (
              <div className="ch-empty">分组还没有频道。</div>
            ) : (
              <ol className="sort-view-preview-list">
                {pageRows.map((entry, rowIndex) => (
                  <li key={entry.channel.id} className={`sort-view-preview-row ${entry.role}`}>
                    <span className="mono sort-view-preview-pos">
                      {page * PREVIEW_PAGE_SIZE + rowIndex + 1}
                    </span>
                    <span className="sort-view-preview-name" dir="auto">
                      {entry.channel.name || entry.channel.id}
                    </span>
                    <Badge tone={entry.role === 'remainder' ? 'muted' : 'info'}>
                      {entry.role === 'top' ? '置顶' : entry.role === 'bottom' ? '置底' : '其余'}
                    </Badge>
                  </li>
                ))}
              </ol>
            )}
            {pageCount > 1 ? (
              <div className="sort-view-pager">
                <button
                  type="button"
                  className="ghost"
                  disabled={page === 0}
                  onClick={() => setPreviewPage((current) => Math.max(0, current - 1))}
                >
                  上一页
                </button>
                <button
                  type="button"
                  className="ghost"
                  disabled={page >= pageCount - 1}
                  onClick={() => setPreviewPage((current) => Math.min(pageCount - 1, current + 1))}
                >
                  下一页
                </button>
              </div>
            ) : null}
          </div>
        </div>
      </Modal>
      {picker
        ? createPortal(
            <PickerModal
              channels={channels}
              existingKeys={existingKeys}
              sourceNames={sourceNames}
              defaultZone={picker.zone}
              onAdd={addPicked}
              onClose={() => setPicker(null)}
            />,
            document.body,
          )
        : null}
      {confirmDiscard ? (
        <Confirm
          title="放弃修改？"
          text="排序视图有未保存的修改。"
          confirmText="放弃修改"
          tone="primary"
          onCancel={() => setConfirmDiscard(false)}
          onConfirm={() => {
            setConfirmDiscard(false);
            onClose();
          }}
        />
      ) : null}
      {confirmDelete ? (
        <Confirm
          title="删除排序视图？"
          text="删除后保留基础频道顺序；以后仍可重新创建视图。"
          confirmText="删除视图"
          busy={busy}
          onCancel={() => setConfirmDelete(false)}
          onConfirm={() => void removeView()}
        />
      ) : null}
      <span className="sr-only" aria-live="polite">
        {notice}
      </span>
    </>
  );
}
