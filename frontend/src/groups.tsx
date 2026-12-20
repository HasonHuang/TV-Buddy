/** 分组与频道管理。
 *
 * 版式基准：`docs/design/reference/img/p02-groups.png`（列表）、
 * `m01-group-edit.png` 与 `m02-channel-edit.png`（弹窗）。
 *
 * 频道上的 `tvg_id` / `tvg_name` / `logo` 和 `resolver_*` 都存在配置的
 * 未知字段里（`Channel.extra`），后端已经消费它们，所以这里直接读写同名键。
 */

import { type DragEvent, useCallback, useEffect, useMemo, useRef, useState } from 'react';

import {
  type QualityEffective,
  type QualityOverrideLike,
  type QualityResult,
  api,
  copyText,
  fetchQualityEffective,
  fetchQualityExemptions,
  fetchQualityResults,
  fetchQualityStatus,
  putConfig,
  runQuality,
} from './api';
import { headersToText, parseHeaders } from './headers';
import { Icon } from './icons';
import { channelModeOptions, modeCode, modeOptions, modeTip } from './modes';
import { QualityBadges, qualityCounts } from './quality';
import { BypassCacheOption, manualRunMessage } from './quality-manual';
import { qualityModeOf, qualityWithEnabled, type QualityMode } from './quality-override';
import { ScriptManagerModal } from './scripts';
import { SortViewDialog } from './sort-view';
import { activeView, projectChannels, summarizeView } from './sortViewCore.js';
import {
  Badge,
  Card,
  Confirm,
  Empty,
  Field,
  HoverTip,
  Loading,
  Modal,
  NumberBox,
  PageHead,
  QualityChoice,
  Select,
  Switch,
  useToast,
} from './ui';

export type Channel = {
  id: string;
  name: string;
  url: string;
  /** 频道级工作模式；缺省继承分组。 */
  mode?: string;
  /** `sync:auto`、`sync:<模式>` 或 `manual`。 */
  mode_source?: string;
  /** 来源订阅源 id；空表示本地频道。 */
  source_id?: string;
  source_key?: string;
  /** 跟随来源字段。缺失按 true 处理。 */
  sync_follow?: boolean;
  /** 上游原名。排序视图按当前显示名匹配，不直接使用它。 */
  source_name?: string;
  /** 本地回看（`常驻` 徽章的来源）。 */
  livestream?: boolean;
  /** 手工频道失败隐藏；缺省继承分组。关闭即免检。 */
  offline_on_fail?: boolean;
  /** 质量检测覆盖。`enabled` 为 `false` 时免检。 */
  quality?: QualityOverrideLike | null;
  /** DASH 轨道选择；空数组 = 全轨道（`全轨道` 徽章的来源）。 */
  selected_tracks?: string[];
  [key: string]: unknown;
};

export type SortViewItem = {
  key: string;
  name: string;
  /** `top`（默认）或 `bottom`。 */
  zone?: string;
};

export type SortView = {
  items?: SortViewItem[];
};

export type Group = {
  id: string;
  name: string;
  mode: string;
  access: string;
  format: string;
  /** `manual` 或 `sync`。 */
  origin?: string;
  source_id?: string;
  source_group?: string;
  /** 分组级「手工频道失败隐藏」。频道可单独覆盖。关闭即免检。 */
  offline_on_fail?: boolean;
  /** 质量检测覆盖。`enabled` 为 `false` 时免检。 */
  quality?: QualityOverrideLike | null;
  channels?: Channel[];
  /** 排序视图。只保存名称项与区，不改变基础频道顺序。 */
  sort_view?: SortView | null;
  [key: string]: unknown;
};

/** `/api/panel/health` 的单频道条目。 */
export type HealthEntry = {
  checked_at: number;
  consecutive_fails: number;
  error: string | null;
  http_status: number | null;
  latency_ms: number | null;
  ok: boolean;
};

const ACCESS: { value: string; label: string; desc: string }[] = [
  { value: 'public', label: '公开', desc: '正常出现在订阅里。' },
  { value: 'archived', label: '归档', desc: '停播：不出现在订阅里，也不能播放。' },
];

const FORMATS: { value: string; label: string; desc: string }[] = [
  { value: 'hls', label: 'HLS', desc: '下发 m3u8 清单。' },
  { value: 'mpd', label: 'DASH', desc: '下发 mpd 清单。' },
];

/** 频道跟随源的规则说明。徽章与编辑表单共用。 */
const FOLLOW_HINT =
  '每次同步会用来源里的名称、地址和台标覆盖这个频道。手动改过这些字段后，频道停止跟随，之后的同步不再覆盖。';
const FIXED_HINT = '已停止跟随。同步不改名称、地址和台标。来源删除这个频道时，也会保留。';

/** 分组标题栏里的控件。点击这些控件不切换折叠。
 *
 * `.ops` 整块算控件：按钮密集，点偏到间隙不应折叠分组。
 */
const GROUP_HEAD_CONTROLS = 'button, input, select, textarea, a, .grip, .hover-tip, .ops';

/** 频道行里的操作控件。点击这些控件不切换选中。 */
const CHANNEL_ROW_CONTROLS = 'button, input, select, textarea, a, .grip';

/** 事件起点或终点落在控件上时返回 true。 */
function hitsControl(node: EventTarget | null): boolean {
  return node instanceof Element && node.closest(GROUP_HEAD_CONTROLS) !== null;
}

function hitsChannelControl(node: EventTarget | null): boolean {
  return node instanceof Element && node.closest(CHANNEL_ROW_CONTROLS) !== null;
}

/** 本页记住的已展开分组。只影响显示，不写回配置。 */
const GROUP_EXPANDED_KEY = 'tv_buddy_groups_expanded';

function readExpandedGroups(): string[] {
  try {
    const raw = localStorage.getItem(GROUP_EXPANDED_KEY);
    if (raw === null) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return Array.from(
      new Set(parsed.filter((item): item is string => typeof item === 'string')),
    );
  } catch {
    return [];
  }
}

/** 拖动落点：目标元素与插入方位。`after` 为真表示插到目标后面。 */
type DropMark = { el: HTMLElement; after: boolean };

/** 直接切换落点样式，避免拖动经过每一行都触发 React 重渲染。 */
function markDrop(ref: { current: DropMark | null }, el: HTMLElement | null, after = false) {
  const prev = ref.current;
  if (prev?.el === el && prev.after === after) return;
  if (prev) prev.el.classList.remove('drop-before', 'drop-after');
  ref.current = el ? { el, after } : null;
  if (el) el.classList.add(after ? 'drop-after' : 'drop-before');
}

/** 光标在元素竖向中线之后时返回 true，用于决定插到目标前还是后。 */
function afterMidpoint(event: DragEvent<HTMLElement>): boolean {
  const rect = event.currentTarget.getBoundingClientRect();
  return event.clientY > rect.top + rect.height / 2;
}

/**
 * 拖动影像：一条紧凑的标题条，光标落在影像中间。
 *
 * 默认影像只有把手，且锚在光标左上角，看不出在拖哪一项。
 * 影像由浏览器截取，追加后下一轮事件循环即可移除。
 */
function dragGhost(event: DragEvent<HTMLElement>, name: string, note: string) {
  const ghost = document.createElement('div');
  ghost.className = 'drag-ghost';
  const title = document.createElement('span');
  title.className = 'drag-ghost-name';
  title.textContent = name;
  ghost.append(title);
  const tag = document.createElement('span');
  tag.className = 'drag-ghost-note';
  tag.textContent = note;
  ghost.append(tag);
  document.body.append(ghost);
  const rect = ghost.getBoundingClientRect();
  event.dataTransfer.setDragImage(ghost, rect.width / 2, rect.height / 2);
  window.setTimeout(() => ghost.remove(), 0);
}

/** 播放地址后缀由分组格式决定（S-URL-03）。 */
function entryExt(group: Group): string {
  return group.format === 'mpd' ? 'mpd' : 'm3u8';
}

function entryUrl(group: Group, channel: Channel): string {
  return `${location.origin}/api/play/${group.id}/${channel.id}.${entryExt(group)}`;
}

/**
 * 播放地址。附上当前账号的播放凭证。
 *
 * 与订阅里的地址同规则（`src/playlist.rs::entry_url`）。
 */
function playUrl(group: Group, channel: Channel, token: string): string {
  if (token === '') return entryUrl(group, channel);
  return `${location.origin}/api/play/token/${encodeURIComponent(token)}/${group.id}/${channel.id}.${entryExt(group)}`;
}

/** 读频道配置里的字符串字段；空串按未设置处理。 */
function text(channel: Channel, key: string): string {
  const value = channel[key];
  return typeof value === 'string' ? value : '';
}

type ProxyForm = { kind: string; addr: string; user: string; pass: string };
type GroupForm = {
  id: string;
  name: string;
  mode: string;
  access: string;
  format: string;
  headers: string;
  proxy: ProxyForm;
  offlineOnFail: boolean;
  /** 质量三态；`''` = 继承。 */
  qualityMode: QualityMode;
  /** 保留阈值与未知键；保存时只改 `enabled`。 */
  quality: QualityOverrideLike | null;
};
type ChannelForm = {
  id: string;
  name: string;
  url: string;
  logo: string;
  tvgId: string;
  tvgName: string;
  /** `''` = 跟随分组；其余是显式模式。 */
  mode: string;
  /** 打开弹窗时的模式。用来判断用户是否显式修改。 */
  originalMode: string;
  /** 当前值来自订阅源默认。 */
  modeFromSource: boolean;
  /** `static` = 直接用 URL；`script` = 交给解析脚本。 */
  upstream: 'static' | 'script';
  script: string;
  scriptArg: string;
  scriptTtl: string;
  livestream: boolean;
  timeshiftHours: string;
  timeshiftMaxGb: string;
  /** `''` = 跟随分组；`on` / `off` = 显式覆盖。 */
  offlineOnFail: '' | 'on' | 'off';
  /** 质量三态；`''` = 继承。 */
  qualityMode: QualityMode;
  /** 保留阈值与未知键；保存时只改 `enabled`。 */
  quality: QualityOverrideLike | null;
  headers: string;
  proxy: ProxyForm;
  /** 来源源 id；空表示本地频道。 */
  sourceId: string;
  syncFollow: boolean;
  /** 打开弹窗时的跟随状态。用来判断用户是否显式切换。 */
  originalFollow: boolean;
};

/**
 * 预取覆盖的三态（`PrefetchOverrideCfg` 全是 `Option`）。
 *
 * - `''` 跟随全局：整个覆盖清空；
 * - `'inherit'` 只覆盖数量/并发，开关仍取全局值；
 * - `'on'` / `'off'` 显式开或关。
 */
type PrefetchForm = {
  state: '' | 'inherit' | 'on' | 'off';
  limit: string;
  concurrency: string;
};

const PREFETCH_OPTIONS: { value: PrefetchForm['state']; label: string; desc: string }[] = [
  { value: '', label: '跟随全局', desc: '使用上一级的预取设置。' },
  { value: 'inherit', label: '只覆盖数量与并发', desc: '开关仍跟随上一级。' },
  { value: 'on', label: '开启预取', desc: '为这个分组开启预取。' },
  { value: 'off', label: '关闭预取', desc: '为这个分组关闭预取。' },
];

const OFFLINE_OPTIONS: { value: ChannelForm['offlineOnFail']; label: string; desc: string }[] = [
  { value: '', label: '跟随分组', desc: '使用分组里的手工频道失败处理。' },
  { value: 'off', label: '保留（不检测）', desc: '本频道不参与质量检测，也不会因质量失败隐藏。' },
  { value: 'on', label: '隐藏', desc: '质量失败时只从订阅隐藏，不删除频道。' },
];

/** 免检来源层的展示名。未知值原样显示。 */
function exemptLayerLabel(layer: string): string {
  switch (layer) {
    case 'channel':
      return '频道';
    case 'source_channel':
      return '源频道';
    case 'group':
      return '分组';
    case 'source_group':
      return '源分组';
    case 'source':
      return '源';
    case 'manual_offline':
      return '手工频道失败隐藏已关闭';
    default:
      return layer;
  }
}

type ProbeStatus = {
  tone: 'ok' | 'err' | 'muted';
  dot: '' | 'ok' | 'err';
  tip: string;
};

/** 频道行只显示一个圆点，颜色表示一条生效的检测状态。 */
function channelProbeStatus(
  exemptLayer: string | undefined,
  qualityEnabled: boolean | null,
  result: QualityResult | undefined,
  healthEnabled: boolean,
  health: HealthEntry | undefined,
  offline: boolean,
): ProbeStatus {
  if (exemptLayer) {
    return {
      tone: 'muted',
      dot: '',
      tip: `免检频道不探测、不移出、不下线（来源：${exemptLayerLabel(exemptLayer)}）。`,
    };
  }
  const fromQuality = (item: QualityResult): ProbeStatus => {
    const hidden = item.hidden === true || item.action === 'hidden';
    const text = hidden ? '已隐藏' : item.ok ? '正常' : '异常';
    const tone = hidden || !item.ok ? 'err' : 'ok';
    return { tone, dot: tone, tip: `质量检测：${text}。` };
  };
  const fromHealth = (item: HealthEntry): ProbeStatus => {
    if (offline) {
      return {
        tone: 'err',
        dot: 'err',
        tip: '健康探测失败，已从订阅清单移除。',
      };
    }
    if (item.ok) {
      const latency = item.latency_ms ? ` · ${item.latency_ms}ms` : '';
      return { tone: 'ok', dot: 'ok', tip: `健康探测成功${latency}。` };
    }
    const error = item.error ? `：${item.error}` : '';
    return { tone: 'err', dot: 'err', tip: `健康探测失败${error}。` };
  };
  if (qualityEnabled === true) {
    return result
      ? fromQuality(result)
      : { tone: 'muted', dot: '', tip: '质量检测已开启；还没有本频道结果。' };
  }
  if (qualityEnabled === false) {
    if (!healthEnabled) {
      return { tone: 'muted', dot: '', tip: '健康探测已关闭。' };
    }
    return health
      ? fromHealth(health)
      : { tone: 'muted', dot: '', tip: '健康探测还没有结果。' };
  }
  if (result) return fromQuality(result);
  if (healthEnabled && health) return fromHealth(health);
  return { tone: 'muted', dot: '', tip: '还没有检测结果。' };
}

/** 阈值来源层。 */
function sourceLayerLabel(layer: string): string {
  switch (layer) {
    case 'channel':
      return '频道';
    case 'group':
      return '分组';
    case 'source':
      return '源';
    case 'global':
      return '全局';
    default:
      return layer;
  }
}

type EffectiveState = {
  key: string;
  loading: boolean;
  error: boolean;
  data: QualityEffective | null;
};

/** 频道弹窗的当前生效文案。 */
function channelQualitySummary(
  isNew: boolean,
  mode: QualityMode,
  effective: EffectiveState | null,
  manualOffline: '' | 'on' | 'off',
): string {
  if (isNew) {
    if (manualOffline === 'off') return '新建频道：保存后免检，不参与质量检测。';
    if (mode === 'off') return '新建频道：保存后设为免检。';
    if (mode === 'on') return '新建频道：保存后必检。';
    return '新建频道：保存后按继承计算。';
  }
  if (manualOffline === 'off') {
    return '失败隐藏已关闭：本频道按硬免检处理，不探测，也不因质量失败隐藏。';
  }
  if (mode === 'off') return '当前：免检（来源：频道）。';
  if (mode === 'on') return '当前：必检（来源：频道）。';
  if (effective?.loading) return '正在读取生效设置…';
  if (effective?.error) return '生效设置读取失败，显示本层设置。';
  const data = effective?.data;
  if (data) {
    if (data.exempt) {
      return `当前：免检（来源：${exemptLayerLabel(data.exempt_layer ?? '')}）。`;
    }
    return `当前：必检（来源：${sourceLayerLabel(data.source_layer)}）。`;
  }
  return '当前：继承上层设置。';
}

/** 频道弹窗标题旁的生效徽章。读不到生效值时返回 `null`。 */
function channelEffectiveMode(
  isNew: boolean,
  mode: QualityMode,
  effective: EffectiveState | null,
  manualOffline: '' | 'on' | 'off',
): QualityMode | null {
  if (isNew) return mode === '' ? null : mode;
  if (manualOffline === 'off') return 'off';
  if (mode !== '') return mode;
  if (!effective || effective.loading || effective.error) return null;
  const data = effective.data;
  if (!data) return null;
  return data.exempt ? 'off' : 'on';
}

function emptyProxy(): ProxyForm {
  return { kind: 'http', addr: '', user: '', pass: '' };
}

function emptyPrefetch(): PrefetchForm {
  return { state: '', limit: '', concurrency: '' };
}

function proxyForm(raw: unknown): ProxyForm {
  if (!raw || typeof raw !== 'object') return emptyProxy();
  const value = raw as { kind?: string; addr?: string; username?: string; password?: string };
  return {
    kind: value.kind || 'http',
    addr: value.addr ?? '',
    user: value.username ?? '',
    pass: value.password ?? '',
  };
}

/** 表单 → `proxy` 字段；地址为空表示清空。 */
function proxyPayload(form: ProxyForm): Record<string, unknown> | null {
  if (form.addr.trim() === '') return null;
  return {
    kind: form.kind || 'http',
    addr: form.addr.trim(),
    username: form.user.trim() === '' ? undefined : form.user,
    password: form.pass.trim() === '' ? undefined : form.pass,
  };
}

/** 表单 → 后端 `prefetch` 字段；`null` 表示清空覆盖。 */
function prefetchPayload(form: PrefetchForm): Record<string, unknown> | null {
  if (form.state === '') return null;
  const payload: Record<string, unknown> = {};
  if (form.state !== 'inherit') payload.enabled = form.state === 'on';
  const limit = form.limit.trim();
  if (limit !== '') payload.prefetch_limit = Number(limit);
  const concurrency = form.concurrency.trim();
  if (concurrency !== '') payload.concurrency = Number(concurrency);
  return payload;
}

/** 后端 `prefetch` 字段 → 表单。 */
function prefetchForm(raw: unknown): PrefetchForm {
  if (!raw || typeof raw !== 'object') return emptyPrefetch();
  const value = raw as { enabled?: boolean; prefetch_limit?: number; concurrency?: number };
  const state: PrefetchForm['state'] =
    value.enabled === true ? 'on' : value.enabled === false ? 'off' : 'inherit';
  return {
    state,
    limit: value.prefetch_limit === undefined ? '' : String(value.prefetch_limit),
    concurrency: value.concurrency === undefined ? '' : String(value.concurrency),
  };
}

/** 列表里的预取标记；没有覆盖时不显示。 */
function PrefetchBadge({ raw }: { raw: unknown }) {
  if (!raw || typeof raw !== 'object') return null;
  const form = prefetchForm(raw);
  const label =
    form.state === 'off'
      ? '预取关闭'
      : form.state === 'on'
        ? '预取开启'
        : `预取 ${form.limit || '—'} 片 / ${form.concurrency || '—'} 并发`;
  return <Badge tone={form.state === 'off' ? 'warn' : 'muted'}>{label}</Badge>;
}

/** 网络配置区：代理 + 请求头 + 预取覆盖。三处共用。 */
function NetworkBlock({
  proxy,
  onProxy,
  headers,
  onHeaders,
  prefetch,
  onPrefetch,
  summary,
}: {
  proxy: ProxyForm;
  onProxy: (next: ProxyForm) => void;
  headers: string;
  onHeaders: (next: string) => void;
  prefetch: PrefetchForm;
  onPrefetch: (next: PrefetchForm) => void;
  summary: string;
}) {
  const numeric = prefetch.state !== '';
  return (
    <details className="block">
      <summary>
        <Icon name="settings" size={13} />
        {summary}
      </summary>
      <div className="fields">
        <Field label="代理类型" tip="读取频道时使用的代理协议。代理地址留空时不启用代理。">
          <Select
            ariaLabel="代理类型"
            value={proxy.kind}
            options={[
              { value: 'http', label: 'HTTP', desc: '普通 HTTP 代理。' },
              { value: 'https', label: 'HTTPS', desc: '加密的 HTTP 代理。' },
              { value: 'socks5', label: 'SOCKS5', desc: 'SOCKS5 代理。' },
            ]}
            onChange={(next) => onProxy({ ...proxy, kind: next })}
            compact
          />
        </Field>
        <Field label="代理地址" tip="读取频道时经过的代理。留空表示直接连接。">
          <input
            placeholder="127.0.0.1:8080，留空表示不用"
            value={proxy.addr}
            onChange={(e) => onProxy({ ...proxy, addr: e.target.value })}
          />
        </Field>
        <Field label="代理用户名" tip="代理需要认证时使用。">
          <input
            value={proxy.user}
            autoComplete="off"
            onChange={(e) => onProxy({ ...proxy, user: e.target.value })}
          />
        </Field>
        <Field label="代理密码" tip="代理需要认证时使用。密码只保存在本地数据库。">
          <input
            type="password"
            autoComplete="new-password"
            value={proxy.pass}
            onChange={(e) => onProxy({ ...proxy, pass: e.target.value })}
          />
        </Field>
      </div>
      <Field
        label="请求头"
        tip="读取频道时附加的请求头。源需要额外的身份信息时填写。"
        hint="每行一条，格式为「名称: 值」。留空表示不加。"
      >
        <textarea
          rows={3}
          placeholder="User-Agent: VLC/3.0"
          value={headers}
          onChange={(e) => onHeaders(e.target.value)}
        />
      </Field>
      <Field
        label="预取覆盖"
        tip="覆盖上一级的分组或全局预取设置。留空表示跟随上一级。"
        hint="数值留空表示不覆盖。"
      >
        <Select
          ariaLabel="预取覆盖"
          value={prefetch.state}
          options={PREFETCH_OPTIONS}
          onChange={(next) =>
            onPrefetch({ ...prefetch, state: next as PrefetchForm['state'] })
          }
          width={190}
        />
      </Field>
      {numeric && (
        <div className="fields">
          <Field label="单次上限（0 = 不限）" tip="每个清单最多预取的切片数。0 表示抓满清单窗口。">
            <NumberBox
              min={0}
              value={prefetch.limit}
              placeholder="留空不覆盖"
              onChange={(next) => onPrefetch({ ...prefetch, limit: next })}
            />
          </Field>
          <Field label="并发数（1-32）" tip="同时发出的预取请求数。过高会挤占带宽。">
            <NumberBox
              min={1}
              max={32}
              value={prefetch.concurrency}
              placeholder="留空不覆盖"
              onChange={(next) => onPrefetch({ ...prefetch, concurrency: next })}
            />
          </Field>
        </div>
      )}
    </details>
  );
}

export function GroupsPage({
  onDirtyChange,
}: {
  onDirtyChange?: (dirty: boolean) => void;
} = {}) {
  const { node, ok, err } = useToast();
  const [groups, setGroups] = useState<Group[]>([]);
  /** 首次加载。已有数据后的刷新沿用列表，不切回加载占位。 */
  const [loading, setLoading] = useState(true);
  /** 页头刷新按钮的忙态。 */
  const [refreshing, setRefreshing] = useState(false);
  /** 频道关键字：匹配频道 ID、名称与源地址。 */
  const [keyword, setKeyword] = useState('');
  /** 分组筛选：分组 id；空串表示全部分组。 */
  const [groupFilter, setGroupFilter] = useState('');
  /** 访问范围筛选：`public`、`archived`；空串表示全部。 */
  const [accessFilter, setAccessFilter] = useState('');
  const [groupForm, setGroupForm] = useState<{
    form: GroupForm;
    prefetch: PrefetchForm;
    isNew: boolean;
  } | null>(null);
  const [channelForm, setChannelForm] = useState<{
    gid: string;
    form: ChannelForm;
    prefetch: PrefetchForm;
    isNew: boolean;
  } | null>(null);
  const [sortViewGroup, setSortViewGroup] = useState<Group | null>(null);
  const [confirmBatch, setConfirmBatch] = useState(false);
  const [removing, setRemoving] = useState<
    {
      kind: 'group' | 'channel';
      gid: string;
      cid?: string;
      label: string;
      synced?: boolean;
    } | null
  >(null);
  const [importing, setImporting] = useState<{ kind: 'json' | 'm3u'; force: boolean } | null>(null);
  const [importText, setImportText] = useState('');
  const [m3uMode, setM3uMode] = useState<'append' | 'merge' | 'replace'>('append');
  const [health, setHealth] = useState<Record<string, HealthEntry>>({});
  /** `[health].enabled`。关闭时不按探测结果下线。 */
  const [healthEnabled, setHealthEnabled] = useState(true);
  /** 全局质量检测开关。`null` = 读取中或读取失败。 */
  const [qualityEnabled, setQualityEnabled] = useState<boolean | null>(null);
  /** 质量结果，键为 `gid/cid`。读取失败时保持空，不影响分组页。 */
  const [quality, setQuality] = useState<Record<string, QualityResult>>({});
  /** 最近一次质量任务 ID，用于标记「上次结果」。 */
  const [qualityLastRunId, setQualityLastRunId] = useState('');
  /** 正在发起单频道质量校验的 `gid/cid`。 */
  const [checkingQuality, setCheckingQuality] = useState('');
  const [qualityIgnoreCache, setQualityIgnoreCache] = useState(true);
  const [qualityConfirm, setQualityConfirm] = useState<{
    gid: string;
    cid: string;
    label: string;
    /** 打开确认框时读取的全局质量开关；`null` = 读取失败。 */
    measureOnly: boolean | null;
  } | null>(null);
  /** 免检频道：`gid/cid` → 免检来源层。读取失败时保留上次成功数据。 */
  const [exemptions, setExemptions] = useState<Record<string, string>>({});
  const [exemptionsReady, setExemptionsReady] = useState(false);
  /** 弹窗里的生效设置。`key` 用于丢弃过期响应。 */
  const [effective, setEffective] = useState<{
    key: string;
    loading: boolean;
    error: boolean;
    data: QualityEffective | null;
  } | null>(null);
  const effectiveSeq = useRef(0);
  /** 质量开关请求序号。丢弃过期响应。 */
  const statusSeq = useRef(0);
  const [tracks, setTracks] = useState<{ gid: string; cid: string; body: string } | null>(null);
  /** 多选：批量删除与批量导出。 */
  const [multi, setMulti] = useState(false);
  const [selected, setSelected] = useState<string[]>([]);
  /** 选中的频道。分组单独记录，删除时再合并。 */
  const [selectedChannels, setSelectedChannels] = useState<{ gid: string; cid: string }[]>([]);
  /** 已展开的分组 id。默认空数组＝全部分组收起，不写回配置。 */
  const [expanded, setExpanded] = useState<string[]>(readExpandedGroups);
  /** 搜索期间临时收起的分组。不持久化。 */
  const [searchCollapsed, setSearchCollapsed] = useState<string[]>([]);
  /** 搜索是否生效。 */
  const searchActive = keyword.trim() !== '';
  const isExpanded = (gid: string) =>
    searchActive ? !searchCollapsed.includes(gid) : expanded.includes(gid);
  /** 正在拖动的分组 id。为空表示没有拖动。 */
  const [dragging, setDragging] = useState('');
  /** 正在拖动的频道。只允许在同一分组内排序。 */
  const [draggingChannel, setDraggingChannel] = useState<{ gid: string; cid: string } | null>(
    null,
  );
  /** 拖动落点的 DOM 引用。直接用 class 画插入线，不走 state。 */
  const groupDropRef = useRef<DropMark | null>(null);
  const channelDropRef = useRef<DropMark | null>(null);
  /** 标题栏按下时的元素。按下与松开不在同一元素时，click 落在共同祖先上。 */
  const headPress = useRef<EventTarget | null>(null);
  /** 解析脚本列表；打开频道弹窗时按需加载。 */
  const [scripts, setScripts] = useState<string[]>([]);
  /** 解析脚本管理弹窗。从频道表单打开，不离开当前编辑。 */
  const [scriptManagerOpen, setScriptManagerOpen] = useState(false);
  /** 当前账号的播放凭证。复制播放地址时附上，否则在开启凭证校验时是死链。 */
  const [playToken, setPlayToken] = useState('');
  /** 来源 id → 源名称。分组与频道徽章用。 */
  const [sourceNames, setSourceNames] = useState<Record<string, string>>({});

  useEffect(() => {
    // 新关键字重新展开命中的分组，只清临时状态，不动持久化状态。
    setSearchCollapsed((current) => (current.length > 0 ? [] : current));
  }, [keyword]);

  // 展开状态只影响本页显示，按浏览器记住。
  useEffect(() => {
    try {
      localStorage.setItem(GROUP_EXPANDED_KEY, JSON.stringify(expanded));
    } catch {
      // 隐私模式禁用存储。本次会话仍然生效。
    }
  }, [expanded]);

  // 分组被删除后，清掉失效的分组筛选。
  useEffect(() => {
    if (groupFilter !== '' && !groups.some((group) => group.id === groupFilter)) {
      setGroupFilter('');
    }
  }, [groups, groupFilter]);

  // 选中具体分组时展开它，保证筛选后能看到频道。
  useEffect(() => {
    if (groupFilter === '') return;
    setExpanded((current) =>
      current.includes(groupFilter) ? current : [...current, groupFilter],
    );
  }, [groupFilter]);

  useEffect(() => {
    void api<{ token?: string }>('GET', '/me')
      .then((body) => setPlayToken(body.token ?? ''))
      .catch(() => setPlayToken(''));
  }, []);

  const load = useCallback(async (silent = false): Promise<boolean> => {
    try {
      const list = await api<Group[]>('GET', '/groups/export');
      setGroups(list);
      // 只保留仍存在的分组 id。加载失败时不清理，避免误删记忆。
      const live = new Set(list.map((group) => group.id));
      const keepLive = (current: string[]) => {
        const next = current.filter((id) => live.has(id));
        return next.length === current.length ? current : next;
      };
      setExpanded(keepLive);
      setSearchCollapsed(keepLive);
      // 逐频道探测结果；未启用探测时为空对象。
      const body = await api<{ enabled?: boolean; entries?: Record<string, HealthEntry> }>(
        'GET',
        '/health',
      );
      setHealthEnabled(body.enabled !== false);
      setHealth(body.entries ?? {});
      const playlist = await api<{ sources?: { id: string; name: string }[] }>(
        'GET',
        '/playlist',
      ).catch(() => ({ sources: [] }));
      setSourceNames(
        Object.fromEntries(
          (playlist.sources ?? []).map((source) => [source.id, source.name || source.id]),
        ),
      );
      return true;
    } catch (error) {
      if (!silent) err(error instanceof Error ? error.message : String(error));
      return false;
    } finally {
      setLoading(false);
    }
  }, [err]);

  useEffect(() => {
    void load();
  }, [load]);

  /** 页头刷新：重读列表、探测与来源，并更新质量徽章。 */
  const refresh = async () => {
    setRefreshing(true);
    try {
      await load();
      window.dispatchEvent(new Event('tv-buddy:quality-changed'));
    } finally {
      setRefreshing(false);
    }
  };

  // 质量结果单独读取。接口关闭或失败时不提示，分组页照常可用。
  // 质量页改变结果后广播事件，这里重新拉取徽章数据。
  useEffect(() => {
    let active = true;
    const loadQuality = () => {
      fetchQualityResults({ limit: 500 })
        .then((body) => {
          if (!active) return;
          setQualityLastRunId(body.last_run_id ?? '');
          setQuality(
            Object.fromEntries(
              (body.items ?? []).map((item) => [`${item.gid}/${item.cid}`, item]),
            ),
          );
        })
        .catch(() => {
          if (active) {
            setQuality({});
            setQualityLastRunId('');
          }
        });
    };
    loadQuality();
    window.addEventListener('tv-buddy:quality-changed', loadQuality);
    return () => {
      active = false;
      window.removeEventListener('tv-buddy:quality-changed', loadQuality);
    };
  }, []);

  // 全局质量开关决定显示哪条检测状态。读取失败时保持 null。
  useEffect(() => {
    let active = true;
    const loadStatus = () => {
      const seq = ++statusSeq.current;
      fetchQualityStatus()
        .then((status) => {
          if (active && statusSeq.current === seq) setQualityEnabled(status.enabled);
        })
        .catch(() => {
          if (active && statusSeq.current === seq) setQualityEnabled(null);
        });
    };
    loadStatus();
    window.addEventListener('tv-buddy:quality-changed', loadStatus);
    return () => {
      active = false;
      window.removeEventListener('tv-buddy:quality-changed', loadStatus);
    };
  }, []);

  // 免检频道列表。失败时保留最后一次成功数据；下次广播或刷新重试。
  useEffect(() => {
    let active = true;
    const loadExemptions = () => {
      fetchQualityExemptions()
        .then((body) => {
          if (!active) return;
          setExemptions(
            Object.fromEntries(
              (body.items ?? []).map((item) => [`${item.gid}/${item.cid}`, item.layer]),
            ),
          );
          setExemptionsReady(true);
        })
        .catch(() => {
          // 保留旧数据给徽章用；摘要不再以「当前」口吻显示旧值。
          if (active) setExemptionsReady(false);
        });
    };
    loadExemptions();
    window.addEventListener('tv-buddy:quality-changed', loadExemptions);
    return () => {
      active = false;
      window.removeEventListener('tv-buddy:quality-changed', loadExemptions);
    };
  }, []);

  /** 每个分组的免检频道数。从 `gid/cid` 键聚合。 */
  const exemptByGroup = useMemo(() => {
    const map = new Map<string, number>();
    for (const key of Object.keys(exemptions)) {
      const index = key.indexOf('/');
      if (index <= 0) continue;
      const gid = key.slice(0, index);
      map.set(gid, (map.get(gid) ?? 0) + 1);
    }
    return map;
  }, [exemptions]);

  /** 分组弹窗的生效提示。 */
  const groupEffectiveHint = (() => {
    if (!exemptionsReady) return '';
    if (!groupForm || groupForm.isNew) return '';
    const group = groups.find((item) => item.id === groupForm.form.id);
    if (!group || group.access === 'archived') return '';
    const channels = group.channels ?? [];
    if (channels.length === 0) return '';
    const layers = channels
      .map((channel) => exemptions[`${group.id}/${channel.id}`])
      .filter((layer): layer is string => Boolean(layer));
    if (layers.length === 0) return `当前：组内 0 / ${channels.length} 个频道免检。`;
    const unique = [...new Set(layers)];
    const source = unique.length === 1 ? `（来源：${exemptLayerLabel(unique[0])}）` : '';
    return layers.length === channels.length
      ? `当前：组内 ${channels.length} 个频道全部免检${source}。`
      : `当前：组内 ${layers.length} / ${channels.length} 个频道免检${source}。`;
  })();

  /** 频道弹窗标题旁的生效状态。与列表徽章一致。 */
  const channelMode = channelForm
    ? channelEffectiveMode(
        channelForm.isNew,
        channelForm.form.qualityMode,
        effective?.key === `${channelForm.gid}/${channelForm.form.id}` ? effective : null,
        channelForm.form.sourceId ? '' : channelForm.form.offlineOnFail,
      )
    : null;

  /** 读取弹窗对象的生效设置。用请求序号丢弃过期响应。 */
  const loadEffective = (params: { gid?: string; cid?: string }, key: string) => {
    if (!params.gid) {
      setEffective(null);
      return;
    }
    const seq = ++effectiveSeq.current;
    setEffective({ key, loading: true, error: false, data: null });
    fetchQualityEffective(params)
      .then((data) => {
        if (effectiveSeq.current !== seq) return;
        setEffective({ key, loading: false, error: false, data });
      })
      .catch(() => {
        if (effectiveSeq.current !== seq) return;
        setEffective({ key, loading: false, error: true, data: null });
      });
  };

  /** 打开确认框前刷新全局质量开关，避免用旧值描述操作后果。 */
  const openQualityConfirm = async (gid: string, cid: string, label: string) => {
    const seq = ++statusSeq.current;
    let measureOnly: boolean | null = null;
    try {
      const status = await fetchQualityStatus();
      measureOnly = !status.enabled;
      if (statusSeq.current === seq) setQualityEnabled(status.enabled);
    } catch {
      if (statusSeq.current === seq) setQualityEnabled(null);
    }
    // 读取失败时保持 neutral（null），不承诺「只测量」。
    setQualityIgnoreCache(true);
    setQualityConfirm({ gid, cid, label, measureOnly });
  };

  const checkQuality = async (gid: string, cid: string, ignoreCache: boolean) => {
    const key = `${gid}/${cid}`;
    setCheckingQuality(key);
    try {
      const result = await runQuality('channel', key, 'quick', ignoreCache);
      ok(manualRunMessage(result));
      window.dispatchEvent(new Event('tv-buddy:quality-changed'));
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    } finally {
      setCheckingQuality('');
    }
  };

  // 分组或频道被单独删除后，清掉已失效的选中项。
  useEffect(() => {
    const groupIds = new Set(groups.map((group) => group.id));
    const channelIds = new Map(
      groups.map((group) => [
        group.id,
        new Set((group.channels ?? []).map((channel) => channel.id)),
      ]),
    );
    setSelected((current) => {
      const next = current.filter((gid) => groupIds.has(gid));
      return next.length === current.length ? current : next;
    });
    setSelectedChannels((current) => {
      const next = current.filter((item) => channelIds.get(item.gid)?.has(item.cid) ?? false);
      return next.length === current.length ? current : next;
    });
  }, [groups]);

  /** 重新读取解析脚本。返回文件名，供脚本管理关闭后校正选中项。 */
  const loadScripts = useCallback(async () => {
    try {
      const body = await api<{ scripts?: { name: string }[] }>('GET', '/resolver/scripts');
      const names = (body.scripts ?? []).map((item) => item.name);
      setScripts(names);
      return names;
    } catch {
      // 没有脚本目录时保持空列表。
      return [] as string[];
    }
  }, []);

  const saveGroup = async () => {
    if (!groupForm) return;
    const { form, prefetch, isNew } = groupForm;
    const payload = {
      name: form.name,
      mode: form.mode,
      access: form.access,
      format: form.format,
      headers: parseHeaders(form.headers),
      proxy: proxyPayload(form.proxy),
      prefetch: prefetchPayload(prefetch),
      offline_on_fail: form.offlineOnFail,
      quality: qualityWithEnabled(form.quality, form.qualityMode),
    };
    try {
      if (isNew) {
        await api('POST', '/groups', { id: form.id, ...payload });
        setExpanded((current) =>
          current.includes(form.id) ? current : [...current, form.id],
        );
        setSearchCollapsed((current) => current.filter((id) => id !== form.id));
      } else {
        await api('PUT', `/groups/${form.id}`, payload);
      }
      setGroupForm(null);
      ok(isNew ? '分组已创建' : '分组已保存');
      await load();
      window.dispatchEvent(new Event('tv-buddy:quality-changed'));
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const saveChannel = async () => {
    if (!channelForm) return;
    const { gid, form, prefetch, isNew } = channelForm;
    // `Channel.extra` 不能存 null，清空字段一律写空串。
    const payload: Record<string, unknown> = {
      name: form.name,
      url: form.url,
      logo: form.logo.trim(),
      tvg_id: form.tvgId.trim(),
      tvg_name: form.tvgName.trim(),
      resolver_script: form.upstream === 'script' ? form.script.trim() : '',
      resolver_arg: form.upstream === 'script' ? form.scriptArg : '',
      resolver_ttl: form.upstream === 'script' ? Number(form.scriptTtl) || 30 : 30,
      livestream: form.livestream,
      timeshift_hours: form.livestream ? Number(form.timeshiftHours) || 0 : 0,
      timeshift_max_gb: form.livestream ? Number(form.timeshiftMaxGb) || 0 : 0,
      // `null` 清空覆盖，回到跟随分组。
      offline_on_fail: form.offlineOnFail === '' ? null : form.offlineOnFail === 'on',
      quality: qualityWithEnabled(form.quality, form.qualityMode),
      headers: parseHeaders(form.headers),
      proxy: proxyPayload(form.proxy),
      prefetch: prefetchPayload(prefetch),
    };
    if (form.mode !== form.originalMode) {
      payload.mode = form.mode === '' ? null : form.mode;
    }
    // 只在用户显式切换时发送；否则由服务端按来源字段变化自动固定。
    if (!isNew && form.syncFollow !== form.originalFollow) {
      payload.sync_follow = form.syncFollow;
    }
    try {
      if (isNew) {
        await api('POST', `/groups/${gid}/channels`, { id: form.id, ...payload });
        setExpanded((current) => (current.includes(gid) ? current : [...current, gid]));
        setSearchCollapsed((current) => current.filter((id) => id !== gid));
      } else {
        await api('PUT', `/groups/${gid}/channels/${form.id}`, payload);
      }
      setChannelForm(null);
      ok(isNew ? '频道已创建' : '频道已保存');
      await load();
      window.dispatchEvent(new Event('tv-buddy:quality-changed'));
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const doRemove = async () => {
    if (!removing) return;
    const { kind, gid, cid } = removing;
    try {
      if (kind === 'group') {
        await api('DELETE', `/groups/${gid}`);
        ok('分组已删除');
      } else {
        await api('DELETE', `/groups/${gid}/channels/${cid}`);
        ok('频道已删除');
      }
      setRemoving(null);
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const detach = async (kind: 'group' | 'channel', gid: string, cid?: string) => {
    try {
      await api(
        'POST',
        kind === 'group'
          ? `/groups/${gid}/detach`
          : `/groups/${gid}/channels/${cid}/detach`,
      );
      ok(kind === 'group' ? '分组已断开订阅' : '频道已断开订阅');
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const copy = async (value: string, label: string) => {
    const done = await copyText(value);
    if (done) ok(`${label}已复制`);
    else err('复制失败，请手动选取');
  };

  /**
   * 重排后整份回写。
   *
   * 目标没有单独的排序端点：它在前端改数组顺序后 `PUT /api/panel/config` 全量保存，
   * 本实现与之一致。播放列表按 `[[groups]]` / `[[groups.channels]]` 的数组顺序输出
   * （`playlist::render_total`），所以顺序即订阅里的顺序。
   */
  const reorder = async (mutate: (list: Group[]) => boolean) => {
    try {
      const config = await api<{ groups?: Group[] } & Record<string, unknown>>('GET', '/config');
      const list = config.groups ?? [];
      if (!mutate(list)) return;
      await putConfig({ ...config, groups: list });
      // 顺序只影响分组列表；直接更新本地状态，不必重拉探测与播放列表。
      setGroups(list);
      ok('顺序已保存');
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
      // 保存冲突或失败时刷新，避免继续拿旧快照操作。
      await load();
    }
  };

  /** 按 id 上移或下移分组，避免使用渲染快照里的下标。 */
  const moveGroup = (gid: string, delta: number) =>
    reorder((list) => {
      const from = list.findIndex((item) => item.id === gid);
      if (from < 0) return false;
      const to = from + delta;
      if (to < 0 || to >= list.length) return false;
      const [moved] = list.splice(from, 1);
      list.splice(to, 0, moved);
      return true;
    });

  /** 拖动或置顶排序：`targetGid` 为空表示把分组移到第一位。 */
  const moveGroupTo = (gid: string, targetGid: string | null, after = false) =>
    reorder((list) => {
      const from = list.findIndex((item) => item.id === gid);
      if (from < 0) return false;
      if (targetGid === null) {
        if (from === 0) return false;
        const [moved] = list.splice(from, 1);
        list.unshift(moved);
        return true;
      }
      const to = list.findIndex((item) => item.id === targetGid);
      if (to < 0 || from === to) return false;
      const [moved] = list.splice(from, 1);
      const at = to > from ? to - 1 : to;
      list.splice(at + (after ? 1 : 0), 0, moved);
      return true;
    });

  /** 在最新配置里按 id 找频道，避免使用渲染快照里的下标。 */
  const moveChannel = (gid: string, cid: string, delta: number) =>
    reorder((list) => {
      const channels = list.find((item) => item.id === gid)?.channels;
      if (!channels) return false;
      const from = channels.findIndex((item) => item.id === cid);
      if (from < 0) return false;
      const to = from + delta;
      if (to < 0 || to >= channels.length) return false;
      const [moved] = channels.splice(from, 1);
      channels.splice(to, 0, moved);
      return true;
    });

  /** 把频道插到目标频道的前面或后面；`targetCid` 为空表示移到第一位。 */
  const moveChannelTo = (gid: string, cid: string, targetCid: string | null, after = false) =>
    reorder((list) => {
      const channels = list.find((item) => item.id === gid)?.channels;
      if (!channels) return false;
      const from = channels.findIndex((item) => item.id === cid);
      if (from < 0) return false;
      if (targetCid === null) {
        if (from === 0) return false;
        const [moved] = channels.splice(from, 1);
        channels.unshift(moved);
        return true;
      }
      const to = channels.findIndex((item) => item.id === targetCid);
      if (to < 0 || from === to) return false;
      const [moved] = channels.splice(from, 1);
      const at = to > from ? to - 1 : to;
      channels.splice(at + (after ? 1 : 0), 0, moved);
      return true;
    });

  const submitImport = async () => {
    if (!importing) return;
    const { kind, force } = importing;
    try {
      if (kind === 'm3u') {
        const result = await api<{
          parsed_channels: number;
          added_groups: number;
          merged_channels: number;
          replaced_groups: number;
          skipped_groups: number;
        }>('POST', '/groups/import/m3u', { text: importText, mode: m3uMode });
        ok(
          `已解析 ${result.parsed_channels} 个频道：新增 ${result.added_groups} 组、合并 ${result.merged_channels} 个频道、替换 ${result.replaced_groups} 组、跳过 ${result.skipped_groups} 组`,
        );
      } else {
        let parsed: unknown;
        try {
          parsed = JSON.parse(importText);
        } catch {
          err('JSON 解析失败，请检查格式');
          return;
        }
        if (!Array.isArray(parsed)) {
          err('JSON 必须是分组数组');
          return;
        }
        const result = await api<{ imported: number; skipped: number }>(
          'POST',
          force ? '/groups/import/force' : '/groups/import',
          parsed,
        );
        ok(
          force
            ? `已覆盖导入 ${result.imported} 个分组`
            : `已导入 ${result.imported} 个分组，跳过 ${result.skipped} 个同 ID`,
        );
      }
      setImporting(null);
      setImportText('');
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** 导出全部：把 `GET /groups/export` 的原文下载成 `groups.json`。 */
  const exportAll = async () => {
    await download('/groups/export', 'groups.json', '分组已导出');
  };

  /** 复制该分组的 M3U 订阅链接。链接里带当前账号的播放凭证。 */
  const copyGroupPlaylist = async (group: Group) => {
    if (playToken === '') {
      err('播放凭证未就绪，请刷新页面后再试');
      return;
    }
    const link = `${location.origin}/api/sub/${encodeURIComponent(playToken)}/${encodeURIComponent(group.id)}/playlist.m3u`;
    await copy(link, `分组「${group.name || group.id}」的 M3U 链接`);
  };

  const download = async (path: string, filename: string, done: string) => {
    try {
      const data = await api<unknown>('GET', path);
      const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = filename;
      anchor.click();
      URL.revokeObjectURL(url);
      ok(done);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** DASH 轨道预览：`GET /dash/tracks/{gid}/{cid}`。 */
  const showTracks = async (gid: string, cid: string) => {
    try {
      const data = await api<{ tracks?: unknown[] }>('GET', `/dash/tracks/${gid}/${cid}`);
      setTracks({ gid, cid, body: JSON.stringify(data.tracks ?? data, null, 2) });
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const toggleSelected = (gid: string) => {
    setSelected((current) =>
      current.includes(gid) ? current.filter((item) => item !== gid) : [...current, gid],
    );
  };

  const toggleChannelSelected = (gid: string, cid: string) => {
    setSelectedChannels((current) =>
      current.some((item) => item.gid === gid && item.cid === cid)
        ? current.filter((item) => !(item.gid === gid && item.cid === cid))
        : [...current, { gid, cid }],
    );
  };

  const isChannelSelected = (gid: string, cid: string) =>
    selectedChannels.some((item) => item.gid === gid && item.cid === cid);

  /** 折叠或展开一个分组的频道列表。 */
  const toggleCollapsed = (gid: string) => {
    const toggle = (current: string[]) =>
      current.includes(gid) ? current.filter((item) => item !== gid) : [...current, gid];
    if (searchActive) setSearchCollapsed(toggle);
    else setExpanded(toggle);
  };

  /** 批量导出：逐个 `GET /groups/{gid}/export`，合成一个 JSON 数组。 */
  const exportSelected = async () => {
    try {
      const items = await Promise.all(
        selected.map((gid) => api<unknown>('GET', `/groups/${gid}/export`)),
      );
      const blob = new Blob([JSON.stringify(items, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = 'groups-selected.json';
      anchor.click();
      URL.revokeObjectURL(url);
      ok(`已导出 ${items.length} 个分组`);
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  /** 批量删除：先删频道，再删分组。分组内的频道随分组一起删除。 */
  const removeSelected = async () => {
    const groupIds = selected;
    const channels = selectedChannels.filter((item) => !groupIds.includes(item.gid));
    if (groupIds.length === 0 && channels.length === 0) return;
    try {
      for (const item of channels) {
        await api('DELETE', `/groups/${item.gid}/channels/${item.cid}`);
      }
      for (const gid of groupIds) {
        await api('DELETE', `/groups/${gid}`);
      }
      const removed = [
        groupIds.length > 0 ? `${groupIds.length} 个分组` : '',
        channels.length > 0 ? `${channels.length} 个频道` : '',
      ]
        .filter(Boolean)
        .join('、');
      ok(`已删除 ${removed}`);
      setSelected([]);
      setSelectedChannels([]);
      setMulti(false);
      await load();
    } catch (error) {
      err(error instanceof Error ? error.message : String(error));
    }
  };

  const openGroup = (group?: Group) => {
    setGroupForm({
      form: group
        ? {
            id: group.id,
            name: group.name,
            mode: group.mode,
            access: group.access,
            format: group.format,
            headers: headersToText(group.headers),
            proxy: proxyForm(group.proxy),
            offlineOnFail: group.offline_on_fail === true,
            qualityMode: qualityModeOf(group.quality),
            quality: group.quality ?? null,
          }
        : {
            id: '',
            name: '',
            mode: 'proxy',
            access: 'public',
            format: 'hls',
            headers: '',
            proxy: emptyProxy(),
            offlineOnFail: false,
            qualityMode: '',
            quality: null,
          },
      prefetch: prefetchForm(group?.prefetch),
      isNew: !group,
    });
    setEffective(null);
  };

  const openChannel = (gid: string, channel?: Channel) => {
    setScriptManagerOpen(false);
    void loadScripts();
    const script = channel ? text(channel, 'resolver_script') : '';
    setChannelForm({
      gid,
      form: channel
        ? {
            id: channel.id,
            name: channel.name,
            url: channel.url,
            logo: text(channel, 'logo') || text(channel, 'tvg_logo'),
            tvgId: text(channel, 'tvg_id'),
            tvgName: text(channel, 'tvg_name'),
            mode: channel.mode ?? '',
            originalMode: channel.mode ?? '',
            modeFromSource: text(channel, 'mode_source').startsWith('sync:'),
            upstream: script === '' ? 'static' : 'script',
            script,
            scriptArg: text(channel, 'resolver_arg'),
            scriptTtl: String(channel.resolver_ttl ?? 30),
            livestream: channel.livestream === true,
            timeshiftHours: String(channel.timeshift_hours ?? 4),
            timeshiftMaxGb: String(channel.timeshift_max_gb ?? 0),
            offlineOnFail:
              channel.offline_on_fail === true
                ? 'on'
                : channel.offline_on_fail === false
                  ? 'off'
                  : '',
            qualityMode: qualityModeOf(channel.quality),
            quality: channel.quality ?? null,
            headers: headersToText(channel.headers),
            proxy: proxyForm(channel.proxy),
            sourceId: channel.source_id ?? '',
            syncFollow: channel.sync_follow !== false,
            originalFollow: channel.sync_follow !== false,
          }
        : {
            id: '',
            name: '',
            url: '',
            logo: '',
            tvgId: '',
            tvgName: '',
            mode: '',
            originalMode: '',
            modeFromSource: false,
            upstream: 'static',
            script: '',
            scriptArg: '',
            scriptTtl: '30',
            livestream: false,
            timeshiftHours: '4',
            timeshiftMaxGb: '0',
            offlineOnFail: '',
            qualityMode: '',
            quality: null,
            headers: '',
            proxy: emptyProxy(),
            sourceId: '',
            syncFollow: true,
            originalFollow: true,
          },
      prefetch: prefetchForm(channel?.prefetch),
      isNew: !channel,
    });
    if (channel) loadEffective({ gid, cid: channel.id }, `${gid}/${channel.id}`);
    else setEffective(null);
  };

  const needle = keyword.trim().toLowerCase();
  /** 任一项筛选生效。空状态文案与「清除筛选」按钮共用。 */
  const filtering = needle !== '' || groupFilter !== '' || accessFilter !== '';
  /** 频道命中搜索：ID、名称、源地址任一包含关键字。 */
  const matchesChannel = (channel: Channel) => {
    if (needle === '') return true;
    return `${channel.id} ${channel.name} ${channel.url}`.toLowerCase().includes(needle);
  };
  const groupOptions = [
    { value: '', label: '全部分组' },
    ...groups.map((group) => ({
      value: group.id,
      label: group.name || group.id,
      desc: group.name !== '' && group.name !== group.id ? `[${group.id}]` : undefined,
    })),
  ];
  const accessOptions = [
    { value: '', label: '全部访问范围' },
    ...ACCESS.map((item) => ({ value: item.value, label: item.label })),
  ];
  /** 每个分组按排序视图派生出的显示顺序、角色与数量。输入始终是基础频道。 */
  const derivedViews = useMemo(() => {
    const map = new Map<
      string,
      {
        channels: Channel[];
        roles: Map<string, 'top' | 'bottom' | 'remainder'>;
        hasView: boolean;
        summary: {
          matchedChannels: number;
          remainderChannels: number;
          unmatchedItems: number;
          totalChannels: number;
          itemCount: number;
        } | null;
      }
    >();
    for (const group of groups) {
      const raw = group.channels ?? [];
      const view = activeView(group);
      if (!view) {
        map.set(group.id, { channels: raw, roles: new Map(), hasView: false, summary: null });
        continue;
      }
      const projection = projectChannels(raw, view);
      const roles = new Map<string, 'top' | 'bottom' | 'remainder'>();
      for (const entry of projection.ordered) {
        roles.set(entry.channel.id, entry.role);
      }
      const summary = summarizeView(raw, view);
      map.set(group.id, {
        channels: projection.ordered.map((entry) => entry.channel),
        roles,
        hasView: true,
        summary: {
          matchedChannels: summary.matchedChannels,
          remainderChannels: summary.remainderChannels,
          unmatchedItems: summary.unmatchedItems,
          totalChannels: summary.totalChannels,
          itemCount: summary.items.length,
        },
      });
    }
    return map;
  }, [groups]);

  /** 先按分组与访问范围过滤分组，再按关键字过滤组内频道。
   *
   * 关键字生效时，组内只保留命中的频道；没有命中频道的分组不显示。
   */
  const visible = groups
    .filter((group) => groupFilter === '' || group.id === groupFilter)
    .filter((group) => accessFilter === '' || group.access === accessFilter)
    .map((group) => ({
      group,
      channels: (derivedViews.get(group.id)?.channels ?? group.channels ?? []).filter(
        matchesChannel,
      ),
    }))
    .filter((item) => needle === '' || item.channels.length > 0);
  /** 全部频道数，含折叠与未匹配项。筛选条常驻显示。 */
  const totalChannels = groups.reduce((sum, group) => sum + (group.channels?.length ?? 0), 0);
  /** 当前可见的频道数。筛选时只算命中的频道。 */
  const shownChannels = visible.reduce((sum, item) => sum + item.channels.length, 0);
  /** 当前可见分组里已展开的数量。 */
  const expandedVisible = visible.filter((item) => isExpanded(item.group.id)).length;
  const allVisibleExpanded = visible.length > 0 && expandedVisible === visible.length;
  const allVisibleCollapsed = visible.length > 0 && expandedVisible === 0;

  /** 只作用于当前可见（搜索或筛选结果）的分组。 */
  const setVisibleExpanded = (open: boolean) => {
    const ids = visible.map((item) => item.group.id);
    if (searchActive) {
      setSearchCollapsed(open ? [] : ids);
      return;
    }
    if (open) {
      setExpanded((current) => {
        const next = new Set([...current, ...ids]);
        return next.size === current.length ? current : [...next];
      });
    } else {
      const drop = new Set(ids);
      setExpanded((current) =>
        current.some((id) => drop.has(id)) ? current.filter((id) => !drop.has(id)) : current,
      );
    }
  };

  const clearFilters = () => {
    setKeyword('');
    setGroupFilter('');
    setAccessFilter('');
  };
  const selectedLooseChannels = selectedChannels.filter((item) => !selected.includes(item.gid));
  const selectionText = [
    selected.length > 0 ? `${selected.length} 个分组` : '',
    selectedChannels.length > 0 ? `${selectedChannels.length} 个频道` : '',
  ]
    .filter(Boolean)
    .join('、');

  const head = (
      <PageHead icon="groups" title="分组管理" sub="管理直播分组与频道">
        <button
          className="ghost"
          title="重新读取分组、频道、探测状态与来源名称"
          disabled={loading || refreshing}
          onClick={() => void refresh()}
        >
          <Icon name="refresh" size={14} />
          {refreshing ? '刷新中…' : '刷新'}
        </button>
        <button
          className="ghost"
          title="从 M3U 文本导入分组与频道"
          onClick={() => {
            setImporting({ kind: 'm3u', force: false });
            setImportText('');
          }}
        >
          <Icon name="upload" size={14} />
          M3U 导入
        </button>
        <button
          className="ghost"
          title="从 JSON 追加分组；同 ID 的分组会跳过"
          onClick={() => {
            setImporting({ kind: 'json', force: false });
            setImportText('');
          }}
        >
          <Icon name="folder" size={14} />
          JSON 导入
        </button>
        <button
          className="ghost"
          title="从 JSON 覆盖分组；同 ID 的分组会整体替换"
          onClick={() => {
            setImporting({ kind: 'json', force: true });
            setImportText('');
          }}
        >
          <Icon name="folder" size={14} />
          JSON 覆盖
        </button>
        <button
          className="ghost"
          title="导出全部分组与频道为 JSON"
          onClick={() => void exportAll()}
        >
          <Icon name="download" size={14} />
          导出全部
        </button>
        <button
          className="ghost"
          title={multi ? '退出批量选择模式' : '进入批量选择模式，可批量删除分组或频道'}
          aria-pressed={multi}
          onClick={() => {
            setMulti(!multi);
            setSelected([]);
            setSelectedChannels([]);
          }}
        >
          <Icon name="check" size={14} />
          多选
        </button>
        <button title="新建一个分组" onClick={() => openGroup()}>
          <Icon name="plus" size={14} />
          新建分组
        </button>
      </PageHead>
  );

  if (loading) {
    return (
      <>
        {head}
        <Loading />
        {node}
      </>
    );
  }

  return (
    <>
      {head}

      <div className="filter-bar">
        <input
          className="search"
          aria-label="搜索频道"
          title="按频道 ID、频道名称或源地址筛选"
          placeholder="搜索频道 ID、名称或源地址"
          value={keyword}
          onChange={(event) => setKeyword(event.target.value)}
        />
        <Select
          ariaLabel="按分组筛选"
          title="按分组筛选；可输入名称搜索"
          value={groupFilter}
          options={groupOptions}
          onChange={setGroupFilter}
          searchable
          searchPlaceholder="搜索分组名称"
          width={220}
        />
        <Select
          ariaLabel="按访问范围筛选"
          title="按访问范围筛选"
          value={accessFilter}
          options={accessOptions}
          onChange={setAccessFilter}
          width={160}
        />
        {filtering && (
          <button className="ghost" title="清除全部筛选条件" onClick={clearFilters}>
            <Icon name="close" size={14} />
            清除筛选
          </button>
        )}
        {visible.length > 0 && (
          <div className="row">
            <button
              className="ghost"
              title="展开当前筛选结果中的全部分组"
              aria-disabled={allVisibleExpanded}
              onClick={() => setVisibleExpanded(true)}
            >
              <Icon name="down" size={14} />
              全部展开
            </button>
            <button
              className="ghost"
              title="收起当前筛选结果中的全部分组"
              aria-disabled={allVisibleCollapsed}
              onClick={() => setVisibleExpanded(false)}
            >
              <Icon name="up" size={14} />
              全部收起
            </button>
          </div>
        )}
        {groups.length > 0 && (
          <span className="muted filter-count" aria-live="polite">
            {filtering
              ? `显示 ${visible.length} / ${groups.length} 个分组 · ${shownChannels} 个频道 · 已展开 ${expandedVisible} 组`
              : `共 ${groups.length} 个分组 · ${totalChannels} 个频道 · 已展开 ${expandedVisible} 组`}
          </span>
        )}
      </div>

      {visible.length === 0 && (
        <Card>
          <Empty
            icon="groups"
            text={
              groups.length === 0
                ? '还没有分组。点「新建分组」创建，或用 M3U 导入现有清单。'
                : '没有匹配的分组或频道。'
            }
            action={
              groups.length === 0 ? (
                <div className="row">
                  <button
                    className="ghost"
                    onClick={() => {
                      setImporting({ kind: 'm3u', force: false });
                      setImportText('');
                    }}
                  >
                    <Icon name="upload" size={14} />
                    M3U 导入
                  </button>
                  <button onClick={() => openGroup()}>
                    <Icon name="plus" size={14} />
                    新建分组
                  </button>
                </div>
              ) : (
                <button className="ghost" onClick={clearFilters}>
                  <Icon name="close" size={14} />
                  清除筛选
                </button>
              )
            }
          />
        </Card>
      )}

      {visible.map(({ group, channels: shown }) => {
        const rawChannels = group.channels ?? [];
        const viewInfo = derivedViews.get(group.id);
        const hasView = viewInfo?.hasView === true;
        const channels = hasView ? viewInfo!.channels : rawChannels;
        const channelIndexMap = new Map(channels.map((item, index) => [item.id, index]));
        // 排序按 `groups` 的绝对下标；搜索过滤时也不会错位。
        const groupIndex = groups.indexOf(group);
        const isExpandedGroup = isExpanded(group.id);
        const panelId = `group-channels-${encodeURIComponent(group.id)}`;
        const counts = qualityCounts(channels, quality, group.id);
        const exemptInGroup = exemptByGroup.get(group.id) ?? 0;
        return (
          <div
            className={`card flush group-card${isExpandedGroup ? '' : ' collapsed'}${
              dragging === group.id ? ' dragging' : ''
            }${multi && selected.includes(group.id) ? ' selected' : ''}`}
            key={group.id}
            onDragOver={(event) => {
              if (dragging === '') return;
              event.preventDefault();
              if (dragging === group.id) {
                markDrop(groupDropRef, null);
                return;
              }
              markDrop(groupDropRef, event.currentTarget, afterMidpoint(event));
            }}
            onDragLeave={(event) => {
              if (event.currentTarget.contains(event.relatedTarget as Node | null)) {
                return;
              }
              if (groupDropRef.current?.el === event.currentTarget) {
                markDrop(groupDropRef, null);
              }
            }}
            onDrop={(event) => {
              event.preventDefault();
              if (dragging !== '' && dragging !== group.id) {
                void moveGroupTo(dragging, group.id, afterMidpoint(event));
              }
              setDragging('');
              markDrop(groupDropRef, null);
            }}
          >
            <div
              className="group-head"
              onPointerDown={(event) => {
                headPress.current = event.target;
              }}
              onClick={(event) => {
                // 只响应空白处与标题。控件和悬停说明保持原行为。
                // 按下与松开跨元素时，click 的目标是共同祖先，所以要同时看起点。
                const pressed = headPress.current;
                headPress.current = null;
                if (hitsControl(event.target) || hitsControl(pressed)) {
                  return;
                }
                toggleCollapsed(group.id);
              }}
            >
              <span
                className="grip"
                draggable
                title="拖动排序"
                onDragStart={(event) => {
                  setDragging(group.id);
                  event.dataTransfer.effectAllowed = 'move';
                  // Firefox 需要写入数据才会开始拖动。
                  event.dataTransfer.setData('text/plain', group.id);
                  dragGhost(event, group.name || group.id, `[${group.id}]`);
                }}
                onDragEnd={() => {
                  setDragging('');
                  markDrop(groupDropRef, null);
                }}
              >
                <Icon name="grip" size={14} />
              </span>
              {multi && (
                <input
                  type="checkbox"
                  style={{ width: 'auto', height: 'auto' }}
                  title="选择分组"
                  aria-label={`选择分组 ${group.name || group.id}`}
                  checked={selected.includes(group.id)}
                  onChange={() => toggleSelected(group.id)}
                />
              )}
              <Icon name="folder" size={15} className="folder" />
              <span className="gname">{group.name || group.id}</span>
              <span className="gid">[{group.id}]</span>
              <div className="group-meta">
                {group.source_id ? (
                  <HoverTip text="这个分组由托管源同步生成。断开订阅后，分组和频道保留为本地内容。">
                    <Badge tone="info">
                      来源：{sourceNames[group.source_id] ?? group.source_id}
                    </Badge>
                  </HoverTip>
                ) : (
                  <Badge tone="muted">本地</Badge>
                )}
                {group.offline_on_fail === true && group.quality?.enabled !== false && (
                  <HoverTip text="组内手工频道质量失败后从订阅隐藏。免检频道不检测；同步频道由质量准入移出。">
                    <Badge tone="warn">失败隐藏</Badge>
                  </HoverTip>
                )}
                <HoverTip text={modeTip(group.mode)}>
                  <span className={`badge mode ${group.mode}`}>{modeCode(group.mode)}</span>
                </HoverTip>
                {counts.tested > 0 && (
                  <HoverTip
                    text={`已测 ${counts.tested} 个频道；合格 ${counts.valid} 个。未测频道不计入。`}
                  >
                    <span className={`badge ${counts.valid === counts.tested ? 'ok' : 'warn'}`}>
                      合格 {counts.valid} / {counts.tested}
                    </span>
                  </HoverTip>
                )}
                {exemptInGroup > 0 ? (
                  <HoverTip text="免检频道不探测、不移出。合格分母不含免检频道。">
                    <Badge tone="muted">免检 {exemptInGroup}</Badge>
                  </HoverTip>
                ) : group.quality?.enabled === true ? (
                  <HoverTip text="本组频道必检，除非更具体的频道设为免检。">
                    <Badge tone="info">必检</Badge>
                  </HoverTip>
                ) : group.quality?.enabled === false ? (
                  <HoverTip text="本组及继承本值的频道不参与质量检测。更具体的频道可设为必检。">
                    <Badge tone="muted">免检</Badge>
                  </HoverTip>
                ) : null}
                <span
                  className="count"
                  title={
                    needle !== ''
                      ? `匹配 ${shown.length} 个频道，共 ${channels.length} 个`
                      : undefined
                  }
                >
                  {needle !== ''
                    ? `${shown.length} / ${channels.length} 频道`
                    : `${channels.length} 频道`}
                </span>
                {viewInfo?.summary && viewInfo.summary.unmatchedItems > 0 ? (
                  <HoverTip text={`排序视图有 ${viewInfo.summary.unmatchedItems} 个名称项未匹配频道；点「排序视图」查看。`}>
                    <Badge tone="warn">视图未匹配 {viewInfo.summary.unmatchedItems} 项</Badge>
                  </HoverTip>
                ) : null}
              </div>
              <div className="ops">
                {!multi && (
                  <>
                    <div className="sort-group" role="group" aria-label="调整分组顺序">
                      <button
                        className="icon-btn"
                        disabled={groupIndex === 0}
                        title="置顶分组"
                        aria-label="置顶分组"
                        onClick={() => void moveGroupTo(group.id, null)}
                      >
                        <Icon name="pin" size={12} />
                      </button>
                      <button
                        className="icon-btn"
                        disabled={groupIndex <= 0}
                        title="上移分组"
                        aria-label="上移分组"
                        onClick={() => void moveGroup(group.id, -1)}
                      >
                        <Icon name="up" size={12} />
                      </button>
                      <button
                        className="icon-btn"
                        disabled={groupIndex >= groups.length - 1}
                        title="下移分组"
                        aria-label="下移分组"
                        onClick={() => void moveGroup(group.id, 1)}
                      >
                        <Icon name="down" size={12} />
                      </button>
                    </div>
                    <button
                      className="chip icon-only"
                      title={
                        group.access === 'archived'
                          ? '归档分组已停播，不提供订阅链接'
                          : '复制该分组的 M3U 链接'
                      }
                      aria-label={
                        group.access === 'archived'
                          ? '归档分组已停播，不提供订阅链接'
                          : '复制该分组的 M3U 链接'
                      }
                      disabled={group.access === 'archived'}
                      onClick={() => void copyGroupPlaylist(group)}
                    >
                      <Icon name="copy" size={13} />
                    </button>
                    <button
                      className="chip"
                      aria-label="编辑分组"
                      onClick={() => openGroup(group)}
                    >
                      编辑
                    </button>
                    <button
                      className="chip"
                      title={
                        viewInfo?.hasView && viewInfo.summary
                          ? `排序视图：置顶/置底共 ${viewInfo.summary.itemCount} 项，显式排序 ${viewInfo.summary.matchedChannels} 个频道，其余 ${viewInfo.summary.remainderChannels} 个自动顺延`
                          : '按频道名称设置分组的显示顺序'
                      }
                      aria-label={`编辑排序视图 ${group.name || group.id}`}
                      onClick={() => setSortViewGroup(group)}
                    >
                      <Icon name="grip" size={12} />
                      排序视图
                    </button>
                    {group.source_id && (
                      <button
                        className="chip"
                        title="断开来源关系，内容保留"
                        onClick={() => void detach('group', group.id)}
                      >
                        <Icon name="link" size={12} />
                        断开订阅
                      </button>
                    )}
                    <button
                      className="chip primary"
                      aria-label="新增频道"
                      onClick={() => openChannel(group.id)}
                    >
                      <Icon name="plus" size={13} />
                      频道
                    </button>
                    <button
                      className="chip danger-text"
                      title="删除这个分组"
                      aria-label={`删除分组 ${group.name || group.id}`}
                      onClick={() =>
                        setRemoving({
                          kind: 'group',
                          gid: group.id,
                          label: group.name || group.id,
                        })
                      }
                    >
                      <Icon name="trash" size={12} />
                      删除
                    </button>
                  </>
                )}
                <button
                  className="icon-btn chev"
                  title={isExpandedGroup ? '折叠分组' : '展开分组'}
                  aria-label={`${isExpandedGroup ? '折叠' : '展开'}分组 ${group.name || group.id}`}
                  aria-expanded={isExpandedGroup}
                  aria-controls={isExpandedGroup ? panelId : undefined}
                  onClick={() => toggleCollapsed(group.id)}
                >
                  <Icon name="down" size={13} className={isExpandedGroup ? '' : 'folded'} />
                </button>
              </div>
            </div>

            {isExpandedGroup && (
              <div className="group-channels" id={panelId}>
                {shown.map((channel) => {
              // 排序按钮按完整列表的下标判断边界，搜索过滤不影响排序。
              const channelIndex = channelIndexMap.get(channel.id) ?? 0;
              const viewRole = viewInfo?.roles.get(channel.id);
              const menuKey = `${group.id}/${channel.id}`;
              const state = health[menuKey];
              const qualityResult = quality[menuKey];
              const exemptLayer = exemptions[menuKey];
              const offlineOnFail =
                channel.offline_on_fail ?? (group.offline_on_fail === true);
              const offline = healthEnabled && offlineOnFail && state?.ok === false;
              const probe = channelProbeStatus(
                exemptLayer,
                qualityEnabled,
                qualityResult,
                healthEnabled,
                state,
                offline,
              );
              const logo = text(channel, 'logo') || text(channel, 'tvg_logo');
              const tvgId = text(channel, 'tvg_id');
              const effectiveMode = channel.mode ?? group.mode;
              const modeDiff = effectiveMode !== group.mode;
              const allTracks =
                effectiveMode === 'dash' && (channel.selected_tracks ?? []).length === 0;
              const local =
                effectiveMode === 'passthrough'
                  ? channel.url
                  : playUrl(group, channel, playToken);
              return (
                <div
                  className={`ch-row${multi ? ' selectable' : ''}${
                    isChannelSelected(group.id, channel.id) ? ' selected' : ''
                  }${
                    !hasView &&
                    draggingChannel?.gid === group.id &&
                    draggingChannel.cid === channel.id
                      ? ' dragging'
                      : ''
                  }`}
                  key={channel.id}
                  onClickCapture={(event) => {
                    if (!multi) return;
                    if (hitsChannelControl(event.target)) return;
                    toggleChannelSelected(group.id, channel.id);
                  }}
                  onDragOver={(event) => {
                    if (hasView || draggingChannel?.gid !== group.id) return;
                    if (draggingChannel.cid === channel.id) {
                      markDrop(channelDropRef, null);
                      return;
                    }
                    event.preventDefault();
                    markDrop(channelDropRef, event.currentTarget, afterMidpoint(event));
                  }}
                  onDragLeave={(event) => {
                    if (hasView) return;
                    if (event.currentTarget.contains(event.relatedTarget as Node | null)) {
                      return;
                    }
                    if (channelDropRef.current?.el === event.currentTarget) {
                      markDrop(channelDropRef, null);
                    }
                  }}
                  onDrop={(event) => {
                    // 分组拖动交给外层分组卡处理；这里只接频道拖动。
                    if (hasView || !draggingChannel) return;
                    event.preventDefault();
                    if (draggingChannel.gid === group.id) {
                      void moveChannelTo(
                        group.id,
                        draggingChannel.cid,
                        channel.id,
                        afterMidpoint(event),
                      );
                    }
                    setDraggingChannel(null);
                    markDrop(channelDropRef, null);
                  }}
                >
                  {hasView ? (
                    <span
                      className="grip locked"
                      title={
                        viewRole === 'remainder'
                          ? '由排序视图管理：未列入视图的频道自动顺延，保持基础顺序'
                          : '由排序视图管理：在排序视图里调整'
                      }
                    >
                      <Icon name="grip" size={13} />
                    </span>
                  ) : (
                    <span
                      className="grip"
                      draggable
                      title="拖动排序"
                      onDragStart={(event) => {
                        setDraggingChannel({ gid: group.id, cid: channel.id });
                        markDrop(channelDropRef, null);
                        event.dataTransfer.effectAllowed = 'move';
                        // Firefox 需要写入数据才会开始拖动。
                        event.dataTransfer.setData('text/plain', channel.id);
                        dragGhost(event, channel.name || channel.id, `[${channel.id}]`);
                      }}
                      onDragEnd={() => {
                        setDraggingChannel(null);
                        markDrop(channelDropRef, null);
                      }}
                    >
                      <Icon name="grip" size={13} />
                    </span>
                  )}
                  {multi && (
                    <input
                      className="ch-select"
                      type="checkbox"
                      title="选择频道"
                      aria-label={`选择频道 ${channel.name || channel.id}`}
                      checked={isChannelSelected(group.id, channel.id)}
                      onChange={() => toggleChannelSelected(group.id, channel.id)}
                    />
                  )}
                  <span
                    className={`dot ${probe.dot}`}
                    role="img"
                    aria-label={probe.tip}
                    title={probe.tip}
                  />
                  <div className="ch-main">
                    <div className="ch-name">
                      <span>{channel.name || channel.id}</span>
                      <span className="cid">[{channel.id}]</span>
                      {channel.livestream === true && <Badge tone="info">回看</Badge>}
                      {allTracks && <Badge tone="muted">全部轨道</Badge>}
                    </div>
                    <div className="ch-url">{channel.url}</div>
                    <div className="ch-url local">
                      {local}
                      {effectiveMode === 'passthrough' && (
                        <Badge tone="warn">直通</Badge>
                      )}
                    </div>
                    <div className="ch-badges">
                      {hasView && (viewRole === 'top' || viewRole === 'bottom') && (
                        <HoverTip
                          text={
                            viewRole === 'top'
                              ? '由排序视图排在其余频道之前。'
                              : '由排序视图排在其余频道之后。'
                          }
                        >
                          <Badge tone="info">视图排序</Badge>
                        </HoverTip>
                      )}
                      {channel.source_id ? (
                        <HoverTip
                          text={
                            channel.sync_follow === false
                              ? FIXED_HINT
                              : `正在跟随来源。${FOLLOW_HINT}`
                          }
                        >
                          <Badge tone={channel.sync_follow === false ? 'warn' : 'info'}>
                            来源：{sourceNames[channel.source_id] ?? channel.source_id}
                            {channel.sync_follow === false ? ' · 固定' : ' · 跟随'}
                          </Badge>
                        </HoverTip>
                      ) : (
                        <Badge tone="muted">本地</Badge>
                      )}
                      {modeDiff && effectiveMode !== 'passthrough' && (
                        <HoverTip text={modeTip(effectiveMode)}>
                          <Badge tone="muted">{modeCode(effectiveMode)}</Badge>
                        </HoverTip>
                      )}
                      {tvgId !== '' && <Badge tone="muted">tvg-id</Badge>}
                      {logo !== '' && <Badge tone="muted">台标</Badge>}
                      <PrefetchBadge raw={channel.prefetch} />
                      {qualityEnabled !== false && !exemptLayer ? (
                        <QualityBadges
                          result={qualityResult}
                          latestRunId={qualityLastRunId}
                          onClick={
                            multi
                              ? undefined
                              : () => {
                                  window.location.hash = `#/quality/results?gid=${encodeURIComponent(
                                    group.id,
                                  )}&cid=${encodeURIComponent(channel.id)}`;
                                }
                          }
                        />
                      ) : null}
                    </div>
                  </div>
                  {!multi && (
                    <div className="ch-ops">
                      {!hasView && (
                        <div className="sort-group" role="group" aria-label="调整频道顺序">
                          <button
                            className="icon-btn"
                            disabled={channelIndex === 0}
                            title="置顶频道"
                            aria-label="置顶频道"
                            onClick={() => void moveChannelTo(group.id, channel.id, null)}
                          >
                            <Icon name="pin" size={12} />
                          </button>
                          <button
                            className="icon-btn"
                            disabled={channelIndex === 0}
                            title="上移频道"
                            aria-label="上移频道"
                            onClick={() => void moveChannel(group.id, channel.id, -1)}
                          >
                            <Icon name="up" size={12} />
                          </button>
                          <button
                            className="icon-btn"
                            disabled={channelIndex >= channels.length - 1}
                            title="下移频道"
                            aria-label="下移频道"
                            onClick={() => void moveChannel(group.id, channel.id, 1)}
                          >
                            <Icon name="down" size={12} />
                          </button>
                        </div>
                      )}
                      <button
                        className="chip icon-only"
                        title="复制播放地址"
                        aria-label="复制播放地址"
                        onClick={() => void copy(local, '播放地址')}
                      >
                        <Icon name="copy" size={13} />
                      </button>
                      {!exemptLayer ? (
                        <button
                          className="chip"
                          title="立即校验这个频道。使用已保存的质量规则。"
                          disabled={checkingQuality === menuKey}
                          onClick={() => {
                            void openQualityConfirm(
                              group.id,
                              channel.id,
                              channel.name || channel.id,
                            );
                          }}
                        >
                          {checkingQuality === menuKey ? '已排入…' : '校验'}
                        </button>
                      ) : null}
                      <button
                        className="chip"
                        aria-label="编辑频道"
                        onClick={() => openChannel(group.id, channel)}
                      >
                        编辑
                      </button>
                      {channel.source_id && (
                        <button
                          className="chip"
                          title="断开来源关系，内容保留"
                          onClick={() => void detach('channel', group.id, channel.id)}
                        >
                          <Icon name="link" size={12} />
                          断开订阅
                        </button>
                      )}
                      {effectiveMode === 'dash' && (
                        <button
                          className="chip"
                          title="查看轨道"
                          aria-label="查看 DASH 轨道"
                          onClick={() => void showTracks(group.id, channel.id)}
                        >
                          <Icon name="search" size={12} />
                          轨道
                        </button>
                      )}
                      <button
                        className="chip danger-text"
                        title="删除这个频道"
                        aria-label={`删除频道 ${channel.name || channel.id}`}
                        onClick={() =>
                          setRemoving({
                            kind: 'channel',
                            gid: group.id,
                            cid: channel.id,
                            label: channel.name || channel.id,
                            synced: Boolean(channel.source_id),
                          })
                        }
                      >
                        <Icon name="trash" size={12} />
                        删除
                      </button>
                    </div>
                  )}
                </div>
              );
                })}

                {channels.length === 0 && (
                  <div className="ch-empty">这个分组还没有频道。</div>
                )}
              </div>
            )}
          </div>
        );
      })}

      {multi && (selected.length > 0 || selectedChannels.length > 0) && (
        <div className="batch-bar" role="region" aria-label="批量操作">
          <div className="batch-info">
            <Icon name="check" size={14} />
            <span aria-live="polite">已选 {selectionText}</span>
          </div>
          <div className="row">
            <button
              className="chip"
              title="退出多选并清除选择"
              onClick={() => {
                setMulti(false);
                setSelected([]);
                setSelectedChannels([]);
              }}
            >
              退出多选
            </button>
            {selected.length > 0 && (
              <button
                className="chip"
                title="导出已选分组为 JSON"
                onClick={() => void exportSelected()}
              >
                <Icon name="download" size={12} />
                批量导出
              </button>
            )}
            <button
              className="chip danger-text"
              title="删除已选分组与频道"
              onClick={() => setConfirmBatch(true)}
            >
              <Icon name="trash" size={12} />
              批量删除
            </button>
          </div>
        </div>
      )}

      {groupForm && (
        <Modal
          title={groupForm.isNew ? '新建分组' : '编辑分组'}
          onClose={() => setGroupForm(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setGroupForm(null)}>
                取消
              </button>
              <button onClick={() => void saveGroup()}>保存</button>
            </>
          }
        >
          <Field
            label="分组 ID"
            tip="用于订阅地址。建成后不能修改。"
            hint="建成后不能改。"
          >
            <input
              value={groupForm.form.id}
              disabled={!groupForm.isNew}
              placeholder="如 cctv"
              onChange={(event) =>
                setGroupForm({ ...groupForm, form: { ...groupForm.form, id: event.target.value } })
              }
            />
          </Field>
          <Field label="显示名称" tip="面板与播放器里显示的分组名称。">
            <input
              value={groupForm.form.name}
              placeholder="如 央视频道"
              onChange={(event) =>
                setGroupForm({ ...groupForm, form: { ...groupForm.form, name: event.target.value } })
              }
            />
          </Field>
          <div className="fields">
            <Field
              label="工作模式"
              tip="PROXY 兼容性最好。302 与 PASSTHROUGH 由播放器直连源，不经过本机。"
            >
              <Select
                ariaLabel="工作模式"
                value={groupForm.form.mode}
                options={modeOptions()}
                onChange={(next) =>
                  setGroupForm({
                    ...groupForm,
                    form: { ...groupForm.form, mode: next },
                  })
                }
                width={200}
              />
            </Field>
            <Field label="内容格式" tip="选择下发给播放器的清单格式。">
              <Select
                ariaLabel="内容格式"
                value={groupForm.form.format}
                options={FORMATS}
                onChange={(next) =>
                  setGroupForm({
                    ...groupForm,
                    form: { ...groupForm.form, format: next },
                  })
                }
                width={160}
              />
            </Field>
          </div>
          {(() => {
            const current = groups.find((group) => group.id === groupForm.form.id);
            const explicit = (current?.channels ?? []).filter((channel) => channel.mode).length;
            const unsafeChannels = (current?.channels ?? []).filter(
              (channel) => channel.source_id && !channel.mode,
            );
            const unsafeManual = unsafeChannels.filter(
              (channel) => channel.mode_source === 'manual',
            ).length;
            const unsafeBackfill = unsafeChannels.length - unsafeManual;
            return (
              <>
                {explicit > 0 && (
                  <p className="hint">
                    {explicit} 个频道使用单独设置的模式，不受分组修改影响。
                  </p>
                )}
                {groupForm.form.mode === 'passthrough' && unsafeChannels.length > 0 && (
                  <p className="msg warn">
                    组内有 {unsafeChannels.length} 个同步频道未设置工作模式，直通会绕过凭证。
                    {unsafeBackfill > 0 && ` 其中 ${unsafeBackfill} 个可按源默认回填。`}
                    {unsafeManual > 0 &&
                      ` 另有 ${unsafeManual} 个已选择跟随分组，请为它们设置非直通的显式模式。`}
                  </p>
                )}
              </>
            );
          })()}
          <Field
            label="访问范围"
            tip="归档的分组停播：不出现在订阅里，也不能播放。"
          >
            <Select
              ariaLabel="访问范围"
              value={groupForm.form.access}
              options={ACCESS}
              onChange={(next) =>
                setGroupForm({
                  ...groupForm,
                  form: { ...groupForm.form, access: next },
                })
              }
              width={200}
            />
          </Field>
          <hr className="divider" />
          <div className="section-title">质量检测</div>
          <QualityChoice
            value={groupForm.form.qualityMode}
            descriptions={{
              '': '清除本分组设置，跟随源分组、源级与全局。',
              on: '本组频道必检，覆盖源级免检。',
              off: '本组频道免检。更具体的频道仍可设为必检。',
            }}
            onChange={(qualityMode) =>
              setGroupForm({ ...groupForm, form: { ...groupForm.form, qualityMode } })
            }
          />
          {!groupForm.isNew ? (
            <p className="hint">三态为本分组设置；实际生效值见下方摘要。</p>
          ) : null}
          {groupEffectiveHint ? <p className="hint">{groupEffectiveHint}</p> : null}

          <hr className="divider" />
          <div className="section-title">失败处理（仅手工频道）</div>
          <div className="row between">
            <span className="muted">手工频道失败后从订阅隐藏</span>
            <Switch
              label="手工频道失败后从订阅隐藏"
              checked={groupForm.form.offlineOnFail}
              onChange={(offlineOnFail) =>
                setGroupForm({
                  ...groupForm,
                  form: { ...groupForm.form, offlineOnFail },
                })
              }
            />
          </div>
          <p className="hint">
            只影响手工频道的订阅输出，不删除频道。关闭后本组手工频道免检。
            同步频道由质量准入处理。
          </p>
          <NetworkBlock
            summary="网络配置 · 分组默认值，频道可以单独覆盖"
            proxy={groupForm.form.proxy}
            onProxy={(proxy) =>
              setGroupForm({ ...groupForm, form: { ...groupForm.form, proxy } })
            }
            headers={groupForm.form.headers}
            onHeaders={(headers) =>
              setGroupForm({ ...groupForm, form: { ...groupForm.form, headers } })
            }
            prefetch={groupForm.prefetch}
            onPrefetch={(prefetch) => setGroupForm({ ...groupForm, prefetch })}
          />
        </Modal>
      )}

      {channelForm && (
        <Modal
          title={channelForm.isNew ? '新建频道' : '编辑频道'}
          onClose={() => setChannelForm(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setChannelForm(null)}>
                取消
              </button>
              <button onClick={() => void saveChannel()}>保存</button>
            </>
          }
        >
          <div className="fields">
            <Field label="频道 ID" tip="用于订阅地址。建成后不能修改。" hint="建成后不能改。">
              <input
                value={channelForm.form.id}
                disabled={!channelForm.isNew}
                placeholder="如 c1"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, id: event.target.value },
                  })
                }
              />
            </Field>
            <Field label="频道名称" tip="面板与播放器里显示的频道名称。">
              <input
                value={channelForm.form.name}
                placeholder="如 CCTV-1"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, name: event.target.value },
                  })
                }
              />
            </Field>
          </div>
          {channelForm.form.sourceId !== '' && (
            <div className="fields">
              <Field
                label="订阅来源"
                tip="开启时，同步用来源覆盖名称、地址和台标。关闭时保留当前值。"
                hint={
                  channelForm.form.syncFollow
                    ? FOLLOW_HINT
                    : `${FIXED_HINT} 勾选后恢复跟随。`
                }
              >
                <div className="row">
                  <Badge tone="info">
                    来源：{sourceNames[channelForm.form.sourceId] ?? channelForm.form.sourceId}
                  </Badge>
                  <label>
                    <input
                      type="checkbox"
                      checked={channelForm.form.syncFollow}
                      onChange={(event) =>
                        setChannelForm({
                          ...channelForm,
                          form: { ...channelForm.form, syncFollow: event.target.checked },
                        })
                      }
                    />{' '}
                    跟随订阅源
                  </label>
                </div>
              </Field>
            </div>
          )}
          <div className="fields">
            <Field label="源地址" tip="频道原始地址。系统从这里读取清单与切片。">
              <input
                value={channelForm.form.url}
                placeholder="http://upstream/index.m3u8"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, url: event.target.value },
                  })
                }
              />
            </Field>
            <Field label="频道台标地址" tip="播放器列表里显示的台标地址。可以填站内路径或外部图片地址。">
              <input
                value={channelForm.form.logo}
                placeholder="/static/logo/x.png 或 https://…"
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, logo: event.target.value },
                  })
                }
              />
            </Field>
          </div>
          <div className="fields">
            <Field label="EPG 频道 ID" tip="用于匹配节目单的频道标识。留空时使用频道 ID。" hint="留空则同频道 ID。">
              <input
                value={channelForm.form.tvgId}
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, tvgId: event.target.value },
                  })
                }
              />
            </Field>
            <Field label="EPG 频道名称" tip="用于匹配节目单的频道名称。留空时使用频道名称。" hint="留空则同频道名称。">
              <input
                value={channelForm.form.tvgName}
                onChange={(event) =>
                  setChannelForm({
                    ...channelForm,
                    form: { ...channelForm.form, tvgName: event.target.value },
                  })
                }
              />
            </Field>
          </div>

          <hr className="divider" />
          <div className="section-title">地址解析</div>
          <Field
            label="地址来源"
            tip="固定地址直接读取。解析脚本先运行脚本，再使用脚本的输出。"
          >
            <Select
              ariaLabel="地址来源"
              value={channelForm.form.upstream}
              options={[
                { value: 'static', label: '固定地址', desc: '直接读取下面的源地址。' },
                { value: 'script', label: '解析脚本', desc: '先运行脚本，再把输出当作源地址。' },
              ]}
              onChange={(next) =>
                setChannelForm({
                  ...channelForm,
                  form: {
                    ...channelForm.form,
                    upstream: next as 'static' | 'script',
                  },
                })
              }
              width={160}
            />
          </Field>
          {channelForm.form.upstream === 'script' && (
            <div className="fields">
              <Field
                label="脚本"
                tip="脚本的输出就是源地址。点「管理」可上传、覆盖或删除脚本。"
                hint="位于 <缓存目录>/resolvers/。"
              >
                <div className="input-group">
                  <Select
                    ariaLabel="脚本"
                    value={channelForm.form.script}
                    options={[
                      { value: '', label: '（请选择）' },
                      ...scripts.map((name) => ({ value: name, label: name })),
                    ]}
                    onChange={(next) =>
                      setChannelForm({
                        ...channelForm,
                        form: { ...channelForm.form, script: next },
                      })
                    }
                  />
                  <button
                    className="ghost"
                    type="button"
                    title="管理解析脚本，查看脚本开发指南"
                    onClick={() => setScriptManagerOpen(true)}
                  >
                    管理
                  </button>
                </div>
              </Field>
              <Field label="脚本参数" tip="传给解析脚本的参数。不需要时留空。">
                <input
                  value={channelForm.form.scriptArg}
                  onChange={(event) =>
                    setChannelForm({
                      ...channelForm,
                      form: { ...channelForm.form, scriptArg: event.target.value },
                    })
                  }
                />
              </Field>
              <Field label="缓存秒数" tip="脚本结果的缓存时间。0 表示每次都重新运行脚本。">
                <NumberBox
                  min={0}
                  value={channelForm.form.scriptTtl}
                  onChange={(next) =>
                    setChannelForm({
                      ...channelForm,
                      form: { ...channelForm.form, scriptTtl: next },
                    })
                  }
                />
              </Field>
            </div>
          )}
          <div className="preview">
            {channelForm.form.upstream === 'script'
              ? `python3 resolvers/${channelForm.form.script || '…'} ${channelForm.form.scriptArg}`.trim()
              : channelForm.form.url || '（尚未填写）'}
            {channelForm.form.upstream === 'static' && channelForm.form.url !== '' && (
              <button
                className="icon-btn"
                title="复制"
                onClick={() => void copy(channelForm.form.url, '源地址')}
              >
                <Icon name="copy" size={13} />
              </button>
            )}
          </div>

          <Field
            label="工作模式"
            tip="频道可以单独覆盖分组的工作模式。未设置时跟随分组。"
            hint={
              channelForm.form.modeFromSource
                ? '当前值来自订阅源默认。手动修改后以频道为准。'
                : undefined
            }
          >
            <Select
              ariaLabel="工作模式"
              value={channelForm.form.mode}
              options={channelModeOptions(
                groups.find((group) => group.id === channelForm.gid)?.mode ?? 'proxy',
                channelForm.form.sourceId !== '',
                !(
                  channelForm.form.sourceId !== '' &&
                  (groups.find((group) => group.id === channelForm.gid)?.mode ?? 'proxy') ===
                    'passthrough'
                ),
              )}
              onChange={(next) =>
                setChannelForm({
                  ...channelForm,
                  form: { ...channelForm.form, mode: next, modeFromSource: false },
                })
              }
              width={220}
            />
          </Field>
          {channelForm.form.upstream === 'script' &&
            (channelForm.form.mode === 'passthrough' ||
              (channelForm.form.mode === '' &&
                (groups.find((group) => group.id === channelForm.gid)?.mode ?? 'proxy') ===
                  'passthrough')) && (
              <p className="msg warn">
                直通模式不运行解析脚本，播放器会直接使用源地址。
              </p>
            )}

          <details className="block">
            <summary>
              <Icon name="livestream" size={13} />
              回看配置
            </summary>
            <div className="row between" style={{ marginBottom: 8 }}>
              <span className="muted">保留历史切片，可以回看过去的节目。</span>
              <Switch
                label="开启回看"
                checked={channelForm.form.livestream}
                onChange={(livestream) =>
                  setChannelForm({ ...channelForm, form: { ...channelForm.form, livestream } })
                }
              />
            </div>
            {channelForm.form.livestream && (
              <div className="fields">
                <Field label="保留小时数" tip="历史切片保留的时长。0 表示不按时间限制。" hint="0 表示不限制。">
                  <NumberBox
                    min={0}
                    value={channelForm.form.timeshiftHours}
                    onChange={(next) =>
                      setChannelForm({
                        ...channelForm,
                        form: { ...channelForm.form, timeshiftHours: next },
                      })
                    }
                  />
                </Field>
                <Field label="磁盘上限（GB）" hint="0 表示不限制。">
                  <NumberBox
                    min={0}
                    value={channelForm.form.timeshiftMaxGb}
                    onChange={(next) =>
                      setChannelForm({
                        ...channelForm,
                        form: { ...channelForm.form, timeshiftMaxGb: next },
                      })
                    }
                  />
                </Field>
              </div>
            )}
          </details>

          <hr className="divider" />
          <div className="section-title">
            质量检测
            {channelMode ? (
              <Badge tone={channelMode === 'off' ? 'muted' : 'info'}>
                {channelMode === 'off' ? '免检' : '必检'}
              </Badge>
            ) : null}
          </div>
          <QualityChoice
            value={channelForm.form.qualityMode}
            descriptions={{
              '': '清除本频道设置，跟随分组、源与全局。',
              on: channelForm.form.sourceId
                ? '本频道必检，覆盖上层免检。'
                : '本频道必检，覆盖上层免检。关闭失败隐藏时仍免检。',
              off: '本频道不探测、不移出、不下线。',
            }}
            onChange={(qualityMode) =>
              setChannelForm({
                ...channelForm,
                form: { ...channelForm.form, qualityMode },
              })
            }
          />
          <p className="hint">
            {channelForm.isNew
              ? '新建频道：保存后按本层设置计算。'
              : '三态为本频道设置；实际生效值见标题徽章与下方说明。'}
          </p>
          <p className="hint">
            {channelQualitySummary(
              channelForm.isNew,
              channelForm.form.qualityMode,
              effective?.key === `${channelForm.gid}/${channelForm.form.id}` ? effective : null,
              channelForm.form.sourceId ? '' : channelForm.form.offlineOnFail,
            )}
          </p>

          <hr className="divider" />
          <div className="section-title">失败处理</div>
          {channelForm.form.sourceId ? (
            <p className="hint">
              由源门控管理，失败立即移出。源停用或删除时可选择保留频道。
            </p>
          ) : (
            <>
              <Field
                label="失败后从订阅隐藏"
                tip="仅影响订阅清单，不删除频道。仅当本频道参与质量检测时，「隐藏」才生效。"
                hint="选择「保留（不检测）」时，本频道不探测，也不会因质量失败隐藏。"
              >
                <Select
                  ariaLabel="失败后从订阅隐藏"
                  value={channelForm.form.offlineOnFail}
                  options={OFFLINE_OPTIONS}
                  onChange={(next) =>
                    setChannelForm({
                      ...channelForm,
                      form: {
                        ...channelForm.form,
                        offlineOnFail: next as ChannelForm['offlineOnFail'],
                      },
                    })
                  }
                  width={200}
                />
              </Field>
              <p className="hint">
                关闭失败隐藏是硬免检：即使质量选「必检」，本频道仍不探测。
              </p>
            </>
          )}

          <NetworkBlock
            summary="网络配置 · 留空则使用分组配置"
            proxy={channelForm.form.proxy}
            onProxy={(proxy) =>
              setChannelForm({ ...channelForm, form: { ...channelForm.form, proxy } })
            }
            headers={channelForm.form.headers}
            onHeaders={(headers) =>
              setChannelForm({ ...channelForm, form: { ...channelForm.form, headers } })
            }
            prefetch={channelForm.prefetch}
            onPrefetch={(prefetch) => setChannelForm({ ...channelForm, prefetch })}
          />
        </Modal>
      )}

      {channelForm && scriptManagerOpen && (
        <ScriptManagerModal
          kind="resolver"
          initialName={channelForm.form.script}
          onClose={() => setScriptManagerOpen(false)}
          onChanged={(saved) => {
            void loadScripts().then((names) => {
              setChannelForm((current) => {
                if (!current) return current;
                // 从脚本管理返回后直接选中刚保存的文件。
                if (saved) {
                  return {
                    ...current,
                    form: { ...current.form, upstream: 'script', script: saved },
                  };
                }
                // 选中的脚本被删除时清空，避免保存失效引用。
                if (current.form.script === '' || names.includes(current.form.script)) {
                  return current;
                }
                return { ...current, form: { ...current.form, script: '' } };
              });
            });
          }}
        />
      )}

      {importing && (
        <Modal
          title={
            importing.kind === 'm3u' ? 'M3U 导入' : importing.force ? 'JSON 覆盖导入' : 'JSON 导入'
          }
          onClose={() => setImporting(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setImporting(null)}>
                取消
              </button>
              <button
                title="按当前文本导入分组"
                disabled={importText.trim() === ''}
                onClick={() => void submitImport()}
              >
                导入
              </button>
            </>
          }
        >
          {importing.kind === 'm3u' ? (
            <Field
              label="同名分组处理"
              tip="选择导入内容遇到同名分组时怎么做。"
            >
              <Select
                ariaLabel="M3U 导入模式"
                value={m3uMode}
                options={[
                  { value: 'append', label: '跳过同名分组', desc: '只导入新分组。' },
                  { value: 'merge', label: '补齐同名分组', desc: '保留原频道，只加入缺少的。' },
                  { value: 'replace', label: '替换同名分组', desc: '整组换成导入的内容。' },
                ]}
                onChange={(next) =>
                  setM3uMode(next as 'append' | 'merge' | 'replace')
                }
                width={260}
              />
            </Field>
          ) : (
            <p className="muted">
              {importing.force
                ? '按分组 ID 覆盖：已有的分组整体替换，其余新增。'
                : '按分组 ID 追加：已有的分组跳过，其余新增。'}
            </p>
          )}
          <Field
            label={importing.kind === 'm3u' ? 'M3U 文本' : '分组 JSON 数组'}
            tip="导入会新增或覆盖分组。重复的频道 ID 按所选方式处理。"
          >
            <textarea
              style={{ minHeight: 300 }}
              placeholder={
                importing.kind === 'm3u'
                  ? '#EXTM3U\n#EXTINF:-1 tvg-id="cctv1" group-title="央视",CCTV-1\nhttp://…'
                  : '[{ "id": "cctv", "name": "央视", "mode": "proxy", "channels": [] }]'
              }
              value={importText}
              onChange={(event) => setImportText(event.target.value)}
            />
          </Field>
        </Modal>
      )}

      {tracks && (
        <Modal
          title={`轨道 ${tracks.gid}/${tracks.cid}`}
          onClose={() => setTracks(null)}
          footer={
            <button className="ghost" onClick={() => setTracks(null)}>
              关闭
            </button>
          }
        >
          <pre className="mono" style={{ whiteSpace: 'pre-wrap' }}>
            {tracks.body}
          </pre>
        </Modal>
      )}

      {confirmBatch ? (
        <Confirm
          title="批量删除选中项？"
          text={
            selected.length > 0 && selectedLooseChannels.length > 0
              ? `将删除选中的 ${selected.length} 个分组及其全部频道，以及 ${selectedLooseChannels.length} 个其他频道。这个操作不能撤销。`
              : selected.length > 0
                ? `将删除选中的 ${selected.length} 个分组及其全部频道。这个操作不能撤销。`
                : `将删除选中的 ${selectedLooseChannels.length} 个频道。这个操作不能撤销。`
          }
          confirmText="删除选中项"
          onCancel={() => setConfirmBatch(false)}
          onConfirm={() => {
            setConfirmBatch(false);
            void removeSelected();
          }}
        />
      ) : null}

      {removing && (
        <Confirm
          title={removing.kind === 'group' ? '删除分组' : '删除频道'}
          text={
            removing.synced
              ? `确认删除「${removing.label}」？此操作不可撤销。这个频道来自订阅源，删除后会加入排除列表，下次同步不会恢复。`
              : `确认删除「${removing.label}」？此操作不可撤销。`
          }
          onCancel={() => setRemoving(null)}
          onConfirm={() => void doRemove()}
        />
      )}

      {qualityConfirm ? (
        <Confirm
          title="重新校验这个频道？"
          text={
            qualityConfirm.measureOnly === true
              ? `将测量「${qualityConfirm.label}」。质量检测已关闭，只测量，不移出。`
              : qualityConfirm.measureOnly === false
                ? `将校验「${qualityConfirm.label}」。失败会立即从分组移出。`
                : `将校验「${qualityConfirm.label}」。失败后是否移出取决于全局质量开关。`
          }
          confirmText="开始校验"
          onCancel={() => setQualityConfirm(null)}
          onConfirm={() => {
            const target = qualityConfirm;
            setQualityConfirm(null);
            void checkQuality(target.gid, target.cid, qualityIgnoreCache);
          }}
        >
          <BypassCacheOption
            checked={qualityIgnoreCache}
            onChange={setQualityIgnoreCache}
          />
        </Confirm>
      ) : null}

      {sortViewGroup && (
        <SortViewDialog
          group={groups.find((item) => item.id === sortViewGroup.id) ?? sortViewGroup}
          sourceNames={sourceNames}
          onClose={() => setSortViewGroup(null)}
          onSaved={async (message) => {
            const reloaded = await load(true);
            setSortViewGroup(null);
            if (reloaded) ok(message);
            else err(`${message}，但列表刷新失败，请手动刷新`);
          }}
          onError={(message) => err(message)}
          onDirtyChange={onDirtyChange}
        />
      )}

      {node}
    </>
  );
}
