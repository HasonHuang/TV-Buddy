/** 订阅源全页工作台。 */

import { useEffect, useMemo, useRef, useState } from 'react';

import { ApiError, fetchQualityStatus } from '../api';
import type { Source } from '../playlist';
import { modeOptions } from '../modes';
import { DailyTimesInput } from '../daily-times';
import { NameRuleEditor } from '../name-rules';
import {
  Badge,
  Card,
  Confirm,
  Empty,
  Field,
  Modal,
  NumberBox,
  QualityChoice,
  Select,
  Switch,
  useToast,
} from '../ui';
import {
  qualityModeOf,
  qualityWithEnabled,
  type GlobalQuality,
} from '../quality-override';
import { GroupsChannels } from './groups-channels';
import { ChannelPreviewModal } from '../player/ChannelPreviewModal';
import type { PreviewRequest } from '../player/PreviewButton';
import {
  cleanSource,
  isDirty,
  lines,
  MAX_CHANNEL_OVERRIDES,
  MAX_CHANNEL_TARGET_GROUPS,
  migrateQualityKeysToUrl,
  overrideCount,
  stripAggregateTargets,
  targetCount,
  newUid,
  qualityKeyOf,
  scopeKey,
  toEditable,
  toSource,
  type EditableSource,
  type ExistingGroupOption,
  type ScopeView,
  type SnapshotStatus,
  type WorkspaceTab,
} from './model';
import { moveSnapshotKey, dropSnapshot } from './snapshot';
import { firstNameRuleError, hasEmptyNameValue } from './nameRulesCore.js';
import { SnapshotBar } from './snapshot-bar';
import { Tabs } from './tabs';
import { useSourceSnapshot } from './use-source-snapshot';
import type { NameSuggestion } from './name-suggest';

const TABS: { id: WorkspaceTab; label: string }[] = [
  { id: 'basic', label: '基本' },
  { id: 'channels', label: '分组与频道' },
  { id: 'names', label: '批量改名' },
  { id: 'sync', label: '同步' },
  { id: 'advanced', label: '高级' },
  { id: 'preview', label: '预检' },
];

type FieldKey = 'name' | 'url';

type ValidationIssue = {
  message: string;
  tab?: WorkspaceTab;
  field?: FieldKey;
};

function clock(value: number | undefined): string {
  if (!value) return '—';
  return new Date(value * 1000).toLocaleTimeString([], {
    hour: '2-digit',
    minute: '2-digit',
  });
}

function valueOf(value: number | undefined | null): string {
  return typeof value === 'number' ? value.toLocaleString() : '—';
}

/**
 * 多行文本。编辑期间显示原文，解析结果只写回草稿。
 *
 * 若每次按键都用 `lines()` 的结果重建 value，空行会被过滤掉，表现为无法
 * 换行。这里保留本地原文，失焦后再跟随外部值。
 */
function MultilineField({
  label,
  hint,
  value,
  onChange,
}: {
  label: string;
  hint: string;
  value: string;
  onChange: (text: string) => void;
}) {
  const [text, setText] = useState(value);
  const [editing, setEditing] = useState(false);
  useEffect(() => {
    if (!editing) setText(value);
  }, [value, editing]);
  return (
    <Field label={label} hint={hint}>
      <textarea
        className="multiline"
        aria-label={label}
        spellCheck={false}
        value={text}
        onFocus={() => setEditing(true)}
        onChange={(event) => {
          setText(event.target.value);
          onChange(event.target.value);
        }}
        onBlur={() => setEditing(false)}
      />
    </Field>
  );
}

function suggestionsOf(
  rows: ScopeView['rows'] | undefined,
): NameSuggestion[] | undefined {
  if (!rows) return undefined;
  const map = new Map<string, { name: string; count: number; groups: Set<string> }>();
  const seen = new Set<string>();
  for (const row of rows) {
    // 同一频道可能重复出现在不同 scope 的响应里。
    if (seen.has(row.key)) continue;
    seen.add(row.key);
    const name = row.raw_name.trim();
    if (!name) continue;
    const key = name.toLowerCase();
    const item = map.get(key) ?? { name, count: 0, groups: new Set<string>() };
    item.count += 1;
    item.groups.add(row.original_group || row.group || '（无分组）');
    map.set(key, item);
  }
  return [...map.values()]
    .sort((left, right) => right.count - left.count || left.name.localeCompare(right.name))
    .map((item) => ({ name: item.name, count: item.count, groups: [...item.groups] }));
}

export function SourceWorkspace({
  initialSource,
  isNew,
  initialTab,
  existingGroups,
  backfillCount,
  globalDailyTimes,
  matchRuleRefs = 0,
  onTabChange,
  onClose,
  onSave,
  onSavedId,
  onBackfill,
  onDirtyChange,
}: {
  initialSource: Source;
  isNew: boolean;
  initialTab: WorkspaceTab;
  existingGroups: ExistingGroupOption[];
  backfillCount: number;
  globalDailyTimes: string[];
  /** 引用当前源的全局频道匹配规则数。 */
  matchRuleRefs?: number;
  onTabChange: (tab: WorkspaceTab) => void;
  onClose: () => void;
  onSave: (
    source: Source,
    options: { thenSync: boolean; keepContent: boolean | null },
  ) => Promise<Source>;
  onSavedId: (id: string) => void;
  onBackfill: (id: string, count: number, mode: string) => void;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const [draft, setDraft] = useState<EditableSource>(() => toEditable(initialSource));
  const [baseline, setBaseline] = useState<Source>(() => cleanSource(initialSource));
  const [isNewSource, setIsNewSource] = useState(isNew);
  const [tab, setTab] = useState<WorkspaceTab>(initialTab);
  const [selectedGroup, setSelectedGroup] = useState<string | null>(null);
  const [previewRequest, setPreviewRequest] = useState<PreviewRequest | null>(null);
  const [saving, setSaving] = useState(false);
  const [closeAfterSave, setCloseAfterSave] = useState(false);
  const [saveError, setSaveError] = useState('');
  const [fieldError, setFieldError] = useState<{
    field: FieldKey;
    message: string;
  } | null>(null);
  const [confirmRead, setConfirmRead] = useState(false);
  const [pendingMode, setPendingMode] = useState<string | null>(null);
  const [pendingContent, setPendingContent] = useState<{ channels: number; message: string } | null>(
    null,
  );
  const [contentBusy, setContentBusy] = useState(false);
  const { node, ok, err } = useToast();
  const [globalQuality, setGlobalQuality] = useState<GlobalQuality>('loading');
  const draftKey = useRef(isNew ? `new:${newUid()}` : '');
  const draftRef = useRef(draft);
  draftRef.current = draft;
  const cacheKey = draft.id || draftKey.current;
  const cacheKeyRef = useRef(cacheKey);
  cacheKeyRef.current = cacheKey;
  const isNewRef = useRef(isNewSource);
  isNewRef.current = isNewSource;
  const onDirtyChangeRef = useRef(onDirtyChange);
  onDirtyChangeRef.current = onDirtyChange;
  const hook = useSourceSnapshot({
    source: draft,
    cacheKey,
    activeTab: tab,
    scope: selectedGroup,
  });
  const snapshot = hook.snapshot;
  const counts = snapshot?.counts;
  const groups = snapshot?.groups ?? [];
  const allScope = snapshot?.scopes.get(scopeKey(null));
  const loadedScope = snapshot?.scopes.get(scopeKey(selectedGroup));
  const selectedGroupInfo = selectedGroup
    ? groups.find((group) => group.original === selectedGroup)
    : undefined;
  // 快照不可重算时（过期、源过大或抓取参数已变），用已加载的「全部」行
  // 在本地过滤分组，避免选组后显示空表。
  const fallbackScope =
    !loadedScope &&
    allScope &&
    selectedGroup &&
    (hook.status === 'uncached' ||
      hook.status === 'expired' ||
      hook.status === 'stale')
      ? (() => {
          const rows = allScope.rows.filter((row) => row.original_group === selectedGroup);
          const expected = selectedGroupInfo?.total;
          return {
            rows,
            total: expected ?? rows.length,
            truncated: Boolean(
              allScope.truncated && expected !== undefined && rows.length < expected,
            ),
          };
        })()
      : undefined;
  const scope = loadedScope ?? fallbackScope;
  const rows = scope?.rows ?? [];
  const total = scope?.total ?? selectedGroupInfo?.total ?? snapshot?.channelTotal ?? 0;
  const truncated = scope?.truncated ?? false;
  const dirty = useMemo(() => isDirty(draft, baseline), [draft, baseline]);
  const hasEmptyRule = hasEmptyNameValue(draft.name_rules);
  const tableDisabled =
    hook.status === 'stale' || hook.status === 'reading' || hook.status === 'none';
  const loadingRows =
    !hasEmptyRule &&
    !scope &&
    (hook.reading ||
      hook.pending ||
      (tab === 'channels' &&
        hook.status === 'ready' &&
        Boolean(snapshot?.serverId)));

  const patch = (value: Partial<EditableSource>) => {
    setSaveError('');
    setFieldError((current) => {
      if (!current) return current;
      if (current.field === 'name' && value.name !== undefined) return null;
      if (current.field === 'url' && value.url !== undefined) return null;
      return current;
    });
    setDraft((current) => ({ ...current, ...value }));
  };

  useEffect(() => {
    onDirtyChange(dirty);
  }, [dirty, onDirtyChange]);

  // 源级「继承」要显示全局开关状态。质量页改动后刷新。
  useEffect(() => {
    let cancelled = false;
    const load = () => {
      fetchQualityStatus()
        .then((status) => {
          if (cancelled) return;
          const enabled = status.enabled ?? status.quality_enabled;
          setGlobalQuality(enabled ? 'on' : 'off');
        })
        .catch(() => {
          if (!cancelled) setGlobalQuality('unknown');
        });
    };
    load();
    window.addEventListener('tv-buddy:quality-changed', load);
    return () => {
      cancelled = true;
      window.removeEventListener('tv-buddy:quality-changed', load);
    };
  }, []);

  // 保存并同步成功后回到列表。用户若在保存期间继续编辑，就留在这里。
  useEffect(() => {
    if (!closeAfterSave || saving) return;
    setCloseAfterSave(false);
    if (!dirty) onClose();
  }, [closeAfterSave, dirty, saving, onClose]);

  // 地址栏在同一源的 tab 之间变化时，父级只更新路由；这里跟上。
  useEffect(() => {
    setTab(initialTab);
  }, [initialTab]);

  useEffect(
    () => () => {
      onDirtyChangeRef.current(false);
      // 未保存的新源没有可复用的入口；释放它占用的前端快照槽。
      if (isNewRef.current) dropSnapshot(cacheKeyRef.current);
    },
    [],
  );

  useEffect(() => {
    if (!dirty) return;
    const handler = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', handler);
    return () => window.removeEventListener('beforeunload', handler);
  }, [dirty]);

  useEffect(() => {
    if (selectedGroup && groups.every((group) => group.original !== selectedGroup)) {
      setSelectedGroup(null);
    }
  }, [groups, selectedGroup]);

  const changeTab = (next: WorkspaceTab) => {
    setTab(next);
    onTabChange(next);
  };

  const focusField = (field: FieldKey) => {
    window.requestAnimationFrame(() => {
      const node = document.getElementById(field === 'name' ? 'source-name' : 'source-url');
      node?.scrollIntoView({ block: 'center' });
      node?.focus();
    });
  };

  const reportIssue = (issue: ValidationIssue) => {
    setSaveError(issue.message);
    if (issue.field) {
      setFieldError({ field: issue.field, message: issue.message });
    } else {
      setFieldError(null);
    }
    if (issue.tab) changeTab(issue.tab);
    if (issue.field) focusField(issue.field);
    err(issue.message);
  };

  const doRead = async () => {
    const url = draft.url.trim();
    if (!url) {
      reportIssue({ message: '先填写源地址', tab: 'basic', field: 'url' });
      return;
    }
    setFieldError(null);
    await hook.read();
  };

  const requestRead = () => {
    if (draft.url.trim() === '') {
      reportIssue({ message: '先填写源地址', tab: 'basic', field: 'url' });
      return;
    }
    const ruleError = firstNameRuleError(draft.name_rules, '名称规则');
    if (ruleError) {
      reportIssue({ message: ruleError, tab: 'names' });
      return;
    }
    if (snapshot) {
      setConfirmRead(true);
      return;
    }
    void doRead();
  };

  const validate = (): ValidationIssue | null => {
    if (!draft.name.trim()) {
      return { message: '名称不能为空', tab: 'basic', field: 'name' };
    }
    if (!draft.url.trim()) {
      return { message: '地址不能为空', tab: 'basic', field: 'url' };
    }
    const ruleError = firstNameRuleError(draft.name_rules, '名称规则');
    if (ruleError) return { message: ruleError, tab: 'names' };
    const groupPatterns = Object.entries(draft.group_include ?? {});
    const totalPatterns = groupPatterns.reduce((sum, [, patterns]) => sum + patterns.length, 0);
    if (totalPatterns > 5000) {
      return { message: '组内白名单超过 5000 条规则', tab: 'channels' };
    }
    for (const [group, patterns] of groupPatterns) {
      if (!group.trim()) {
        return { message: '组内白名单不能有空分组名', tab: 'channels' };
      }
      for (const pattern of patterns) {
        if (!pattern.trim()) {
          return { message: `分组「${group}」的组内白名单有空规则`, tab: 'channels' };
        }
        if (new TextEncoder().encode(pattern).length > 512) {
          return {
            message: `分组「${group}」的组内白名单规则超过 512 字节`,
            tab: 'channels',
          };
        }
      }
    }
    if (Object.keys(draft.quality_groups ?? {}).length > 2000) {
      return { message: '源分组质量设置超过 2000 条', tab: 'channels' };
    }
    if (Object.keys(draft.quality_channels ?? {}).length > 5000) {
      return { message: '源频道质量设置超过 5000 条', tab: 'channels' };
    }
    if (overrideCount(draft.channel_overrides ?? {}) > MAX_CHANNEL_OVERRIDES) {
      return { message: `频道覆盖超过 ${MAX_CHANNEL_OVERRIDES} 条`, tab: 'channels' };
    }
    if (targetCount(draft.channel_overrides ?? {}) > MAX_CHANNEL_TARGET_GROUPS) {
      return { message: `频道单独目标超过 ${MAX_CHANNEL_TARGET_GROUPS} 条`, tab: 'channels' };
    }
    for (const item of Object.values(draft.channel_overrides ?? {})) {
      const raw = item.target_group;
      if (!raw) continue;
      const mode = String(raw.mode ?? '').trim().toLowerCase();
      const value = String(raw.value ?? '').trim();
      if (!['map', 'existing', 'new'].includes(mode)) {
        return { message: `频道目标方式不支持 ${raw.mode}`, tab: 'channels' };
      }
      if (!value) return { message: '频道目标分组不能为空', tab: 'channels' };
      if (/[\u0000-\u001f\u007f-\u009f]/.test(String(raw.value ?? ''))) {
        return { message: '频道目标分组不能包含控制字符', tab: 'channels' };
      }
      if (new TextEncoder().encode(value).length > 512) {
        return { message: '频道目标分组超过 512 字节', tab: 'channels' };
      }
      if (draft.mode !== 'sync' && mode !== 'map') {
        return {
          message: '聚合源不能使用「并入已有组」或「新建组」频道目标',
          tab: 'channels',
        };
      }
    }
    const clock = /^([01]\d|2[0-3]):[0-5]\d$/;
    const ownTimes = draft.sync_daily_times ?? [];
    if (ownTimes.length > 24) return { message: '每天时间最多 24 个', tab: 'sync' };
    const badTime = ownTimes.find((value) => !clock.test(value));
    if (badTime !== undefined) {
      return { message: `每天时间格式必须是 HH:MM：${badTime}`, tab: 'sync' };
    }
    const effectiveTimes = ownTimes.length > 0 ? ownTimes : globalDailyTimes;
    if (draft.schedule === 'daily') {
      if (effectiveTimes.length === 0) {
        return { message: '每天定时至少需要一个时间点', tab: 'sync' };
      }
      if (effectiveTimes.length > 24) return { message: '每天时间最多 24 个', tab: 'sync' };
      const badInherited = effectiveTimes.find((value) => !clock.test(value));
      if (badInherited !== undefined) {
        return {
          message: `全局每天时间格式必须是 HH:MM：${badInherited}`,
          tab: 'sync',
        };
      }
    }
    if (draft.mode === 'sync') {
      const badExisting = Object.entries(draft.merge_into).some(
        ([from, to]) => !from.trim() || !to.trim(),
      );
      if (badExisting) {
        return { message: '请为每个「并入已有组」选择目标分组', tab: 'channels' };
      }
      const badNew = Object.entries(draft.merge_new).some(
        ([from, to]) => !from.trim() || !to.trim(),
      );
      if (badNew) return { message: '请填写每个「新建组」的组名', tab: 'channels' };
    }
    return null;
  };

  const persist = async (thenSync: boolean, keepContent: boolean | null) => {
    const issue = validate();
    if (issue) {
      reportIssue(issue);
      return false;
    }
    setSaveError('');
    setFieldError(null);
    setSaving(true);
    const submitted = draft;
    try {
      const plain = cleanSource(toSource(draft));
      const saved = await onSave(plain, { thenSync, keepContent });
      // 保存期间用户可能继续编辑。只有草稿没有变化时，才能标记为已保存。
      const untouched = draftRef.current === submitted;
      const oldKey = cacheKey;
      if (isNewSource && saved.id) {
        moveSnapshotKey(oldKey, saved.id);
        setIsNewSource(false);
        onSavedId(saved.id);
      }
      setDraft((current) => ({ ...current, id: saved.id }));
      setBaseline(cleanSource(saved));
      if (untouched) {
        onDirtyChangeRef.current(false);
        if (thenSync) setCloseAfterSave(true);
      }
      ok('已保存');
      return true;
    } catch (error) {
      if (error instanceof ApiError && error.code === 'content_exists') {
        setPendingContent({ channels: 0, message: error.message });
        return false;
      }
      const message =
        error instanceof ApiError && error.code === 'stale_revision'
          ? '配置已被其他会话修改。请刷新页面后重试。'
          : error instanceof Error
            ? error.message
            : String(error);
      setSaveError(message);
      err(message);
      return false;
    } finally {
      setSaving(false);
    }
  };

  // Ctrl/Cmd+S：保存当前工作台草稿。用 ref 取最新的保存函数，监听只注册一次。
  const saveRef = useRef<() => boolean>(() => false);
  saveRef.current = () => {
    if (!dirty || saving) return false;
    void persist(false, null);
    return true;
  };
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (
        !(event.metaKey || event.ctrlKey) ||
        event.shiftKey ||
        event.altKey ||
        event.key.toLowerCase() !== 's'
      ) {
        return;
      }
      if (saveRef.current()) event.preventDefault();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const saveContent = async (keep: boolean) => {
    setContentBusy(true);
    try {
      if (await persist(false, keep)) setPendingContent(null);
    } finally {
      setContentBusy(false);
    }
  };

  const modePatch = (next: string) => ({ mode: next });

  const modeChange = (next: string) => {
    if (next === draft.mode) return;
    const clearsMerges =
      Object.keys(draft.merge_into).length > 0 || Object.keys(draft.merge_new).length > 0;
    const clearsTargets =
      next !== 'sync' && stripAggregateTargets(draft.channel_overrides ?? {}).cleared > 0;
    if (next !== 'sync' && (clearsMerges || clearsTargets)) {
      setPendingMode(next);
      return;
    }
    patch(modePatch(next));
  };

  const suggestions = useMemo(() => {
    if (hook.status === 'stale') return undefined;
    const list = suggestionsOf(snapshot?.nameRows);
    return list && list.length > 0 ? list : undefined;
  }, [snapshot, hook.status]);

  const summary = useMemo<
    { label: string; value: number | undefined; tone: string; title?: string }[]
  >(() => {
    const renamed = counts
      ? counts.rule_name_changed + counts.global_rule_name_changed + counts.channel_name_changed
      : undefined;
    return [
      { label: '管理集', value: counts?.members, tone: 'neutral' },
      { label: '输出可见', value: counts?.visible, tone: 'ok' },
      {
        label: '输出排除',
        value: counts?.output_excluded,
        tone: (counts?.output_excluded ?? 0) > 0 ? 'warn' : 'neutral',
      },
      {
        label: '保留救回',
        value: counts?.kept_rescued,
        tone: (counts?.kept_rescued ?? 0) > 0 ? 'accent' : 'neutral',
      },
      {
        label: '组内未保留',
        value: counts?.group_not_in_include,
        tone: (counts?.group_not_in_include ?? 0) > 0 ? 'warn' : 'neutral',
      },
      {
        label: '已改名',
        value: renamed,
        tone: (renamed ?? 0) > 0 ? 'violet' : 'neutral',
        title: counts
          ? `源规则 ${counts.rule_name_changed} · 全局 ${counts.global_rule_name_changed} · 频道 ${counts.channel_name_changed}`
          : undefined,
      },
      {
        label: '警告',
        value: snapshot?.warnings.length,
        tone: (snapshot?.warnings.length ?? 0) > 0 ? 'danger' : 'neutral',
      },
    ];
  }, [counts, snapshot]);

  // 失效质量设置：只做可靠判断。快照未就绪或行不完整时不给清除入口。
  const allRowsComplete = Boolean(
    allScope && !allScope.truncated && allScope.rows.length === allScope.total,
  );
  const channelKeysTotal = Object.keys(draft.quality_channels ?? {}).length;
  const orphanGroups = useMemo(() => {
    if (hook.status !== 'ready' || !hook.dataCurrent) return [] as string[];
    const known = new Set(groups.map((group) => group.original));
    return Object.keys(draft.quality_groups ?? {}).filter(
      (key) => key.trim() !== '' && !known.has(key),
    );
  }, [hook.status, hook.dataCurrent, groups, draft.quality_groups]);
  const channelsCurrent =
    hook.status === 'ready' && hook.dataCurrent && Boolean(allScope);
  const channelsReliable = channelsCurrent && allRowsComplete;
  const orphanChannels = useMemo(() => {
    if (!channelsReliable) return [] as string[];
    const known = new Set<string>();
    for (const row of allScope?.rows ?? []) {
      known.add(row.key);
      known.add(qualityKeyOf(row));
      known.add(`url:${row.url_hash}`);
      known.add(row.key.replace(/\u001f/g, ''));
    }
    return Object.keys(draft.quality_channels ?? {}).filter(
      (key) => key.trim() !== '' && !known.has(key),
    );
  }, [channelsReliable, allScope, draft.quality_channels]);

  // 旧规则键迁移为地址键。允许截断：只迁移当前行能唯一匹配的键。
  const migratedRef = useRef(false);
  useEffect(() => {
    if (!channelsCurrent) return;
    const { next, changed } = migrateQualityKeysToUrl(
      draft.quality_channels ?? {},
      allScope?.rows ?? [],
    );
    if (!changed) return;
    patch({ quality_channels: next });
    if (!migratedRef.current) {
      migratedRef.current = true;
      ok('已迁移频道质量设置到地址键，保存后生效');
    }
    // patch 每次渲染都是新函数，不放进依赖。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [channelsCurrent, allScope, draft.quality_channels]);
  const [confirmOrphans, setConfirmOrphans] = useState(false);
  const clearOrphans = () => {
    const nextGroups = { ...(draft.quality_groups ?? {}) };
    for (const key of orphanGroups) delete nextGroups[key];
    const nextChannels = { ...(draft.quality_channels ?? {}) };
    for (const key of orphanChannels) delete nextChannels[key];
    const count = orphanGroups.length + orphanChannels.length;
    patch({ quality_groups: nextGroups, quality_channels: nextChannels });
    setConfirmOrphans(false);
    ok(`已清除 ${count} 项失效质量设置，保存后生效`);
  };

  const tabItems = TABS.map((item) => ({
    ...item,
    badge:
      item.id === 'channels' && groups.length > 0
        ? String(groups.length)
        : item.id === 'preview' && (snapshot?.warnings.length ?? 0) > 0
          ? String(snapshot?.warnings.length)
          : undefined,
  }));

  return (
    <div className="source-workspace">
      <header className="source-head">
        <div className="source-head-main">
          <button className="ghost source-back" onClick={onClose} disabled={saving}>
            ← 返回
          </button>
          <div>
            <h1>
              {isNewSource ? '添加订阅源' : '编辑订阅源'} · {draft.name.trim() || '未命名'}
            </h1>
            <div className="row source-head-meta">
              <Badge tone={draft.mode === 'sync' ? 'info' : 'muted'}>
                {draft.mode === 'sync' ? '托管' : '聚合'}
              </Badge>
              {isNewSource && !dirty ? (
                <span className="muted">新建</span>
              ) : dirty ? (
                <span className="dirty-dot">未保存</span>
              ) : (
                <span className="muted">已保存</span>
              )}
              <span className="muted">快照 {clock(snapshot?.fetchedAt)}</span>
            </div>
          </div>
        </div>
        <div className="row source-head-actions">
          {tab !== 'preview' ? (
            <button
              className="ghost"
              title="查看预检结果"
              onClick={() => changeTab('preview')}
              disabled={saving}
            >
              预检
            </button>
          ) : null}
          <button
            className="primary"
            disabled={saving || !dirty}
            title={dirty ? '保存修改（Ctrl/Cmd+S）' : '没有未保存的修改'}
            onClick={() => void persist(false, null)}
          >
            {saving ? '保存中…' : '保存'}
          </button>
        </div>
      </header>

      <SnapshotBar
        status={hook.status}
        snapshot={snapshot}
        reading={hook.reading}
        pending={hook.pending}
        error={hook.error}
        onRead={requestRead}
      />

      {snapshot &&
      (tab === 'channels' || tab === 'names' || tab === 'sync' || tab === 'preview') ? (
        <div className="summary-strip" aria-live="polite">
          {summary.map((item) => (
            <div
              className={`summary-item ${item.tone}${typeof item.value === 'number' ? '' : ' unset'}`}
              key={item.label}
              title={item.title}
            >
              <span>{item.label}</span>
              <strong>{valueOf(item.value)}</strong>
            </div>
          ))}
          {snapshot.sync ? (
            <div className="summary-item neutral">
              <span>同步差异</span>
              <strong>
                +{snapshot.sync.add} / ~{snapshot.sync.update} / -{snapshot.sync.remove}
              </strong>
            </div>
          ) : null}
          {hook.pending ? <span className="summary-pending">更新中…</span> : null}
        </div>
      ) : null}

      {saveError ? (
        <p className="msg danger" role="alert">
          {saveError}
        </p>
      ) : null}

      <Tabs
        tabs={tabItems}
        value={tab}
        onChange={changeTab}
        idPrefix="source-tab"
      />

      <div
        className="source-body"
        role="tabpanel"
        id={`source-tab-panel-${tab}`}
        aria-labelledby={`source-tab-${tab}`}
      >
        {tab === 'basic' ? (
          <BasicSection
            draft={draft}
            patch={patch}
            onMode={modeChange}
            fieldError={fieldError}
          />
        ) : null}

        {tab === 'channels' ? (
          <>
            {orphanGroups.length > 0 ||
            orphanChannels.length > 0 ||
            (channelKeysTotal > 0 && !channelsReliable) ? (
              <OrphanQualityNotice
                groups={orphanGroups}
                channels={orphanChannels}
                channelKeys={channelKeysTotal}
                channelsReliable={channelsReliable}
                onClear={() => setConfirmOrphans(true)}
              />
            ) : null}
            <GroupsChannels
            draft={draft}
            groups={groups}
            rows={rows}
            total={total}
            truncated={truncated}
            loadingRows={loadingRows}
            overrides={draft.channel_overrides}
            existingGroups={existingGroups}
            suggestions={suggestions}
            selected={selectedGroup}
            disabled={tableDisabled}
            onSelect={setSelectedGroup}
            onDraft={patch}
            onOverrides={(next) => patch({ channel_overrides: next })}
            qualityGroups={draft.quality_groups ?? {}}
            qualityChannels={draft.quality_channels ?? {}}
            onQualityGroups={(next) => patch({ quality_groups: next })}
            onQualityChannels={(next) => patch({ quality_channels: next })}
            qualityReadOnly={draft.mode !== 'sync'}
            globalQuality={globalQuality}
            onNotice={ok}
            onError={setSaveError}
            onPreview={setPreviewRequest}
            />
          </>
        ) : null}

        {tab === 'names' ? (
          <Card
            title="批量改名规则"
            note="类型、匹配原名、新名称与命中。"
            tip="整名、包含、通配、正则。结果为空时回退原名。"
          >
            <NameRuleEditor
              rules={draft.name_rules}
              hits={hook.dataCurrent ? counts?.rule_hits : undefined}
              stats={
                hook.pending || !hook.dataCurrent ? undefined : snapshot?.ruleStats
              }
              pending={hook.pending}
              suggestions={suggestions}
              disabled={saving}
              onChange={(rules) => patch({ name_rules: rules })}
            />
            <p className="hint">
              源级规则未命中时才应用全局规则；频道级改名优先。频道级改名在「分组与频道」页。
              {suggestions
                ? `建议来自已加载 ${snapshot?.nameRows.length.toLocaleString() ?? 0} 条频道。`
                : '读取频道后显示建议与命中数。'}
            </p>
          </Card>
        ) : null}

        {tab === 'sync' ? (
          <SyncSection
            draft={draft}
            patch={patch}
            snapshot={snapshot}
            saving={saving}
            globalQuality={globalQuality}
            backfillCount={backfillCount}
            globalDailyTimes={globalDailyTimes}
            onBackfill={() =>
              onBackfill(draft.id, backfillCount, baseline.playback_mode)
            }
            onSaveSync={() => void persist(true, null)}
          />
        ) : null}

        {tab === 'advanced' ? <AdvancedSection draft={draft} patch={patch} /> : null}

        {tab === 'preview' ? (
          <PreviewSection
            snapshot={snapshot}
            status={hook.status}
            canSync={draft.mode === 'sync'}
            onRead={requestRead}
            saving={saving}
            onSave={() => void persist(false, null)}
            onSaveSync={() => void persist(true, null)}
          />
        ) : null}
      </div>

      {confirmRead ? (
        <Confirm
          title="重新读取频道？"
          text="会替换当前频道数据；未保存的修改会保留。"
          confirmText="重新读取"
          tone="primary"
          busy={hook.reading}
          onCancel={() => setConfirmRead(false)}
          onConfirm={() => {
            setConfirmRead(false);
            void doRead();
          }}
        />
      ) : null}

      {pendingMode ? (
        <Confirm
          title="切换为聚合？"
          text={(() => {
            const stripped = stripAggregateTargets(draft.channel_overrides ?? {});
            return `切换后会忽略并清空「并入已有组」和「新建组」设置${
              stripped.cleared > 0
                ? `，以及 ${stripped.cleared} 条频道目标中的「并入已有组」「新建组」设置`
                : ''
            }。保存时这些设置会丢失。${
              matchRuleRefs > 0
                ? `有 ${matchRuleRefs} 条全局频道匹配规则引用这个源。源改为聚合源后，这些规则不再匹配这个源。`
                : ''
            }`;
          })()}
          confirmText="切换并清空"
          onCancel={() => setPendingMode(null)}
          onConfirm={() => {
            const stripped = stripAggregateTargets(draft.channel_overrides ?? {});
            patch({
              ...modePatch(pendingMode),
              merge_into: {},
              merge_new: {},
              ...(stripped.cleared > 0 ? { channel_overrides: stripped.next } : {}),
            });
            setPendingMode(null);
          }}
        />
      ) : null}

      {pendingContent ? (
        <Modal
          title="源已有频道"
          onClose={() => setPendingContent(null)}
          footer={
            <>
              <button className="ghost" disabled={contentBusy} onClick={() => setPendingContent(null)}>
                取消
              </button>
              <button className="ghost" disabled={contentBusy} onClick={() => void saveContent(false)}>
                删除频道并保存
              </button>
              <button disabled={contentBusy} onClick={() => void saveContent(true)}>
                保留频道并保存
              </button>
            </>
          }
        >
          <p>
            {pendingContent.message ||
              '这个托管源已有频道。请选择保留为手工频道，还是一并删除。'}
          </p>
        </Modal>
      ) : null}

      {confirmOrphans ? (
        <Confirm
          title="清除失效质量设置？"
          text="这些键未命中当前源的频道或分组。只删除质量设置，不影响频道本身。保存后生效。"
          confirmText="清除失效项"
          tone="danger"
          onCancel={() => setConfirmOrphans(false)}
          onConfirm={clearOrphans}
        />
      ) : null}

      <ChannelPreviewModal
        request={previewRequest}
        onClose={() => setPreviewRequest(null)}
      />

      {node}
    </div>
  );
}

/** 失效质量设置提示。只在快照足够可靠时允许清除。 */
function OrphanQualityNotice({
  groups,
  channels,
  channelKeys,
  channelsReliable,
  onClear,
}: {
  groups: string[];
  channels: string[];
  channelKeys: number;
  channelsReliable: boolean;
  onClear: () => void;
}) {
  const total = groups.length + channels.length;
  const pendingHint = channelKeys > 0 && !channelsReliable;
  return (
    <div className="card orphan-quality">
      <div className="card-head">
        <div className="card-head-text">
          <h2>
            {total > 0 ? `有 ${total} 项质量设置未命中当前源` : '尚不能检查失效频道'}
          </h2>
        </div>
        {total > 0 && channelsReliable ? (
          <div className="card-actions">
            <button className="ghost" onClick={onClear}>
              清除失效项
            </button>
          </div>
        ) : null}
      </div>
      {groups.slice(0, 5).map((key) => (
        <p className="hint" key={`group:${key}`} dir="auto">
          分组「{key}」不在当前清单中。
        </p>
      ))}
      {groups.length > 5 ? (
        <p className="hint">还有 {groups.length - 5} 个失效分组。</p>
      ) : null}
      {channels.slice(0, 5).map((key) => (
        <p className="hint mono" key={`channel:${key}`} dir="auto">
          频道键 {key} 未命中。
        </p>
      ))}
      {channels.length > 5 ? (
        <p className="hint">还有 {channels.length - 5} 个失效频道。</p>
      ) : null}
      {pendingHint ? <p className="hint">重新读取预检后可检查失效频道。</p> : null}
      <p className="hint">清除只删除质量设置，不影响频道本身；保存后生效。</p>
    </div>
  );
}

function BasicSection({
  draft,
  patch,
  onMode,
  fieldError,
}: {
  draft: EditableSource;
  patch: (value: Partial<EditableSource>) => void;
  onMode: (mode: string) => void;
  fieldError: { field: FieldKey; message: string } | null;
}) {
  const nameError = fieldError?.field === 'name' ? fieldError.message : '';
  const urlError = fieldError?.field === 'url' ? fieldError.message : '';
  return (
    <Card title="基本" note="名称、地址和处理方式。">
      <div className="form-grid two">
        <Field label="名称">
          <input
            id="source-name"
            value={draft.name}
            placeholder="订阅源名称"
            aria-invalid={nameError ? true : undefined}
            aria-describedby={nameError ? 'source-name-error' : undefined}
            onChange={(event) => patch({ name: event.target.value })}
          />
          {nameError ? (
            <p className="field-error" id="source-name-error" role="alert">
              {nameError}
            </p>
          ) : null}
        </Field>
        <Field label="启用">
          <Switch checked={draft.enabled} onChange={(next) => patch({ enabled: next })} label="启用源" />
        </Field>
      </div>
      <Field label="源地址" hint="支持 http(s) 的 M3U 或 TXT 地址。读取频道和保存都会使用这个地址。">
        <input
          id="source-url"
          value={draft.url}
          placeholder="https://example.com/playlist.m3u"
          aria-invalid={urlError ? true : undefined}
          aria-describedby={urlError ? 'source-url-error' : undefined}
          onChange={(event) => patch({ url: event.target.value })}
        />
        {urlError ? (
          <p className="field-error" id="source-url-error" role="alert">
            {urlError}
          </p>
        ) : null}
      </Field>

      <h3>处理方式</h3>
      <div className="source-mode-cards" role="radiogroup" aria-label="处理方式">
        <button
          className={`source-mode-card${draft.mode === 'sync' ? ' active' : ''}`}
          role="radio"
          aria-checked={draft.mode === 'sync'}
          onClick={() => onMode('sync')}
        >
          <strong>托管</strong>
          <span>把源里的频道保存到本地。可以分组、授权、设置节目单。</span>
        </button>
        <button
          className={`source-mode-card${draft.mode !== 'sync' ? ' active' : ''}`}
          role="radio"
          aria-checked={draft.mode !== 'sync'}
          onClick={() => onMode('aggregate')}
        >
          <strong>聚合</strong>
          <span>播放时读取源，不在本地保存。不能改频道、分组或授权。</span>
        </button>
      </div>
    </Card>
  );
}

function SyncSection({
  draft,
  patch,
  snapshot,
  saving,
  globalQuality,
  backfillCount,
  globalDailyTimes,
  onBackfill,
  onSaveSync,
}: {
  draft: EditableSource;
  patch: (value: Partial<EditableSource>) => void;
  snapshot: import('./model').StoredSnapshot | null;
  saving: boolean;
  globalQuality: GlobalQuality;
  backfillCount: number;
  globalDailyTimes: string[];
  onBackfill: () => void;
  onSaveSync: () => void;
}) {
  if (draft.mode !== 'sync') {
    return (
      <>
        <Empty text="聚合源不支持同步。切换到托管后可配置同步。" />
        <QualityCard
          draft={draft}
          patch={patch}
          globalQuality={globalQuality}
          readOnly
        />
      </>
    );
  }
  return (
    <>
    <Card title="同步" note="调度、播放模式与同步差异。">
      <div className="form-grid">
        <Field label="调度" hint={draft.schedule === 'inherit' ? '使用全局设置' : undefined}>
          <Select
            ariaLabel="调度"
            value={draft.schedule}
            options={[
              { value: 'inherit', label: '继承全局', desc: '使用全局设置。' },
              { value: 'interval', label: '按间隔', desc: '每隔一段时间同步。' },
              { value: 'daily', label: '每天定时', desc: '每天在固定时间同步。' },
            ]}
            onChange={(next) => patch({ schedule: next })}
            compact
          />
        </Field>
        {draft.schedule === 'interval' ? (
          <Field label="间隔（秒）" hint="0 表示使用全局值">
            <NumberBox
              min={0}
              value={draft.sync_interval_secs}
              onChange={(next) => patch({ sync_interval_secs: Number(next) || 0 })}
            />
          </Field>
        ) : null}
        {draft.schedule === 'daily' ? (
          <Field
            className="span-all"
            label="每天时间"
            hint={
              draft.sync_daily_times.length === 0
                ? `留空继承全局：${globalDailyTimes.length > 0 ? globalDailyTimes.join('、') : '未设置'}`
                : '可添加多个时间点。'
            }
          >
            <DailyTimesInput
              value={draft.sync_daily_times}
              onChange={(next) => patch({ sync_daily_times: next })}
              ariaLabel="源每天时间"
              emptyHint="留空继承全局时间。"
            />
          </Field>
        ) : null}
      </div>

      <div className="form-grid two wide-controls">
        <Field label="新分组与频道默认" tip="只影响之后新建的分组和频道。已有频道不受影响。">
          <Select
            ariaLabel="新分组与频道默认"
            value={draft.playback_mode}
            options={[
              { value: 'auto', label: '自动选择', desc: '按源的类型自动选。' },
              ...modeOptions(),
            ]}
            onChange={(next) => patch({ playback_mode: next })}
            compact
          />
        </Field>
        <Field label="新分组内容格式">
          <Select
            ariaLabel="新分组内容格式"
            value={draft.format}
            options={[
              { value: 'auto', label: '自动', desc: '跟随源的类型。' },
              { value: 'hls', label: 'HLS', desc: 'm3u8 清单。' },
              { value: 'mpd', label: 'DASH', desc: 'mpd 清单。' },
            ]}
            onChange={(next) => patch({ format: next })}
            compact
          />
        </Field>
        <Field label="插入位置">
          <Select
            ariaLabel="插入位置"
            value={draft.position}
            options={[
              { value: '', label: '继承全局', desc: '使用全局设置。' },
              { value: 'top', label: '顶部', desc: '放在订阅开头。' },
              { value: 'bottom', label: '底部', desc: '放在订阅末尾。' },
            ]}
            onChange={(next) => patch({ position: next })}
            compact
          />
        </Field>
        <Field label="单源上限" hint="0 表示使用全局值">
          <NumberBox
            min={0}
            value={draft.max_channels}
            onChange={(next) => patch({ max_channels: Number(next) || 0 })}
          />
        </Field>
      </div>

      {snapshot?.sync ? (
        <div className="sync-diff">
          <Badge tone="ok">新增 {snapshot.sync.add}</Badge>
          <Badge tone="info">更新 {snapshot.sync.update}</Badge>
          <Badge tone="warn">移除 {snapshot.sync.remove}</Badge>
          <Badge tone="muted">分组 +{snapshot.sync.groups_add} / -{snapshot.sync.groups_remove}</Badge>
          {snapshot.sync.groups_rename > 0 ? (
            <Badge tone="info">分组改名 {snapshot.sync.groups_rename}</Badge>
          ) : null}
          {snapshot.sync.skipped_duplicates > 0 ? (
            <Badge tone="muted">重复 {snapshot.sync.skipped_duplicates}</Badge>
          ) : null}
          {snapshot.sync.guard.over_limit ? <Badge tone="danger">超过单源上限</Badge> : null}
          {snapshot.sync.guard.empty ? <Badge tone="danger">空清单拦截</Badge> : null}
        </div>
      ) : (
        <p className="hint">读取频道后显示同步差异。</p>
      )}

      <div className="row between">
        <span className="hint">
          同步差异按当前草稿和最近快照计算；保存后由后台同步应用。
        </span>
        <div className="row">
          {backfillCount > 0 && draft.id ? (
            <button className="ghost" onClick={onBackfill}>
              按源默认回填（{backfillCount} 条）
            </button>
          ) : null}
          <button disabled={saving} onClick={onSaveSync}>
            保存并同步
          </button>
        </div>
      </div>
    </Card>
    <QualityCard draft={draft} patch={patch} globalQuality={globalQuality} />
    </>
  );
}

/**
 * 源级质量三态。
 *
 * 免检只在质量路径生效：不参与质量检测。
 * 更具体的分组或频道可以覆盖本值。
 */
function QualityCard({
  draft,
  patch,
  globalQuality,
  readOnly = false,
}: {
  draft: EditableSource;
  patch: (value: Partial<EditableSource>) => void;
  globalQuality: GlobalQuality;
  readOnly?: boolean;
}) {
  const mode = qualityModeOf(draft.quality);
  const inheritText =
    globalQuality === 'on'
      ? '跟随全局开关。全局当前已开启。'
      : globalQuality === 'off'
        ? '跟随全局开关。全局当前已关闭，本源不探测。'
        : globalQuality === 'loading'
          ? '跟随全局开关。正在读取全局状态…'
          : '跟随全局开关。全局状态暂时未知。';
  return (
    <Card
      title="质量检测"
      note="源级默认。分组与频道可以单独覆盖。"
      actions={
        <a className="chip" href="#/quality/rules">
          打开质量校验规则
        </a>
      }
    >
      <QualityChoice
        value={mode}
        disabled={readOnly}
        onChange={(next) => patch({ quality: qualityWithEnabled(draft.quality, next) })}
        descriptions={{
          '': inheritText,
          on: '本源频道必检。全局开关仍需开启。',
          off: '本源频道免检，不参与质量检测。',
        }}
      />
      {readOnly ? (
        <p className="hint">聚合源不使用质量检测；切换到托管后生效。</p>
      ) : null}
    </Card>
  );
}

function AdvancedSection({
  draft,
  patch,
}: {
  draft: EditableSource;
  patch: (value: Partial<EditableSource>) => void;
}) {
  const proxy = draft.proxy ?? {
    kind: 'http',
    addr: '',
    username: null,
    password: null,
  };
  const patchProxy = (value: Partial<typeof proxy>) => {
    patch({ proxy: { ...proxy, ...value } });
  };
  return (
    <Card title="高级" note="抓取请求头与代理。源级过滤在「分组与频道」。">
      <MultilineField
        label="抓取请求头"
        hint="每行一条「名称: 值」。读取播放列表时带上。"
        value={draft.headers.join('\n')}
        onChange={(text) => patch({ headers: lines(text) })}
      />
      <div className="form-grid two">
        <Field label="代理类型" hint="一般不用填。">
          <input
            value={proxy.kind}
            placeholder="http"
            onChange={(event) => patchProxy({ kind: event.target.value })}
          />
        </Field>
        <Field label="代理地址" hint="格式为 host:port。">
          <input
            value={proxy.addr}
            placeholder="host:port"
            onChange={(event) => patchProxy({ addr: event.target.value })}
          />
        </Field>
        <Field label="代理用户名" hint="代理需要登录时填写。">
          <input
            value={proxy.username ?? ''}
            autoComplete="off"
            onChange={(event) => patchProxy({ username: event.target.value })}
          />
        </Field>
        <Field label="代理密码" hint="代理需要登录时填写。">
          <input
            type="password"
            value={proxy.password ?? ''}
            autoComplete="new-password"
            onChange={(event) => patchProxy({ password: event.target.value })}
          />
        </Field>
      </div>

      <h3>源级过滤</h3>
      <p className="hint">
        源级「只保留 / 排除」已移到「分组与频道」页的「源级过滤」卡片；频道级「保留」仍可救回源级与组内过滤。
      </p>
    </Card>
  );
}

function PreviewSection({
  snapshot,
  status,
  canSync,
  saving,
  onRead,
  onSave,
  onSaveSync,
}: {
  snapshot: import('./model').StoredSnapshot | null;
  status: SnapshotStatus;
  canSync: boolean;
  saving: boolean;
  onRead: () => void;
  onSave: () => void;
  onSaveSync: () => void;
}) {
  if (!snapshot) {
    return (
      <Empty
        text={status === 'reading' ? '正在读取频道…' : '读取频道后显示预检结果。'}
        action={<button onClick={onRead}>读取频道</button>}
      />
    );
  }
  const counts = snapshot.counts;
  return (
    <div className="preview-page">
      <Card title="预检结果" note="计数来自同一份频道快照；修改规则后自动重算，不回源。">
        <div className="preview-metrics">
          <span>源总条数 <strong>{valueOf(counts.total)}</strong></span>
          <span>管理集 <strong>{valueOf(counts.members)}</strong></span>
          <span>输出可见 <strong>{valueOf(counts.visible)}</strong></span>
          <span>输出排除 <strong>{valueOf(counts.output_excluded)}</strong></span>
          <span>保留救回 <strong>{valueOf(counts.kept_rescued)}</strong></span>
          <span>组内未保留 <strong>{valueOf(counts.group_not_in_include)}</strong></span>
          <span>源规则改名 <strong>{valueOf(counts.rule_name_changed)}</strong></span>
          <span>全局改名 <strong>{valueOf(counts.global_rule_name_changed)}</strong></span>
          <span>频道改名 <strong>{valueOf(counts.channel_name_changed)}</strong></span>
          <span>空名称 <strong>{valueOf(counts.empty_name)}</strong></span>
          <span>歧义 <strong>{valueOf(counts.ambiguous)}</strong></span>
          <span>孤立设置 <strong>{valueOf(counts.orphan)}</strong></span>
        </div>
        {snapshot.warnings.length > 0 ? (
          <div className="preview-warnings">
            {snapshot.warnings.map((warning, index) => (
              <p className="msg warn" key={`${warning}-${index}`}>
                {warning}
              </p>
            ))}
          </div>
        ) : (
          <p className="muted">没有警告。</p>
        )}
        <div className="row between">
          <span className="hint">保存后由后台同步/聚合应用预检结果。</span>
          {canSync ? (
            <button disabled={saving} onClick={onSaveSync}>
              保存并同步
            </button>
          ) : (
            <button disabled={saving} onClick={onSave}>
              保存
            </button>
          )}
        </div>
      </Card>

      <Card title="分组与丢弃" note="按上游原名统计。含当前草稿的分组规则。">
        {snapshot.trace.out_groups.length === 0 ? (
          <p className="muted">没有输出分组。</p>
        ) : (
          <p className="muted">
            {snapshot.trace.out_groups.map((item) => `${item.name} ${item.count}`).join('、')}
          </p>
        )}
        {snapshot.trace.dropped_groups.length > 0 ? (
          <p className="msg warn">
            丢弃分组：{snapshot.trace.dropped_groups.join('、')}
          </p>
        ) : null}
      </Card>

      <Card title="名称变化" note="最多显示 20 条。频道级改名优先。">
        {snapshot.nameSample.length === 0 ? (
          <p className="muted">没有名称变化。</p>
        ) : (
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th>原名</th>
                  <th>新名</th>
                  <th>来源</th>
                  <th>分组</th>
                </tr>
              </thead>
              <tbody>
                {snapshot.nameSample.map((item, index) => {
                  const stats =
                    item.rule_scope === 'global'
                      ? snapshot.globalRuleStats
                      : snapshot.ruleStats;
                  const stat =
                    item.rule === null
                      ? undefined
                      : stats.find((entry) => entry.index === item.rule);
                  const multiValueRule = (stat?.value_stats?.length ?? 0) > 1;
                  return (
                    <tr key={`${item.name}-${index}`}>
                      <td dir="auto">{item.name}</td>
                      <td dir="auto">{item.final_name}</td>
                      <td>
                        {item.from_override
                          ? '频道改名'
                          : item.rule === null
                            ? '—'
                            : `${item.rule_scope === 'global' ? '全局规则' : '源规则'} ${
                                item.rule + 1
                              }${
                                multiValueRule && item.value_index != null
                                  ? ` · 第 ${item.value_index + 1} 个值`
                                  : ''
                              }`}
                      </td>
                      <td dir="auto">{item.group}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </Card>

      <Card title="频道样例" note="最多 5 条输出可见频道。">
        {snapshot.sample.length === 0 ? (
          <p className="muted">没有输出频道。</p>
        ) : (
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th>频道</th>
                  <th>分组</th>
                  <th>tvg-id</th>
                </tr>
              </thead>
              <tbody>
                {snapshot.sample.map((item, index) => (
                  <tr key={`${item.name}-${index}`}>
                    <td dir="auto">{item.name}</td>
                    <td dir="auto">{item.group}</td>
                    <td className="mono">{item.tvg_id || '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Card>

      <Card title="源级规则命中" note="源级规则优先；只统计可见行；频道级改名优先。">
        {snapshot.ruleStats.length === 0 ? (
          <p className="muted">没有名称规则。</p>
        ) : (
          <div className="preview-rule-list">
            {snapshot.ruleStats.map((stat) => (
              <div className="preview-rule" key={stat.index}>
                <span>规则 {stat.index + 1}</span>
                <Badge tone="info">命中 {stat.hits}</Badge>
                <Badge tone="ok">改名 {stat.changed}</Badge>
                {stat.empty > 0 ? <Badge tone="warn">空结果 {stat.empty}</Badge> : null}
                {stat.value_stats && stat.value_stats.length > 1 ? (
                  <span className="hint">
                    {stat.value_stats
                      .map((value) => `值 ${value.index + 1} 命中 ${value.hits}`)
                      .join(' · ')}
                  </span>
                ) : null}
                {stat.samples.map((sample, index) => (
                  <span className="muted" key={`${sample.raw_name}-${index}`} dir="auto">
                    {sample.value_index != null && (stat.value_stats?.length ?? 0) > 1
                      ? `值 ${sample.value_index + 1} · `
                      : ''}
                    {sample.raw_name} → {sample.final_name}
                  </span>
                ))}
              </div>
            ))}
          </div>
        )}
      </Card>

      <Card title="全局规则命中" note="源级未命中时应用；只统计可见行。">
        {snapshot.globalRuleStats.length === 0 ? (
          <p className="muted">没有全局名称规则。</p>
        ) : (
          <div className="preview-rule-list">
            {snapshot.globalRuleStats.map((stat) => (
              <div className="preview-rule" key={`global-${stat.index}`}>
                <span>全局规则 {stat.index + 1}</span>
                <Badge tone="info">命中 {stat.hits}</Badge>
                <Badge tone="ok">改名 {stat.changed}</Badge>
                {stat.empty > 0 ? <Badge tone="warn">空结果 {stat.empty}</Badge> : null}
                {stat.value_stats && stat.value_stats.length > 1 ? (
                  <span className="hint">
                    {stat.value_stats
                      .map((value) => `值 ${value.index + 1} 命中 ${value.hits}`)
                      .join(' · ')}
                  </span>
                ) : null}
                {stat.samples.map((sample, index) => (
                  <span className="muted" key={`${sample.raw_name}-${index}`} dir="auto">
                    {sample.value_index != null && (stat.value_stats?.length ?? 0) > 1
                      ? `值 ${sample.value_index + 1} · `
                      : ''}
                    {sample.raw_name} → {sample.final_name}
                  </span>
                ))}
              </div>
            ))}
          </div>
        )}
      </Card>
    </div>
  );
}
