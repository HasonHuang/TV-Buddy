/** 分组「订阅输出」：按用户查看实际输出，并编辑同名规则。 */

import { useEffect, useMemo, useRef, useState } from 'react';
import { api } from './api';
import { Icon } from './icons';
import {
  addableNameGroups,
  limitMode,
  normalizeLimit,
  normalizePolicy,
  ORDER_LABELS,
  ORDER_VALUES,
  policySignature,
  REASON_LABELS,
  reasonDetail,
  resolutionText,
  sameNameBadge,
  sameNameInfoText,
  speedText,
  uniqueNameGroups,
} from './sameNameCore.js';
import { Tabs } from './source/tabs';
import {
  Badge,
  Confirm,
  Field,
  HoverTip,
  Loading,
  Modal,
  NumberInput,
  Select,
} from './ui';

type SameNameOrder = 'base' | 'speed' | 'resolution';

type SameNameOverride = {
  key: string;
  name: string;
  order?: SameNameOrder;
  limit?: number;
};

type SameNamePolicy = {
  order: SameNameOrder;
  limit: number;
  overrides: SameNameOverride[];
};

type SameNameSummary = {
  configured: boolean;
  order: string;
  limit: number;
  override_count?: number;
  matched_overrides?: number;
  unmatched_overrides?: number;
};

type GroupLite = {
  id: string;
  name: string;
  same_name_summary?: SameNameSummary;
};

type ChannelLite = {
  id: string;
  name: string;
  source_id?: string;
};

type UserLite = {
  id: string;
  username: string;
  role: string;
  allowed_group_ids?: string[];
  channel_filter_enabled?: boolean;
};

type MetricInfo = {
  speed_kib?: number | null;
  width?: number | null;
  height?: number | null;
  pixels?: number | null;
  measured_at?: number | null;
};

type SameNameInfo = {
  key: string;
  order: string;
  limit: number;
  rank: number;
  candidates: number;
};

type SourceInfo = { id: string; label: string } | null;

type OutputRow = {
  position: number;
  channel_id: string;
  name: string;
  upstream_name?: string;
  source: SourceInfo;
  same_name: SameNameInfo | null;
  metric: MetricInfo | null;
};

type ExcludedRow = {
  channel_id: string;
  name: string;
  upstream_name?: string;
  source: SourceInfo;
  reason: string;
  same_name: SameNameInfo | null;
  metric: MetricInfo | null;
};

type OutputResponse = {
  ok: boolean;
  group: { id: string; name: string };
  user: { id: string; username: string; role: string };
  config_revision: number;
  calculated_at: number;
  decision_fingerprint: string;
  archived: boolean;
  group_visible: boolean;
  included_total: number;
  excluded_total: number;
  reason_counts: Record<string, number>;
  included: OutputRow[];
  excluded: ExcludedRow[];
  metrics_requested: boolean;
  metrics_found: boolean;
  metrics_warning: boolean;
  same_name_summary?: SameNameSummary;
};

const OUTPUT_PAGE = 100;
const CHANNEL_PAGE = 500;

function emptyPolicy(): SameNamePolicy {
  return { order: 'base', limit: 0, overrides: [] };
}

function draftFromPolicy(raw: unknown): SameNamePolicy {
  const normalized = normalizePolicy(raw);
  if (!normalized) return emptyPolicy();
  return {
    order: normalized.order as SameNameOrder,
    limit: normalized.limit,
    overrides: normalized.overrides.map((item) => ({
      key: item.key,
      name: item.name,
      ...(item.order !== undefined ? { order: item.order as SameNameOrder } : {}),
      ...(item.limit !== undefined ? { limit: item.limit } : {}),
    })),
  };
}

function orderLabel(value: string): string {
  return (ORDER_LABELS as Record<string, string>)[value] ?? value;
}

function reasonLabel(reason: string): string {
  return (REASON_LABELS as Record<string, string>)[reason] ?? reason;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function timeText(epoch: number): string {
  if (!Number.isFinite(epoch) || epoch <= 0) return '';
  return new Date(epoch * 1000).toLocaleTimeString('zh-CN', { hour12: false });
}

async function fetchAllChannels(gid: string): Promise<ChannelLite[]> {
  const channels: ChannelLite[] = [];
  let offset = 0;
  let total = Number.POSITIVE_INFINITY;
  while (channels.length < total) {
    const search = new URLSearchParams({
      gid,
      order: 'base',
      offset: String(offset),
      limit: String(CHANNEL_PAGE),
    });
    const page = await api<{
      items: ChannelLite[];
      total: number;
      has_more?: boolean;
    }>('GET', `/channels?${search.toString()}`);
    total = page.total;
    if (page.items.length === 0) break;
    channels.push(...page.items);
    offset = channels.length;
    if (page.has_more === false) break;
  }
  return channels;
}

async function fetchOutputPage(
  gid: string,
  userId: string,
  includedOffset: number,
  excludedOffset: number,
  signal?: AbortSignal,
): Promise<OutputResponse> {
  const search = new URLSearchParams({
    included_offset: String(includedOffset),
    excluded_offset: String(excludedOffset),
    included_limit: String(OUTPUT_PAGE),
    excluded_limit: String(OUTPUT_PAGE),
  });
  if (userId !== '') search.set('user_id', userId);
  return api<OutputResponse>('GET', `/groups/${encodeURIComponent(gid)}/output?${search.toString()}`, undefined, {
    signal,
  });
}

function summaryFromPolicy(
  policy: ReturnType<typeof normalizePolicy>,
  channels: ChannelLite[] | null,
): SameNameSummary {
  if (!policy) {
    return {
      configured: false,
      order: 'base',
      limit: 0,
      override_count: 0,
      matched_overrides: 0,
      unmatched_overrides: 0,
    };
  }
  let matched: number | undefined;
  if (channels) {
    const keys = new Set(uniqueNameGroups(channels).map((group) => group.key));
    matched = policy.overrides.filter((item) => keys.has(item.key)).length;
  }
  return {
    configured: true,
    order: policy.order,
    limit: policy.limit,
    override_count: policy.overrides.length,
    ...(matched !== undefined
      ? {
          matched_overrides: matched,
          unmatched_overrides: policy.overrides.length - matched,
        }
      : {}),
  };
}

function overrideSummary(item: { order?: string; limit?: number }): string {
  const parts: string[] = [];
  if (item.order !== undefined) parts.push(orderLabel(item.order));
  if (item.limit !== undefined) {
    parts.push(item.limit === 0 ? '不限制' : `最多 ${item.limit} 条`);
  }
  return parts.join(' · ') || '未设置';
}

function metricNodes(entry: { same_name: SameNameInfo | null; metric: MetricInfo | null }) {
  const metric = entry.metric;
  if (!entry.same_name && !metric) return null;
  const speed = speedText(metric?.speed_kib ?? 0);
  const resolution = resolutionText(metric);
  if (speed === '' && resolution === '') {
    const needs = entry.same_name && entry.same_name.order !== 'base';
    if (!needs) return null;
    return <span className="so-metric muted">未测量</span>;
  }
  const time = metric?.measured_at ? new Date(metric.measured_at * 1000).toLocaleString('zh-CN', { hour12: false }) : '';
  return (
    <span className="so-metric" title={time ? `测量于 ${time}` : undefined}>
      {speed !== '' ? <Badge tone="muted">{speed}</Badge> : null}
      {resolution !== '' ? <Badge tone="muted">{resolution}</Badge> : null}
    </span>
  );
}

function sourceBadge(source: SourceInfo) {
  return source ? <Badge tone="muted">订阅：{source.label}</Badge> : <Badge tone="muted">手工</Badge>;
}

export function SubscriptionOutputDialog({
  group,
  sourceNames,
  onClose,
  onSaved,
  onDirtyChange,
}: {
  group: GroupLite;
  sourceNames: Record<string, string>;
  onClose: () => void;
  onSaved: (message: string) => Promise<void> | void;
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const gid = group.id;
  const [tab, setTab] = useState<'actual' | 'rules'>('actual');
  const [live, setLive] = useState('');

  // 同名规则草稿
  const [rulesStarted, setRulesStarted] = useState(false);
  const [rulesLoading, setRulesLoading] = useState(false);
  const [rulesLoaded, setRulesLoaded] = useState(false);
  const [ruleLoadError, setRuleLoadError] = useState('');
  const [ruleError, setRuleError] = useState('');
  const [ruleNotice, setRuleNotice] = useState('');
  const [attempted, setAttempted] = useState(false);
  const [draft, setDraft] = useState<SameNamePolicy>(emptyPolicy);
  const [baseline, setBaseline] = useState('null');
  const [saving, setSaving] = useState(false);
  const [pickerKey, setPickerKey] = useState('');
  const ruleAlertRef = useRef<HTMLDivElement>(null);

  // 频道与用户
  const [channels, setChannels] = useState<ChannelLite[] | null>(null);
  const [channelsLoading, setChannelsLoading] = useState(false);
  const [channelsError, setChannelsError] = useState('');
  const channelsStartedRef = useRef(false);
  const [users, setUsers] = useState<UserLite[] | null>(null);
  const [usersError, setUsersError] = useState('');
  const [usersNonce, setUsersNonce] = useState(0);

  // 实际输出
  const [userId, setUserId] = useState('');
  const [currentUsername, setCurrentUsername] = useState('');
  const [data, setData] = useState<OutputResponse | null>(null);
  const [included, setIncluded] = useState<OutputRow[]>([]);
  const [excluded, setExcluded] = useState<ExcludedRow[]>([]);
  const [subTab, setSubTab] = useState<'included' | 'excluded'>('included');
  const [loading, setLoading] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [loadError, setLoadError] = useState('');
  const [loadingMore, setLoadingMore] = useState<'' | 'included' | 'excluded'>('');
  const [moreError, setMoreError] = useState('');
  const [reloadNote, setReloadNote] = useState('');
  const [refreshNonce, setRefreshNonce] = useState(0);
  const dataRef = useRef<OutputResponse | null>(null);
  const includedRef = useRef<OutputRow[]>([]);
  const excludedRef = useRef<ExcludedRow[]>([]);
  const fingerprintRef = useRef('');
  const lastUserRef = useRef<string | null>(null);
  const outputSeqRef = useRef(0);
  const moreAbortRef = useRef<AbortController | null>(null);

  const [confirmDiscard, setConfirmDiscard] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);

  const [summary, setSummary] = useState<SameNameSummary>(
    group.same_name_summary ?? {
      configured: false,
      order: 'base',
      limit: 0,
      override_count: 0,
      matched_overrides: 0,
      unmatched_overrides: 0,
    },
  );

  const dirty = rulesLoaded && policySignature(draft) !== baseline;
  const canonical = useMemo(() => normalizePolicy(draft), [draft]);
  const clearsStored = rulesLoaded && canonical === null && baseline !== 'null';
  const channelGroups = useMemo(
    () => (channels ? uniqueNameGroups(channels) : []),
    [channels],
  );
  const groupsByKey = useMemo(
    () => new Map(channelGroups.map((item) => [item.key, item])),
    [channelGroups],
  );
  const orphanList = useMemo(
    () => (channels ? draft.overrides.filter((item) => !groupsByKey.has(item.key)) : []),
    [channels, draft, groupsByKey],
  );
  const addable = useMemo(() => {
    const existing = new Set(draft.overrides.map((item) => item.key));
    return addableNameGroups(channels ?? [], existing);
  }, [channels, draft.overrides]);

  const clientErrors = useMemo(() => {
    const errors: { index?: number; message: string }[] = [];
    if (!Number.isInteger(draft.limit) || draft.limit < 0 || draft.limit > 10000) {
      errors.push({ message: '默认上限必须是 0–10000 的整数。' });
    }
    if (draft.overrides.length > 5000) {
      errors.push({ message: '同名规则最多 5000 条覆盖。' });
    }
    draft.overrides.forEach((item, index) => {
      if (item.order === undefined && item.limit === undefined) {
        errors.push({ index, message: `「${item.name}」至少设置排序或上限中的一项。` });
      }
      if (
        item.limit !== undefined &&
        (!Number.isInteger(item.limit) || item.limit < 0 || item.limit > 10000)
      ) {
        errors.push({ index, message: `「${item.name}」的上限必须是 0–10000 的整数。` });
      }
    });
    return errors;
  }, [draft]);

  const errorByIndex = useMemo(() => {
    const map = new Map<number, string>();
    for (const error of clientErrors) {
      if (error.index !== undefined && !map.has(error.index)) map.set(error.index, error.message);
    }
    return map;
  }, [clientErrors]);

  // 同名规则：按需读取
  useEffect(() => {
    if (tab !== 'rules' || rulesStarted) return;
    setRulesStarted(true);
    void loadRuleData();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab, rulesStarted]);

  useEffect(() => {
    if (tab !== 'rules' || channelsStartedRef.current) return;
    channelsStartedRef.current = true;
    void loadChannels();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab]);

  useEffect(() => {
    if (!rulesLoaded) return;
    const onBeforeUnload = (event: BeforeUnloadEvent) => {
      if (!dirty) return;
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', onBeforeUnload);
    return () => window.removeEventListener('beforeunload', onBeforeUnload);
  }, [dirty, rulesLoaded]);

  useEffect(() => {
    onDirtyChange?.(dirty);
    return () => onDirtyChange?.(false);
  }, [dirty, onDirtyChange]);

  useEffect(() => {
    if (!ruleError) return;
    requestAnimationFrame(() => {
      ruleAlertRef.current?.focus({ preventScroll: true });
      ruleAlertRef.current?.scrollIntoView({ block: 'nearest' });
    });
  }, [ruleError]);

  // 用户列表
  useEffect(() => {
    let alive = true;
    api<{ users: UserLite[] }>('GET', '/users')
      .then((response) => {
        if (!alive) return;
        setUsers(response.users);
        setUsersError('');
      })
      .catch((error) => {
        if (!alive) return;
        setUsersError(errorText(error));
      });
    return () => {
      alive = false;
    };
  }, [usersNonce]);

  // 实际输出：进入页签、切换用户或刷新时重置。
  useEffect(() => {
    if (tab !== 'actual') return;
    moreAbortRef.current?.abort();
    setLoadingMore('');
    const seq = ++outputSeqRef.current;
    const controller = new AbortController();
    const userChanged = lastUserRef.current !== userId;
    lastUserRef.current = userId;
    if (userChanged) {
      dataRef.current = null;
      setData(null);
      includedRef.current = [];
      setIncluded([]);
      excludedRef.current = [];
      setExcluded([]);
      fingerprintRef.current = '';
      setSubTab('included');
      setReloadNote('');
      setMoreError('');
    }
    const refreshInPlace = dataRef.current !== null;
    setLoadError('');
    if (refreshInPlace) setRefreshing(true);
    else setLoading(true);
    const run = async () => {
      try {
        const response = await fetchOutputPage(gid, userId, 0, 0, controller.signal);
        if (outputSeqRef.current !== seq) return;
        dataRef.current = response;
        setData(response);
        includedRef.current = response.included;
        setIncluded(response.included);
        excludedRef.current = response.excluded;
        setExcluded(response.excluded);
        fingerprintRef.current = response.decision_fingerprint;
        if (userId === '') setCurrentUsername(response.user.username);
        if (response.same_name_summary) setSummary(response.same_name_summary);
        setMoreError('');
        setLive(
          `用户 ${response.user.username} 在本分组输出 ${response.included_total} 个频道，共 ${response.included_total + response.excluded_total} 个。`,
        );
      } catch (error) {
        if (controller.signal.aborted || outputSeqRef.current !== seq) return;
        setLoadError(errorText(error));
      } finally {
        if (outputSeqRef.current === seq) {
          setLoading(false);
          setRefreshing(false);
        }
      }
    };
    void run();
    return () => {
      controller.abort();
      outputSeqRef.current += 1;
    };
  }, [tab, userId, refreshNonce, gid]);

  async function loadRuleData() {
    setRulesLoading(true);
    setRuleLoadError('');
    try {
      const response = await api<{ same_name: unknown }>(
        'GET',
        `/groups/${encodeURIComponent(gid)}/same-name`,
      );
      const raw = response.same_name ?? null;
      setDraft(draftFromPolicy(raw));
      setBaseline(policySignature(raw));
      setRulesLoaded(true);
      setRulesLoading(false);
    } catch (error) {
      setRuleLoadError(errorText(error));
      setRulesLoading(false);
    }
  }

  async function loadChannels() {
    setChannelsLoading(true);
    setChannelsError('');
    try {
      const result = await fetchAllChannels(gid);
      setChannels(result);
      setChannelsLoading(false);
    } catch (error) {
      setChannelsError(errorText(error));
      setChannelsLoading(false);
    }
  }

  const changeTab = (next: 'actual' | 'rules') => {
    if (next === tab || saving) return;
    setRuleError('');
    if (next === 'actual') setReloadNote('');
    setTab(next);
  };

  const requestClose = () => {
    if (saving) return;
    if (dirty) setConfirmDiscard(true);
    else onClose();
  };

  const manualRefresh = () => {
    setReloadNote('');
    setRefreshNonce((value) => value + 1);
  };

  const focusRow = (index: number) => {
    requestAnimationFrame(() => {
      const row = document.getElementById(`so-override-row-${index}`);
      row?.querySelector<HTMLButtonElement>('button')?.focus();
    });
  };

  const focusPicker = () => {
    requestAnimationFrame(() => {
      document.getElementById('so-add-name')?.querySelector<HTMLButtonElement>('button')?.focus();
    });
  };

  const addOverride = (key: string) => {
    setPickerKey('');
    const info = groupsByKey.get(key);
    if (!info) return;
    const index = draft.overrides.length;
    setDraft((current) => ({
      ...current,
      overrides: [...current.overrides, { key: info.key, name: info.name }],
    }));
    setRuleNotice('');
    setRuleError('');
    setLive(`已添加「${info.name}」的覆盖规则`);
    focusRow(index);
  };

  const updateOverride = (index: number, patch: Partial<SameNameOverride>) => {
    setDraft((current) => ({
      ...current,
      overrides: current.overrides.map((item, itemIndex) =>
        itemIndex === index ? { ...item, ...patch } : item,
      ),
    }));
    setRuleNotice('');
    setRuleError('');
  };

  const removeOverride = (index: number) => {
    setDraft((current) => ({
      ...current,
      overrides: current.overrides.filter((_, itemIndex) => itemIndex !== index),
    }));
    setRuleNotice('');
    setRuleError('');
    focusPicker();
  };

  const removeOrphan = (key: string) => {
    setDraft((current) => ({
      ...current,
      overrides: current.overrides.filter((item) => item.key !== key),
    }));
    setRuleNotice('');
    setRuleError('');
  };

  const removeAllOrphans = () => {
    const orphanKeys = new Set(orphanList.map((item) => item.key));
    if (orphanKeys.size === 0) return;
    setDraft((current) => ({
      ...current,
      overrides: current.overrides.filter((item) => !orphanKeys.has(item.key)),
    }));
    setRuleNotice('');
    setRuleError('');
    setLive(`已移除 ${orphanKeys.size} 条未匹配规则`);
  };

  const saveRules = async () => {
    setAttempted(true);
    if (clientErrors.length > 0) {
      setRuleError(clientErrors.map((error) => error.message).join(' '));
      return;
    }
    if (clearsStored) {
      setRuleError('当前设置等于不启用规则。请使用「清除规则」删除已保存的规则。');
      return;
    }
    if (!dirty || saving) return;
    setSaving(true);
    setRuleError('');
    setRuleNotice('');
    try {
      const response = await api<{ same_name: unknown }>(
        'PUT',
        `/groups/${encodeURIComponent(gid)}/same-name`,
        canonical,
      );
      const saved = response.same_name ?? null;
      setDraft(draftFromPolicy(saved));
      setBaseline(policySignature(saved));
      const normalized = normalizePolicy(saved);
      const nextSummary = summaryFromPolicy(normalized, channels);
      setSummary(nextSummary);
      setAttempted(false);
      setRuleNotice('同名规则已保存。');
      setLive('同名规则已保存');
      await onSaved('同名规则已保存');
    } catch (error) {
      setRuleError(errorText(error));
    } finally {
      setSaving(false);
    }
  };

  const clearRules = async () => {
    setSaving(true);
    setRuleError('');
    try {
      await api('DELETE', `/groups/${encodeURIComponent(gid)}/same-name`);
      setDraft(emptyPolicy());
      setBaseline('null');
      setAttempted(false);
      setConfirmClear(false);
      setSummary({
        configured: false,
        order: 'base',
        limit: 0,
        override_count: 0,
        matched_overrides: 0,
        unmatched_overrides: 0,
      });
      setRuleNotice('同名规则已清除。');
      setLive('同名规则已清除');
      await onSaved('同名规则已清除');
    } catch (error) {
      setConfirmClear(false);
      setRuleError(errorText(error));
    } finally {
      setSaving(false);
    }
  };

  const loadMore = async (which: 'included' | 'excluded') => {
    if (loading || refreshing || loadingMore !== '' || !dataRef.current) return;
    const seq = ++outputSeqRef.current;
    const controller = new AbortController();
    moreAbortRef.current?.abort();
    moreAbortRef.current = controller;
    setLoadingMore(which);
    setMoreError('');
    try {
      const response = await fetchOutputPage(
        gid,
        userId,
        includedRef.current.length,
        excludedRef.current.length,
        controller.signal,
      );
      if (outputSeqRef.current !== seq) return;
      if (response.decision_fingerprint !== fingerprintRef.current) {
        setReloadNote('规则或频道状态已更新，列表已重新加载。');
        setMoreError('');
        setRefreshNonce((value) => value + 1);
        return;
      }
      let nextIncluded = includedRef.current;
      let nextExcluded = excludedRef.current;
      if (which === 'included') {
        nextIncluded = [...includedRef.current, ...response.included];
        includedRef.current = nextIncluded;
        setIncluded(nextIncluded);
        setLive(`已显示 ${nextIncluded.length} / 共 ${response.included_total} 条`);
      } else {
        nextExcluded = [...excludedRef.current, ...response.excluded];
        excludedRef.current = nextExcluded;
        setExcluded(nextExcluded);
        setLive(`已显示 ${nextExcluded.length} / 共 ${response.excluded_total} 条`);
      }
      const previous = dataRef.current;
      const header = previous ?? response;
      const nextData: OutputResponse = {
        ...header,
        included_total: response.included_total,
        excluded_total: response.excluded_total,
        reason_counts: response.reason_counts,
        config_revision: response.config_revision,
        calculated_at: response.calculated_at,
        decision_fingerprint: response.decision_fingerprint,
        archived: response.archived,
        group_visible: response.group_visible,
        metrics_requested: response.metrics_requested,
        metrics_found: response.metrics_found,
        metrics_warning: response.metrics_warning,
        included: nextIncluded,
        excluded: nextExcluded,
      };
      dataRef.current = nextData;
      setData(nextData);
    } catch (error) {
      if (!controller.signal.aborted && outputSeqRef.current === seq) {
        setMoreError(errorText(error));
      }
    } finally {
      if (outputSeqRef.current === seq) setLoadingMore('');
    }
  };

  const userOptions = [
    {
      value: '',
      label: currentUsername ? `当前用户 · ${currentUsername}` : '当前用户（我）',
      desc: '按当前登录用户的可见范围计算。',
    },
    ...(users ?? []).map((user) => ({
      value: user.id,
      label: user.username,
      desc:
        user.role === 'admin'
          ? '管理员 · 可见全部分组'
          : (user.allowed_group_ids?.length ?? 0) > 0
            ? `普通用户 · 可见 ${user.allowed_group_ids?.length} 个分组`
            : '普通用户 · 可见全部分组',
    })),
  ];

  const defaultOrder = draft.order;
  const defaultLimit = draft.limit;
  const addableOptions = addable.map((item) => {
    const sources = Array.from(
      new Set(
        item.channels.map((channel) => {
          const sourceId = (channel as ChannelLite).source_id ?? '';
          return sourceId === '' ? '手工' : sourceNames[sourceId] ?? sourceId;
        }),
      ),
    );
    const sourceText = sources.slice(0, 2).join('、');
    return {
      value: item.key,
      label: `${item.name} · ${item.channels.length} 个频道`,
      desc: `${sourceText}${sources.length > 2 ? ' 等' : ''}${item.channels.length > 1 ? ' · 多副本' : ''}`,
    };
  });

  const ruleSummaryText = sameNameBadge(summary);
  const showMetricsMissing =
    data !== null &&
    !data.metrics_warning &&
    data.metrics_requested &&
    !data.metrics_found;
  const hasData = data !== null;
  const includedEmptyMessage = data?.archived
    ? '分组已归档，不会有频道进入订阅。'
    : data && !data.group_visible
      ? '该用户看不到此分组。'
      : '本分组没有可输出的频道。';
  const footer =
    tab === 'rules' && rulesLoaded ? (
      <>
        {baseline !== 'null' ? (
          <button
            type="button"
            className="ghost danger-text so-clear-rule"
            disabled={saving}
            onClick={() => setConfirmClear(true)}
          >
            清除规则
          </button>
        ) : null}
        <button type="button" className="ghost" disabled={saving} onClick={requestClose}>
          关闭
        </button>
        <button
          type="button"
          disabled={!dirty || saving || clearsStored}
          onClick={() => void saveRules()}
        >
          {saving ? '保存中…' : '保存规则'}
        </button>
      </>
    ) : (
      <button type="button" className="ghost" disabled={saving} onClick={requestClose}>
        关闭
      </button>
    );

  return (
    <>
      <Modal
        title={`订阅输出 · ${group.name || group.id}`}
        onClose={requestClose}
        className="modal-wide subscription-output-modal"
        footer={footer}
        headMeta={<span className="muted">[{group.id}]</span>}
      >
        <div className="sr-only" aria-live="polite" aria-atomic="true">
          {live}
        </div>
        <Tabs
          tabs={[
            { id: 'actual', label: '实际输出' },
            { id: 'rules', label: '同名规则' },
          ]}
          value={tab}
          onChange={changeTab}
          idPrefix="subscription-output"
          label="订阅输出页签"
        />

        {tab === 'actual' ? (
          <div
            className="so-panel"
            role="tabpanel"
            id="subscription-output-panel-actual"
            aria-labelledby="subscription-output-actual"
            aria-busy={loading || refreshing}
          >
            <div className="so-toolbar">
              <div className="so-toolbar-field">
                <span className="so-label">查看用户</span>
                <Select
                  aria-label="查看用户"
                  value={userId}
                  options={userOptions}
                  onChange={(next) => setUserId(next)}
                  searchable
                  searchPlaceholder="搜索用户名"
                  disabled={saving}
                />
              </div>
              <button
                type="button"
                className="ghost"
                onClick={manualRefresh}
                disabled={loading || refreshing || loadingMore !== ''}
              >
                {refreshing ? '刷新中…' : '刷新'}
              </button>
              {data?.calculated_at ? (
                <span className="muted so-time">计算于 {timeText(data.calculated_at)}</span>
              ) : null}
            </div>

            {usersError && (
              <div className="so-inline-note">
                用户列表读取失败，暂时只能查看当前用户。
                <button type="button" className="ghost" onClick={() => setUsersNonce((value) => value + 1)}>
                  重试
                </button>
              </div>
            )}

            <div className="so-rule-strip">
              <span>
                {ruleSummaryText !== '' ? (
                  <>
                    <strong>{ruleSummaryText}</strong>
                    {summary.unmatched_overrides && summary.unmatched_overrides > 0 ? (
                      <Badge tone="warn">未匹配 {summary.unmatched_overrides} 项</Badge>
                    ) : null}
                  </>
                ) : (
                  '未设置同名规则，同名副本全部输出。'
                )}
              </span>
              <button type="button" className="ghost" onClick={() => changeTab('rules')}>
                {summary.configured ? '修改规则' : '设置同名规则'}
              </button>
            </div>

            {dirty && (
              <div className="so-banner warn">
                <span>有未保存的同名规则改动；以下按已保存规则计算。</span>
                <button type="button" className="ghost" onClick={() => changeTab('rules')}>
                  返回规则
                </button>
              </div>
            )}
            {reloadNote && (
              <div className="so-banner info" role="status">
                {reloadNote}
              </div>
            )}
            {data?.archived && (
              <div className="so-banner info">此分组已归档（停播），不会出现在任何订阅里。</div>
            )}
            {data && !data.archived && !data.group_visible && (
              <div className="so-banner info">
                用户「{data.user.username}」看不到这个分组，订阅里不会出现本分组。
              </div>
            )}
            {data?.metrics_warning && (
              <div className="so-banner warn" role="status">
                测速与画质数据读取失败，同名排序按原顺序；数量上限仍然生效。
              </div>
            )}
            {showMetricsMissing && (
              <div className="so-banner info" role="status">
                没有可用的测速或分辨率数据，同名副本按原顺序输出。
              </div>
            )}

            {loading && !hasData ? (
              <Loading compact text="正在计算订阅输出…" />
            ) : loadError && !hasData ? (
              <div className="so-error-block" role="alert">
                <div>计算失败：{loadError}</div>
                <button type="button" className="ghost" onClick={manualRefresh}>
                  重试
                </button>
              </div>
            ) : data ? (
              <>
                <div className="so-headline">
                  <span>
                    本分组 · 用户「{data.user.username}」
                  </span>
                  <span className="muted">
                    {data.included_total + data.excluded_total} 个频道
                  </span>
                </div>
                <p className="hint so-hint">
                  按已保存配置、该用户的可见范围、在线状态与最近一次测量实时计算；不触发测速，也不修改频道。聚合源在拉取订阅时拼接，不受同名规则影响，也不计入此视图。
                </p>
                {loadError && (
                  <div className="so-error-block" role="alert">
                    <span>刷新失败：{loadError}</span>
                    <button type="button" className="ghost" onClick={manualRefresh}>
                      重试
                    </button>
                  </div>
                )}
                <div className="so-summary">
                  用户「{data.user.username}」在本分组输出 <strong>{data.included_total}</strong> 个频道
                  （共 {data.included_total + data.excluded_total} 个）。
                </div>
                <Tabs
                  tabs={[
                    { id: 'included', label: '进入订阅', badge: String(data.included_total) },
                    { id: 'excluded', label: '未进入订阅', badge: String(data.excluded_total) },
                  ]}
                  value={subTab}
                  onChange={(next) => {
                    setSubTab(next as 'included' | 'excluded');
                    setMoreError('');
                  }}
                  idPrefix="subscription-output-list"
                  label="输出列表"
                />

                <div
                  role="tabpanel"
                  id={`subscription-output-list-panel-${subTab}`}
                  aria-labelledby={`subscription-output-list-${subTab}`}
                >
                {subTab === 'excluded' && (
                  <div className="so-reason-counts">
                    {Object.entries(data.reason_counts).map(([reason, count]) => (
                      <Badge key={reason} tone="muted">
                        {reasonLabel(reason)} {count}
                      </Badge>
                    ))}
                  </div>
                )}

                {subTab === 'included' ? (
                  included.length === 0 ? (
                    <div className="so-empty">
                      <span>{includedEmptyMessage}</span>
                      {data.excluded_total > 0 ? (
                        <button type="button" className="ghost" onClick={() => setSubTab('excluded')}>
                          查看未进入原因
                        </button>
                      ) : null}
                    </div>
                  ) : (
                    <ul className="so-list">
                      {included.map((entry) => (
                        <li key={`${entry.channel_id}-${entry.position}`} className="so-row">
                          <span className="so-position" aria-label={`本组订阅顺序 ${entry.position}`}>
                            {entry.position}
                          </span>
                          <div className="so-main">
                            <div className="so-name">
                              <span dir="auto">{entry.name || '（空名称）'}</span>
                              <span className="so-id">{entry.channel_id}</span>
                              {sourceBadge(entry.source)}
                            </div>
                            <div className="so-meta">
                              {entry.same_name ? (
                                <HoverTip text="同名可用副本按规则排序后的序号；不可见、离线和被过滤的副本不参与排名。">
                                  <Badge tone="info">{sameNameInfoText(entry.same_name)}</Badge>
                                </HoverTip>
                              ) : null}
                              {metricNodes(entry)}
                            </div>
                          </div>
                        </li>
                      ))}
                    </ul>
                  )
                ) : excluded.length === 0 ? (
                  <div className="so-empty">没有被排除的频道。</div>
                ) : (
                  <ul className="so-list">
                    {excluded.map((entry) => (
                      <li key={`${entry.channel_id}-${entry.reason}`} className="so-row">
                        <span className="so-position so-position-muted" aria-hidden="true">
                          –
                        </span>
                        <div className="so-main">
                          <div className="so-name">
                            <span dir="auto">{entry.name || '（空名称）'}</span>
                            <span className="so-id">{entry.channel_id}</span>
                            {sourceBadge(entry.source)}
                            <Badge tone="warn">{reasonLabel(entry.reason)}</Badge>
                          </div>
                          <div className="so-meta">
                            <span>{reasonDetail(entry)}</span>
                            {entry.same_name && entry.reason === 'same_name_limit' ? (
                              <span className="muted">同名 {entry.same_name.rank} / {entry.same_name.candidates}</span>
                            ) : null}
                            {metricNodes(entry)}
                          </div>
                        </div>
                      </li>
                    ))}
                  </ul>
                )}

                {moreError && (
                  <div className="so-error-block" role="alert">
                    <span>加载失败：{moreError}</span>
                    <button type="button" className="ghost" onClick={() => void loadMore(subTab)}>
                      重试
                    </button>
                  </div>
                )}
                {subTab === 'included' && included.length < data.included_total && (
                  <div className="so-more">
                    <span className="muted">
                      已显示 {included.length} / 共 {data.included_total}
                    </span>
                    <button
                      type="button"
                      className="ghost"
                      disabled={loadingMore !== '' || loading || refreshing}
                      onClick={() => void loadMore('included')}
                    >
                      {loadingMore === 'included' ? '加载中…' : '加载更多'}
                    </button>
                  </div>
                )}
                {subTab === 'excluded' && excluded.length < data.excluded_total && (
                  <div className="so-more">
                    <span className="muted">
                      已显示 {excluded.length} / 共 {data.excluded_total}
                    </span>
                    <button
                      type="button"
                      className="ghost"
                      disabled={loadingMore !== '' || loading || refreshing}
                      onClick={() => void loadMore('excluded')}
                    >
                      {loadingMore === 'excluded' ? '加载中…' : '加载更多'}
                    </button>
                  </div>
                )}
                </div>
              </>
            ) : null}
          </div>
        ) : (
          <div
            className="so-panel"
            role="tabpanel"
            id="subscription-output-panel-rules"
            aria-labelledby="subscription-output-rules"
          >
            {rulesLoading && !rulesLoaded ? (
              <Loading compact text="正在读取同名规则…" />
            ) : ruleLoadError && !rulesLoaded ? (
              <div className="so-error-block" role="alert">
                <span>读取同名规则失败：{ruleLoadError}</span>
                <button type="button" className="ghost" onClick={() => void loadRuleData()}>
                  重试
                </button>
              </div>
            ) : !rulesLoaded ? (
              <Loading compact text="正在读取同名规则…" />
            ) : (
              <>
                {ruleError && (
                  <div
                    ref={ruleAlertRef}
                    className="so-banner danger"
                    role="alert"
                    tabIndex={-1}
                  >
                    {ruleError}
                  </div>
                )}
                {ruleNotice && (
                  <div className="so-banner ok" role="status">
                    <span>{ruleNotice}</span>
                    <button type="button" className="ghost" onClick={() => changeTab('actual')}>
                      查看实际输出
                    </button>
                  </div>
                )}
                {clearsStored && (
                  <div className="so-banner info">
                    当前设置等于不启用规则。保存会清除已保存的同名规则；请使用「清除规则」。
                  </div>
                )}
                <p className="sort-view-desc hint so-rules-desc">
                  只在生成订阅时生效；分组里仍保留全部频道，管理列表与导出不变。频道名的位置由「排序视图」决定；同名规则只在同名副本原有的槽位里决定先后和数量，不改变频道名位置。过滤掉不可见或离线的副本后再计数，前面的副本不可用时，后面的可用副本自动补位。名称键只忽略 ASCII 大小写和多余空白。
                </p>

                <div className="so-rule-grid">
                  <section className="so-rule-section" aria-label="默认规则">
                    <h4>默认规则</h4>
                    <Field label="同名副本排序" tip="按当前质量检测结果排序；没有测量结果的副本排在后面。">
                      <Select
                        aria-label="同名副本排序"
                        value={draft.order}
                        options={ORDER_VALUES.map((order) => ({
                          value: order,
                          label: orderLabel(order),
                          desc:
                            order === 'speed'
                              ? '按最近一次测速从快到慢。'
                              : order === 'resolution'
                                ? '按分辨率的宽 × 高从高到低。'
                                : '保持分组与排序视图中的原顺序。',
                        }))}
                        onChange={(next) => {
                          setDraft((current) => ({ ...current, order: next as SameNameOrder }));
                          setRuleError('');
                          setRuleNotice('');
                        }}
                      />
                    </Field>
                    <Field
                      label="每个同名频道最多保留"
                      hint="0 表示不限。先排除不可见、离线等频道，再按上限计数。"
                      tip="限制只在生成订阅时生效。分组配置保留全部频道。"
                    >
                      <div className="so-number-row">
                        <NumberInput
                          aria-label="每个同名频道最多保留"
                          value={draft.limit}
                          min={0}
                          max={10000}
                          step={1}
                          onChange={(value) => {
                            setDraft((current) => ({ ...current, limit: normalizeLimit(value) }));
                            setRuleError('');
                            setRuleNotice('');
                          }}
                        />
                        <span className="muted">条</span>
                      </div>
                    </Field>
                    <p className="hint">
                      {draft.order === 'speed'
                        ? '按最近一次测速结果；没有测速、探测失败或地址已变的按无测量处理，排在后面。'
                        : draft.order === 'resolution'
                          ? '按最近一次分辨率的像素面积（宽 × 高）；面积相同或无测量保持原顺序。'
                          : '保持原顺序；只设上限时保留最靠前的副本。'}
                    </p>
                  </section>

                  <section className="so-rule-section" aria-label="按频道名覆盖">
                    <h4>按频道名覆盖</h4>
                    <div id="so-add-name" className="so-add-override">
                      <Select
                        aria-label="添加频道名覆盖"
                        value={pickerKey}
                        options={addableOptions}
                        onChange={(next) => addOverride(next)}
                        placeholder={
                          channels === null
                            ? channelsError
                              ? '频道读取失败，暂时无法添加'
                              : '正在读取频道…'
                            : addableOptions.length === 0
                              ? '没有可添加的频道名'
                              : '添加频道名…'
                        }
                        disabled={
                          channels === null ||
                          channelsError !== '' ||
                          addableOptions.length === 0
                        }
                        searchable
                        searchPlaceholder="搜索频道名、来源"
                      />
                      {channelsError && (
                        <div className="so-inline-note" role="alert">
                          频道读取失败，暂时无法添加或检查未匹配项。
                          <button type="button" className="ghost" onClick={() => void loadChannels()}>
                            重试
                          </button>
                        </div>
                      )}
                      {channelsLoading && !channels && (
                        <div className="so-inline-note">
                          <Loading compact text="正在读取频道名称…" />
                        </div>
                      )}
                    </div>

                    {channels === null ? (
                      <p className="muted so-empty-inline">
                        {channelsError
                          ? '频道列表不可用，暂时无法显示覆盖匹配状态。'
                          : '正在读取频道名称；读取完成后再显示覆盖列表。'}
                      </p>
                    ) : draft.overrides.length === 0 ? (
                      <p className="muted so-empty-inline">还没有按频道名覆盖设置。</p>
                    ) : (
                      <div className="so-override-list">
                        <div className="so-override-head" aria-hidden="true">
                          <span>频道名</span>
                          <span>排序</span>
                          <span>上限</span>
                          <span />
                        </div>
                        {draft.overrides.map((item, index) => {
                          const info = groupsByKey.get(item.key);
                          if (!info) return null;
                          const mode = limitMode(item);
                          const rowError = attempted ? errorByIndex.get(index) : undefined;
                          const errorId = rowError ? `so-override-error-${index}` : undefined;
                          return (
                            <div
                              key={`${item.key}-${index}`}
                              id={`so-override-row-${index}`}
                              className={`so-override-row${rowError ? ' invalid' : ''}`}
                            >
                              <div className="so-override-name">
                                <span dir="auto">{item.name}</span>
                                <span className="muted">
                                  {info.channels.length} 个频道
                                  {info.channels.length > 1 ? ' · 多副本' : ''}
                                </span>
                              </div>
                              <Select
                                aria-label={`${item.name} 的排序`}
                                describedBy={errorId}
                                value={item.order ?? ''}
                                options={[
                                  {
                                    value: '',
                                    label: `跟随默认（${orderLabel(defaultOrder)}）`,
                                  },
                                  ...ORDER_VALUES.map((order) => ({
                                    value: order,
                                    label: orderLabel(order),
                                  })),
                                ]}
                                onChange={(next) => {
                                  setDraft((current) => ({
                                    ...current,
                                    overrides: current.overrides.map((entry, itemIndex) => {
                                      if (itemIndex !== index) return entry;
                                      const copy = { ...entry };
                                      if (next === '') delete copy.order;
                                      else copy.order = next as SameNameOrder;
                                      return copy;
                                    }),
                                  }));
                                  setRuleNotice('');
                                  setRuleError('');
                                }}
                              />
                              <div className="so-override-limit">
                                <Select
                                  aria-label={`${item.name} 的最多保留数量`}
                                  describedBy={errorId}
                                  value={mode}
                                  options={[
                                    {
                                      value: 'inherit',
                                      label:
                                        defaultLimit > 0
                                          ? `跟随默认（最多 ${defaultLimit} 条）`
                                          : '跟随默认（不限）',
                                    },
                                    { value: 'unlimited', label: '不限制' },
                                    { value: 'custom', label: '指定数量…' },
                                  ]}
                                  onChange={(next) => {
                                    setDraft((current) => ({
                                      ...current,
                                      overrides: current.overrides.map((entry, itemIndex) => {
                                        if (itemIndex !== index) return entry;
                                        const copy = { ...entry };
                                        if (next === 'inherit') {
                                          delete copy.limit;
                                        } else if (next === 'unlimited') {
                                          copy.limit = 0;
                                        } else {
                                          copy.limit =
                                            copy.limit && copy.limit > 0
                                              ? copy.limit
                                              : defaultLimit > 0
                                                ? defaultLimit
                                                : 1;
                                        }
                                        return copy;
                                      }),
                                    }));
                                    setRuleNotice('');
                                    setRuleError('');
                                  }}
                                />
                                {mode === 'custom' && (
                                  <NumberInput
                                    aria-label={`${item.name} 的指定数量`}
                                    describedBy={errorId}
                                    value={item.limit ?? 1}
                                    min={1}
                                    max={10000}
                                    step={1}
                                    onChange={(value) =>
                                      updateOverride(index, {
                                        limit: normalizeLimit(value) || 1,
                                      })
                                    }
                                  />
                                )}
                              </div>
                              <button
                                type="button"
                                className="ghost danger-text so-remove"
                                title="移除覆盖"
                                aria-label={`移除「${item.name}」的覆盖规则`}
                                onClick={() => removeOverride(index)}
                              >
                                <Icon name="trash" size={12} />
                              </button>
                              <div className="so-override-note">
                                {rowError ? (
                                  <span id={errorId} className="field-error">{rowError}</span>
                                ) : item.order === undefined && item.limit === undefined ? (
                                  <span className="muted">至少设置排序或上限中的一项。</span>
                                ) : (
                                  <span className="muted">覆盖值：{overrideSummary(item)}</span>
                                )}
                              </div>
                            </div>
                          );
                        })}
                      </div>
                    )}

                    {orphanList.length > 0 && (
                      <div className="so-orphans" role="status">
                        <div className="so-orphans-head">
                          <span>
                            <Badge tone="warn">未匹配的频道名（{orphanList.length} 项）</Badge>
                          </span>
                          <button type="button" className="ghost" onClick={removeAllOrphans}>
                            移除全部未匹配项
                          </button>
                        </div>
                        <p className="hint">
                          当前分组没有同名频道，可能是频道被改名或删除。规则会保留；以后出现同名频道时自动生效。
                        </p>
                        <ul className="so-orphan-list">
                          {orphanList.map((item) => (
                            <li key={item.key}>
                              <span dir="auto">{item.name}</span>
                              <span className="muted">{overrideSummary(item)}</span>
                              <button
                                type="button"
                                className="ghost danger-text"
                                title="移除未匹配规则"
                                aria-label={`移除未匹配的「${item.name}」`}
                                onClick={() => removeOrphan(item.key)}
                              >
                                移除
                              </button>
                            </li>
                          ))}
                        </ul>
                      </div>
                    )}
                  </section>
                </div>
              </>
            )}
          </div>
        )}
      </Modal>

      {confirmDiscard && (
        <Confirm
          title="放弃未保存的修改？"
          text="同名规则改动尚未保存。"
          confirmText="放弃修改"
          tone="danger"
          onCancel={() => setConfirmDiscard(false)}
          onConfirm={() => {
            setConfirmDiscard(false);
            onClose();
          }}
        />
      )}
      {confirmClear && (
        <Confirm
          title="清除同名规则？"
          text="分组和频道保留。订阅恢复原始顺序，同名副本不再限制数量。"
          confirmText="清除规则"
          tone="danger"
          busy={saving}
          onCancel={() => setConfirmClear(false)}
          onConfirm={() => void clearRules()}
        />
      )}
    </>
  );
}
