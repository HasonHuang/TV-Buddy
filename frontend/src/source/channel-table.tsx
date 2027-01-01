/** 频道表：搜索、筛选、分页、行内改名与批量动作。 */

import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';

import {
  copyText,
  type ChannelGroupTarget,
  type ChannelOverride,
  type PreviewChannel,
} from '../api';
import { Icon } from '../icons';
import { Badge, Confirm, Select } from '../ui';
import { PreviewButton, type PreviewRequest } from '../player/PreviewButton';
import { previewRequestIssue } from '../player/preview-target.js';
import type { GlobalQuality } from '../quality-override';
import {
  bulkAction,
  bulkChannelTarget,
  bulkClearRename,
  canExclude,
  canKeep,
  canRename,
  clearRename,
  commitRename,
  renameWouldStore,
  setAction,
  setChannelTarget,
  stateLabel,
  stateTone,
  summarize,
  viewOf,
  type RowAction,
  type RowState,
} from './channel-view';
import { BulkTargetModal, ChannelTargetPopover } from './channel-target';
import {
  channelFinalGroupOf,
  channelTargetFromRow,
  channelTargetOf,
  hasNameOrAction,
  MAX_CHANNEL_OVERRIDES,
  MAX_CHANNEL_TARGET_GROUPS,
  overrideCount,
  targetCount,
  unlistedModeOf,
  qualityKeyOf,
  setQualityToggle,
  type EditableSource,
  type ExistingGroupOption,
} from './model';

const PAGE_SIZE = 200;
const PREVIEW_LIMIT = 5000;
const MAX_QUALITY_CHANNELS = 5000;

type StateFilter = 'all' | RowState;

const STATE_OPTIONS: { value: StateFilter; label: string; desc?: string }[] = [
  { value: 'all', label: '全部状态' },
  { value: 'visible', label: '输出可见' },
  { value: 'excluded', label: '已排除' },
  { value: 'kept', label: '保留救回' },
  { value: 'filtered', label: '被过滤' },
  { value: 'group_filtered', label: '组内未保留' },
];

/** 频道地址的查看气泡与复制。气泡挂到 body，fixed 定位，避开表格裁切。 */
function UrlView({
  url,
  label,
  onCopied,
  onCopyError,
}: {
  url: string;
  label: string;
  onCopied: (message: string) => void;
  onCopyError: (message: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<{
    left?: number;
    right?: number;
    top?: number;
    bottom?: number;
  } | null>(null);
  const [copied, setCopied] = useState(false);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const copyRef = useRef<HTMLButtonElement>(null);

  const copy = async () => {
    if (!url) {
      onCopyError('该频道没有地址');
      return;
    }
    if (await copyText(url)) {
      setCopied(true);
      onCopied('地址已复制');
    } else {
      onCopyError('复制失败，请手动选取');
    }
  };

  // 「已复制」短暂反馈，避免只能靠远处 toast 确认。
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1600);
    return () => window.clearTimeout(timer);
  }, [copied]);

  const toggle = () => {
    if (open) {
      setOpen(false);
      return;
    }
    const rect = btnRef.current?.getBoundingClientRect();
    if (!rect) return;
    const vertical =
      window.innerHeight - rect.bottom < 56
        ? { bottom: window.innerHeight - rect.top + 6 }
        : { top: rect.bottom + 6 };
    const maxW = Math.min(440, window.innerWidth - 24);
    // 右侧空间不足时右边缘对齐按钮，气泡向左展开。
    const horizontal =
      rect.left + maxW > window.innerWidth - 12
        ? { right: Math.max(12, window.innerWidth - rect.right) }
        : { left: Math.max(12, rect.left) };
    setPos({ ...vertical, ...horizontal });
    setCopied(false);
    setOpen(true);
  };

  useEffect(() => {
    if (!open) return;
    // 打开即聚焦复制按钮，键盘用户可直接回车复制。无地址时没有可执行动作。
    if (url) copyRef.current?.focus();
    const onDown = (event: MouseEvent) => {
      const target = event.target as Node;
      if (popRef.current?.contains(target) || btnRef.current?.contains(target)) return;
      setOpen(false);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setOpen(false);
    };
    // 表格滚动时气泡会脱离所在行，直接关闭。
    const onScroll = () => setOpen(false);
    document.addEventListener('mousedown', onDown);
    window.addEventListener('keydown', onKey);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [open, url]);

  return (
    <>
      <button
        ref={btnRef}
        type="button"
        className="chip icon-only channel-url-btn"
        aria-label={`查看频道地址：${label}`}
        title="查看频道地址"
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={toggle}
      >
        <Icon name="link" size={14} />
      </button>
      {open && pos
        ? createPortal(
            <div
              ref={popRef}
              className="url-popover"
              role="dialog"
              aria-label="频道地址"
              style={{
                left: pos.left,
                right: pos.right,
                top: pos.top,
                bottom: pos.bottom,
              }}
            >
              <code className="mono url-popover-value" title={url || undefined}>
                {url || '（无地址）'}
              </code>
              <button
                ref={copyRef}
                type="button"
                className={`icon-btn url-popover-copy${copied ? ' is-copied' : ''}`}
                aria-label={copied ? '地址已复制' : '复制地址'}
                title={copied ? '地址已复制' : '复制地址'}
                disabled={!url}
                onClick={copy}
              >
                <Icon name={copied ? 'check' : 'copy'} size={16} />
              </button>
              <span className="sr-only" aria-live="polite">
                {copied ? '地址已复制' : ''}
              </span>
            </div>,
            document.body,
          )
        : null}
    </>
  );
}

export function ChannelTable({
  source,
  existingGroups,
  rows,
  total,
  truncated,
  overrides,
  displayGroups,
  scopeKey,
  groupKey,
  disabled,
  onChange,
  onWhitelist,
  onNotice,
  qualityChannels,
  onQualityChannels,
  qualityReadOnly,
  globalQuality,
  onError,
  onPreview,
}: {
  source: EditableSource;
  existingGroups: ExistingGroupOption[];
  rows: PreviewChannel[];
  total: number;
  truncated: boolean;
  overrides: Record<string, ChannelOverride>;
  /** 原分组 → 分组默认显示目标；null 表示丢弃。 */
  displayGroups: Map<string, string | null>;
  /** 切换分组时清空选择。 */
  scopeKey: string;
  /** 当前原分组；null 表示「全部频道」。 */
  groupKey: string | null;
  disabled?: boolean;
  onChange: (next: Record<string, ChannelOverride>) => void;
  onWhitelist: (patterns: string[], keepKeys: string[]) => boolean;
  onNotice: (message: string) => void;
  /** 地址键或旧规则键 → 参与 / 免检。缺键 = 继承。 */
  qualityChannels: Record<string, boolean>;
  onQualityChannels: (next: Record<string, boolean>) => void;
  /** 聚合源只读。 */
  qualityReadOnly?: boolean;
  /** 全局质量开关；关闭时本页设置仅保存不生效。 */
  globalQuality?: GlobalQuality;
  /** 质量批量失败走错误条，不用成功 toast。 */
  onError: (message: string) => void;
  /** 打开频道预览弹窗；使用行内原始地址，未保存草稿也可用。 */
  onPreview: (request: PreviewRequest) => void;
}) {
  const [keyword, setKeyword] = useState('');
  const [filter, setFilter] = useState<StateFilter>('all');
  const [onlyRenamed, setOnlyRenamed] = useState(false);
  const [onlyTargeted, setOnlyTargeted] = useState(false);
  const [targetEdit, setTargetEdit] = useState<{ key: string; anchor: HTMLElement } | null>(
    null,
  );
  const [bulkTargetOpen, setBulkTargetOpen] = useState(false);
  const [page, setPage] = useState(1);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [editingKey, setEditingKey] = useState('');
  const [editingName, setEditingName] = useState('');
  const [live, setLive] = useState('');
  const [whitelistConfirm, setWhitelistConfirm] = useState<{
    patterns: string[];
    keepKeys: string[];
    selectedCount: number;
    selectedKeys: string[];
    softCount: number;
    unselectedKeep: number;
    excludedSelected: number;
    /** 所选频道中已单独改派的数量。 */
    targetedSelected: number;
    /** 当前分组已单独改派的总数量。 */
    groupTargeted: number;
    /** 当前分组被丢弃；确认后会先加入映射表。 */
    groupDropped: boolean;
  } | null>(null);
  const [keepSoft, setKeepSoft] = useState(false);
  const searchRef = useRef<HTMLInputElement>(null);
  const selectAllRef = useRef<HTMLInputElement>(null);
  const skipBlurRef = useRef(false);

  const views = useMemo(() => rows.map((row) => viewOf(row, overrides)), [rows, overrides]);
  const viewByKey = useMemo(
    () => new Map(views.map((view) => [view.row.key, view])),
    [views],
  );
  const counts = useMemo(() => summarize(views), [views]);
  const resolveExisting = (id: string) =>
    existingGroups.find((group) => group.id === id)?.name ?? '（目标分组已删除）';
  const unlistedDrop = unlistedModeOf(source) === 'drop';
  const finalGroupFor = (row: PreviewChannel, override?: ChannelOverride) => {
    const target =
      override !== undefined ? channelTargetOf(override) : channelTargetFromRow(row.channel_target);
    if (!target && row.global_match && !row.fixed) return row.global_match.target_name;
    return channelFinalGroupOf(
      source,
      row.original_group,
      override,
      resolveExisting,
      unlistedDrop,
      channelTargetFromRow(row.channel_target),
    );
  };

  const filtered = useMemo(() => {
    const needle = keyword.trim().toLowerCase();
    return views.filter((view) => {
      if (filter !== 'all' && view.state !== filter) return false;
      if (onlyRenamed && !view.renamed) return false;
      if (onlyTargeted && !view.target && !view.row.global_match) return false;
      if (!needle) return true;
      const { row } = view;
      const finalGroup = finalGroupFor(row, view.override);
      return [
        row.raw_name,
        view.name,
        finalGroup ?? '丢弃',
        row.group,
        row.tvg_id,
        row.current_name ?? '',
      ]
        .join(' ')
        .toLowerCase()
        .includes(needle);
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [views, filter, onlyRenamed, onlyTargeted, keyword, source, existingGroups, unlistedDrop]);

  const pageCount = Math.max(1, Math.ceil(filtered.length / PAGE_SIZE));
  const safePage = Math.min(page, pageCount);
  const pageRows = filtered.slice((safePage - 1) * PAGE_SIZE, safePage * PAGE_SIZE);
  // 质量设置按规则键写入，不依赖行状态。所有已加载行都可选。
  const selectable = filtered;
  const allSelected =
    selectable.length > 0 && selectable.every((view) => selected.has(view.row.key));
  const someSelected = selectable.some((view) => selected.has(view.row.key));

  useEffect(() => {
    setSelected(new Set());
    setPage(1);
    setEditingKey('');
    setTargetEdit(null);
    setBulkTargetOpen(false);
  }, [scopeKey]);

  useEffect(() => {
    setPage(1);
  }, [keyword, filter, onlyRenamed, onlyTargeted]);

  useEffect(() => {
    if (selectAllRef.current) {
      selectAllRef.current.indeterminate = someSelected && !allSelected;
    }
  }, [someSelected, allSelected]);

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

  const announce = (message: string) => {
    setLive(message);
    onNotice(message);
  };

  const atOverrideCap = (key: string) => {
    const local = overrides[key];
    const row = viewByKey.get(key)?.row;
    const oldKey = row?.override_key;
    const current =
      local ??
      (oldKey && oldKey !== key && Object.prototype.hasOwnProperty.call(overrides, oldKey)
        ? overrides[oldKey]
        : undefined);
    if (current && hasNameOrAction(current)) return false;
    return overrideCount(overrides) >= MAX_CHANNEL_OVERRIDES;
  };

  const setRowAction = (key: string, action: RowAction) => {
    const view = viewByKey.get(key);
    if (!view) return;
    if (action !== 'default' && atOverrideCap(key)) {
      announce(`频道覆盖已达到 ${MAX_CHANNEL_OVERRIDES} 条上限，请先清除部分设置。`);
      return;
    }
    onChange(setAction(overrides, view, action));
    const label = action === 'keep' ? '保留' : action === 'exclude' ? '排除' : '恢复默认动作';
    announce(`已${label}：${view.row.raw_name || view.row.key}`);
  };

  const applyBulk = (action: RowAction) => {
    const result = bulkAction(overrides, viewByKey, selected, action);
    if (action !== 'default' && overrideCount(result.next) > MAX_CHANNEL_OVERRIDES) {
      announce(`频道覆盖将超过 ${MAX_CHANNEL_OVERRIDES} 条，已取消。请减少选择。`);
      return;
    }
    onChange(result.next);
    setSelected(new Set());
    const label = action === 'keep' ? '保留' : action === 'exclude' ? '排除' : '恢复默认动作';
    announce(
      `已${label} ${result.done} 条${result.skipped > 0 ? `，跳过 ${result.skipped} 条` : ''}`,
    );
  };

  const applyTarget = (key: string, target: ChannelGroupTarget | null) => {
    const view = viewByKey.get(key);
    if (!view) {
      setTargetEdit(null);
      return;
    }
    const next = setChannelTarget(overrides, view, target);
    if (target && targetCount(next) > MAX_CHANNEL_TARGET_GROUPS) {
      announce(`单独目标已达到 ${MAX_CHANNEL_TARGET_GROUPS} 条上限，请先清除部分目标。`);
      return;
    }
    onChange(next);
    setTargetEdit(null);
    const label = view.row.raw_name || view.row.key;
    if (!target) {
      announce(`已恢复跟随分组：${label}`);
    } else {
      const dest =
        target.mode === 'existing' ? resolveExisting(target.value) : target.value;
      announce(`已将 ${label} 改派到「${dest}」`);
    }
  };

  const applyBulkTarget = (target: ChannelGroupTarget | null): string | null => {
    const result = bulkChannelTarget(overrides, viewByKey, selected, target);
    if (target && targetCount(result.next) > MAX_CHANNEL_TARGET_GROUPS) {
      return `单独目标将达到 ${MAX_CHANNEL_TARGET_GROUPS} 条上限，请减少选择。`;
    }
    if (result.done === 0) {
      return target ? '没有可改派的频道' : '所选频道没有单独目标可清除';
    }
    onChange(result.next);
    setSelected(new Set());
    if (!target) {
      announce(
        `已恢复 ${result.done} 条频道跟随分组目标${
          result.skipped > 0 ? `，跳过 ${result.skipped} 条` : ''
        }`,
      );
    } else {
      const dest =
        target.mode === 'existing' ? resolveExisting(target.value) : target.value;
      announce(
        `已改派 ${result.done} 条频道到「${dest}」${
          result.skipped > 0 ? `，跳过 ${result.skipped} 条` : ''
        }`,
      );
    }
    return null;
  };

  const applyClearRename = () => {
    const result = bulkClearRename(overrides, viewByKey, selected);
    onChange(result.next);
    setSelected(new Set());
    announce(`已清除 ${result.done} 条频道改名`);
  };

  const qualityOf = (row: PreviewChannel): boolean | undefined => {
    const urlKey = qualityKeyOf(row);
    const legacyUrlKey = `url:${row.url_hash}`;
    if (Object.prototype.hasOwnProperty.call(qualityChannels, urlKey)) {
      return qualityChannels[urlKey];
    }
    if (
      legacyUrlKey !== urlKey &&
      Object.prototype.hasOwnProperty.call(qualityChannels, legacyUrlKey)
    ) {
      return qualityChannels[legacyUrlKey];
    }
    return Object.prototype.hasOwnProperty.call(qualityChannels, row.key)
      ? qualityChannels[row.key]
      : undefined;
  };

  const applyQuality = (value: boolean | null) => {
    if (qualityReadOnly) {
      onError('聚合源不使用质量检测；切换到托管后生效。');
      return;
    }
    if (selected.size === 0) return;
    const rowByKey = new Map(rows.map((row) => [row.key, row]));
    let next = { ...qualityChannels };
    for (const key of selected) {
      const row = rowByKey.get(key);
      const urlKey = row ? qualityKeyOf(row) : key;
      if (urlKey !== key) delete next[key];
      if (row && `url:${row.url_hash}` !== urlKey) delete next[`url:${row.url_hash}`];
      next = setQualityToggle(next, urlKey, value);
    }
    if (value !== null && Object.keys(next).length > MAX_QUALITY_CHANNELS) {
      onError(`源频道质量设置将超过 ${MAX_QUALITY_CHANNELS} 条，已取消。请减少选择。`);
      return;
    }
    onQualityChannels(next);
    const count = selected.size;
    setSelected(new Set());
    const label = value === false ? '免检' : value === true ? '必检' : '恢复继承';
    announce(`频道质量检测已设为${label}：${count} 条`);
  };

  /** 单行质量三态。`select` 的值：`''` / `on` / `off`。 */
  const setRowQuality = (row: PreviewChannel, raw: string) => {
    if (qualityReadOnly) {
      onError('聚合源不使用质量检测；切换到托管后生效。');
      return;
    }
    const value = raw === '' ? null : raw === 'on';
    const urlKey = qualityKeyOf(row);
    let next = { ...qualityChannels };
    if (urlKey !== row.key) delete next[row.key];
    if (`url:${row.url_hash}` !== urlKey) delete next[`url:${row.url_hash}`];
    next = setQualityToggle(next, urlKey, value);
    if (value !== null && Object.keys(next).length > MAX_QUALITY_CHANNELS) {
      onError(`源频道质量设置将超过 ${MAX_QUALITY_CHANNELS} 条，已取消。`);
      return;
    }
    onQualityChannels(next);
  };

  const buildWhitelist = () => {
    if (!groupKey || selected.size === 0 || truncated) return;
    const groupDropped = displayGroups.get(groupKey) === null;
    const selectedViews = views.filter(
      (view) =>
        selected.has(view.row.key) && view.row.base_state !== 'global_excluded',
    );
    if (selectedViews.length === 0) return;

    const idCounts = new Map<string, number>();
    const nameCounts = new Map<string, number>();
    for (const view of views) {
      const id = view.row.tvg_id.trim().toLowerCase();
      const name = view.row.raw_name.trim().toLowerCase();
      if (id) idCounts.set(id, (idCounts.get(id) ?? 0) + 1);
      if (name) nameCounts.set(name, (nameCounts.get(name) ?? 0) + 1);
    }
    const tooLong = (value: string) => new TextEncoder().encode(value).length > 512;
    const patterns = new Set<string>();
    const softKeys: string[] = [];
    let excludedSelected = 0;
    for (const view of selectedViews) {
      const { row } = view;
      if (view.state === 'excluded') excludedSelected += 1;
      if (row.base_state === 'not_in_include' || row.base_state === 'source_excluded') {
        softKeys.push(row.key);
      }
      const id = row.tvg_id.trim();
      const name = row.raw_name.trim();
      if (
        id &&
        !/[*?]/.test(id) &&
        idCounts.get(id.toLowerCase()) === 1 &&
        !tooLong(`id:${id}`)
      ) {
        patterns.add(`id:${id}`);
      } else if (
        name &&
        !/[*?]/.test(name) &&
        nameCounts.get(name.toLowerCase()) === 1 &&
        !tooLong(`name:${name}`)
      ) {
        patterns.add(`name:${name}`);
      } else {
        patterns.add(`key:${row.key}`);
      }
    }
    const unselectedKeep = views.filter(
      (view) =>
        !selected.has(view.row.key) &&
        view.action === 'keep' &&
        view.row.base_state !== 'group_dropped' &&
        view.row.base_state !== 'global_excluded',
    ).length;
    setWhitelistConfirm({
      patterns: [...patterns],
      keepKeys: softKeys,
      selectedCount: selectedViews.length,
      selectedKeys: selectedViews.map((view) => view.row.key),
      softCount: softKeys.length,
      unselectedKeep,
      excludedSelected,
      targetedSelected: selectedViews.filter((view) => view.target !== null).length,
      groupTargeted: views.filter((view) => view.target !== null).length,
      groupDropped,
    });
    setKeepSoft(softKeys.length > 0);
  };

  const commitEditing = (key: string) => {
    const view = viewByKey.get(key);
    if (!view) {
      setEditingKey('');
      return;
    }
    const name = editingName.trim();
    if (renameWouldStore(view, name) && atOverrideCap(key)) {
      announce(`频道覆盖已达到 ${MAX_CHANNEL_OVERRIDES} 条上限，请先清除部分设置。`);
      setEditingKey('');
      return;
    }
    onChange(commitRename(overrides, view, editingName));
    setEditingKey('');
  };

  const canBulkKeep = [...selected].some((key) => {
    const view = viewByKey.get(key);
    return view ? canKeep(view) : false;
  });
  const canBulkExclude = [...selected].some((key) => {
    const view = viewByKey.get(key);
    return view ? canExclude(view) : false;
  });
  const canBulkClear = [...selected].some((key) => viewByKey.get(key)?.renamed);
  const canWhitelist = [...selected].some((key) => {
    const view = viewByKey.get(key);
    return view !== undefined && view.row.base_state !== 'global_excluded';
  });
  const bulkEligible = [...selected].filter((key) => {
    const view = viewByKey.get(key);
    return view !== undefined && view.row.base_state !== 'global_excluded';
  });
  const canBulkTarget = bulkEligible.length > 0;

  return (
    <div className={`channel-table${selected.size > 0 ? ' has-selection' : ''}`}>
      <div className="channel-summary" aria-live="polite">
        <span>
          {truncated
            ? `当前分组共 ${total} 条，已加载 ${rows.length} 条`
            : `当前分组共 ${total} 条`}
        </span>
        <div className="row">
          <Badge tone="info">输出可见 {counts.visible}</Badge>
          <Badge tone="warn">已排除 {counts.excluded}</Badge>
          <Badge tone="ok">保留救回 {counts.kept}</Badge>
          <Badge tone="warn">组内未保留 {counts.groupFiltered}</Badge>
          <Badge tone="muted">被过滤 {counts.filtered}</Badge>
          <Badge tone="muted">频道改名 {counts.renamed}</Badge>
          <Badge tone="info">单独改派 {counts.targeted}</Badge>
        </div>
      </div>

      {truncated ? (
        <p className="msg warn">
          当前分组超过 {PREVIEW_LIMIT} 行上限，只加载前 {rows.length} 条。请用搜索或状态筛选缩小范围。
        </p>
      ) : null}

      <div className="filter-bar channel-filter">
        {/* 不自动聚焦。预检重算会重挂载表格，抢走其他输入框的焦点。 */}
        <input
          ref={searchRef}
          type="search"
          aria-label="搜索频道"
          placeholder="搜索原名、显示名、分组或 tvg-id"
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
        <label className="check-line">
          <input
            type="checkbox"
            checked={onlyRenamed}
            onChange={(event) => setOnlyRenamed(event.target.checked)}
          />
          只看已改名
        </label>
        <label className="check-line">
          <input
            type="checkbox"
            checked={onlyTargeted}
            onChange={(event) => setOnlyTargeted(event.target.checked)}
          />
          只看已改派
        </label>
        <span className="muted">已选 {selected.size}</span>
      </div>

      {globalQuality === 'off' ? (
        <p className="hint">全局质量检测已关闭；下方质量设置保存后在开启时生效。</p>
      ) : null}

      {rows.length === 0 ? (
        <div className="ch-empty">当前分组没有已加载频道。</div>
      ) : filtered.length === 0 ? (
        <div className="ch-empty">
          没有匹配的频道。
          <button
            className="ghost"
            onClick={() => {
              setKeyword('');
              setFilter('all');
              setOnlyRenamed(false);
              setOnlyTargeted(false);
            }}
          >
            清除搜索与筛选
          </button>
        </div>
      ) : (
        <div className="table-wrap channel-table-wrap">
          <table className="table" aria-label="源频道列表">
            <thead>
              <tr>
                <th className="channel-check">
                  <input
                    ref={selectAllRef}
                    type="checkbox"
                    aria-label={
                      truncated ? '全选已加载的当前筛选结果' : '全选当前筛选结果'
                    }
                    checked={allSelected}
                    disabled={disabled}
                    onChange={toggleAll}
                  />
                </th>
                <th>原名</th>
                <th>显示名</th>
                <th className="channel-group-col">最终分组</th>
                <th className="channel-id-col">标识</th>
                <th>质量检测</th>
                <th>状态</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              {pageRows.map((view) => {
                const { row } = view;
                const editing = editingKey === row.key;
                const finalGroup = finalGroupFor(row, view.override);
                const hasTarget = view.target !== null;
                const quality = qualityOf(row);
                const previewRequest: PreviewRequest = {
                  kind: 'url',
                  url: row.url,
                  sourceId: source.id || undefined,
                  name: row.raw_name || row.tvg_id || row.key,
                  sourceName: source.name,
                };
                const previewIssue = previewRequestIssue(previewRequest);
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
                        <span dir="auto">{row.raw_name || '（未命名）'}</span>
                        <UrlView
                          url={row.url}
                          label={row.raw_name || row.tvg_id || row.key}
                          onCopied={announce}
                          onCopyError={onError}
                        />
                        {row.fixed ? (
                          <span
                            className="badge muted"
                            title={
                              row.current_name
                                ? `固定名称：${row.current_name}`
                                : '来源频道已固定，名称由分组页管理'
                            }
                          >
                            固定
                          </span>
                        ) : null}
                        {row.name_from_channel ? (
                          <span className="badge info">频道改名</span>
                        ) : null}
                      </div>
                    </td>
                    <td>
                      {editing ? (
                        <input
                          className="channel-rename-input"
                          aria-label="新的频道名称"
                          dir="auto"
                          value={editingName}
                          autoFocus
                          onChange={(event) => setEditingName(event.target.value)}
                          onBlur={() => {
                            if (skipBlurRef.current) {
                              skipBlurRef.current = false;
                              return;
                            }
                            commitEditing(row.key);
                          }}
                          onKeyDown={(event) => {
                            if (event.key === 'Enter') commitEditing(row.key);
                            if (event.key === 'Escape') {
                              skipBlurRef.current = true;
                              setEditingKey('');
                            }
                          }}
                        />
                      ) : (
                        <span dir="auto" className={view.renamed ? 'channel-renamed' : ''}>
                          {view.name || '—'}
                        </span>
                      )}
                    </td>
                    <td className="channel-group-col">
                      {finalGroup === null ? (
                        <Badge tone="warn">丢弃</Badge>
                      ) : (
                        <span dir="auto">{finalGroup ?? row.group ?? '—'}</span>
                      )}
                      {hasTarget ? (
                        <span
                          className="channel-target-flag"
                          title="已单独设置目标分组，不随分组目标变化"
                        >
                          <Badge tone="info">改派</Badge>
                        </span>
                      ) : null}
                      {!hasTarget && row.global_match && !row.fixed ? (
                        <span
                          className="channel-target-flag"
                          title="全局频道匹配规则将这个频道改派到当前分组。下一次同步继续按规则处理。"
                        >
                          <Badge tone="info">全局规则 {row.global_match.rule_index + 1}</Badge>
                        </span>
                      ) : null}
                    </td>
                    <td className="channel-id-col mono" title={row.key}>
                      {row.tvg_id || '—'}
                    </td>
                    <td>
                      <Select
                        ariaLabel={`${row.raw_name || row.key} 质量检测`}
                        value={quality === false ? 'off' : quality === true ? 'on' : ''}
                        options={[
                          { value: '', label: '继承' },
                          { value: 'on', label: '必检' },
                          { value: 'off', label: '免检' },
                        ]}
                        onChange={(next) => setRowQuality(row, next)}
                        disabled={disabled || qualityReadOnly}
                        compact
                        width={96}
                      />
                    </td>
                    <td>
                      <Badge tone={stateTone(view.state, row.base_state)}>
                        {stateLabel(view.state, row.base_state)}
                      </Badge>
                    </td>
                    <td>
                      <div className="channel-row-actions">
                        <PreviewButton
                          request={previewRequest}
                          onOpen={onPreview}
                          disabled={previewIssue !== null}
                          reason={previewIssue ? previewIssue.hint : undefined}
                        />
                        {row.base_state === 'global_excluded' ? (
                          <span className="muted">—</span>
                        ) : (
                          <>
                          {row.base_state !== 'group_dropped' ? (
                            <>
                              {canKeep(view) ? (
                                <button
                                  className="chip"
                                  aria-pressed={view.action === 'keep'}
                                  disabled={disabled}
                                  onClick={() => setRowAction(row.key, 'keep')}
                                >
                                  保留
                                </button>
                              ) : null}
                              {canExclude(view) || view.action === 'exclude' ? (
                                <button
                                  className="chip"
                                  aria-pressed={view.action === 'exclude'}
                                  disabled={disabled || !canExclude(view)}
                                  onClick={() => setRowAction(row.key, 'exclude')}
                                >
                                  排除
                                </button>
                              ) : null}
                              {view.action !== 'default' ? (
                                <button
                                  className="chip"
                                  disabled={disabled}
                                  onClick={() => setRowAction(row.key, 'default')}
                                >
                                  恢复默认动作
                                </button>
                              ) : null}
                              {canRename(view) ? (
                                <button
                                  className="chip"
                                  disabled={disabled}
                                  onClick={() => {
                                    skipBlurRef.current = false;
                                    setEditingKey(row.key);
                                    setEditingName(view.name);
                                  }}
                                >
                                  改名
                                </button>
                              ) : null}
                              {view.renamed ? (
                                <button
                                  className="chip"
                                  disabled={disabled}
                                  onClick={() => {
                                    onChange(clearRename(overrides, view));
                                    announce(`已清除频道改名：${row.raw_name || row.key}`);
                                  }}
                                >
                                  清除改名
                                </button>
                              ) : null}
                            </>
                          ) : null}
                          <button
                            className="chip"
                            disabled={disabled}
                            title={`改派分组：${row.raw_name || row.key}`}
                            aria-label={`改派分组：${
                              row.raw_name || row.tvg_id || row.key
                            }，最终分组：${finalGroup ?? '丢弃'}，${
                              hasTarget ? '已单独改派' : '跟随分组目标'
                            }`}
                            onClick={(event) =>
                              setTargetEdit({ key: row.key, anchor: event.currentTarget })
                            }
                          >
                            改派分组…
                          </button>
                          </>
                        )}
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      {filtered.length > PAGE_SIZE ? (
        <div className="row channel-pager">
          <button className="chip" disabled={safePage <= 1} onClick={() => setPage(safePage - 1)}>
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
      ) : null}

      {selected.size > 0 ? (
        <div className="batch-bar channel-batch" role="region" aria-label="频道批量操作">
          <div className="batch-info">
            <Icon name="check" size={14} />
            <span aria-live="polite">
              已选 {selected.size} 条{truncated ? '（仅已加载行）' : ''}
            </span>
          </div>
          <div className="batch-row quality-row">
            <span className="batch-label">质量检测：</span>
            <button
              className="chip"
              disabled={disabled || qualityReadOnly}
              onClick={() => applyQuality(false)}
            >
              免检所选
            </button>
            <button
              className="chip"
              disabled={disabled || qualityReadOnly}
              onClick={() => applyQuality(true)}
            >
              必检所选
            </button>
            <button
              className="chip"
              disabled={disabled || qualityReadOnly}
              onClick={() => applyQuality(null)}
            >
              恢复继承
            </button>
          </div>
          {qualityReadOnly ? (
            <p className="hint">聚合源不使用质量检测；切换到托管后生效。</p>
          ) : null}
          <div className="batch-row">
            <button className="chip" disabled={disabled || !canBulkKeep} onClick={() => applyBulk('keep')}>
              保留所选
            </button>
            <button
              className="chip"
              disabled={disabled || !canBulkTarget}
              onClick={() => {
                const additional = bulkEligible.filter(
                  (key) => !viewByKey.get(key)?.target,
                ).length;
                if (targetCount(overrides) + additional > MAX_CHANNEL_TARGET_GROUPS) {
                  announce(
                    `单独目标将超过 ${MAX_CHANNEL_TARGET_GROUPS} 条上限，请减少选择或先清除部分目标。`,
                  );
                  return;
                }
                setBulkTargetOpen(true);
              }}
            >
              改派分组…
            </button>
            {groupKey ? (
              <button
                className="chip danger"
                disabled={disabled || truncated || !canWhitelist}
                title={
                  truncated
                    ? '当前分组未加载完整，不能用选择集建立白名单'
                    : displayGroups.get(groupKey) === null
                      ? '保留该分组，只导入所选频道；其他频道以后也不再导入'
                      : '只保留所选频道；其他频道以后也不再导入'
                }
                onClick={buildWhitelist}
              >
                组内只保留
              </button>
            ) : null}
            <button
              className="chip"
              disabled={disabled || !canBulkExclude}
              onClick={() => applyBulk('exclude')}
            >
              排除所选
            </button>
            <button className="chip" disabled={disabled} onClick={() => applyBulk('default')}>
              恢复默认动作
            </button>
            <button
              className="chip"
              disabled={disabled || !canBulkClear}
              onClick={applyClearRename}
            >
              清除所选改名
            </button>
            <button className="chip" onClick={() => setSelected(new Set())}>
              清除选择
            </button>
          </div>
        </div>
      ) : null}

      {whitelistConfirm ? (
        <Confirm
          title={
            whitelistConfirm.groupDropped
              ? '保留该分组并只保留所选？'
              : '建立组内白名单？'
          }
          tone="danger"
          confirmText={
            whitelistConfirm.groupDropped ? '保留该组并只保留所选' : '替换组内白名单'
          }
          text={
            whitelistConfirm.groupDropped
              ? `分组「${groupKey ?? ''}」当前被丢弃。确认后会保留该分组，只保留所选 ${whitelistConfirm.selectedCount} 条；其余频道和以后新增频道不导入；源级与全局过滤仍生效。`
              : `分组「${groupKey ?? ''}」保留所选 ${whitelistConfirm.selectedCount} 条。其余未选频道默认不导入（已有频道级「保留」的除外）；以后新增频道也不保留；将替换现有组白名单；源级过滤仍生效。`
          }
          onCancel={() => setWhitelistConfirm(null)}
          onConfirm={() => {
            const keepKeys = keepSoft
              ? whitelistConfirm.groupDropped
                ? whitelistConfirm.selectedKeys
                : whitelistConfirm.keepKeys
              : [];
            const accepted = onWhitelist(whitelistConfirm.patterns, keepKeys);
            setWhitelistConfirm(null);
            if (!accepted) return;
            setSelected(new Set());
            const dropped = whitelistConfirm.groupDropped;
            const keptCount = keepKeys.length;
            announce(
              `${dropped ? `已保留分组「${groupKey ?? ''}」` : '已设置组内白名单'}：${
                whitelistConfirm.patterns.length
              } 条规则${keptCount > 0 ? `，同时保留 ${keptCount} 条` : ''}`,
            );
          }}
        >
          {whitelistConfirm.groupDropped ? (
            <label className="check-line whitelist-check">
              <input
                type="checkbox"
                checked={keepSoft}
                onChange={(event) => setKeepSoft(event.target.checked)}
              />
              同时将所选 {whitelistConfirm.selectedCount} 条设为频道级保留
              <span className="hint">
                确保所选频道不被源级过滤排除；会覆盖源级只保留/排除。
              </span>
            </label>
          ) : whitelistConfirm.softCount > 0 ? (
            <label className="check-line whitelist-check">
              <input
                type="checkbox"
                checked={keepSoft}
                onChange={(event) => setKeepSoft(event.target.checked)}
              />
              同时将 {whitelistConfirm.softCount} 条被源级过滤的所选频道设为保留
              <span className="hint">不勾选时，它们仍不会导入。</span>
            </label>
          ) : null}
          {whitelistConfirm.unselectedKeep > 0 ? (
            <p className="msg warn">
              组内已有 {whitelistConfirm.unselectedKeep} 条未选频道设为「保留」，它们仍会导入；需要移除时请在表中改回默认动作。
            </p>
          ) : null}
          {whitelistConfirm.excludedSelected > 0 ? (
            <p className="hint">
              所选中有 {whitelistConfirm.excludedSelected} 条频道级「排除」，仍只隐藏输出，不会被白名单抵消。
            </p>
          ) : null}
          {whitelistConfirm.targetedSelected > 0 ? (
            <p className="hint">
              所选中有 {whitelistConfirm.targetedSelected} 条已单独改派，不受组内白名单影响。
            </p>
          ) : whitelistConfirm.groupTargeted > 0 ? (
            <p className="hint">
              本组已有 {whitelistConfirm.groupTargeted} 条频道单独改派，不受组内白名单影响。
            </p>
          ) : null}
        </Confirm>
      ) : null}

      {targetEdit
        ? (() => {
            const view = viewByKey.get(targetEdit.key);
            if (!view) return null;
            return (
              <ChannelTargetPopover
                key={targetEdit.key}
                anchor={targetEdit.anchor}
                source={source}
                row={view.row}
                override={view.override}
                existingGroups={existingGroups}
                inheritDisplay={displayGroups.get(view.row.original_group) ?? null}
                disabled={disabled}
                onApply={(target) => applyTarget(view.row.key, target)}
                onClose={() => setTargetEdit(null)}
              />
            );
          })()
        : null}

      {bulkTargetOpen ? (
        <BulkTargetModal
          source={source}
          existingGroups={existingGroups}
          count={bulkEligible.length}
          existingTargets={
            bulkEligible.filter((key) => Boolean(viewByKey.get(key)?.target)).length
          }
          skipped={selected.size - bulkEligible.length}
          onApply={applyBulkTarget}
          onClose={() => setBulkTargetOpen(false)}
        />
      ) : null}

      <span className="sr-only" aria-live="polite">
        {live}
      </span>

      <p className="hint">
        排除只影响播放列表与 EPG。保留可越过源级/组内过滤，不能越过全局排除与分组丢弃；
        被丢弃的分组用「组内只保留」先保留该组，或给频道单独改派分组。
      </p>
    </div>
  );
}
