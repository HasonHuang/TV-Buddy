/** 订阅源：聚合与托管共同形成一个总清单。 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';

import { api, ApiError } from './api';
import type {
  ChannelOverride,
  NameRule,
  PreviewChannel,
  SubsPreview,
} from './api';
import { ChannelBrowser } from './channel-browser';
import { modeText, syncModeOptions } from './modes';
import { NameRuleEditor } from './name-rules';
import {
  Badge,
  Confirm,
  DateInput,
  Drawer,
  Field,
  HoverTip,
  Loading,
  Modal,
  NumberBox,
  PageHead,
  Select,
  Switch,
  Tip,
  useToast,
} from './ui';

type Source = {
  id: string;
  name: string;
  url: string;
  enabled: boolean;
  ttl_secs: number;
  group_mode: string;
  merge_group: string;
  unlisted_groups: string;
  group_map: Record<string, string>;
  include: string[];
  exclude: string[];
  mode: string;
  schedule: string;
  sync_interval_secs: number;
  sync_daily_at: string;
  group_prefix: string;
  playback_mode: string;
  format: string;
  position: string;
  headers: string[];
  proxy?: {
    kind: string;
    addr: string;
    username?: string | null;
    password?: string | null;
  } | null;
  max_channels: number;
  merge_into: Record<string, string>;
  merge_new: Record<string, string>;
  name_rules: NameRule[];
  channel_overrides: Record<string, ChannelOverride>;
};

type GlobalCfg = {
  merge_ttl_secs: number;
  merge_position: string;
  global_exclude: string[];
  sync_enabled: boolean;
  sync_schedule: string;
  sync_interval_secs: number;
  sync_daily_at: string;
  sync_allow_empty: boolean;
  sync_warn_removal_ratio: number;
  sync_max_channels: number;
  sync_total_warn: number;
  sync_concurrency: number;
  sync_fetch_timeout_secs: number;
};

type Status = {
  id: string;
  mode: string;
  /** 后端按已保存配置计算的可回填频道数。 */
  backfill_count: number;
  error: string | null;
  channels: number;
  groups: number;
  last_ok: number;
  last_try: number;
  last_sync: number;
  added: number;
  updated: number;
  removed: number;
  skipped_removals: number;
  needs_review: boolean;
  zero_blocked: boolean;
  shrink_permille: number;
  duration_ms: number;
  syncing: boolean;
  queued: boolean;
  next_sync: number;
  /** 门控阶段与进度。 */
  gate_phase: string;
  gate_tested: number;
  gate_remaining: number;
};

type GroupCount = { name: string; count: number };
type ExistingGroup = {
  id: string;
  name: string;
  origin?: string;
  channels?: {
    id: string;
    mode?: string | null;
    source_id?: string;
    sync_follow?: boolean;
    mode_source?: string;
  }[];
};

function backfillModeText(mode: string): string {
  return mode === 'auto' || mode === ''
    ? '自动选择（.mpd → dash，其他 → proxy）'
    : modeText(mode);
}

type Preview = SubsPreview;

type DrawerState = {
  isNew: boolean;
  draft: Source;
  /** 打开抽屉时的深拷贝，用于未保存检查。 */
  baseline: Source;
  groups: GroupCount[] | null;
  preview: Preview | null;
  channels: PreviewChannel[] | null;
  channelTotal: number;
  channelTruncated: boolean;
  channelWarnings: string[];
  browserOpen: boolean;
  channelsBusy: boolean;
  channelsError: string;
  error: string;
  busy: boolean;
};

type Pending =
  | { kind: 'save'; source: Source; id: string; channels: number }
  | { kind: 'delete'; id: string; name: string; channels: number };

const GLOBAL_DEFAULT: GlobalCfg = {
  merge_ttl_secs: 300,
  merge_position: 'bottom',
  global_exclude: [],
  sync_enabled: true,
  sync_schedule: 'interval',
  sync_interval_secs: 21600,
  sync_daily_at: '03:30',
  sync_allow_empty: false,
  sync_warn_removal_ratio: 0.2,
  sync_max_channels: 20000,
  sync_total_warn: 5000,
  sync_concurrency: 1,
  sync_fetch_timeout_secs: 25,
};

function blankSource(): Source {
  return {
    id: '',
    name: '',
    url: '',
    enabled: true,
    ttl_secs: 0,
    group_mode: 'keep',
    merge_group: '',
    unlisted_groups: 'keep',
    group_map: {},
    include: [],
    exclude: [],
    // 新源默认托管：频道落盘后才能分组、授权、设节目单。
    mode: 'sync',
    schedule: 'inherit',
    sync_interval_secs: 0,
    sync_daily_at: '',
    group_prefix: '',
    playback_mode: 'auto',
    format: 'auto',
    position: '',
    headers: [],
    proxy: null,
    max_channels: 0,
    merge_into: {},
    merge_new: {},
    name_rules: [],
    channel_overrides: {},
  };
}

function lines(value: string): string[] {
  return value
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean);
}

function mapText(map: Record<string, string>): string {
  return Object.entries(map)
    .map(([from, to]) => `${from}=${to}`)
    .join('\n');
}

function parseMap(text: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of lines(text)) {
    const index = line.indexOf('=');
    if (index <= 0) continue;
    out[line.slice(0, index).trim()] = line.slice(index + 1).trim();
  }
  return out;
}

/**
 * 多行输入。编辑期间显示原文，解析结果只写回草稿。
 *
 * 若直接用解析后的列表或映射生成 value，空行会被过滤掉：回车新建的行
 * 立刻消失，表现为无法换行。改名表还会丢掉没写完的「源=目标」行。
 */
function MultilineBox({
  label,
  tip,
  hint,
  value,
  disabled,
  onChange,
}: {
  label: string;
  tip?: string;
  hint?: string;
  value: string;
  disabled?: boolean;
  onChange: (text: string) => void;
}) {
  const [text, setText] = useState(value);
  const [editing, setEditing] = useState(false);

  // 外部修改（如「加入改名表」）在未编辑时同步到输入框。
  useEffect(() => {
    if (!editing) setText(value);
  }, [value, editing]);

  return (
    <label>
      {label}
      {tip ? <Tip text={tip} /> : null}
      <textarea
        value={text}
        disabled={disabled}
        spellCheck={false}
        onFocus={() => setEditing(true)}
        onChange={(event) => {
          setText(event.target.value);
          onChange(event.target.value);
        }}
        onBlur={() => setEditing(false)}
      />
      {hint ? <span className="hint">{hint}</span> : null}
    </label>
  );
}

/** 代理字段 → 草稿值。保留空地址，保存时再清空。 */
function proxyDraft(
  current: Source['proxy'],
  patch: Partial<NonNullable<Source['proxy']>>,
): Source['proxy'] {
  return {
    kind: patch.kind ?? current?.kind ?? 'http',
    addr: patch.addr ?? current?.addr ?? '',
    username: patch.username ?? current?.username,
    password: patch.password ?? current?.password,
  };
}

/** 去掉未填完整的目标项，避免把空键或空值发给后端。 */
function cleanTargets(map: Record<string, string>): Record<string, string> {
  return Object.fromEntries(
    Object.entries(map)
      .map(([from, to]) => [from.trim(), to.trim()] as const)
      .filter(([from, to]) => from !== '' && to !== ''),
  );
}

/** 保存前清掉空地址代理、无效逐行目标与空频道设置。 */
function cleanSource(source: Source): Source {
  const proxy = source.proxy?.addr.trim() ? source.proxy : null;
  const sync = source.mode === 'sync';
  const overrides: [string, ChannelOverride][] = [];
  for (const [key, value] of Object.entries(source.channel_overrides ?? {})) {
    const next: ChannelOverride = { ...value };
    const name = next.new_name?.trim();
    if (name) next.new_name = name;
    else delete next.new_name;
    if (!next.action || next.action === 'default') delete next.action;
    if (next.new_name || next.action) overrides.push([key, next]);
  }
  return {
    ...source,
    proxy,
    merge_into: sync ? cleanTargets(source.merge_into) : {},
    merge_new: sync ? cleanTargets(source.merge_new) : {},
    name_rules: (source.name_rules ?? []).map((rule) => ({
      ...rule,
      kind: rule.kind || 'literal',
    })),
    channel_overrides: Object.fromEntries(overrides),
  };
}

/** 稳定序列化：对象键排序，避免映射顺序造成假脏。 */
function stableStringify(value: unknown): string {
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

function isDirty(drawer: DrawerState): boolean {
  return stableStringify(cleanSource(drawer.draft)) !== stableStringify(cleanSource(drawer.baseline));
}

/** 只读自有键。分组名可能撞上 `constructor` 等原型属性。 */
function ownValue(map: Record<string, string>, key: string): string {
  return Object.prototype.hasOwnProperty.call(map, key) ? map[key] ?? '' : '';
}

/** 每一行的目标方式。已选已有组时优先，与后端一致。 */
function targetModeOf(source: Source, name: string): 'default' | 'new' | 'existing' {
  if (Object.prototype.hasOwnProperty.call(source.merge_into, name)) return 'existing';
  if (Object.prototype.hasOwnProperty.call(source.merge_new, name)) return 'new';
  return 'default';
}

/** 后端未知的分组方式按 `keep`。 */
function groupModeOf(source: Source): 'keep' | 'map' | 'merge' {
  const mode = source.group_mode.trim();
  return mode === 'map' || mode === 'merge' ? mode : 'keep';
}

/** 有键的项。后端 `map.is_empty()` 只看键，值可以为空。 */
function mapHasKeys(map: Record<string, string>): boolean {
  return Object.keys(map).some((key) => key.trim() !== '');
}

/** 有非空值的项。逐行目标保存前会清掉空值。 */
function mapHasValues(map: Record<string, string>): boolean {
  return Object.keys(cleanTargets(map)).length > 0;
}

/** `unlisted_groups` 原样读取。`drop` 是有效配置，不做归一。 */
function unlistedModeOf(source: Source): 'keep' | 'drop' {
  return source.unlisted_groups.trim() === 'drop' ? 'drop' : 'keep';
}

/**
 * 一个源分组的最终分组名。`null` 表示丢弃。
 *
 * 规则与 `src/subs.rs` 的 `GroupRules::target` 一致：
 * 逐行目标 → 分组方式 → 改名表 → 映射外分组。
 * 聚合源不使用逐行目标。
 */
function finalGroupOf(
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

function when(value: number): string {
  if (!value) return '—';
  return new Date(value * 1000).toLocaleString();
}

function sourceModeBadge(source: Source) {
  return source.mode === 'sync' ? (
    <Badge tone="info">托管</Badge>
  ) : (
    <Badge tone="muted">聚合</Badge>
  );
}

type StatusView = { tone: string; label: string; hint: string; note?: string };

/** 相对时间（秒）。状态每 5 秒轮询一次，显示会跟着刷新。 */
function ago(value: number): string {
  if (!value) return '—';
  const seconds = Math.max(0, Math.round(Date.now() / 1000 - value));
  if (seconds < 60) return `${seconds} 秒前`;
  if (seconds < 3600) return `${Math.round(seconds / 60)} 分钟前`;
  if (seconds < 86400) return `${Math.round(seconds / 3600)} 小时前`;
  return `${Math.round(seconds / 86400)} 天前`;
}

/** 最近一次同步的增删摘要。 */
function deltaText(status: Status): string {
  const parts: string[] = [];
  if (status.added) parts.push(`新增 ${status.added}`);
  if (status.updated) parts.push(`更新 ${status.updated}`);
  if (status.removed) parts.push(`移除 ${status.removed}`);
  return parts.join('，') || '无变化';
}

/** 状态徽章的文字、颜色、悬停说明与行内摘要。只算一次，避免两处规则漂移。 */
function statusView(status?: Status, warnRatio = 0.2): StatusView | null {
  if (!status) return null;
  const sync = status.mode === 'sync';
  if (status.syncing) {
    const gating = status.gate_phase === 'gating';
    const tested = status.gate_tested ?? 0;
    return {
      tone: 'info',
      label: '同步中',
      hint: gating
        ? '正在执行质量门控探测。停用源可中止本轮。'
        : '正在抓取上游并写入本地频道。',
      note:
        gating && tested > 0
          ? `已探测 ${tested} 个频道`
          : gating
            ? '质量门控探测中'
            : '正在抓取上游',
    };
  }
  if (status.queued) {
    return {
      tone: 'info',
      label: '排队中',
      hint: '已有同步任务在运行。这个源会等前一个任务结束后执行。',
      note: '等待前一个任务完成',
    };
  }
  if (status.error) {
    return {
      tone: 'danger',
      label: sync ? '同步失败' : '抓取失败',
      hint: status.needs_review
        ? `${status.error} 另外，源返回空清单，本地频道已保留。`
        : status.error,
      note: status.error,
    };
  }
  if (status.needs_review) {
    return {
      tone: 'warn',
      label: '待确认',
      hint: '源返回空清单。本地频道已保留。如需接受空清单，请开启全局「允许空清单清空」。',
      note: '空清单，本地频道已保留',
    };
  }
  const threshold = Math.max(0, Math.round(warnRatio * 1000));
  if (status.shrink_permille > 0 && status.shrink_permille >= threshold) {
    return {
      tone: 'warn',
      label: '频道变少',
      hint: `最近一次同步移除了 ${(status.shrink_permille / 10).toFixed(1)}% 的频道。`,
      note: `移除 ${(status.shrink_permille / 10).toFixed(1)}% 的频道`,
    };
  }
  if (status.zero_blocked) {
    return {
      tone: 'warn',
      label: '空清单',
      hint: '源返回空清单。本地频道已保留。',
      note: '本地频道已保留',
    };
  }
  // 同步源用 last_sync，聚合源用 last_ok。
  const last = status.last_sync || status.last_ok;
  if (last > 0) {
    return {
      tone: 'ok',
      label: sync ? '同步完成' : '正常',
      hint: sync
        ? `最近一次同步成功：${when(last)}。${deltaText(status)}。`
        : `最近一次抓取成功：${when(last)}。`,
      note: sync ? `${ago(last)} · ${deltaText(status)}` : ago(last),
    };
  }
  return {
    tone: 'muted',
    label: sync ? '未同步' : '—',
    hint: sync ? '还没有同步过。点「立即同步」开始。' : '还没有抓取记录。',
  };
}

export function PlaylistPage() {
  const [global, setGlobal] = useState<GlobalCfg>(GLOBAL_DEFAULT);
  const [sources, setSources] = useState<Source[]>([]);
  /** 首次读取订阅源；之后操作后的刷新保留页面。 */
  const [loading, setLoading] = useState(true);
  const [statuses, setStatuses] = useState<Record<string, Status>>({});
  const [drawer, setDrawer] = useState<DrawerState | null>(null);
  const [confirmClose, setConfirmClose] = useState(false);
  const [pending, setPending] = useState<Pending | null>(null);
  const [allGroups, setAllGroups] = useState<ExistingGroup[]>([]);
  const [unauthorizedSync, setUnauthorizedSync] = useState(0);
  /** 正在切换启用状态的源 id。 */
  const [toggling, setToggling] = useState('');
  const { node, ok, err } = useToast();
  const [backfill, setBackfill] = useState<{
    id: string;
    count: number;
    mode: string;
  } | null>(null);
  const [backfillBusy, setBackfillBusy] = useState(false);
  const browserButtonRef = useRef<HTMLButtonElement>(null);

  const load = useCallback(async () => {
    try {
      const next = await api<GlobalCfg & { sources?: Partial<Source>[] }>('GET', '/playlist');
      setGlobal({ ...GLOBAL_DEFAULT, ...next });
      setSources((next.sources ?? []).map((source) => ({ ...blankSource(), ...source })));
      const status = await api<{ sources: Status[] }>('GET', '/subs/status').catch(() => ({
        sources: [],
      }));
      setStatuses(Object.fromEntries((status.sources ?? []).map((item) => [item.id, item])));
      // 同步分组不自动授权。统计未授权给受限用户的数量，只做提示。
      const [users, options] = await Promise.all([
        api<{ users: { role: string; allowed_group_ids: string[] }[] }>('GET', '/users').catch(
          () => ({ users: [] }),
        ),
        api<{ groups: ExistingGroup[] }>('GET', '/users/channel-options').catch(() => ({
          groups: [],
        })),
      ]);
      const restricted = (users.users ?? []).filter((user) => user.role !== 'admin');
      // 空授权列表表示可见全部分组，不需要再提示未授权。
      const seesAllGroups = restricted.some(
        (user) => (user.allowed_group_ids ?? []).length === 0,
      );
      if (restricted.length === 0 || seesAllGroups) {
        setUnauthorizedSync(0);
      } else {
        const granted = new Set(restricted.flatMap((user) => user.allowed_group_ids ?? []));
        setUnauthorizedSync(
          (options.groups ?? []).filter((group) => group.origin === 'sync' && !granted.has(group.id))
            .length,
        );
      }
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setLoading(false);
    }
  }, [err]);

  const loadGroups = useCallback(async () => {
    try {
      const config = await api<{ groups?: ExistingGroup[] }>('GET', '/config');
      setAllGroups(config.groups ?? []);
    } catch {
      // 分组列表只用于并入选择器；读取失败不影响编辑。
    }
  }, []);

  const runBackfill = async () => {
    if (!backfill) return;
    setBackfillBusy(true);
    try {
      const result = await api<{ updated: number }>(
        'POST',
        `/subs/${backfill.id}/backfill-mode`,
      );
      ok(`已回填 ${result.updated} 个频道`);
      setBackfill(null);
      await load();
      await loadGroups();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setBackfillBusy(false);
    }
  };

  useEffect(() => {
    void load();
    void loadGroups();
  }, [load, loadGroups]);

  // 同步状态轮询：托管源在后台跑，页面需要看到进度。
  useEffect(() => {
    const timer = window.setInterval(() => {
      void api<{ sources: Status[] }>('GET', '/subs/status')
        .then((status) =>
          setStatuses(Object.fromEntries((status.sources ?? []).map((item) => [item.id, item]))),
        )
        .catch(() => undefined);
    }, 5000);
    return () => window.clearInterval(timer);
  }, []);

  const saveGlobal = async () => {
    try {
      await api('PUT', '/playlist/settings', global);
      ok('全局设置已保存');
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const openSource = (source?: Source) => {
    const draft = source ? { ...blankSource(), ...source } : blankSource();
    const baseline = JSON.parse(JSON.stringify(draft)) as Source;
    setDrawer({
      isNew: !source,
      draft,
      baseline,
      groups: null,
      preview: null,
      channels: null,
      channelTotal: 0,
      channelTruncated: false,
      channelWarnings: [],
      browserOpen: false,
      channelsBusy: false,
      channelsError: '',
      error: '',
      busy: false,
    });
    setConfirmClose(false);
  };

  const patch = (value: Partial<Source>, keepChannels = false) => {
    setDrawer((current) =>
      current
        ? {
            ...current,
            draft: { ...current.draft, ...value },
            preview: null,
            channels: keepChannels ? current.channels : null,
            browserOpen: keepChannels ? current.browserOpen : false,
            channelsError: keepChannels ? current.channelsError : '',
            error: '',
          }
        : current,
    );
  };

  const requestCloseDrawer = () => {
    if (!drawer) return;
    if (drawer.busy) return;
    if (isDirty(drawer)) {
      setConfirmClose(true);
      return;
    }
    setDrawer(null);
  };

  const setTargetMode = (name: string, mode: 'default' | 'new' | 'existing') => {
    if (!drawer) return;
    const mergeInto = { ...drawer.draft.merge_into };
    const mergeNew = { ...drawer.draft.merge_new };
    delete mergeInto[name];
    delete mergeNew[name];
    if (mode === 'existing') mergeInto[name] = '';
    if (mode === 'new') mergeNew[name] = '';
    patch({ merge_into: mergeInto, merge_new: mergeNew });
  };

  const readGroups = async () => {
    if (!drawer) return;
    const url = drawer.draft.url.trim();
    if (!url) {
      err('先填写源地址');
      return;
    }
    try {
      const data = await api<{ groups: GroupCount[]; total: number }>('POST', '/subs/groups', {
        id: drawer.draft.id || undefined,
        url,
        mode: drawer.draft.mode,
        headers: drawer.draft.headers,
        proxy: drawer.draft.proxy?.addr.trim() ? drawer.draft.proxy : undefined,
      });
      const nextGroups = data.groups ?? [];
      setDrawer((current) => {
        if (!current) return current;
        // 源分组变化后，清掉已不存在分组的目标项，避免保存时被空值拦住。
        const names = new Set(nextGroups.map((group) => group.name));
        return {
          ...current,
          groups: nextGroups,
          draft: {
            ...current.draft,
            merge_into: Object.fromEntries(
              Object.entries(current.draft.merge_into).filter(([name]) => names.has(name)),
            ),
            merge_new: Object.fromEntries(
              Object.entries(current.draft.merge_new).filter(([name]) => names.has(name)),
            ),
          },
        };
      });
      ok(`读到 ${nextGroups.length} 个分组、${data.total} 个频道`);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const runPreview = async () => {
    if (!drawer) return;
    const source = drawer.draft;
    if (!source.url.trim()) {
      err('先填写源地址');
      return;
    }
    setDrawer((current) => (current ? { ...current, busy: true, error: '' } : current));
    try {
      const result = await api<Preview>('POST', '/subs/preview', {
        ...cleanSource(source),
        id: source.id || undefined,
      });
      setDrawer((current) =>
        current
          ? {
              ...current,
              preview: result,
              channels: result.channels ?? current.channels,
              channelTotal: result.channel_total,
              channelTruncated: result.channels_truncated,
              channelWarnings: result.warnings ?? [],
              busy: false,
            }
          : current,
      );
    } catch (error) {
      const text = error instanceof Error ? error.message : String(error);
      setDrawer((current) =>
        current ? { ...current, busy: false, error: text, preview: null } : current,
      );
    }
  };

  const openBrowser = async (refresh = false) => {
    if (!drawer) return;
    if (!refresh && drawer.channels) {
      setDrawer((current) => (current ? { ...current, browserOpen: true } : current));
      return;
    }
    const source = drawer.draft;
    if (!source.url.trim()) {
      err('先填写源地址');
      return;
    }
    setDrawer((current) =>
      current
        ? {
            ...current,
            browserOpen: true,
            channelsBusy: true,
            channelsError: '',
          }
        : current,
    );
    try {
      const result = await api<Preview>('POST', '/subs/preview', {
        ...cleanSource(source),
        id: source.id || undefined,
        want_channels: true,
      });
      const { channels: rows = [], ...summary } = result;
      setDrawer((current) =>
        current
          ? {
              ...current,
              browserOpen: true,
              channelsBusy: false,
              channelsError: '',
              channels: rows,
              channelTotal: result.channel_total,
              channelTruncated: result.channels_truncated,
              channelWarnings: result.warnings ?? [],
              preview: summary,
            }
          : current,
      );
    } catch (error) {
      const text = error instanceof Error ? error.message : String(error);
      setDrawer((current) =>
        current
          ? {
              ...current,
              channelsBusy: false,
              channelsError: text,
            }
          : current,
      );
    }
  };

  const saveSource = async (source: Source, keepContent?: boolean | null, thenSync = false) => {
    const wasSync = source.id
      ? sources.find((item) => item.id === source.id)?.mode === 'sync'
      : false;
    const query =
      keepContent === undefined || keepContent === null
        ? ''
        : `?keep_content=${keepContent ? 1 : 0}`;
    try {
      const payload = cleanSource(source);
      let saved: Source;
      if (!source.id) {
        const result = await api<{ source: Source }>('POST', '/playlist/sources', payload);
        saved = result.source;
      } else {
        const result = await api<{ source: Source }>(
          'PUT',
          `/playlist/sources/${encodeURIComponent(source.id)}${query}`,
          payload,
        );
        saved = result.source;
      }
      ok(source.mode === 'sync' ? '托管源已保存' : '聚合源已保存');
      setDrawer(null);
      setPending(null);
      await load();
      await loadGroups();
      if (thenSync && saved.id && saved.mode === 'sync') {
        await triggerSync(saved.id);
      } else if (!wasSync && saved.id && saved.mode === 'sync' && saved.enabled) {
        // 聚合切托管：立即补一次同步，不等下一个周期。禁用源交给调度器跳过。
        await triggerSync(saved.id);
      }
    } catch (error) {
      if (error instanceof ApiError && error.code === 'content_exists') {
        const channels = statuses[source.id]?.channels ?? 0;
        setDrawer((current) => (current ? { ...current, busy: false } : current));
        setPending({ kind: 'save', source, id: source.id, channels });
        return;
      }
      const text = error instanceof Error ? error.message : String(error);
      setDrawer((current) => (current ? { ...current, busy: false, error: text } : current));
      err(text);
    }
  };

  const submitDrawer = (thenSync: boolean) => {
    if (!drawer) return;
    if (!drawer.draft.name.trim() || !drawer.draft.url.trim()) {
      setDrawer({ ...drawer, error: '名称与地址不能为空' });
      return;
    }
    const badRule = drawer.draft.name_rules.findIndex((rule) => !rule.pattern.trim());
    if (badRule >= 0) {
      setDrawer({
        ...drawer,
        error: `第 ${badRule + 1} 条名称规则的匹配模式不能为空`,
      });
      return;
    }
    if (drawer.draft.mode === 'sync') {
      const badExisting = Object.entries(drawer.draft.merge_into).some(
        ([from, to]) => !from.trim() || !to.trim(),
      );
      if (badExisting) {
        setDrawer({ ...drawer, error: '请为每个「并入已有组」选择目标分组' });
        return;
      }
      const badNew = Object.entries(drawer.draft.merge_new).some(
        ([from, to]) => !from.trim() || !to.trim(),
      );
      if (badNew) {
        setDrawer({ ...drawer, error: '请填写每个「合并到新组」的组名' });
        return;
      }
    }
    setDrawer({ ...drawer, busy: true, error: '' });
    void saveSource(drawer.draft, undefined, thenSync);
  };

  const triggerSync = async (id: string) => {
    try {
      await api('POST', '/subs/sync', { id });
      // 后端已把源加入队列。先本地标记，避免等下一次轮询才显示。
      setStatuses((current) => {
        const status = current[id];
        return status ? { ...current, [id]: { ...status, queued: true } } : current;
      });
      ok('已排入同步队列');
      window.setTimeout(() => void load(), 1200);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** 启用/禁用是独立保存，不触发模式切换的二次确认与自动同步。 */
  const toggleEnabled = async (source: Source) => {
    if (toggling) return;
    setToggling(source.id);
    try {
      const next = { ...source, enabled: !source.enabled };
      await api(
        'PUT',
        `/playlist/sources/${encodeURIComponent(source.id)}`,
        cleanSource(next),
      );
      ok(next.enabled ? '源已启用' : '源已禁用');
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setToggling('');
    }
  };

  const askDelete = async (source: Source) => {
    try {
      await api('DELETE', `/playlist/sources/${encodeURIComponent(source.id)}`);
      ok('源已删除，频道保留为本地频道');
      await load();
    } catch (error) {
      if (error instanceof ApiError && error.code === 'content_exists') {
        setPending({
          kind: 'delete',
          id: source.id,
          name: source.name,
          channels: statuses[source.id]?.channels ?? 0,
        });
        return;
      }
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const resolveDelete = async (toManual: boolean) => {
    if (!pending || pending.kind !== 'delete') return;
    try {
      await api(
        'DELETE',
        `/playlist/sources/${encodeURIComponent(pending.id)}?keep_content=${toManual ? 1 : 0}`,
      );
      ok(toManual ? '源已删除，频道转为本地频道' : '源与频道已删除');
      setPending(null);
      setDrawer(null);
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const existingGroupOptions = useMemo(
    () =>
      allGroups.map((group) => ({
        value: group.id,
        label: `${group.name}（${group.id}）`,
      })),
    [allGroups],
  );

  const totalSyncChannels = sources.reduce(
    (sum, source) =>
      source.mode === 'sync' ? sum + (statuses[source.id]?.channels ?? 0) : sum,
    0,
  );

  // 后端 GroupRules 的可见结果：空映射 + 丢弃 + 无显式目标 → 零频道。
  // 显式目标不受「映射外丢弃」影响，所以存在目标时不再提示零频道。
  const draft = drawer?.draft;
  const draftMapEmpty = draft ? !mapHasKeys(draft.group_map) : true;
  const hasExplicitTargets =
    draft?.mode === 'sync' &&
    (mapHasValues(draft.merge_into) || mapHasValues(draft.merge_new));
  const unlistedDrop = draft !== undefined && unlistedModeOf(draft) === 'drop';
  const showUnlistedGroups =
    draft !== undefined &&
    (groupModeOf(draft) === 'map' || !draftMapEmpty || hasExplicitTargets || unlistedDrop);
  const dropsAllGroups =
    draft !== undefined && unlistedDrop && draftMapEmpty && !hasExplicitTargets;
  const existingName = useCallback(
    (id: string) => allGroups.find((group) => group.id === id)?.name ?? '（目标分组已删除）',
    [allGroups],
  );

  return (
    <>
      <PageHead
        icon="subs"
        title="订阅源"
        sub="聚合源在播放时读取源。托管源把频道保存到本地。"
      >
        <button onClick={() => openSource()} disabled={loading}>
          添加源
        </button>
        <Tip text="聚合：每次播放时读取源。托管：频道保存在本地，可以分组、授权、设置节目单。" />
      </PageHead>

      {loading ? (
        <Loading text="读取订阅源…" />
      ) : (
        <>
      {unauthorizedSync > 0 ? (
        <div className="msg warn">
          有 {unauthorizedSync} 个托管分组还没有授权给普通用户。请到「用户与设备」页勾选。
        </div>
      ) : null}
      {global.sync_total_warn > 0 && totalSyncChannels > global.sync_total_warn ? (
        <div className="msg warn">
          托管频道共 {totalSyncChannels} 条，超过建议上限 {global.sync_total_warn} 条。清单太大时，保存配置会变慢。
        </div>
      ) : null}

      <div className="card">
        <div className="row between">
          <h2>订阅源</h2>
          <span className="muted">{sources.length} 个源</span>
        </div>
        <div className="table-wrap">
          <table className="table source-table">
            <thead>
              <tr>
                <th>启用</th>
                <th>名称</th>
                <th>地址</th>
                <th>模式</th>
                <th className="right">频道 / 分组</th>
                <th>最近同步</th>
                <th>状态</th>
                <th className="right">操作</th>
              </tr>
            </thead>
            <tbody>
              {sources.map((source) => {
                const status = statuses[source.id];
                const view = statusView(status, global.sync_warn_removal_ratio);
                const lastSuccess = status
                  ? status.last_sync || status.last_ok
                  : 0;
                return (
                  <tr key={source.id}>
                    <td>
                      <button
                        className={`chip source-toggle ${source.enabled ? 'on' : 'off'}`}
                        aria-pressed={source.enabled}
                        title={source.enabled ? '当前已启用，点击禁用' : '当前已禁用，点击启用'}
                        disabled={toggling === source.id}
                        onClick={() => void toggleEnabled(source)}
                      >
                        {toggling === source.id
                          ? '保存中…'
                          : source.enabled
                            ? '已启用'
                            : '已禁用'}
                      </button>
                    </td>
                    <td className="source-name">
                      <strong>{source.name || source.id}</strong>
                    </td>
                    <td className="mono" style={{ maxWidth: 320, overflowWrap: 'anywhere' }}>
                      {source.url}
                    </td>
                    <td>{sourceModeBadge(source)}</td>
                    <td className="right">
                      {source.mode === 'sync'
                        ? `${status?.channels ?? 0} / ${status?.groups ?? 0}`
                        : '—'}
                    </td>
                    <td>{when(lastSuccess)}</td>
                    <td>
                      {view ? (
                        <div className="source-status">
                          <HoverTip text={view.hint}>
                            <Badge tone={view.tone}>{view.label}</Badge>
                          </HoverTip>
                          {view.note ? (
                            <span
                              className={`source-status-note ${
                                view.tone === 'danger' ? 'danger-text' : 'muted'
                              }`}
                              title={view.note}
                            >
                              {view.note}
                            </span>
                          ) : null}
                        </div>
                      ) : null}
                    </td>
                    <td className="right source-actions">
                      {source.mode === 'sync' && (
                        <button
                          className="ghost"
                          title="马上同步这个源。已有任务在运行时排队等待"
                          disabled={status?.syncing || status?.queued}
                          onClick={() => void triggerSync(source.id)}
                        >
                          {status?.syncing
                            ? '同步中…'
                            : status?.queued
                              ? '排队中…'
                              : '立即同步'}
                        </button>
                      )}
                      <button className="ghost" onClick={() => openSource(source)}>
                        编辑
                      </button>
                      <button className="chip danger-text" onClick={() => void askDelete(source)}>
                        删除
                      </button>
                    </td>
                  </tr>
                );
              })}
              {sources.length === 0 && (
                <tr>
                  <td colSpan={8} className="muted">
                    暂无订阅源。点右上角「添加源」开始。
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </div>

      <div className="card">
        <div className="row between">
          <h2>全局设置</h2>
          <button onClick={() => void saveGlobal()}>保存全局设置</button>
        </div>
        <div className="form-grid four">
          <label>
            聚合缓存（秒）
            <Tip text="这段时间内重复读取源时，直接使用上次结果。" />
            <NumberBox
              value={global.merge_ttl_secs}
              onChange={(next) =>
                setGlobal({ ...global, merge_ttl_secs: Number(next) || 300 })
              }
            />
          </label>
          <Field label="合并位置" tip="聚合内容放在每个用户订阅的哪一端。">
            <Select
              ariaLabel="合并位置"
              value={global.merge_position}
              options={[
                { value: 'bottom', label: '底部', desc: '放在订阅末尾。' },
                { value: 'top', label: '顶部', desc: '放在订阅开头。' },
              ]}
              onChange={(next) => setGlobal({ ...global, merge_position: next })}
              compact
            />
          </Field>
          <label className="check form-check">
            <input
              type="checkbox"
              checked={global.sync_enabled}
              onChange={(event) =>
                setGlobal({ ...global, sync_enabled: event.target.checked })
              }
            />
            <span>
              自动同步
              <Tip text="关闭后，托管源不会按计划自动同步。你仍可在列表里手动同步。" />
            </span>
          </label>
        </div>
        <div className="form-grid four">
          <Field label="默认调度" tip="新建托管源默认使用的同步时间。">
            <Select
              ariaLabel="默认调度"
              value={global.sync_schedule}
              options={[
                { value: 'interval', label: '按间隔', desc: '每隔一段时间同步一次。' },
                { value: 'daily', label: '每天定时', desc: '每天在固定时间同步一次。' },
              ]}
              onChange={(next) => setGlobal({ ...global, sync_schedule: next })}
              compact
            />
          </Field>
          {global.sync_schedule === 'daily' ? (
            <label>
              默认每天时间
              <Tip text="每天执行同步的时间。" />
              <DateInput
                type="time"
                ariaLabel="默认每天时间"
                value={global.sync_daily_at}
                onChange={(next) => setGlobal({ ...global, sync_daily_at: next })}
              />
            </label>
          ) : (
            <label>
              默认间隔（秒）
              <Tip text="两次同步之间等待的秒数。最短 300 秒。" />
              <NumberBox
                min={300}
                value={global.sync_interval_secs}
                onChange={(next) =>
                  setGlobal({
                    ...global,
                    sync_interval_secs: Number(next) || 21600,
                  })
                }
              />
            </label>
          )}
        </div>
        <div className="form-grid four">
          <label>
            单源频道上限
            <Tip text="一个托管源最多导入多少条频道。填 0 表示不限。" />
            <NumberBox
              min={0}
              value={global.sync_max_channels}
              onChange={(next) =>
                setGlobal({ ...global, sync_max_channels: Number(next) || 0 })
              }
            />
          </label>
          <label>
            总频道提醒上限
            <Tip text="托管频道总数超过这个值时给出提醒。填 0 表示不提醒。" />
            <NumberBox
              min={0}
              value={global.sync_total_warn}
              onChange={(next) =>
                setGlobal({ ...global, sync_total_warn: Number(next) || 0 })
              }
            />
          </label>
          <label>
            同步并发数
            <Tip text="同时抓取多少个托管源。范围 1–16；并发越高，抓取越快，也越占用上游带宽。" />
            <NumberBox
              min={1}
              max={16}
              value={global.sync_concurrency}
              onChange={(next) =>
                setGlobal({ ...global, sync_concurrency: Number(next) || 1 })
              }
            />
          </label>
          <label>
            同步抓取超时
            <Tip text="单个托管源一次抓取的最长等待时间（秒）。范围 1–600。" />
            <NumberBox
              min={1}
              max={600}
              value={global.sync_fetch_timeout_secs}
              onChange={(next) =>
                setGlobal({
                  ...global,
                  sync_fetch_timeout_secs: Number(next) || 25,
                })
              }
            />
          </label>
          <label>
            缩水提醒比例
            <Tip text="一次同步删除的频道超过这个比例时标黄。例如 0.2 表示 20%。" />
            <NumberBox
              min={0}
              max={1}
              step={0.05}
              value={global.sync_warn_removal_ratio}
              onChange={(next) =>
                setGlobal({
                  ...global,
                  sync_warn_removal_ratio: Number(next) || 0,
                })
              }
            />
          </label>
          <label className="check form-check">
            <input
              type="checkbox"
              checked={global.sync_allow_empty}
              onChange={(event) =>
                setGlobal({ ...global, sync_allow_empty: event.target.checked })
              }
            />
            <span>
              允许空清单清空
              <Tip text="开启后，源返回 0 条时会清空本地频道。关闭时保留原频道，只标记待确认。" />
            </span>
          </label>
        </div>
        <MultilineBox
          label="全局排除"
          tip="这些名字不会出现在聚合和同步结果里。每行一条。支持 *（任意长度）和 ?（一个字符）通配符。"
          value={(global.global_exclude ?? []).join('\n')}
          onChange={(text) => setGlobal({ ...global, global_exclude: lines(text) })}
        />
      </div>
        </>
      )}

      {drawer && (
        <Drawer
          title={drawer.isNew ? '添加订阅源' : `编辑：${drawer.draft.name || drawer.draft.id}`}
          onClose={requestCloseDrawer}
          footer={
            <>
              <button className="ghost" disabled={drawer.busy} onClick={requestCloseDrawer}>
                取消
              </button>
              <button
                disabled={drawer.busy || !isDirty(drawer)}
                onClick={() => submitDrawer(false)}
              >
                {drawer.busy ? '保存中…' : '保存'}
              </button>
              {drawer.draft.mode === 'sync' && (
                <button
                  disabled={drawer.busy || !isDirty(drawer)}
                  onClick={() => submitDrawer(true)}
                >
                  保存并开始同步
                </button>
              )}
            </>
          }
        >
          {drawer.error && <p className="msg danger">{drawer.error}</p>}
          <h3>基本</h3>
          <div className="form-grid two">
            <label>
              名称
              <input
                value={drawer.draft.name}
                onChange={(event) => patch({ name: event.target.value })}
              />
            </label>
            <div className="check form-check">
              <Switch
                checked={drawer.draft.enabled}
                onChange={(next) => patch({ enabled: next })}
                label="启用"
              />
              <span>
                {drawer.draft.enabled ? '已启用' : '已禁用'}
                <Tip text="关闭后，这个源不参与聚合，也不自动同步。" />
              </span>
            </div>
          </div>
          <label>
            地址
            <Tip text="M3U 播放列表的地址。支持 http(s) 链接。" />
            <input
              value={drawer.draft.url}
              placeholder="http(s)://…/playlist.m3u"
              onChange={(event) => patch({ url: event.target.value })}
            />
          </label>
          <hr className="divider" />
          <h3>模式</h3>
          <Field
            label="处理方式"
            tip="聚合只转发。托管把频道保存到本地。"
          >
            <Select
              ariaLabel="处理方式"
              value={drawer.draft.mode}
              options={[
                {
                  value: 'sync',
                  label: '托管',
                  desc: '把源里的频道保存到本地。可以改频道名、排序、授权或设置节目单。',
                },
                {
                  value: 'aggregate',
                  label: '聚合',
                  desc: '直接转发源里的频道，不在本地保存。不能改频道名、排序、授权或设置节目单。',
                },
              ]}
              onChange={(next) =>
                patch(
                  // 托管源禁止 passthrough，切换时归一为自动选择。
                  next === 'sync' && drawer.draft.playback_mode === 'passthrough'
                    ? { mode: next, playback_mode: 'auto' }
                    : { mode: next },
                )
              }
            />
          </Field>
          {drawer.draft.mode === 'sync' && (
            <p className="muted">
              托管源会建立本地分组。删除源或改回聚合时，系统会先问你要不要保留内容。
            </p>
          )}
          <hr className="divider" />
          <h3>分组</h3>
          <div className="form-grid">
            <Field
              label="分组方式"
              tip="未单独设置目标的分组使用这条规则。读取分组后，表格里每行的目标优先。"
            >
              <Select
                ariaLabel="分组方式"
                value={drawer.draft.group_mode}
                options={[
                  { value: 'keep', label: '保留原名', desc: '分组名不变。' },
                  { value: 'map', label: '按映射改名', desc: '按下面的改名表更换分组名。' },
                  { value: 'merge', label: '全部并成一组', desc: '所有分组放进同一个分组。' },
                ]}
                onChange={(next) => patch({ group_mode: next })}
                compact
              />
            </Field>
            {drawer.draft.group_mode === 'merge' && (
              <label>
                合并到分组
                <Tip text="未单独设置目标的分组都放进这个分组。请填写分组名。" />
                <input
                  value={drawer.draft.merge_group}
                  placeholder="目标分组名"
                  onChange={(event) => patch({ merge_group: event.target.value })}
                />
              </label>
            )}
            {showUnlistedGroups && (
              <Field
                label="映射外的分组"
                tip="没有写进改名表的分组怎么处理。改名表同时是分组选择集，所以「保留原名」模式下也会生效。"
              >
                <Select
                  ariaLabel="映射外的分组"
                  value={drawer.draft.unlisted_groups}
                  options={[
                    { value: 'drop', label: '丢弃', desc: '不导入这些分组。' },
                    { value: 'keep', label: '保留', desc: '按原样或合并规则导入。' },
                  ]}
                  onChange={(next) => patch({ unlisted_groups: next })}
                  compact
                />
              </Field>
            )}
            {drawer.draft.mode === 'sync' && (
              <label>
                分组名前缀
                <Tip text="加到每个分组名的前面。留空时保留源里的原名。" />
                <input
                  value={drawer.draft.group_prefix}
                  placeholder="留空则保留原名"
                  onChange={(event) => patch({ group_prefix: event.target.value })}
                />
              </label>
            )}
          </div>
          <div className="row">
            <button className="ghost" disabled={drawer.busy} onClick={() => void readGroups()}>
              读取分组
            </button>
            <Tip text="只看源里有哪些分组、各有多少频道。不会修改设置。" />
            {dropsAllGroups && (
              <span className="msg warn">
                分组方式是「按映射改名」，但改名表为空，而且映射外的分组设为「丢弃」。这样不会导入任何频道。请添加映射，或把「映射外的分组」改为「保留」。
              </span>
            )}
          </div>
          {drawer.groups && drawer.groups.length > 0 && (
            <div className="table-wrap">
              <table className="table">
                <thead>
                  <tr>
                    <th>源里的分组</th>
                    <th className="right">频道</th>
                    <th>最终分组</th>
                    <th className="right">操作</th>
                  </tr>
                </thead>
                <tbody>
                  {drawer.groups.map((group) => {
                    const targetMode = targetModeOf(drawer.draft, group.name);
                    const finalName = finalGroupOf(
                      drawer.draft,
                      group.name,
                      existingName,
                      unlistedDrop,
                    );
                    // 前缀只影响新建的同步分组；并入已有组时保留原组名。
                    const prefix =
                      drawer.draft.mode === 'sync' && targetMode !== 'existing'
                        ? drawer.draft.group_prefix.replace(/[\u0000-\u001f\u007f]/g, '')
                        : '';
                    return (
                      <tr key={group.name}>
                        <td>{group.name}</td>
                        <td className="right">{group.count}</td>
                        <td>
                          <div className="final-group">
                            {finalName === null ? (
                              <Badge tone="warn">丢弃</Badge>
                            ) : (
                              <span className={targetMode === 'default' ? 'muted' : undefined}>
                                {prefix}
                                {finalName}
                              </span>
                            )}
                          </div>
                          {drawer.draft.mode === 'sync' && (
                            <div className="target-picker">
                              <Select
                                ariaLabel={`${group.name} 目标方式`}
                                value={targetMode}
                                options={[
                                  {
                                    value: 'default',
                                    label: '按分组方式',
                                    desc: '使用上面的分组规则。',
                                  },
                                  {
                                    value: 'new',
                                    label: '合并到新组',
                                    desc: '输入新组名；同名会合并。',
                                  },
                                  {
                                    value: 'existing',
                                    label: '并入已有组',
                                    desc: '保持该分组的名称与设置。',
                                  },
                                ]}
                                onChange={(next) =>
                                  setTargetMode(
                                    group.name,
                                    next as 'default' | 'new' | 'existing',
                                  )
                                }
                                compact
                              />
                              {targetMode === 'new' && (
                                <input
                                  aria-label={`${group.name} 新组名`}
                                  value={ownValue(drawer.draft.merge_new, group.name)}
                                  placeholder="新组名"
                                  title="多个上游分组使用同一个新组名时会合并到同一个组。"
                                  onChange={(event) => {
                                    patch({
                                      merge_new: {
                                        ...drawer.draft.merge_new,
                                        [group.name]: event.target.value,
                                      },
                                    });
                                  }}
                                />
                              )}
                              {targetMode === 'existing' && (
                                <Select
                                  ariaLabel={`${group.name} 并入分组`}
                                  value={ownValue(drawer.draft.merge_into, group.name)}
                                  placeholder="选择已有分组"
                                  options={[
                                    { value: '', label: '选择已有分组' },
                                    ...existingGroupOptions,
                                  ]}
                                  onChange={(next) => {
                                    patch({
                                      merge_into: {
                                        ...drawer.draft.merge_into,
                                        [group.name]: next,
                                      },
                                    });
                                  }}
                                  compact
                                />
                              )}
                            </div>
                          )}
                        </td>
                        <td className="right">
                          <button
                            className="ghost"
                            title="加入改名表，并切换为「按映射改名」"
                            onClick={() => {
                              // 逐行目标会覆盖改名表。加入改名表时清掉，
                              // 让这一行按映射结果生效。
                              const mergeInto = { ...drawer.draft.merge_into };
                              const mergeNew = { ...drawer.draft.merge_new };
                              delete mergeInto[group.name];
                              delete mergeNew[group.name];
                              patch({
                                group_mode: 'map',
                                merge_into: mergeInto,
                                merge_new: mergeNew,
                                group_map: {
                                  ...drawer.draft.group_map,
                                  [group.name]:
                                    ownValue(drawer.draft.group_map, group.name) ||
                                    group.name,
                                },
                              });
                            }}
                          >
                            加入改名表
                          </button>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
          <MultilineBox
            label="分组改名表"
            tip="每行一条「源里的分组=新分组名」。写入的分组同时成为选择集，映射外的分组按上面的设置处理。"
            value={mapText(drawer.draft.group_map)}
            disabled={groupModeOf(drawer.draft) !== 'map'}
            onChange={(text) => patch({ group_map: parseMap(text) })}
            hint={
              groupModeOf(drawer.draft) !== 'map'
                ? '当前分组方式不使用改名表。点表格里的「加入改名表」会自动切换为「按映射改名」。'
                : undefined
            }
          />
          <div className="form-grid two">
            <MultilineBox
              label="只保留"
              tip="入源过滤：只保留匹配的频道。每行一条。支持 *（任意长度）和 ?（一个字符）。开头可写 group: 匹配分组，id: 匹配 tvg-id，url: 精确匹配地址。不含通配符时按子串匹配。"
              value={drawer.draft.include.join('\n')}
              onChange={(text) => patch({ include: lines(text) })}
            />
            <MultilineBox
              label="排除"
              tip="入源过滤：匹配的频道不进入同步计划，也不参与质量检测。支持 * 与 ? 通配符。在列表里删除托管频道时，会自动写入这里。"
              value={drawer.draft.exclude.join('\n')}
              onChange={(text) => patch({ exclude: lines(text) })}
            />
          </div>

          <hr className="divider" />
          <h3>名称规则</h3>
          <NameRuleEditor
            rules={drawer.draft.name_rules}
            hits={drawer.preview?.counts.rule_hits}
            disabled={drawer.busy}
            onChange={(rules) => patch({ name_rules: rules })}
          />

          <hr className="divider" />
          <h3>输出保留与排除</h3>
          {drawer.preview ? (
            <p className="muted">
              管理集 {drawer.preview.members} · 输出可见 {drawer.preview.visible} · 输出排除{' '}
              {drawer.preview.output_excluded} · 保留救回 {drawer.preview.kept_rescued}
            </p>
          ) : (
            <p className="muted">
              已设置 {Object.keys(drawer.draft.channel_overrides).length} 个频道。打开浏览器可查看全部。
            </p>
          )}
          <div className="row">
            <button
              ref={browserButtonRef}
              className="ghost"
              disabled={drawer.channelsBusy || drawer.busy}
              onClick={() => void openBrowser()}
            >
              浏览频道
            </button>
            <Tip text="读取源频道后可逐条保留或排除。会先抓取一次源。" />
            {drawer.channels && (
              <span className="hint">已读取 {drawer.channels.length} 条频道</span>
            )}
          </div>
          <p className="hint">
            排除只影响播放列表与 EPG；被排除频道仍参与质量检测。保留可越过源级只保留/排除，
            不能越过全局排除与分组丢弃。删除频道请用分组页。
          </p>

          {drawer.draft.mode === 'sync' && (
            <>
              <hr className="divider" />
              <h3>同步</h3>
              <div className="form-grid">
                <Field
                  label="调度"
                  tip="这个源多久同步一次。"
                  hint={drawer.draft.schedule === 'inherit' ? '使用全局设置' : undefined}
                >
                  <Select
                    ariaLabel="调度"
                    value={drawer.draft.schedule}
                    options={[
                      { value: 'inherit', label: '继承全局', desc: '使用全局设置。' },
                      { value: 'interval', label: '按间隔', desc: '每隔一段时间同步。' },
                      { value: 'daily', label: '每天定时', desc: '每天在固定时间同步。' },
                    ]}
                    onChange={(next) => patch({ schedule: next })}
                    compact
                  />
                </Field>
                {drawer.draft.schedule === 'interval' && (
                  <label>
                    间隔（秒）
                    <NumberBox
                      min={0}
                      value={drawer.draft.sync_interval_secs}
                      onChange={(next) =>
                        patch({ sync_interval_secs: Number(next) || 0 })
                      }
                    />
                    <span className="hint">0 表示使用全局值</span>
                  </label>
                )}
                {drawer.draft.schedule === 'daily' && (
                  <label>
                    每天时间
                    <DateInput
                      type="time"
                      ariaLabel="每天时间"
                      value={drawer.draft.sync_daily_at}
                      onChange={(next) => patch({ sync_daily_at: next })}
                    />
                    <span className="hint">留空表示使用全局值</span>
                  </label>
                )}
              </div>
              <div className="form-grid two wide-controls">
                <Field
                  label="新分组与频道默认"
                  tip="用于之后新建的同步分组和新频道。已有频道不受影响。管理员改过的频道模式不会被覆盖。"
                >
                  <Select
                    ariaLabel="新分组与频道默认"
                    value={drawer.draft.playback_mode}
                    options={[
                      { value: 'auto', label: '自动选择', desc: '按源的类型自动选。结果落在 PROXY 或 DASH。' },
                      ...syncModeOptions(),
                    ]}
                    onChange={(next) => patch({ playback_mode: next })}
                    compact
                  />
                </Field>
                <Field
                  label="新分组内容格式"
                  tip="只影响之后新建的同步分组。已有分组沿用分组自己的内容格式。"
                >
                  <Select
                    ariaLabel="新分组内容格式"
                    value={drawer.draft.format}
                    options={[
                      { value: 'auto', label: '自动', desc: '跟随源的类型。' },
                      { value: 'hls', label: 'HLS', desc: 'm3u8 清单。' },
                      { value: 'mpd', label: 'DASH', desc: 'mpd 清单。' },
                    ]}
                    onChange={(next) => patch({ format: next })}
                    compact
                  />
                </Field>
                <Field label="插入位置" tip="这个源的内容放在订阅的哪一端。">
                  <Select
                    ariaLabel="插入位置"
                    value={drawer.draft.position}
                    options={[
                      { value: '', label: '继承全局', desc: '使用全局设置。' },
                      { value: 'top', label: '顶部', desc: '放在订阅开头。' },
                      { value: 'bottom', label: '底部', desc: '放在订阅末尾。' },
                    ]}
                    onChange={(next) => patch({ position: next })}
                    compact
                  />
                </Field>
                <label>
                  单源上限
                  <Tip text="这个源最多导入多少条频道。" />
                  <NumberBox
                    min={0}
                    value={drawer.draft.max_channels}
                    onChange={(next) => patch({ max_channels: Number(next) || 0 })}
                  />
                  <span className="hint">0 表示使用全局值</span>
                </label>
              </div>
              {(() => {
                const saved = sources.find((item) => item.id === drawer.draft.id);
                const count =
                  saved?.mode === 'sync' ? statuses[saved.id]?.backfill_count ?? 0 : 0;
                if (count === 0) {
                  return null;
                }
                return (
                  <div className="row between">
                    <span className="hint">按源默认回填现有频道（{count} 条）</span>
                    <button
                      className="ghost"
                      type="button"
                      onClick={() =>
                        setBackfill({
                          id: drawer.draft.id,
                          count,
                          // 后端按已保存的源配置回填；草稿里未保存的改动不算。
                          mode: saved?.playback_mode ?? drawer.draft.playback_mode,
                        })
                      }
                    >
                      回填
                    </button>
                  </div>
                );
              })()}
              <p className="muted">
                已有分组的工作模式与内容格式在「分组管理」里修改；这里只设置之后新建分组与频道的默认值。
              </p>
            </>
          )}

          <hr className="divider" />
          <h3>高级</h3>
          <MultilineBox
            label="抓取请求头"
            tip="每行一条「名称: 值」。读取播放列表时带上。"
            value={drawer.draft.headers.join('\n')}
            onChange={(text) => patch({ headers: lines(text) })}
          />
          <div className="form-grid two">
            <label>
              代理类型
              <Tip text="读取源时使用的代理协议。一般不用填。" />
              <input
                value={drawer.draft.proxy?.kind ?? ''}
                placeholder="http"
                onChange={(event) =>
                  patch({
                    proxy: proxyDraft(drawer.draft.proxy, { kind: event.target.value }),
                  })
                }
              />
            </label>
            <label>
              代理地址
              <Tip text="代理服务器地址，格式为 host:port。" />
              <input
                value={drawer.draft.proxy?.addr ?? ''}
                placeholder="host:port"
                onChange={(event) =>
                  patch({
                    proxy: proxyDraft(drawer.draft.proxy, { addr: event.target.value }),
                  })
                }
              />
            </label>
          </div>
          <div className="form-grid two">
            <label>
              代理用户名
              <Tip text="代理需要登录时填写。" />
              <input
                value={drawer.draft.proxy?.username ?? ''}
                autoComplete="off"
                onChange={(event) =>
                  patch({
                    proxy: proxyDraft(drawer.draft.proxy, { username: event.target.value }),
                  })
                }
              />
            </label>
            <label>
              代理密码
              <Tip text="代理需要登录时填写。" />
              <input
                type="password"
                value={drawer.draft.proxy?.password ?? ''}
                autoComplete="new-password"
                onChange={(event) =>
                  patch({
                    proxy: proxyDraft(drawer.draft.proxy, { password: event.target.value }),
                  })
                }
              />
            </label>
          </div>

          <hr className="divider" />
          <h3>预检</h3>
          <div className="row">
            <button className="ghost" disabled={drawer.busy} onClick={() => void runPreview()}>
              抓取并预检
            </button>
            <Tip text="先试读一次源，看看规则的效果。不会保存设置。" />
          </div>
          {drawer.preview && (
            <>
              <p className="muted">
                源里共 {drawer.preview.trace.total} 个频道；管理集 {drawer.preview.members}；
                输出可见 {drawer.preview.visible}；输出排除 {drawer.preview.output_excluded}；
                保留救回 {drawer.preview.kept_rescued}。
              </p>
              {drawer.preview.warnings.length > 0 && (
                <div className="preview-warnings">
                  {drawer.preview.warnings.map((warning) => (
                    <p className="msg warn" key={warning}>
                      {warning}
                    </p>
                  ))}
                </div>
              )}
              {drawer.preview.trace.out_groups.length > 0 && (
                <p className="muted">
                  预检分组
                  <Tip text="按上游分组名统计。不含分组前缀与「并入已有组」的目标名；逐行结果看上方表格。" />
                  ：
                  {drawer.preview.trace.out_groups
                    .map((item) => `${item.name} ${item.count}`)
                    .join('、')}
                </p>
              )}
              {drawer.preview.trace.dropped_groups.length > 0 && (
                <p className="muted">
                  丢弃分组：{drawer.preview.trace.dropped_groups.join('、')}
                </p>
              )}
              {drawer.preview.name_sample.length > 0 && (
                <>
                  <h4>名称变化</h4>
                  <div className="table-wrap">
                    <table className="table">
                      <thead>
                        <tr>
                          <th>原名</th>
                          <th>新名</th>
                          <th>规则</th>
                          <th>分组</th>
                        </tr>
                      </thead>
                      <tbody>
                        {drawer.preview.name_sample.map((item, index) => (
                          <tr key={`${item.name}-${index}`}>
                            <td>{item.name}</td>
                            <td>{item.final_name}</td>
                            <td>
                              {item.from_override
                                ? '频道覆盖'
                                : item.rule === null
                                  ? '—'
                                  : `#${item.rule + 1}`}
                            </td>
                            <td>{item.group}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </>
              )}
              {drawer.preview.sync && (
                <div className="row">
                  <Badge tone="ok">新增 {drawer.preview.sync.add}</Badge>
                  <Badge tone="info">更新 {drawer.preview.sync.update}</Badge>
                  <Badge tone="warn">移除 {drawer.preview.sync.remove}</Badge>
                  {drawer.preview.sync.groups_add > 0 && (
                    <Badge tone="ok">新增分组 {drawer.preview.sync.groups_add}</Badge>
                  )}
                  {drawer.preview.sync.groups_rename > 0 && (
                    <Badge tone="info">分组改名 {drawer.preview.sync.groups_rename}</Badge>
                  )}
                  {drawer.preview.sync.groups_remove > 0 && (
                    <Badge tone="warn">移除分组 {drawer.preview.sync.groups_remove}</Badge>
                  )}
                  <Badge tone="muted">重复 {drawer.preview.sync.skipped_duplicates}</Badge>
                  {drawer.preview.sync.guard.over_limit && (
                    <Badge tone="danger">超过单源上限</Badge>
                  )}
                  {drawer.preview.sync.guard.empty && (
                    <Badge tone="warn">空清单会阻止清空</Badge>
                  )}
                </div>
              )}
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
                    {drawer.preview.sample.map((item, index) => (
                      <tr key={`${item.name}-${index}`}>
                        <td>{item.name}</td>
                        <td>{item.group}</td>
                        <td className="mono">{item.tvg_id || '—'}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </>
          )}
        </Drawer>
      )}

      {drawer?.browserOpen && (
        <ChannelBrowser
          title={`频道保留与排除 — ${drawer.draft.name || drawer.draft.id || '新源'}`}
          channels={drawer.channels ?? []}
          total={drawer.channelTotal}
          truncated={drawer.channelTruncated}
          warnings={drawer.channelWarnings}
          overrides={drawer.draft.channel_overrides}
          busy={drawer.channelsBusy}
          error={drawer.channelsError}
          onChange={(next) => patch({ channel_overrides: next }, true)}
          onRefresh={() => void openBrowser(true)}
          onClose={() => {
            setDrawer((current) => (current ? { ...current, browserOpen: false } : current));
            requestAnimationFrame(() => browserButtonRef.current?.focus({ preventScroll: true }));
          }}
        />
      )}

      {confirmClose && (
        <Confirm
          title="放弃未保存的修改？"
          text="关闭抽屉后，本次修改不会保存。"
          confirmText="放弃修改"
          tone="primary"
          onCancel={() => setConfirmClose(false)}
          onConfirm={() => {
            setConfirmClose(false);
            setDrawer(null);
          }}
        />
      )}

      {pending && (
        <Modal
          title="这个源已有内容"
          onClose={() => setPending(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setPending(null)}>
                取消
              </button>
              <button
                className="ghost"
                onClick={() => {
                  if (pending.kind === 'delete') void resolveDelete(true);
                  else void saveSource(pending.source, true, false);
                }}
              >
                保留为本地频道
              </button>
              <button
                onClick={() => {
                  if (pending.kind === 'delete') void resolveDelete(false);
                  else void saveSource(pending.source, false, false);
                }}
              >
                一并删除
              </button>
            </>
          }
        >
          <p>
            {pending.kind === 'delete'
              ? `「${pending.name}」已有 ${pending.channels} 个频道。`
              : `「${pending.source.name}」已有 ${pending.channels} 个频道。切换为聚合后，这些频道不再跟随源。`}
          </p>
          <p className="muted">保留为本地频道：频道和分组都保留，只是不再跟随源。</p>
          <p className="muted">一并删除：删除这个源创建的分组和频道。</p>
        </Modal>
      )}

      {backfill && (
        <Confirm
          title="按源默认回填工作模式"
          text={`将把 ${backfill.count} 个未设置模式的同步频道改为「${backfillModeText(
            backfill.mode,
          )}」。管理员手动设置过的频道不变。`}
          confirmText="回填"
          tone="primary"
          busy={backfillBusy}
          onCancel={() => setBackfill(null)}
          onConfirm={() => void runBackfill()}
        />
      )}

      {node}
    </>
  );
}
