/** EPG 配置页：源、频道绑定、关键字规则。 */

import { Fragment, useCallback, useEffect, useMemo, useRef, useState } from 'react';

import { api } from './api';
import { type Header, headersToText, parseHeaders } from './headers';
import { ScriptManagerModal } from './scripts';
import {
  Badge,
  Card,
  Confirm,
  Empty,
  Field,
  ListPager,
  Loading,
  Modal,
  Select,
  Switch,
  usePagedList,
  useToast,
} from './ui';

type SourceUrl = {
  url: string;
  priority: number;
  user_agent: string;
  headers: Header[];
};

export type Source = {
  id: string;
  name: string;
  enabled: boolean;
  kind: string;
  urls: SourceUrl[];
  refresh_secs: number;
  priority: number;
  script: string;
  output_files: string[];
  timeout_secs: number;
  tz_shift_mins: number;
  last_fetch_started_at_ms?: number | null;
  last_fetch_finished_at_ms?: number | null;
  last_fetch_ok?: boolean;
  last_error?: string | null;
  channels?: number;
  programmes?: number;
  coverage_start_ms?: number | null;
  coverage_end_ms?: number | null;
  url_statuses?: UrlStatus[];
};

type UrlStatus = {
  url: string;
  priority: number;
  last_fetch_started_at_ms?: number | null;
  last_fetch_finished_at_ms?: number | null;
  last_fetch_ok: boolean;
  last_error?: string | null;
  channels: number;
  programmes: number;
};

export type BindingRow = {
  gid: string;
  cid: string;
  name: string;
  group_id: string;
  group_name: string;
  out_id: string;
  source_id: string;
  source_name: string;
  raw_channel_id: string;
  upstream_display_name: string;
  origin: 'auto' | 'manual' | 'none' | string;
  updated_at_ms: number;
  match_via: string;
  programmes: number;
};

type SourceChannel = {
  id: string;
  display_names: string[];
  source_id: string;
  source_name: string;
};

type Condition = {
  op: 'all' | 'any' | 'not' | string;
  keywords: string[];
  groups: Condition[];
};

type Rule = {
  id: string;
  name: string;
  gid: string;
  cid: string;
  condition: Condition;
  action: 'record' | 'start' | 'stop' | string;
  lead_secs: number;
  tail_secs: number;
  output_dir: string;
  name_template: string;
  enabled: boolean;
  created_at_ms: number;
  updated_at_ms: number;
};

type RuleRow = {
  rule: Rule;
  group_name: string;
  channel_name: string;
};

type PreviewMatch = {
  title: string;
  start: string;
  stop: string;
  start_epoch: number;
  stop_epoch: number;
  disp_start: string;
  disp_end: string;
  duration_secs: number;
};

const ORIGIN_LABEL: Record<string, string> = {
  auto: '自动',
  manual: '手动',
  none: '未绑定',
};

const MATCH_VIA_LABEL: Record<string, string> = {
  manual: '手动',
  'tvg-id': 'TVG ID',
  name: '名称',
  id: '源频道 ID',
  duplicate: '重复输出 ID',
  none: '未匹配',
};

/** 匹配方式的显示名称。未知值原样显示。 */
export function matchViaLabel(via: string): string {
  if (!via) return '—';
  return MATCH_VIA_LABEL[via] ?? via;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function timeAgo(ms?: number | null): string {
  if (!ms) return '—';
  const seconds = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (seconds < 60) return `${seconds} 秒前`;
  if (seconds < 3600) return `${Math.round(seconds / 60)} 分钟前`;
  if (seconds < 86400) return `${Math.round(seconds / 3600)} 小时前`;
  return `${Math.round(seconds / 86400)} 天前`;
}

function dateOf(ms?: number | null): string {
  if (!ms) return '—';
  return new Date(ms).toLocaleString();
}

function toSourcePayload(source: Source): Source {
  return {
    id: source.id,
    name: source.name,
    enabled: source.enabled,
    kind: source.kind,
    urls: source.urls.map((url) => ({
      url: url.url,
      priority: Number(url.priority) || 0,
      user_agent: url.user_agent,
      headers: url.headers,
    })),
    refresh_secs: Number(source.refresh_secs) || 0,
    priority: Number(source.priority) || 0,
    script: source.script,
    output_files: source.output_files,
    timeout_secs: Number(source.timeout_secs) || 0,
    tz_shift_mins: Number(source.tz_shift_mins) || 0,
  };
}

/* ---------------- 源 ---------------- */

type UrlForm = {
  id: string;
  url: string;
  priority: string;
  user_agent: string;
  headers: string;
};

type SourceForm = {
  id: string;
  name: string;
  enabled: boolean;
  kind: string;
  urls: UrlForm[];
  refresh_mins: string;
  priority: string;
  script: string;
  output_files: string;
  timeout_secs: string;
  tz_shift_mins: string;
};

let nextUrlFormId = 0;

function newUrlFormId(): string {
  nextUrlFormId += 1;
  return `url-${nextUrlFormId}`;
}

function emptyUrl(): UrlForm {
  return { id: newUrlFormId(), url: '', priority: '0', user_agent: '', headers: '' };
}

function formOf(source?: Source): SourceForm {
  if (!source) {
    return {
      id: '',
      name: '',
      enabled: true,
      kind: 'xml',
      urls: [emptyUrl()],
      refresh_mins: '360',
      priority: '0',
      script: '',
      output_files: '',
      timeout_secs: '0',
      tz_shift_mins: '0',
    };
  }
  return {
    id: source.id,
    name: source.name,
    enabled: source.enabled,
    kind: source.kind || 'xml',
    urls:
      source.urls.length > 0
        ? source.urls.map((url) => ({
            id: newUrlFormId(),
            url: url.url,
            priority: String(url.priority ?? 0),
            user_agent: url.user_agent ?? '',
            headers: headersToText(url.headers ?? []),
          }))
        : [emptyUrl()],
    refresh_mins: String(Math.round((source.refresh_secs || 0) / 60)),
    priority: String(source.priority ?? 0),
    script: source.script ?? '',
    output_files: (source.output_files ?? []).join(', '),
    timeout_secs: String(source.timeout_secs ?? 0),
    tz_shift_mins: String(source.tz_shift_mins ?? 0),
  };
}

function payloadOf(form: SourceForm): Source {
  return {
    id: form.id,
    name: form.name,
    enabled: form.enabled,
    kind: form.kind,
    urls: form.urls
      .filter((url) => url.url.trim() !== '')
      .map((url) => ({
        url: url.url.trim(),
        priority: Number(url.priority) || 0,
        user_agent: url.user_agent.trim(),
        headers: parseHeaders(url.headers),
      })),
    refresh_secs: Math.max(0, Math.round((Number(form.refresh_mins) || 0) * 60)),
    priority: Number(form.priority) || 0,
    script: form.script.trim(),
    output_files: form.output_files
      .split(',')
      .map((item) => item.trim())
      .filter(Boolean),
    timeout_secs: Math.max(0, Number(form.timeout_secs) || 0),
    tz_shift_mins: Number(form.tz_shift_mins) || 0,
  };
}

function sourceErrorLines(source: Source): string[] {
  const lines: string[] = [];
  if (source.last_error) lines.push(source.last_error);
  for (const status of source.url_statuses ?? []) {
    if (status.last_error && !lines.includes(status.last_error)) {
      lines.push(status.last_error);
    }
  }
  return lines;
}

function sourceStatus(source: Source): { tone: string; label: string } {
  if (!source.enabled) return { tone: 'muted', label: '已停用' };
  if (!source.last_fetch_started_at_ms) return { tone: 'muted', label: '未采集' };
  return source.last_fetch_ok
    ? { tone: 'ok', label: '正常' }
    : { tone: 'danger', label: '失败' };
}

function sourceFilterState(source: Source): string {
  if (!source.enabled) return 'disabled';
  if (!source.last_fetch_started_at_ms) return 'never';
  return source.last_fetch_ok ? 'ok' : 'fail';
}

function UrlEditor({
  index,
  url,
  total,
  invalid,
  onChange,
  onRemove,
}: {
  index: number;
  url: UrlForm;
  total: number;
  invalid: boolean;
  onChange: (key: keyof UrlForm, value: string) => void;
  onRemove: () => void;
}) {
  const hasAdvanced = url.user_agent.trim() !== '' || url.headers.trim() !== '';
  const [openAdvanced, setOpenAdvanced] = useState(hasAdvanced);
  return (
    <div className="source-url-card">
      <div className="source-url-head">
        <strong>地址 {index + 1}</strong>
        <div className="source-url-actions">
          <label className="source-url-priority">
            <span className="muted">优先级</span>
            <input
              type="number"
              aria-label={`地址 ${index + 1} 优先级`}
              title="数字越小越优先"
              value={url.priority}
              onChange={(event) => onChange('priority', event.target.value)}
            />
          </label>
          <button
            type="button"
            className="ghost danger-text"
            title={total > 1 ? '删除这个地址' : '清空这个地址'}
            onClick={onRemove}
          >
            {total > 1 ? '删除' : '清空'}
          </button>
        </div>
      </div>
      <input
        className="mono"
        aria-label={`地址 ${index + 1} URL`}
        aria-invalid={invalid ? true : undefined}
        placeholder="https://example.com/epg.xml.gz"
        value={url.url}
        onChange={(event) => onChange('url', event.target.value)}
      />
      <details
        className="source-url-advanced"
        open={openAdvanced}
        onToggle={(event) => setOpenAdvanced(event.currentTarget.open)}
      >
        <summary>请求头（可选）{hasAdvanced ? ' · 已填写' : ''}</summary>
        <div className="fields">
          <Field label="User-Agent" tip="留空使用默认值。">
            <input
              placeholder="留空用默认"
              value={url.user_agent}
              onChange={(event) => onChange('user_agent', event.target.value)}
            />
          </Field>
          <Field label="自定义请求头" tip="每行一个 Header: Value。">
            <textarea
              rows={3}
              placeholder={'Referer: https://example.com/'}
              value={url.headers}
              onChange={(event) => onChange('headers', event.target.value)}
            />
          </Field>
        </div>
      </details>
    </div>
  );
}

function SourceModal({
  source,
  onClose,
  onSaved,
}: {
  source?: Source;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [form, setForm] = useState<SourceForm>(() => formOf(source));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [errors, setErrors] = useState<{ name?: string; urls?: string }>({});
  /** 脚本源的下拉选项。列表接口同时返回 Python 版本。 */
  const [scriptNames, setScriptNames] = useState<string[]>([]);
  const [python, setPython] = useState<string | null | undefined>(undefined);
  const [managerOpen, setManagerOpen] = useState(false);
  const [confirmClose, setConfirmClose] = useState(false);
  const initialSnapshot = useRef(JSON.stringify(payloadOf(form)));
  const dirty = JSON.stringify(payloadOf(form)) !== initialSnapshot.current;
  const requestClose = () => {
    if (dirty) setConfirmClose(true);
    else onClose();
  };

  const set = (key: keyof SourceForm, value: string | boolean) => {
    setForm((current) => ({ ...current, [key]: value }));
    if (key === 'name') setErrors((current) => ({ ...current, name: undefined }));
    if (key === 'kind') setErrors((current) => ({ ...current, urls: undefined }));
  };

  /** 重新读取脚本列表。返回文件名，供脚本管理关闭后校正选中项。 */
  const loadScripts = useCallback(async () => {
    try {
      const body = await api<{ python?: string | null; scripts?: { name: string }[] }>(
        'GET',
        '/epg/scripts',
      );
      const names = (body.scripts ?? []).map((item) => item.name);
      setPython(body.python ?? null);
      setScriptNames(names);
      return names;
    } catch {
      // 未安装 Python 或接口不可用时保持空列表。
      return [] as string[];
    }
  }, []);

  useEffect(() => {
    void loadScripts();
  }, [loadScripts]);

  const setUrl = (index: number, key: keyof UrlForm, value: string) => {
    setForm((current) => ({
      ...current,
      urls: current.urls.map((url, at) => (at === index ? { ...url, [key]: value } : url)),
    }));
    setErrors((current) => ({ ...current, urls: undefined }));
  };

  const addUrl = () => {
    setForm((current) => ({ ...current, urls: [...current.urls, emptyUrl()] }));
    setErrors((current) => ({ ...current, urls: undefined }));
  };

  const removeUrl = (index: number) => {
    setForm((current) => ({
      ...current,
      urls:
        current.urls.length > 1
          ? current.urls.filter((_, at) => at !== index)
          : [emptyUrl()],
    }));
    setErrors((current) => ({ ...current, urls: undefined }));
  };

  const save = async () => {
    const nextErrors: { name?: string; urls?: string } = {};
    if (form.name.trim() === '') nextErrors.name = '请填写源名称。';
    if (form.kind === 'xml' && form.urls.every((url) => url.url.trim() === '')) {
      nextErrors.urls = '至少填写一个 URL。';
    }
    setErrors(nextErrors);
    if (nextErrors.name || nextErrors.urls) return;

    setBusy(true);
    setError('');
    try {
      await api('POST', '/epg/sources', payloadOf(form));
      onSaved();
      onClose();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <Modal
        className="modal-wide epg-modal epg-source-modal"
        title={source ? '编辑 EPG 源' : '添加 EPG 源'}
        headMeta={
          <Badge tone={form.kind === 'script' ? 'info' : 'muted'}>
            {form.kind === 'script' ? '脚本源' : 'XMLTV 源'}
          </Badge>
        }
        onClose={requestClose}
        footer={
          <>
            <button type="button" className="ghost" onClick={requestClose} disabled={busy}>
              取消
            </button>
            <button type="button" onClick={() => void save()} disabled={busy}>
              {busy ? '保存中…' : '保存'}
            </button>
          </>
        }
      >
        {error && (
          <div className="msg err" role="alert">
            {error}
          </div>
        )}
        {(errors.name || errors.urls) && (
          <div className="msg err" role="alert">
            请修正标出的字段后再保存。
          </div>
        )}

        <section className="epg-form-section">
          <h4 className="section-title">基本信息</h4>
          <div className="fields">
            <Field label="名称" tip="面板里显示的名字。">
              <input
                aria-invalid={errors.name ? true : undefined}
                value={form.name}
                onChange={(event) => set('name', event.target.value)}
                placeholder="例如 主源"
              />
              {errors.name && (
                <p className="field-error" role="alert">
                  {errors.name}
                </p>
              )}
            </Field>
            <Field label="类型" tip="XMLTV 源抓 URL；脚本源运行 Python 脚本。">
              <Select
                value={form.kind}
                options={[
                  { value: 'xml', label: 'XMLTV 源' },
                  { value: 'script', label: '脚本源' },
                ]}
                onChange={(next) => set('kind', next)}
              />
            </Field>
            <Field label="源优先级" tip="数字越小越优先。多源同频道时高优先级覆盖低优先级。">
              <input
                type="number"
                value={form.priority}
                onChange={(event) => set('priority', event.target.value)}
              />
            </Field>
            <Field label="状态" tip="停用后不参与采集。">
              <div className="row">
                <Switch
                  checked={form.enabled}
                  onChange={(next) => set('enabled', next)}
                  label="启用源"
                />
                <span className="muted">{form.enabled ? '启用' : '停用'}</span>
              </div>
            </Field>
          </div>
        </section>

        {form.kind === 'xml' ? (
          <section className="epg-form-section">
            <div className="epg-form-section-head">
              <h4 className="section-title">地址</h4>
              <button type="button" className="ghost" onClick={addUrl}>
                添加 URL
              </button>
            </div>
            <p className="muted epg-section-note">
              同一个源可挂多个 URL。多个 URL 含同一频道时，优先级数字小的 URL 获胜。
            </p>
            <div className="source-url-cards">
              {form.urls.map((url, index) => (
                <UrlEditor
                  key={url.id}
                  index={index}
                  url={url}
                  total={form.urls.length}
                  invalid={Boolean(errors.urls)}
                  onChange={(key, value) => setUrl(index, key, value)}
                  onRemove={() => removeUrl(index)}
                />
              ))}
            </div>
            {errors.urls && (
              <p className="field-error" role="alert">
                {errors.urls}
              </p>
            )}
          </section>
        ) : (
          <section className="epg-form-section">
            <h4 className="section-title">脚本</h4>
            <div className="fields">
              <Field
                label="脚本"
                tip="选择缓存目录 epg/scripts 下的 .py 文件。点「管理」可上传、覆盖或删除脚本。"
                hint="脚本的标准输出写 XMLTV。"
              >
                <div className="input-group">
                  <Select
                    aria-label="EPG 脚本"
                    value={form.script}
                    options={[
                      { value: '', label: '（请选择）' },
                      // 源引用的脚本可能已被删除。保留当前值，避免保存时被清空。
                      ...(form.script !== '' && !scriptNames.includes(form.script)
                        ? [{ value: form.script, label: `${form.script}（未找到）` }]
                        : []),
                      ...scriptNames.map((name) => ({ value: name, label: name })),
                    ]}
                    onChange={(next) => set('script', next)}
                  />
                  <button
                    className="ghost"
                    type="button"
                    title="管理采集脚本，查看脚本开发指南"
                    onClick={() => setManagerOpen(true)}
                  >
                    管理
                  </button>
                </div>
              </Field>
              <Field label="产物文件" tip="脚本没有标准输出时，按顺序读取这些文件。">
                <input
                  value={form.output_files}
                  onChange={(event) => set('output_files', event.target.value)}
                  placeholder="epg.xml, epg2.xml"
                />
              </Field>
              <Field label="超时（秒）" tip="0 表示使用全局脚本超时。">
                <input
                  type="number"
                  value={form.timeout_secs}
                  onChange={(event) => set('timeout_secs', event.target.value)}
                />
              </Field>
            </div>
            {python === null ? (
              <div className="msg warn">
                服务端未检测到 python3。脚本源不能运行。请先安装 Python 3。
              </div>
            ) : null}
          </section>
        )}

        <section className="epg-form-section">
          <h4 className="section-title">采集设置</h4>
          <div className="fields">
            <Field label="刷新间隔（分钟）" tip="0 表示沿用全局采集节奏。">
              <input
                type="number"
                value={form.refresh_mins}
                onChange={(event) => set('refresh_mins', event.target.value)}
              />
            </Field>
            <Field label="时区偏移（分钟）" tip="节目时间整体平移。0 表示不改。">
              <input
                type="number"
                value={form.tz_shift_mins}
                onChange={(event) => set('tz_shift_mins', event.target.value)}
              />
            </Field>
          </div>
        </section>
      </Modal>
      {confirmClose && (
        <Confirm
          title="放弃未保存的修改？"
          text={source ? `「${source.name}」的修改还没有保存。` : '新的 EPG 源还没有保存。'}
          confirmText="放弃修改"
          onCancel={() => setConfirmClose(false)}
          onConfirm={onClose}
        />
      )}
      {managerOpen && (
        <ScriptManagerModal
          kind="epg"
          initialName={form.script}
          onClose={() => setManagerOpen(false)}
          onChanged={(saved) => {
            void loadScripts().then((names) => {
              // 从脚本管理返回后直接选中刚保存的文件。
              if (saved) {
                set('script', saved);
                return;
              }
              // 选中的脚本被删除时清空，避免保存失效引用。
              setForm((current) =>
                current.script === '' || names.includes(current.script)
                  ? current
                  : { ...current, script: '' },
              );
            });
          }}
        />
      )}
    </>
  );
}

export function EpgSourcesTab() {
  const [sources, setSources] = useState<Source[]>([]);
  /** 首次读取 EPG 源。 */
  const [loading, setLoading] = useState(true);
  const [editing, setEditing] = useState<Source | undefined>();
  const [adding, setAdding] = useState(false);
  const [pendingDelete, setPendingDelete] = useState<Source | null>(null);
  /** 脚本源的脚本管理弹窗。`initialName` 指向源引用的文件。 */
  const [scriptManager, setScriptManager] = useState<{ initialName: string } | null>(null);
  const [message, setMessage] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState<{ id: string; action: 'save' | 'refresh' } | null>(null);
  const [openError, setOpenError] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [stateFilter, setStateFilter] = useState('all');
  const toast = useToast();
  const filtered = useMemo(() => {
    const text = query.trim().toLowerCase();
    return sources.filter((source) => {
      if (stateFilter !== 'all' && sourceFilterState(source) !== stateFilter) return false;
      if (!text) return true;
      return [
        source.name,
        source.id,
        source.script,
        ...(source.urls ?? []).map((url) => url.url),
      ]
        .join(' ')
        .toLowerCase()
        .includes(text);
    });
  }, [sources, query, stateFilter]);
  const paged = usePagedList(filtered, { resetKey: `${query}\u0000${stateFilter}` });
  const hasFilter = query.trim() !== '' || stateFilter !== 'all';
  const clearFilters = () => {
    setQuery('');
    setStateFilter('all');
  };

  const load = useCallback(async () => {
    try {
      setSources(await api<Source[]>('GET', '/epg/sources'));
      setError('');
    } catch (err) {
      setError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const save = async (source: Source) => {
    setBusy({ id: source.id, action: 'save' });
    try {
      await api('POST', '/epg/sources', toSourcePayload(source));
      await load();
      toast.ok('EPG 源已保存');
    } catch (err) {
      toast.err(errorText(err));
    } finally {
      setBusy(null);
    }
  };

  const remove = async () => {
    if (!pendingDelete) return;
    try {
      await api('DELETE', `/epg/sources/${encodeURIComponent(pendingDelete.id)}`);
      setPendingDelete(null);
      setMessage('EPG 源已删除');
      await load();
    } catch (err) {
      setError(errorText(err));
    }
  };

  const refresh = async (source: Source) => {
    setBusy({ id: source.id, action: 'refresh' });
    setMessage('');
    setError('');
    try {
      const result = await api<{ channels: number; programmes: number }>(
        'POST',
        `/epg/sources/${encodeURIComponent(source.id)}/refresh`,
      );
      setMessage(`「${source.name}」采集完成：${result.channels} 个频道，${result.programmes} 条节目`);
      await load();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(null);
    }
  };

  return (
    <>
      <Card
        title="EPG 源"
        tip="配置 XMLTV 源。支持 .xml / .xml.gz，自动 ETag 减少上游负载。"
        note="按优先级合并。同一频道由高优先级源提供节目。"
        actions={
          <button
            onClick={() => setAdding(true)}
            title="添加一个 XMLTV 源"
            disabled={loading}
          >
            添加源
          </button>
        }
      >
        {message && (
          <div className="msg ok" role="status">
            {message}
          </div>
        )}
        {error && (
          <div className="msg err" role="alert">
            {error}
          </div>
        )}
        {loading ? (
          <Loading compact text="读取 EPG 源…" />
        ) : (
          <>
            {sources.length > 0 && (
              <div className="filter-bar">
                <input
                  className="search"
                  aria-label="搜索 EPG 源"
                  placeholder="搜索源名称、地址或脚本"
                  value={query}
                  onChange={(event) => setQuery(event.target.value)}
                />
                <Select
                  aria-label="采集状态"
                  value={stateFilter}
                  options={[
                    { value: 'all', label: '全部状态' },
                    { value: 'ok', label: '正常' },
                    { value: 'fail', label: '失败' },
                    { value: 'never', label: '未采集' },
                    { value: 'disabled', label: '已停用' },
                  ]}
                  onChange={setStateFilter}
                  width={120}
                />
                <span className="muted filter-count">共 {filtered.length} 个源</span>
                {hasFilter && (
                  <button type="button" className="ghost" onClick={clearFilters}>
                    清除筛选
                  </button>
                )}
              </div>
            )}
            <div className="table-wrap">
              <table className="table epg-source-table">
                <thead>
                  <tr>
                    <th>源</th>
                    <th>地址 / 脚本</th>
                    <th>状态</th>
                    <th>覆盖</th>
                    <th className="right">操作</th>
                  </tr>
                </thead>
                <tbody>
                  {paged.rows.map((source) => {
                    const status = sourceStatus(source);
                    const errors = sourceErrorLines(source);
                    const busyHere = busy?.id === source.id;
                    const refreshing = busyHere && busy.action === 'refresh';
                    const errorOpen = openError === source.id;
                    return (
                      <Fragment key={source.id}>
                        <tr className="epg-source-row">
                          <td>
                            <div className="epg-source-name-row">
                              <Switch
                                checked={source.enabled}
                                onChange={(next) => void save({ ...source, enabled: next })}
                                disabled={busyHere}
                                label={`启用 ${source.name}`}
                              />
                              <div className="epg-source-title">
                                <div className="epg-source-name">
                                  <strong>{source.name}</strong>
                                  <Badge tone="muted">
                                    {source.kind === 'script' ? '脚本' : 'XMLTV'}
                                  </Badge>
                                </div>
                                <div
                                  className="muted mono epg-source-id"
                                  title={source.id}
                                >
                                  {source.id.slice(0, 8)}
                                </div>
                              </div>
                            </div>
                          </td>
                          <td>
                            {source.kind === 'script' ? (
                              <div className="epg-source-script">
                                <span>
                                  脚本 <span className="mono">{source.script || '—'}</span>
                                </span>
                                {(source.output_files ?? []).length > 0 && (
                                  <span>
                                    产物{' '}
                                    <span className="mono">
                                      {source.output_files.join(', ')}
                                    </span>
                                  </span>
                                )}
                                {source.timeout_secs > 0 && (
                                  <span>超时 {source.timeout_secs} 秒</span>
                                )}
                              </div>
                            ) : (
                              <div className="epg-source-urls">
                                {(source.urls ?? []).map((url) => {
                                  const urlStatus = source.url_statuses?.find(
                                    (item) => item.url === url.url,
                                  );
                                  return (
                                    <div
                                      className="epg-source-url"
                                      key={`${url.url}-${url.priority}`}
                                    >
                                      <span
                                        className="epg-source-priority"
                                        title="URL 优先级"
                                      >
                                        P{url.priority ?? 0}
                                      </span>
                                      <span
                                        className="mono ellipsis epg-source-url-text"
                                        title={url.url}
                                      >
                                        {url.url || '—'}
                                      </span>
                                      <span
                                        className={
                                          urlStatus && !urlStatus.last_fetch_ok
                                            ? 'epg-source-url-status danger-text'
                                            : 'epg-source-url-status muted'
                                        }
                                      >
                                        {urlStatus
                                          ? `${urlStatus.last_fetch_ok ? '正常' : '失败'} · ${timeAgo(
                                              urlStatus.last_fetch_finished_at_ms,
                                            )}`
                                          : '未采集'}
                                      </span>
                                    </div>
                                  );
                                })}
                                {(source.urls ?? []).length === 0 && (
                                  <span className="muted">未配置地址</span>
                                )}
                              </div>
                            )}
                          </td>
                          <td>
                            <div className="epg-source-status">
                              <Badge tone={status.tone}>{status.label}</Badge>
                              {source.last_fetch_started_at_ms && (
                                <span className="muted">
                                  {timeAgo(
                                    source.last_fetch_finished_at_ms ??
                                      source.last_fetch_started_at_ms,
                                  )}
                                </span>
                              )}
                              {errors.length > 0 && (
                                <button
                                  type="button"
                                  className="chip"
                                  aria-expanded={errorOpen}
                                  onClick={() =>
                                    setOpenError(errorOpen ? null : source.id)
                                  }
                                >
                                  {errorOpen ? '收起错误' : '查看错误'}
                                </button>
                              )}
                            </div>
                          </td>
                          <td>
                            <div className="epg-source-meta epg-source-meta-cell">
                              <span>
                                优先级 <span className="mono">{source.priority ?? 0}</span>
                              </span>
                              <span>
                                间隔{' '}
                                <span className="mono">
                                  {source.refresh_secs > 0
                                    ? `${Math.round(source.refresh_secs / 60)} 分钟`
                                    : '全局'}
                                </span>
                              </span>
                              <span>
                                <span className="mono">{source.channels ?? 0}</span> 频道
                              </span>
                              <span>
                                <span className="mono">{source.programmes ?? 0}</span> 节目
                              </span>
                              <span>
                                覆盖至{' '}
                                <span className="mono">
                                  {source.coverage_end_ms
                                    ? dateOf(source.coverage_end_ms)
                                    : '—'}
                                </span>
                              </span>
                            </div>
                          </td>
                          <td className="right">
                            <div className="epg-source-actions">
                              <button
                                className="ghost"
                                title="立即采集这个源"
                                disabled={busyHere}
                                onClick={() => void refresh(source)}
                              >
                                {refreshing ? '采集中…' : '采集'}
                              </button>
                              <button
                                className="ghost"
                                title="编辑这个源"
                                onClick={() => setEditing(source)}
                              >
                                编辑
                              </button>
                              <div className="epg-source-secondary">
                                {source.kind === 'script' ? (
                                  <button
                                    className="ghost"
                                    title="管理这个源使用的采集脚本"
                                    onClick={() =>
                                      setScriptManager({ initialName: source.script })
                                    }
                                  >
                                    脚本
                                  </button>
                                ) : null}
                                <button
                                  className="ghost danger-text"
                                  title="删除这个源及其绑定"
                                  onClick={() => setPendingDelete(source)}
                                >
                                  删除
                                </button>
                              </div>
                            </div>
                          </td>
                        </tr>
                        {errorOpen && errors.length > 0 && (
                          <tr className="epg-source-error-row">
                            <td colSpan={5}>
                              <div className="msg err epg-source-errors" role="alert">
                                {errors.map((line, index) => (
                                  <p key={index} className="mono">
                                    {line}
                                  </p>
                                ))}
                              </div>
                            </td>
                          </tr>
                        )}
                      </Fragment>
                    );
                  })}
                  {paged.rows.length === 0 && (
                    <tr>
                      <td colSpan={5}>
                        <Empty
                          icon="search"
                          text={
                            sources.length === 0
                              ? '还没有 EPG 源。先添加一个 XMLTV 地址。'
                              : '没有匹配的 EPG 源。'
                          }
                          action={
                            sources.length === 0 ? (
                              <button onClick={() => setAdding(true)}>添加源</button>
                            ) : (
                              <button
                                type="button"
                                className="ghost"
                                onClick={clearFilters}
                              >
                                清除筛选
                              </button>
                            )
                          }
                        />
                      </td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
            <ListPager
              total={filtered.length}
              page={paged.page}
              pageSize={paged.pageSize}
              onPage={paged.setPage}
              onPageSize={paged.setPageSize}
              summary={`共 ${filtered.length} 个源`}
            />
          </>
        )}
        {toast.node}
        {(adding || editing) && (
          <SourceModal
            source={editing}
            onClose={() => {
              setAdding(false);
              setEditing(undefined);
            }}
            onSaved={() => void load()}
          />
        )}
        {scriptManager && (
          <ScriptManagerModal
            kind="epg"
            initialName={scriptManager.initialName}
            onClose={() => setScriptManager(null)}
            onChanged={() => void load()}
          />
        )}
        {pendingDelete && (
          <Confirm
            title="删除 EPG 源"
            text={`删除「${pendingDelete.name}」？该源的所有频道绑定会一起删除。`}
            onCancel={() => setPendingDelete(null)}
            onConfirm={() => void remove()}
          />
        )}
      </Card>
    </>
  );
}

/* ---------------- 绑定 ---------------- */

function BindingModal({
  row,
  sources,
  boundRows,
  onClose,
  onChanged,
}: {
  row: BindingRow;
  sources: Source[];
  boundRows: BindingRow[];
  onClose: () => void;
  onChanged: () => void;
}) {
  const [mode, setMode] = useState<'source' | 'copy'>('source');
  const [sourceId, setSourceId] = useState(sources[0]?.id ?? '');
  const [query, setQuery] = useState('');
  const [items, setItems] = useState<SourceChannel[]>([]);
  const [total, setTotal] = useState(0);
  const [offset, setOffset] = useState(0);
  const [pageSize, setPageSize] = useState(50);
  const [copyQuery, setCopyQuery] = useState('');
  const [confirmClear, setConfirmClear] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(false);
  const listRef = useRef<HTMLDivElement>(null);

  const copyText = copyQuery.trim().toLowerCase();
  const copyOptions = useMemo(
    () =>
      boundRows.filter((item) => {
        if (item.origin === 'none') return false;
        if (item.gid === row.gid && item.cid === row.cid) return false;
        if (!copyText) return true;
        return `${item.name} ${item.group_name} ${item.source_name} ${item.raw_channel_id}`
          .toLowerCase()
          .includes(copyText);
      }),
    [boundRows, row.gid, row.cid, copyText],
  );
  const copyPages = usePagedList(copyOptions, { resetKey: copyQuery });

  useEffect(() => {
    if (mode !== 'source' || !sourceId) return;
    let alive = true;
    setError('');
    setLoading(true);
    const timer = window.setTimeout(() => {
      api<{ items: SourceChannel[]; total: number }>(
        'GET',
        `/epg/source-channels/${encodeURIComponent(sourceId)}?q=${encodeURIComponent(query)}&limit=${pageSize}&offset=${offset}`,
      )
        .then((data) => {
          if (!alive) return;
          const nextItems = data.items ?? [];
          setItems(nextItems);
          setTotal(data.total ?? 0);
          setError('');
          // 源被重新采集后条数变少：当前页越界时回到第一页。
          if (nextItems.length === 0 && offset > 0) setOffset(0);
        })
        .catch((err) => {
          if (alive) setError(errorText(err));
        })
        .finally(() => {
          if (alive) setLoading(false);
        });
    }, 250);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [mode, sourceId, query, offset, pageSize]);

  // 换页或换关键字后，列表滚回顶部。
  useEffect(() => {
    listRef.current?.scrollTo({ top: 0 });
  }, [sourceId, query, offset, pageSize]);

  const bind = async (rawChannelId: string) => {
    if (!sourceId) return;
    setBusy(true);
    setError('');
    try {
      await api('PUT', `/epg/bindings/${encodeURIComponent(row.gid)}/${encodeURIComponent(row.cid)}`, {
        source_id: sourceId,
        raw_channel_id: rawChannelId,
      });
      onChanged();
      onClose();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const copy = async (value: string) => {
    if (!value) return;
    const [fromGid, fromCid] = JSON.parse(value) as [string, string];
    setBusy(true);
    setError('');
    try {
      await api(
        'POST',
        `/epg/bindings/${encodeURIComponent(row.gid)}/${encodeURIComponent(row.cid)}/copy`,
        { from_gid: fromGid, from_cid: fromCid },
      );
      onChanged();
      onClose();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const clear = async () => {
    setBusy(true);
    setError('');
    try {
      await api(
        'DELETE',
        `/epg/bindings/${encodeURIComponent(row.gid)}/${encodeURIComponent(row.cid)}`,
      );
      onChanged();
      onClose();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const page = Math.floor(offset / pageSize);

  return (
    <>
      <Modal
        className="modal-wide epg-modal epg-binding-modal"
      title={`为「${row.name}」选择 EPG`}
      onClose={onClose}
      footer={
        <>
          {row.origin !== 'none' && (
            <button
              type="button"
              className="ghost danger-text"
              onClick={() => setConfirmClear(true)}
              disabled={busy}
            >
              清除绑定
            </button>
          )}
          <button type="button" className="ghost" onClick={onClose} disabled={busy}>
            关闭
          </button>
        </>
      }
    >
      <div className="tabs epg-mode-tabs" role="group" aria-label="绑定方式">
        <button
          type="button"
          className={`tab${mode === 'source' ? ' active' : ''}`}
          aria-pressed={mode === 'source'}
          onClick={() => setMode('source')}
        >
          绑定到 EPG 源
        </button>
        <button
          type="button"
          className={`tab${mode === 'copy' ? ' active' : ''}`}
          aria-pressed={mode === 'copy'}
          onClick={() => setMode('copy')}
        >
          复用其他频道的 EPG
        </button>
      </div>

      {mode === 'source' ? (
        sources.length === 0 ? (
          <Empty text="还没有 EPG 源。先在「EPG 源」页签添加一个源。" icon="epg" />
        ) : (
          <>
            <div className="filter-bar">
              <Select
                aria-label="EPG 源"
                value={sourceId}
                options={sources.map((source) => ({ value: source.id, label: source.name }))}
                onChange={(value) => {
                  setSourceId(value);
                  setOffset(0);
                  setItems([]);
                  setTotal(0);
                }}
                placeholder="选择源"
                width={220}
              />
              <input
                className="search"
                aria-label="搜索源频道"
                placeholder="搜索源频道名称或 ID"
                value={query}
                onChange={(event) => {
                  setQuery(event.target.value);
                  setOffset(0);
                }}
              />
              <span className="muted filter-count">
                {loading ? '加载中…' : `共 ${total} 个频道`}
              </span>
            </div>
            <div className="binding-list" ref={listRef}>
              {loading && items.length === 0 ? (
                <Loading compact text="读取源频道…" />
              ) : (
                items.map((item) => (
                  <button
                    type="button"
                    className="binding-item"
                    key={`${item.source_id}-${item.id}`}
                    disabled={busy}
                    onClick={() => void bind(item.id)}
                    title={`绑定到 ${item.id}`}
                  >
                    <span className="binding-item-main">
                      <span className="binding-item-name">
                        {item.display_names.join(' / ') || item.id}
                      </span>
                      <span className="muted mono binding-item-id">{item.id}</span>
                    </span>
                    <span className="muted binding-item-action">绑定</span>
                  </button>
                ))
              )}
              {!loading && items.length === 0 && (
                <Empty text="没有匹配的源频道" icon="search" />
              )}
            </div>
            <ListPager
              total={total}
              page={page}
              pageSize={pageSize}
              onPage={(next) => setOffset(next * pageSize)}
              onPageSize={(next) => {
                setPageSize(next);
                setOffset(0);
              }}
              summary={`共 ${total} 个源频道`}
            />
          </>
        )
      ) : (
        <>
          <div className="filter-bar">
            <input
              className="search"
              aria-label="搜索已绑定频道"
              placeholder="搜索频道、源或源频道 ID"
              value={copyQuery}
              onChange={(event) => setCopyQuery(event.target.value)}
            />
            <span className="muted filter-count">共 {copyOptions.length} 个已绑定频道</span>
          </div>
          <div className="binding-list">
            {copyPages.rows.map((item) => (
              <button
                type="button"
                className="binding-item"
                key={`${item.gid}/${item.cid}`}
                disabled={busy}
                onClick={() => void copy(JSON.stringify([item.gid, item.cid]))}
                title={`复用「${item.name}」的 EPG`}
              >
                <span className="binding-item-main">
                  <span className="binding-item-name">
                    {item.name}
                    <span className="muted"> · {item.group_name}</span>
                  </span>
                  <span className="muted binding-item-sub">
                    {item.source_name} / <span className="mono">{item.raw_channel_id}</span>
                  </span>
                </span>
                <span className="muted binding-item-action">{busy ? '处理中…' : '复用'}</span>
              </button>
            ))}
            {copyOptions.length === 0 && (
              <Empty
                text={copyQuery.trim() ? '没有匹配的已绑定频道' : '还没有可复用的已绑定频道'}
                icon="search"
              />
            )}
          </div>
          <ListPager
            total={copyOptions.length}
            page={copyPages.page}
            pageSize={copyPages.pageSize}
            onPage={copyPages.setPage}
            onPageSize={copyPages.setPageSize}
            summary={`共 ${copyOptions.length} 个已绑定频道`}
          />
        </>
      )}
        {error && (
          <div className="msg err" role="alert">
            {error}
          </div>
        )}
      </Modal>
      {confirmClear && (
        <Confirm
          title="清除 EPG 绑定"
          text={`清除「${row.name}」的 EPG 绑定？该频道将不再显示节目单。`}
          confirmText="清除绑定"
          busy={busy}
          onCancel={() => setConfirmClear(false)}
          onConfirm={() => void clear()}
        />
      )}
    </>
  );
}

export function EpgBindingsTab() {
  const [rows, setRows] = useState<BindingRow[]>([]);
  const [sources, setSources] = useState<Source[]>([]);
  /** 首次读取绑定。 */
  const [loading, setLoading] = useState(true);
  const [group, setGroup] = useState('');
  const [query, setQuery] = useState('');
  const [origin, setOrigin] = useState('all');
  const [editing, setEditing] = useState<BindingRow | null>(null);
  const [error, setError] = useState('');

  const load = useCallback(async () => {
    try {
      const [data, sourceList] = await Promise.all([
        api<{ items: BindingRow[]; bound: number; total: number }>('GET', '/epg/bindings'),
        api<Source[]>('GET', '/epg/sources'),
      ]);
      setRows(data.items ?? []);
      setSources(sourceList);
      setError('');
    } catch (err) {
      setError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const groups = useMemo(() => {
    const map = new Map<string, string>();
    for (const row of rows) map.set(row.group_id, row.group_name);
    return [...map.entries()].map(([value, label]) => ({ value, label }));
  }, [rows]);

  const filtered = useMemo(() => {
    const text = query.trim().toLowerCase();
    return rows.filter((row) => {
      if (group && row.group_id !== group) return false;
      if (origin === 'unbound' && row.origin !== 'none') return false;
      if (origin === 'auto' && row.origin !== 'auto') return false;
      if (origin === 'manual' && row.origin !== 'manual') return false;
      if (text && !row.name.toLowerCase().includes(text) && !row.out_id.toLowerCase().includes(text)) {
        return false;
      }
      return true;
    });
  }, [rows, group, origin, query]);
  const paged = usePagedList(filtered, {
    resetKey: `${group}\u0000${origin}\u0000${query}`,
  });
  const bound = rows.filter((row) => row.origin !== 'none').length;
  const hasFilter = group !== '' || origin !== 'all' || query.trim() !== '';

  const clearFilters = () => {
    setGroup('');
    setOrigin('all');
    setQuery('');
  };

  return (
    <Card
      title="EPG 绑定"
      tip="源刷新后自动按精确匹配写入绑定。未匹配的频道在这里手动指定。"
      note={
        loading
          ? '读取中…'
          : `已绑定 ${bound}/${rows.length} · ${rows.length - bound} 个未绑定`
      }
    >
      {loading ? (
        <Loading compact text="读取 EPG 绑定…" />
      ) : (
        <>
          <div className="filter-bar">
            <Select
              aria-label="本地分组"
              value={group}
              options={[{ value: '', label: '全部分组' }, ...groups]}
              onChange={setGroup}
              width={160}
            />
            <input
              className="search"
              aria-label="搜索频道"
              placeholder="搜索频道名称或 ID"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
            />
            <Select
              aria-label="绑定状态"
              value={origin}
              options={[
                { value: 'all', label: '全部' },
                { value: 'unbound', label: '未绑定' },
                { value: 'auto', label: '自动' },
                { value: 'manual', label: '手动' },
              ]}
              onChange={setOrigin}
              width={110}
            />
            <span className="muted filter-count">共 {filtered.length} 个频道</span>
            {hasFilter && (
              <button type="button" className="ghost" onClick={clearFilters}>
                清除筛选
              </button>
            )}
          </div>
          {error && (
            <div className="msg err" role="alert">
              {error}
            </div>
          )}
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th>推流频道</th>
                  <th>绑定</th>
                  <th>节目源</th>
                  <th>节目</th>
                  <th className="right">操作</th>
                </tr>
              </thead>
              <tbody>
                {paged.rows.map((row) => (
                  <tr key={`${row.gid}/${row.cid}`}>
                    <td>
                      <div>
                        <strong>{row.name}</strong>
                        <span className="muted"> · {row.group_name}</span>
                      </div>
                      <div className="muted mono">
                        {row.gid}/{row.cid}
                      </div>
                    </td>
                    <td>
                      <Badge
                        tone={
                          row.origin === 'manual'
                            ? 'ok'
                            : row.origin === 'auto'
                              ? 'info'
                              : 'warn'
                        }
                      >
                        {ORIGIN_LABEL[row.origin] ?? row.origin}
                      </Badge>
                      {row.raw_channel_id && (
                        <div className="mono">{row.raw_channel_id}</div>
                      )}
                      {row.upstream_display_name && (
                        <div
                          className="muted ellipsis"
                          title={row.upstream_display_name}
                        >
                          {row.upstream_display_name}
                        </div>
                      )}
                    </td>
                    <td>
                      <div>{row.source_name || '—'}</div>
                      <div className="muted">{matchViaLabel(row.match_via)}</div>
                    </td>
                    <td>{row.programmes || 0}</td>
                    <td className="right">
                      <button
                        className="ghost"
                        title="选择 EPG 频道"
                        onClick={() => setEditing(row)}
                      >
                        选择
                      </button>
                    </td>
                  </tr>
                ))}
                {paged.rows.length === 0 && (
                  <tr>
                    <td colSpan={5}>
                      <Empty
                        text={rows.length === 0 ? '还没有可绑定的频道。' : '没有匹配的频道。'}
                        icon="search"
                        action={
                          hasFilter ? (
                            <button type="button" className="ghost" onClick={clearFilters}>
                              清除筛选
                            </button>
                          ) : undefined
                        }
                      />
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
          <ListPager
            total={filtered.length}
            page={paged.page}
            pageSize={paged.pageSize}
            onPage={paged.setPage}
            onPageSize={paged.setPageSize}
            summary={`共 ${filtered.length} 个频道`}
          />
        </>
      )}
      {editing && (
        <BindingModal
          row={editing}
          sources={sources}
          boundRows={rows}
          onClose={() => setEditing(null)}
          onChanged={() => void load()}
        />
      )}
    </Card>
  );
}

/* ---------------- 规则 ---------------- */

function emptyCondition(): Condition {
  return { op: 'all', keywords: [], groups: [] };
}

function parseKeywords(text: string): string[] {
  return text
    .split(',')
    .map((item) => item.trim())
    .filter(Boolean);
}

function ConditionEditor({
  value,
  onChange,
  depth = 0,
}: {
  value: Condition;
  onChange: (next: Condition) => void;
  depth?: number;
}) {
  const set = (patch: Partial<Condition>) => onChange({ ...value, ...patch });
  /** 输入框保留原始文本，避免输入逗号时被立即过滤掉。 */
  const [keywordText, setKeywordText] = useState(() => value.keywords.join(', '));

  useEffect(() => {
    const parsed = parseKeywords(keywordText);
    if (parsed.join('\u0000') !== value.keywords.join('\u0000')) {
      setKeywordText(value.keywords.join(', '));
    }
  }, [value.keywords, keywordText]);

  return (
    <div className="condition-node">
      <div className="condition-row">
        <Field label="条件关系" className="condition-op">
          <Select
            aria-label="条件关系"
            value={value.op || 'all'}
            options={[
              { value: 'all', label: '全部满足' },
              { value: 'any', label: '任一满足' },
              { value: 'not', label: '全部不满足' },
            ]}
            onChange={(next) => set({ op: next })}
            width={140}
          />
        </Field>
        <Field
          label="关键字"
          tip="节目标题包含任一关键字即满足这一项。多个关键字用逗号分隔，不区分大小写。"
          className="condition-keywords-field"
        >
          <input
            aria-label="关键字"
            placeholder="关键字，用逗号分隔"
            value={keywordText}
            onChange={(event) => {
              const next = event.target.value;
              setKeywordText(next);
              set({ keywords: parseKeywords(next) });
            }}
          />
        </Field>
        {depth < 3 && (
          <button
            type="button"
            className="ghost condition-add"
            title="添加子条件组"
            onClick={() => set({ groups: [...value.groups, emptyCondition()] })}
          >
            添加子组
          </button>
        )}
      </div>
      {value.keywords.length > 0 && (
        <div className="chip-list condition-keywords" aria-label="已解析的关键字">
          {value.keywords.map((keyword, index) => (
            <Badge tone="muted" key={`${keyword}-${index}`}>
              {keyword}
            </Badge>
          ))}
        </div>
      )}
      {value.groups.map((group, index) => (
        <div className="condition-group" key={index}>
          <div className="row between condition-group-head">
            <span className="muted">条件组 {index + 1}</span>
            <button
              type="button"
              className="ghost danger-text"
              title="删除这个子组"
              onClick={() => set({ groups: value.groups.filter((_, at) => at !== index) })}
            >
              删除
            </button>
          </div>
          <ConditionEditor
            value={group}
            depth={depth + 1}
            onChange={(next) =>
              set({ groups: value.groups.map((item, at) => (at === index ? next : item)) })
            }
          />
        </div>
      ))}
    </div>
  );
}

function conditionSummary(condition: Condition): string {
  const parts: string[] = [];
  if (condition.keywords.length > 0) parts.push(condition.keywords.join('、'));
  for (const group of condition.groups) {
    const inner = conditionSummary(group);
    if (inner) parts.push(`(${inner})`);
  }
  if (parts.length === 0) return '空';
  const joiner = condition.op === 'any' ? ' 或 ' : condition.op === 'not' ? ' 且非 ' : ' 且 ';
  return parts.join(joiner);
}

function ruleActionLabel(action: string): string {
  if (action === 'record') return '录制';
  if (action === 'start') return '开始';
  if (action === 'stop') return '停止';
  return action;
}

function ruleActionTone(action: string): string {
  if (action === 'record') return 'info';
  if (action === 'start') return 'ok';
  if (action === 'stop') return 'warn';
  return 'muted';
}

type RuleDraft = {
  id: string;
  name: string;
  key: string;
  condition: Condition;
  action: string;
  lead_secs: string;
  tail_secs: string;
  output_dir: string;
  name_template: string;
  enabled: boolean;
  created_at_ms: number;
};

function ruleDraft(rule?: Rule, key = ''): RuleDraft {
  if (!rule) {
    return {
      id: '',
      name: '',
      key,
      condition: emptyCondition(),
      action: 'record',
      lead_secs: '0',
      tail_secs: '0',
      output_dir: '',
      name_template: '{program.title} {datetime}',
      enabled: true,
      created_at_ms: 0,
    };
  }
  return {
    id: rule.id,
    name: rule.name,
    key: JSON.stringify([rule.gid, rule.cid]),
    condition: rule.condition ?? emptyCondition(),
    action: rule.action || 'record',
    lead_secs: String(rule.lead_secs ?? 0),
    tail_secs: String(rule.tail_secs ?? 0),
    output_dir: rule.output_dir ?? '',
    name_template: rule.name_template || '{program.title} {datetime}',
    enabled: rule.enabled,
    created_at_ms: rule.created_at_ms ?? 0,
  };
}

function RuleModal({
  rule,
  rows,
  onClose,
  onSaved,
}: {
  rule?: Rule;
  rows: BindingRow[];
  onClose: () => void;
  onSaved: () => void;
}) {
  const [draft, setDraft] = useState<RuleDraft>(() => ruleDraft(rule));
  const [preview, setPreview] = useState<{
    bound: boolean;
    matches: PreviewMatch[];
    lookahead_secs?: number;
    note?: string;
  } | null>(null);
  const [previewToken, setPreviewToken] = useState(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [confirmClose, setConfirmClose] = useState(false);
  const initialSnapshot = useRef(JSON.stringify(ruleDraft(rule)));
  const dirty = JSON.stringify(draft) !== initialSnapshot.current;
  const requestClose = () => {
    if (dirty) setConfirmClose(true);
    else onClose();
  };
  const previewPages = usePagedList(preview?.matches ?? [], {
    initialSize: 10,
    resetKey: previewToken,
  });

  const set = (patch: Partial<RuleDraft>) => setDraft((current) => ({ ...current, ...patch }));

  const payload = (): Rule => {
    const [gid, cid] = draft.key ? (JSON.parse(draft.key) as [string, string]) : ['', ''];
    return {
      id: draft.id,
      name: draft.name,
      gid: gid ?? '',
      cid: cid ?? '',
      condition: draft.condition,
      action: draft.action,
      lead_secs: Number(draft.lead_secs) || 0,
      tail_secs: Number(draft.tail_secs) || 0,
      output_dir: draft.output_dir,
      name_template: draft.name_template,
      enabled: draft.enabled,
      created_at_ms: draft.created_at_ms,
      updated_at_ms: 0,
    };
  };

  const runPreview = async () => {
    setBusy(true);
    setError('');
    try {
      const result = await api<{
        bound: boolean;
        matches: PreviewMatch[];
        lookahead_secs?: number;
      }>('POST', '/epg/rules/preview', payload());
      setPreview({
        bound: result.bound,
        matches: result.matches ?? [],
        lookahead_secs: result.lookahead_secs,
      });
      setPreviewToken((current) => current + 1);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const save = async () => {
    setBusy(true);
    setError('');
    try {
      await api('POST', '/epg/rules', payload());
      onSaved();
      onClose();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <Modal
        className="modal-wide epg-modal epg-rule-modal"
        title={rule ? '编辑关键字规则' : '新建关键字规则'}
        onClose={requestClose}
        footer={
          <>
            <button
              type="button"
              className="ghost"
              onClick={requestClose}
              disabled={busy}
            >
              取消
            </button>
          <button
            type="button"
            className="ghost"
            onClick={() => void runPreview()}
            disabled={busy || !draft.key}
          >
            预览匹配
          </button>
          <button
            type="button"
            onClick={() => void save()}
            disabled={busy || draft.name.trim() === '' || !draft.key}
          >
            {busy ? '处理中…' : '保存'}
          </button>
        </>
      }
    >
      {error && (
        <div className="msg err" role="alert">
          {error}
        </div>
      )}

      <section className="epg-form-section">
        <h4 className="section-title">基本信息</h4>
        <div className="fields">
          <Field label="名称" tip="规则的显示名称。">
            <input
              value={draft.name}
              onChange={(event) => set({ name: event.target.value })}
              placeholder="例如 利物浦比赛自动录制"
            />
          </Field>
          <Field label="频道" tip="只扫描这个频道的节目。">
            <Select
              aria-label="频道"
              value={draft.key}
              options={rows.map((row) => ({
                value: JSON.stringify([row.gid, row.cid]),
                label: `${row.name}（${row.group_name}）`,
                desc: row.origin === 'none' ? '未绑定 EPG' : row.source_name,
              }))}
              onChange={(next) => set({ key: next })}
              placeholder="选择一个频道"
              searchable
              searchPlaceholder="搜索频道"
            />
          </Field>
          <Field label="状态" tip="停用后不自动执行。">
            <div className="row">
              <Switch
                checked={draft.enabled}
                onChange={(next) => set({ enabled: next })}
                label="启用规则"
              />
              <span className="muted">{draft.enabled ? '启用' : '停用'}</span>
            </div>
          </Field>
        </div>
      </section>

      <section className="epg-form-section">
        <h4 className="section-title">匹配条件</h4>
        <p className="muted epg-section-note">
          对节目标题做大小写不敏感的子串匹配。规则只扫描生成节目单的未来窗口。
        </p>
        <ConditionEditor
          value={draft.condition}
          onChange={(next) => set({ condition: next })}
        />
      </section>

      <section className="epg-form-section">
        <h4 className="section-title">动作与输出</h4>
        <div className="fields">
          <Field label="动作" tip="录制会创建定时任务；开始与停止切换回看缓冲。">
            <Select
              aria-label="动作"
              value={draft.action}
              options={[
                { value: 'record', label: '录制' },
                { value: 'start', label: '开始' },
                { value: 'stop', label: '停止' },
              ]}
              onChange={(next) => set({ action: next })}
            />
          </Field>
          <Field label="提前（秒）" tip="录制在节目开始前多久开始。">
            <input
              type="number"
              value={draft.lead_secs}
              onChange={(event) => set({ lead_secs: event.target.value })}
            />
          </Field>
          <Field label="延长（秒）" tip="录制在节目结束后继续多久。">
            <input
              type="number"
              value={draft.tail_secs}
              onChange={(event) => set({ tail_secs: event.target.value })}
            />
          </Field>
          <Field label="输出目录" tip="相对缓存目录 recordings 的子目录。留空用默认。">
            <input
              value={draft.output_dir}
              onChange={(event) => set({ output_dir: event.target.value })}
              placeholder="留空使用全局默认"
            />
          </Field>
          <Field
            label="任务名模板"
            tip="占位符：{program.title} {channel.name} {date} {time} {datetime}；时间可加偏移，如 {datetime+8}。用 / 分隔可建子目录。"
          >
            <input
              value={draft.name_template}
              onChange={(event) => set({ name_template: event.target.value })}
              placeholder="{program.title} {datetime}"
            />
          </Field>
        </div>
      </section>

      {preview && (
        <section className="epg-form-section epg-rule-preview">
          <div className="epg-form-section-head">
            <h4 className="section-title">预览结果</h4>
            <button type="button" className="ghost" onClick={() => setPreview(null)}>
              收起
            </button>
          </div>
          <p className="muted epg-section-note">
            未来 {Math.round((preview.lookahead_secs ?? 0) / 3600)} 小时命中{' '}
            {preview.matches.length} 条
          </p>
          {!preview.bound && (
            <div className="msg err" role="alert">
              该频道还没有 EPG 绑定，规则不会命中。
            </div>
          )}
          {preview.matches.length > 0 ? (
            <>
              <div className="table-wrap">
                <table className="table">
                  <thead>
                    <tr>
                      <th>标题</th>
                      <th>开始</th>
                      <th>时长</th>
                    </tr>
                  </thead>
                  <tbody>
                    {previewPages.rows.map((item, index) => (
                      <tr key={`${item.start}-${item.title}-${index}`}>
                        <td>{item.title}</td>
                        <td className="mono">{item.disp_start}</td>
                        <td>{Math.round(item.duration_secs / 60)} 分钟</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
              <ListPager
                total={preview.matches.length}
                page={previewPages.page}
                pageSize={previewPages.pageSize}
                onPage={previewPages.setPage}
                onPageSize={previewPages.setPageSize}
                summary={`共 ${preview.matches.length} 条命中`}
                pageSizes={[10, 20, 50]}
              />
            </>
          ) : (
            preview.bound && <Empty text="未来窗口内没有命中的节目。" icon="search" />
          )}
        </section>
      )}
      </Modal>
      {confirmClose && (
        <Confirm
          title="放弃未保存的修改？"
          text={rule ? `规则「${rule.name}」的修改还没有保存。` : '新的关键字规则还没有保存。'}
          confirmText="放弃修改"
          onCancel={() => setConfirmClose(false)}
          onConfirm={onClose}
        />
      )}
    </>
  );
}

export function EpgRulesTab() {
  const [rows, setRows] = useState<RuleRow[]>([]);
  const [bindings, setBindings] = useState<BindingRow[]>([]);
  /** 首次读取规则。 */
  const [loading, setLoading] = useState(true);
  const [adding, setAdding] = useState(false);
  const [editing, setEditing] = useState<Rule | undefined>();
  const [pendingDelete, setPendingDelete] = useState<Rule | null>(null);
  const [query, setQuery] = useState('');
  const [error, setError] = useState('');
  const toast = useToast();

  const load = useCallback(async () => {
    try {
      const [ruleRows, bindingData] = await Promise.all([
        api<RuleRow[]>('GET', '/epg/rules'),
        api<{ items: BindingRow[] }>('GET', '/epg/bindings'),
      ]);
      setRows(ruleRows);
      setBindings(bindingData.items ?? []);
      setError('');
    } catch (err) {
      setError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const toggle = async (rule: Rule, enabled: boolean) => {
    try {
      await api('POST', '/epg/rules', { ...rule, enabled });
      await load();
    } catch (err) {
      toast.err(errorText(err));
    }
  };

  const remove = async () => {
    if (!pendingDelete) return;
    try {
      const result = await api<{ removed_tasks: number }>(
        'DELETE',
        `/epg/rules/${encodeURIComponent(pendingDelete.id)}`,
      );
      setPendingDelete(null);
      toast.ok(`规则已删除，同步移除 ${result.removed_tasks} 个待执行任务`);
      await load();
    } catch (err) {
      setError(errorText(err));
    }
  };

  const filtered = useMemo(() => {
    const text = query.trim().toLowerCase();
    if (!text) return rows;
    return rows.filter(({ rule, group_name, channel_name }) =>
      `${rule.name} ${channel_name} ${group_name} ${conditionSummary(rule.condition)}`
        .toLowerCase()
        .includes(text),
    );
  }, [rows, query]);
  const paged = usePagedList(filtered, { resetKey: query });

  return (
    <Card
      title="关键字规则"
      tip="节目标题命中关键字时自动开始、停止或录制。"
      note={`条件可用全部满足 / 任一满足 / 全部不满足嵌套。${
        loading ? '' : ` 共 ${rows.length} 条规则。`
      }`}
      actions={
        <button
          onClick={() => setAdding(true)}
          title="新建一条关键字规则"
          disabled={loading}
        >
          新建规则
        </button>
      }
    >
      {error && (
        <div className="msg err" role="alert">
          {error}
        </div>
      )}
      {loading ? (
        <Loading compact text="读取关键字规则…" />
      ) : (
        <>
          <div className="filter-bar">
            <input
              className="search"
              aria-label="搜索关键字规则"
              placeholder="搜索规则、频道或关键字"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
            />
            <span className="muted filter-count">共 {filtered.length} 条</span>
            {query.trim() !== '' && (
              <button type="button" className="ghost" onClick={() => setQuery('')}>
                清除筛选
              </button>
            )}
          </div>
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th>名称</th>
                  <th>频道</th>
                  <th>条件</th>
                  <th>动作</th>
                  <th>启用</th>
                  <th className="right">操作</th>
                </tr>
              </thead>
              <tbody>
                {paged.rows.map(({ rule, group_name, channel_name }) => {
                  const summary = conditionSummary(rule.condition);
                  return (
                    <tr key={rule.id}>
                      <td>
                        <strong>{rule.name}</strong>
                      </td>
                      <td>
                        {channel_name}
                        <span className="muted"> · {group_name}</span>
                      </td>
                      <td>
                        <span className="ellipsis condition-summary" title={summary}>
                          {summary}
                        </span>
                      </td>
                      <td>
                        <Badge tone={ruleActionTone(rule.action)}>
                          {ruleActionLabel(rule.action)}
                        </Badge>
                      </td>
                      <td>
                        <Switch
                          checked={rule.enabled}
                          onChange={(next) => void toggle(rule, next)}
                          label={`启用 ${rule.name}`}
                        />
                      </td>
                      <td className="right">
                        <div className="epg-row-actions">
                          <button
                            className="ghost"
                            onClick={() => setEditing(rule)}
                            title="编辑这条规则"
                          >
                            编辑
                          </button>
                          <div className="epg-row-secondary">
                            <button
                              className="ghost danger-text"
                              onClick={() => setPendingDelete(rule)}
                              title="删除规则与它生成的待执行任务"
                            >
                              删除
                            </button>
                          </div>
                        </div>
                      </td>
                    </tr>
                  );
                })}
                {paged.rows.length === 0 && (
                  <tr>
                    <td colSpan={6}>
                      <Empty
                        text={
                          query.trim() !== ''
                            ? '没有匹配的规则。'
                            : '还没有关键字规则。例如：标题含「直播」且（「利物浦」或「曼联」）→ 自动录制。'
                        }
                        icon="search"
                        action={
                          query.trim() !== '' ? (
                            <button
                              type="button"
                              className="ghost"
                              onClick={() => setQuery('')}
                            >
                              清除筛选
                            </button>
                          ) : (
                            <button type="button" onClick={() => setAdding(true)}>
                              新建规则
                            </button>
                          )
                        }
                      />
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
          <ListPager
            total={filtered.length}
            page={paged.page}
            pageSize={paged.pageSize}
            onPage={paged.setPage}
            onPageSize={paged.setPageSize}
            summary={`共 ${filtered.length} 条规则`}
          />
        </>
      )}
      {toast.node}
      {(adding || editing) && (
        <RuleModal
          rule={editing}
          rows={bindings}
          onClose={() => {
            setAdding(false);
            setEditing(undefined);
          }}
          onSaved={() => void load()}
        />
      )}
      {pendingDelete && (
        <Confirm
          title="删除关键字规则"
          text={`删除规则「${pendingDelete.name}」？它生成的待执行任务会一起删除。`}
          onCancel={() => setPendingDelete(null)}
          onConfirm={() => void remove()}
        />
      )}
    </Card>
  );
}
