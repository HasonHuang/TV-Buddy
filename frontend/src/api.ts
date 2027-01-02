/** 面板接口客户端。 */

const TOKEN_KEY = 'tv_buddy_token';
const ROLE_KEY = 'tv_buddy_role';

export function getToken(): string {
  return localStorage.getItem(TOKEN_KEY) ?? '';
}

export function setToken(token: string): void {
  localStorage.setItem(TOKEN_KEY, token);
}

/** 登录时记下的角色。只用来决定侧栏显示，权限由服务端判定。 */
export function getRole(): 'admin' | 'user' | null {
  const value = localStorage.getItem(ROLE_KEY);
  return value === 'admin' || value === 'user' ? value : null;
}

export function setRole(role: 'admin' | 'user'): void {
  localStorage.setItem(ROLE_KEY, role);
}

export function clearToken(): void {
  localStorage.removeItem(TOKEN_KEY);
  localStorage.removeItem(ROLE_KEY);
}

/** 带状态码的接口错误。 */
export class ApiError extends Error {
  readonly status: number;
  /** 服务端给的错误码，如 `stale_revision`、`content_exists`。 */
  readonly code: string;
  /** 服务端给的失败原因，如 `unsupported_scheme`、`limit`。 */
  readonly reason: string;
  readonly ruleIndex?: number;
  readonly field?: string;
  readonly patternIndex?: number;

  constructor(
    status: number,
    message: string,
    code = '',
    reason = '',
    extra?: { ruleIndex?: number; field?: string; patternIndex?: number },
  ) {
    super(message);
    this.status = status;
    this.code = code;
    this.reason = reason;
    this.ruleIndex = extra?.ruleIndex;
    this.field = extra?.field;
    this.patternIndex = extra?.patternIndex;
  }
}

/** 未登录事件：由 App 监听，用来回到登录卡。 */
export const UNAUTHORIZED_EVENT = 'tv-buddy:unauthorized';

/** 调用 `/api/panel/*`；自动带 Bearer token。401 时清除 token 并广播。 */
export async function api<T>(
  method: string,
  path: string,
  body?: unknown,
  init?: { signal?: AbortSignal },
): Promise<T> {
  const headers: Record<string, string> = {};
  const token = getToken();
  if (token) headers.Authorization = `Bearer ${token}`;
  if (body !== undefined) headers['Content-Type'] = 'application/json';

  const response = await fetch(`/api/panel${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: init?.signal,
  });

  if (response.status === 401) {
    clearToken();
    window.dispatchEvent(new Event(UNAUTHORIZED_EVENT));
  }

  if (!response.ok) {
    let message = `${response.status} ${response.statusText}`;
    let code = '';
    let reason = '';
    try {
      const data = (await response.json()) as {
        error?: string;
        code?: string;
        reason?: string;
        rule_index?: number;
        field?: string;
        pattern_index?: number;
      };
      if (data.error) message = data.error;
      if (data.code) code = data.code;
      if (data.reason) reason = data.reason;
      throw new ApiError(response.status, message, code, reason, {
        ruleIndex: data.rule_index,
        field: data.field,
        patternIndex: data.pattern_index,
      });
    } catch (error) {
      if (error instanceof ApiError) throw error;
    }
    throw new ApiError(response.status, message, code, reason);
  }
  return (await response.json()) as T;
}

/** 调用 `/api/panel/*` 并取纯文本正文（如 `text/plain` 的匹配报告）。 */
export async function apiText(method: string, path: string): Promise<string> {
  const headers: Record<string, string> = {};
  const token = getToken();
  if (token) headers.Authorization = `Bearer ${token}`;

  const response = await fetch(`/api/panel${path}`, { method, headers });
  if (response.status === 401) {
    clearToken();
    window.dispatchEvent(new Event(UNAUTHORIZED_EVENT));
  }
  if (!response.ok) {
    let message = `${response.status} ${response.statusText}`;
    const body = await response.text().catch(() => '');
    if (body.trim() !== '') message = body.trim();
    throw new ApiError(response.status, message);
  }
  return response.text();
}

/**
 * 保存整份配置。带上 `revision` 并发令牌。
 *
 * 配置已被别处更新时抛出 `ApiError`，`code = "stale_revision"`。
 * 调用方应重新加载配置，不要覆盖。
 */
export async function putConfig<T extends Record<string, unknown>>(
  config: T,
): Promise<number> {
  const result = await api<{ ok: boolean; revision: number }>('PUT', '/config', config);
  return result.revision;
}

/** 复制文本。剪贴板不可用时回退到临时输入框。 */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const input = document.createElement('textarea');
    input.value = text;
    document.body.appendChild(input);
    input.select();
    const ok = document.execCommand('copy');
    document.body.removeChild(input);
    return ok;
  }
}

/** 质量判定原因。与后端结果记录的 `reason` 一致。 */
export type QualityReason =
  | 'pass'
  | 'unreachable'
  | 'speed_low'
  | 'resolution_low'
  | 'resolution_high'
  | 'delay_high'
  | 'probe_error'
  | 'url_duplicate'
  | 'target_missing'
  | 'source_removed'
  | 'source_disabled'
  | 'source_changed'
  | 'budget'
  | 'cancelled'
  | 'guard'
  | 'unknown';

/** 结果动作用途。 */
export type QualityAction =
  | 'admitted'
  | 'rejected'
  | 'removed'
  | 'kept'
  | 'hidden'
  | 'source_removed'
  | 'held'
  | 'removal_paused'
  | 'skipped';

/** 单频道质量结果。字段来自 `GET /quality/results`。 */
export type QualityResult = {
  key: string;
  scope: 'sync' | 'manual' | string;
  source_id: string;
  source_key: string;
  gid: string;
  cid: string;
  name: string;
  target_group: string;
  /** 地址哈希。 */
  url_hash: string;
  /** 频道地址。结果页用于展示和复制。 */
  url?: string;
  action: QualityAction | string;
  reason: QualityReason;
  ok: boolean;
  delay_ms: number | null;
  speed_mib: number | null;
  resolution: string;
  http_status: number | null;
  checked_at: number;
  /** 真实测量时间。非探测事件用事件时间。 */
  measured_at: number;
  /** 判定是否复用通过测量。 */
  cached: boolean;
  /** 失败或暂停重试次数。通过时归零。 */
  attempts: number;
  /** 判定对应的源代次。手动频道为 0。 */
  source_generation: number;
  /** 产生 held 或 removal_paused 的 guard 范围。 */
  guard_scope: string;
  next_check_at: number;
  first_fail_at: number | null;
  rule_hash: string;
  /** 产生该结果的校验任务。结果接口可能对旧数据返回空串。 */
  run_id?: string;
  /** 当前频道是否跟随来源；固定来源的频道失败后不移出。 */
  sync_follow?: boolean;
  /** 分组页徽章兼容字段；结果接口不返回时按最新结果推导。 */
  hidden?: boolean;
  stale?: boolean;
};

/** 一次校验任务的进度。 */
export type QualityRun = {
  run_id: string;
  trigger: string;
  phase: string;
  started_at: number;
  total: number;
  tested: number;
  valid: number;
  admitted: number;
  removed: number;
  rejected: number;
  skipped: number;
  hidden: number;
  bytes: number;
  cancelled: boolean;
  finished: boolean;
  paused_by_guard: boolean;
  measure_only: boolean;
  /** 本轮未测完。未覆盖频道保持原结果。 */
  truncated: boolean;
  /** 本轮未覆盖的频道数。 */
  remaining: number;
  /** `budget`、`time`、`cancelled` 或 `limit`。空串表示未截断。 */
  truncate_reason: string;
  error: string | null;
  /** 父运行状态。 */
  state: 'queued' | 'active' | 'paused' | 'done' | 'cancelled' | 'failed' | string;
  /** 子任务列表（按槽）。 */
  children: Array<{
    slot: string;
    state: 'pending' | 'running' | 'done' | 'cancelled' | 'failed' | string;
    task_id: string | null;
  }>;
  /** 手动等待队列 1-based 名次；活动或非手动父运行填 0。 */
  queue_position: number;
  /** 排队等待秒数。 */
  queued_secs: number;
  /** 真实探测数。 */
  real_probes: number;
  /** 缓存复用数。 */
  cache_reused: number;
  /** Host 缓存复用数。 */
  host_reused: number;
};

/** 进程级探测缓存累计统计。 */
export type QualityCacheStats = {
  entries: number;
  hits: number;
  misses: number;
  expired: number;
  evicted: number;
  single_flight_merged: number;
  bypassed: number;
  epoch: number;
};

export type QualityStatus = {
  enabled: boolean;
  quality_enabled: boolean;
  running: boolean;
  run: QualityRun | null;
  schedule: {
    mode: 'interval' | 'cron' | 'daily' | string;
    interval_hours: number;
    cron: string;
    daily_times: string[];
    next_run_at: number;
  };
  counts: {
    admitted: number;
    removed_7d: number;
    probe_errors_7d: number;
    /** 显式免检频道数。 */
    exempt?: number;
    sources: number;
  };
  /** 探测缓存统计。 */
  cache: QualityCacheStats;
  source_errors: Array<{ id: string; name: string; error: string }>;
  guard: {
    enabled: boolean;
    max_remove_ratio: number;
    min_remove_count: number;
    tripped: boolean;
    quality_tripped: boolean;
    sync_tripped: boolean;
  };
  ffprobe: {
    installed: boolean;
    enabled: boolean;
    ready: boolean;
    note: string;
  };
};

/** 同步源的门控状态。 */
export type QualitySource = {
  id: string;
  name: string;
  enabled: boolean;
  channels: number;
  gate_enabled: boolean;
  phase: string;
  error: string | null;
  tested: number;
  admitted: number;
  rejected: number;
  removed: number;
  paused: boolean;
  pause_reason: string;
  truncated: boolean;
  cursor: string;
  remaining: number;
  last_at: number;
};

/** 质量覆盖的宽类型。保留阈值字段与未知键。 */
export type QualityOverrideLike = {
  enabled?: boolean | null;
  min_speed_mib?: number | null;
  fallback_speed_mib?: number | null;
  max_delay_ms?: number | null;
  min_resolution?: string | null;
  max_resolution?: string | null;
  resolution_speed_map?: Record<string, number> | null;
  host_cache?: boolean | null;
  stale_keep_secs?: number | null;
  [key: string]: unknown;
};

/** 某个频道或全局的有效规则。 */
export type QualityEffective = {
  rules: {
    enabled: boolean;
    min_speed_mib: number;
    fallback_speed_mib: number;
    max_delay_ms: number;
    min_resolution_px: number | null;
    max_resolution_px: number | null;
    host_cache: boolean;
  };
  source_layer: 'channel' | 'group' | 'source' | 'global' | string;
  /** 只有 gid+cid 都命中时才有值。 */
  exempt: boolean | null;
  exempt_layer: string | null;
};

/** 当前免检频道。 */
export type QualityExemption = { gid: string; cid: string; layer: string };

/** 全局 `[quality]` 配置里质量校验页使用的字段。 */
export type QualityCfg = {
  enabled: boolean;
  probe_mode: string;
  schedule: string;
  interval_hours: number;
  cron: string;
  daily_times: string[];
  timeout_secs: number;
  speed_timeout_secs: number;
  concurrency: number;
  /** 同时处理的槽任务数。1–32；有效值不超过 `concurrency`。 */
  worker_count: number;
  /** 队列回滚开关。默认 true。 */
  queue_enabled: boolean;
  /** 测量缓存开关。默认 true。 */
  probe_cache_enabled: boolean;
  /** 正缓存窗口（秒）。0–600；0 表示关闭。 */
  probe_cache_ttl_secs: number;
  /** 缓存 LRU 条目上限。16–16384。 */
  probe_cache_max_entries: number;
  guard_enabled: boolean;
  max_remove_ratio: number;
  min_remove_count: number;
  result_retention_days: number;
  budget_mb_per_run: number;
  max_channels_per_run: number;
  gate_time_budget_secs: number;
  stale_keep_secs: number;
  ffprobe: boolean;
  ffprobe_timeout_secs: number;
  probe_concurrency: number;
  max_ffprobe_per_run: number;
  ffprobe_min_speed_mib: number;
  ffprobe_sample_kb: number;
  sample_bytes_kb: number;
  sample_secs: number;
  sample_segments: number;
  [key: string]: unknown;
};

export type QualityScope =
  | 'all'
  | 'source'
  | 'group'
  | 'channel'
  | 'source_group'
  | 'source_channel';

/** 手动校验请求。`bypassCache` 默认 true；绕过缓存与账本复用。 */
export type QualityRunRequest = {
  mode?: 'quick' | 'full';
  bypassCache?: boolean;
} & (
  | { scope: 'all' }
  | { scope: 'source' | 'group' | 'channel'; id: string }
  | { scope: 'source_group'; source: string; group: string }
  | { scope: 'source_channel'; source: string; key: string }
);

/** 手动校验入队响应。`position` 为队列位置，0 表示立即运行。 */
export type QualityRunQueued = {
  ok: boolean;
  run_id: string;
  /** 前方等待数；0 表示立即作为活动运行。 */
  queued: number;
  position: number;
  parent_run_id: string;
  measure_only: boolean;
  bypass_cache: boolean;
};

/** 读取质量校验状态。 */
export function fetchQualityStatus(): Promise<QualityStatus> {
  return api<QualityStatus>('GET', '/quality/status');
}

/** 读取质量结果。可按来源、分组、频道、动作、原因与关键字过滤。 */
export function fetchQualityResults(params: {
  source_id?: string;
  gid?: string;
  cid?: string;
  action?: string;
  reason?: string;
  q?: string;
  limit?: number;
  offset?: number;
} = {}): Promise<{ total: number; last_run_id?: string; items: QualityResult[] }> {
  const search = new URLSearchParams();
  if (params.source_id) search.set('source_id', params.source_id);
  if (params.gid) search.set('gid', params.gid);
  if (params.cid) search.set('cid', params.cid);
  if (params.action) search.set('action', params.action);
  if (params.reason) search.set('reason', params.reason);
  if (params.q) search.set('q', params.q);
  if (params.limit !== undefined) search.set('limit', String(params.limit));
  if (params.offset !== undefined) search.set('offset', String(params.offset));
  const query = search.toString();
  return api<{ total: number; last_run_id?: string; items: QualityResult[] }>(
    'GET',
    `/quality/results${query ? `?${query}` : ''}`,
  );
}

/** 读取同步源门控统计。 */
export function fetchQualitySources(): Promise<{ items: QualitySource[] }> {
  return api<{ items: QualitySource[] }>('GET', '/quality/sources');
}

/** 读取有效规则与来源层级。 */
export function fetchQualityEffective(params: {
  source_id?: string;
  gid?: string;
  cid?: string;
} = {}): Promise<QualityEffective> {
  const search = new URLSearchParams();
  if (params.source_id) search.set('source_id', params.source_id);
  if (params.gid) search.set('gid', params.gid);
  if (params.cid) search.set('cid', params.cid);
  const query = search.toString();
  return api<QualityEffective>('GET', `/quality/effective${query ? `?${query}` : ''}`);
}

/** 读取当前免检频道。 */
export function fetchQualityExemptions(): Promise<{ items: QualityExemption[] }> {
  return api<{ items: QualityExemption[] }>('GET', '/quality/exemptions');
}

/** 发起一次手动质量校验。
 *
 * 兼容旧调用 `runQuality(scope, id?, mode?, bypassCache?)`。
 * 新范围使用对象参数：`source_group` 传 `source` + `group`，
 * `source_channel` 传 `source` + `key`。`bypassCache` 默认真。
 */
export function runQuality(request: QualityRunRequest): Promise<QualityRunQueued>;
export function runQuality(
  scope: QualityScope,
  id?: string,
  mode?: 'quick' | 'full',
  bypassCache?: boolean,
): Promise<QualityRunQueued>;
export function runQuality(
  scopeOrRequest: QualityScope | QualityRunRequest,
  id?: string,
  mode: 'quick' | 'full' = 'quick',
  bypassCache = true,
): Promise<QualityRunQueued> {
  if (typeof scopeOrRequest === 'string') {
    return api<QualityRunQueued>('POST', '/quality/run', {
      scope: scopeOrRequest,
      ...(id ? { id } : {}),
      run_mode: mode,
      bypass_cache: bypassCache,
    });
  }
  const request = scopeOrRequest;
  const base = {
    run_mode: request.mode ?? 'quick',
    bypass_cache: request.bypassCache ?? true,
  };
  switch (request.scope) {
    case 'all':
      return api<QualityRunQueued>('POST', '/quality/run', {
        scope: 'all',
        ...base,
      });
    case 'source':
    case 'group':
    case 'channel':
      return api<QualityRunQueued>('POST', '/quality/run', {
        scope: request.scope,
        id: request.id,
        ...base,
      });
    case 'source_group':
      return api<QualityRunQueued>('POST', '/quality/run', {
        scope: 'source_group',
        source: request.source,
        group: request.group,
        ...base,
      });
    case 'source_channel':
      return api<QualityRunQueued>('POST', '/quality/run', {
        scope: 'source_channel',
        source: request.source,
        key: request.key,
        ...base,
      });
  }
}

/** 取消当前质量任务；可指定排队或活动运行 id。 */
export function cancelQuality(
  runId?: string,
): Promise<{ ok: boolean; running: boolean; cancelled: string[] }> {
  return api<{ ok: boolean; running: boolean; cancelled: string[] }>(
    'POST',
    '/quality/cancel',
    runId ? { run_id: runId } : undefined,
  );
}

/** 预览 cron、按小时周期或每天时间的未来 3 次运行时间。 */
export function previewQualitySchedule(input: {
  mode: 'interval' | 'cron' | 'daily';
  interval_hours?: number;
  cron?: string;
  daily_times?: string[];
}): Promise<{ times: number[] }> {
  return api<{ times: number[] }>('POST', '/quality/schedule/preview', input);
}

/** 名称规则里的一个匹配值。 */
export type NameRuleValue = {
  /** `literal`、`contains`、`wildcard` 或 `regex`。 */
  kind?: string;
  pattern?: string;
};

/** 线格式名称规则。单值用 `kind` + `pattern`；多值用 `values`。 */
export type NameRule = {
  kind?: string;
  pattern?: string;
  values?: NameRuleValue[];
  replacement: string;
};

/** 频道单独目标分组。 */
export type ChannelGroupTarget = {
  /** `map`、`existing` 或 `new`。 */
  mode: string;
  /** `map` / `new`：目标组名；`existing`：已有分组 id。 */
  value: string;
};

/** 频道级名称覆盖与输出动作。 */
export type ChannelOverride = {
  tvg_id?: string;
  name?: string;
  group?: string;
  url_hash?: string;
  new_name?: string | null;
  /** `default`、`keep` 或 `exclude`。 */
  action?: string;
  /** 单独目标分组。缺省表示跟随分组目标。 */
  target_group?: ChannelGroupTarget | null;
};

/** 预检返回的逐频道行。 */
export type PreviewChannel = {
  key: string;
  raw_name: string;
  base_name: string;
  final_name: string;
  group: string;
  original_group: string;
  tvg_id: string;
  /** 上游频道地址。 */
  url: string;
  url_hash: string;
  /** 地址键哈希。忽略 `$描述` 后缀。 */
  address_hash: string;
  base_state: string;
  state: string;
  action: string;
  rule: number | null;
  /** 命中的匹配值下标，0 起。 */
  value_index?: number | null;
  rule_scope: string | null;
  name_from_channel: boolean;
  empty_name: boolean;
  fixed: boolean;
  current_name: string | null;
  /** 生效的频道单独目标。跟随分组目标时为 null。 */
  channel_target?: { mode: string; value: string } | null;
  /** 命中的覆盖键。回退匹配时与行键不同。 */
  override_key?: string | null;
  /** 命中的全局频道匹配规则。 */
  global_match?: {
    rule_id: string;
    rule_index: number;
    target_group: string;
    target_name: string;
  } | null;
};

/** 全局频道匹配规则。 */
export type GroupMatchRule = {
  id: string;
  enabled: boolean;
  /** `all` 或 `selected`。 */
  source_scope: string;
  sources: string[];
  /** 限定的上游原分组名。空列表表示不限制分组。 */
  groups: string[];
  target_group: string;
  include: string[];
  exclude: string[];
};

export type PreviewNameSample = {
  name: string;
  final_name: string;
  rule: number | null;
  /** 命中的匹配值下标，0 起。 */
  value_index?: number | null;
  rule_scope: string | null;
  group: string;
  tvg_id: string;
  from_override: boolean;
};

export type PreviewCounts = {
  total: number;
  after_group: number;
  after_global_exclude: number;
  after_include: number;
  after_exclude: number;
  after_group_include: number;
  members: number;
  visible: number;
  output_excluded: number;
  kept_rescued: number;
  name_changed: number;
  rule_name_changed: number;
  global_rule_name_changed: number;
  channel_name_changed: number;
  empty_name: number;
  ambiguous: number;
  orphan: number;
  group_not_in_include: number;
  rule_hits: number[];
  global_rule_hits: number[];
};

/** 预检分组汇总。`target_kind=merge_existing` 时 `target` 是分组 gid。 */
export type PreviewGroup = {
  original: string;
  target: string | null;
  target_kind: string;
  total: number;
  members: number;
  visible: number;
  output_excluded: number;
  kept_rescued: number;
  group_dropped: number;
  global_excluded: number;
  not_in_include: number;
  source_excluded: number;
  group_not_in_include: number;
  after_group_include: number;
  filtered: number;
  ambiguous: number;
  /** 生效的频道单独目标数。 */
  channel_targets?: number;
  /** 按目标显示名聚合的频道单独目标数。 */
  channel_target_groups?: {
    name: string;
    mode: string;
    inherit?: boolean;
    count: number;
  }[];
  global_matches?: number;
  global_match_groups?: {
    rule_id: string;
    rule_index: number;
    target_group: string;
    target_name: string;
    count: number;
  }[];
};

export type PreviewRuleSample = {
  raw_name: string;
  final_name: string;
  group: string;
  from_override: boolean;
  /** 命中的匹配值下标，0 起。 */
  value_index?: number;
};

export type PreviewRuleValueStat = {
  index: number;
  hits: number;
  changed: number;
  empty: number;
};

export type PreviewRuleStat = {
  index: number;
  hits: number;
  changed: number;
  empty: number;
  /** 与规则配置的匹配值按下标对齐。旧响应可能没有该字段。 */
  value_stats?: PreviewRuleValueStat[];
  samples: PreviewRuleSample[];
};

export type PreviewSnapshotMeta = {
  id: string;
  fetched_at: number;
  expires_at: number;
};

export type PreviewSync = {
  add: number;
  update: number;
  remove: number;
  groups_add: number;
  groups_remove: number;
  groups_rename: number;
  skipped_duplicates: number;
  guard: {
    over_limit: boolean;
    empty: boolean;
    max_channels: number;
    allow_empty: boolean;
  };
};

/** `/api/panel/subs/preview` 的响应。 */
export type SubsPreview = {
  kept: number;
  members: number;
  visible: number;
  output_excluded: number;
  kept_rescued: number;
  sample: { name: string; group: string; tvg_id: string }[];
  name_sample: PreviewNameSample[];
  snapshot: PreviewSnapshotMeta | null;
  groups: PreviewGroup[];
  rule_stats: PreviewRuleStat[];
  global_rule_stats: PreviewRuleStat[];
  counts: PreviewCounts;
  warnings: string[];
  channel_total: number;
  channels_truncated: boolean;
  channels_scope_total: number;
  channels_scope_truncated: boolean;
  channels?: PreviewChannel[];
  sync?: PreviewSync | null;
  trace: {
    total: number;
    after_group: number;
    after_global_exclude: number;
    after_include: number;
    after_exclude: number;
    after_group_include: number;
    dropped_groups: string[];
    out_groups: { name: string; count: number }[];
  };
};

/** 订阅源配置。字段较多，质量页只读写需要的一小部分。 */
export type PlaylistSourceConfig = {
  id: string;
  name?: string;
  mode?: string;
  enabled?: boolean;
  quality?: Record<string, unknown> | null;
  [key: string]: unknown;
};

/** 读取订阅源配置。 */
export function fetchPlaylistSources(): Promise<{ sources: PlaylistSourceConfig[] }> {
  return api<{ sources: PlaylistSourceConfig[] }>('GET', '/playlist');
}

/** 保存一个订阅源。 */
export function updatePlaylistSource(
  id: string,
  source: PlaylistSourceConfig,
): Promise<{ ok: boolean; source: PlaylistSourceConfig; detached: number }> {
  return api<{ ok: boolean; source: PlaylistSourceConfig; detached: number }>(
    'PUT',
    `/playlist/sources/${encodeURIComponent(id)}`,
    source,
  );
}

/** 触发一个托管源同步。 */
export function syncPlaylistSource(id: string): Promise<{ ok: boolean; queued?: number }> {
  return api<{ ok: boolean; queued?: number }>('POST', '/subs/sync', { id });
}

/** 停用源。`keepChannels=false` 时同时移出频道。 */
export function disableQualitySource(
  id: string,
  keepChannels: boolean,
): Promise<{ ok: boolean }> {
  return api<{ ok: boolean }>('POST', `/playlist/sources/${encodeURIComponent(id)}/disable`, {
    keep_channels: keepChannels,
  });
}

/** 启用源；同步源会排入同步。 */
export function enableQualitySource(id: string): Promise<{ ok: boolean; queued: boolean }> {
  return api<{ ok: boolean; queued: boolean }>(
    'POST',
    `/playlist/sources/${encodeURIComponent(id)}/enable`,
  );
}

/** 删除源。`keepContent=true` 时频道保留为本地频道。 */
export function deleteQualitySource(
  id: string,
  keepContent: boolean,
): Promise<{ ok: boolean; channels: number; to_manual: boolean }> {
  return api<{ ok: boolean; channels: number; to_manual: boolean }>(
    'DELETE',
    `/playlist/sources/${encodeURIComponent(id)}?keep_content=${keepContent ? 1 : 0}`,
  );
}
