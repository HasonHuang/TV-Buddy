/** 全局频道匹配规则编辑器与预览。 */

import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';

import { api } from './api';
import type { GroupMatchRule } from './api';
import { PatternListEditor } from './pattern-list';
import { Badge, Field, Loading, Modal, Select, Tip } from './ui';

export type GroupMatchGroup = {
  id: string;
  name: string;
  origin?: string;
};

export type GroupMatchSource = {
  id: string;
  name: string;
  enabled: boolean;
  mode: string;
};

export type GroupMatchSourceGroup = {
  name: string;
  count: number;
};

export type GroupMatchSaveIssue = {
  ruleIndex?: number;
  field?: string;
  patternIndex?: number;
  message: string;
};

export { groupMatchError } from './group-match-core.js';
import { groupMatchError, mergePreviewRetry, reasonText } from './group-match-core.js';

const MAX_RULES = 64;
const MAX_PER_LIST = 64;
const MAX_PATTERNS_TOTAL = 2000;

const STATUS_TEXT: Record<string, string> = {
  move: '改派',
  fixed: '固定不移动',
  blocked: '已阻止',
  duplicate: '重复',
  already: '已在目标组',
};

function controlOf(text: string): boolean {
  return /[\u0000-\u001f\u007f-\u009f]/.test(text);
}

function byteLength(text: string): number {
  return new TextEncoder().encode(text).length;
}

function ruleId(): string {
  const random = Math.random().toString(36).slice(2, 8);
  return `gm-${Date.now().toString(36)}-${random}`;
}

type PreviewRow = {
  key: string;
  raw_name: string;
  name: string;
  original_group: string;
  rule_id: string;
  rule_index: number;
  target_group: string;
  target_name: string;
  status: string;
  reason: string | null;
};

type PreviewCounts = {
  move: number;
  fixed: number;
  blocked: number;
  duplicate: number;
  already: number;
  stay: number;
};

type PreviewSource = {
  source_id: string;
  source_name: string;
  status: 'ok' | 'failed';
  error?: string;
  counts: PreviewCounts | null;
  rows_truncated: boolean;
  rows_remaining?: number;
  rows: PreviewRow[];
};

type PreviewResult = {
  total: number;
  rows_total: number;
  warnings: { rule_id: string; code: string; message: string }[];
  ignored_sources: { source_id: string; reason: string }[];
  sources: PreviewSource[];
};

function cleanRules(rules: GroupMatchRule[]): GroupMatchRule[] {
  return rules.map((rule) => ({
    id: rule.id.trim(),
    enabled: rule.enabled,
    source_scope: rule.source_scope === 'selected' ? 'selected' : 'all',
    sources: [...new Set(rule.sources.map((item) => item.trim()).filter(Boolean))],
    groups: [...new Set((rule.groups ?? []).map((item) => item.trim()).filter(Boolean))],
    target_group: rule.target_group.trim(),
    include: [...new Set(rule.include.map((item) => item.trim()).filter(Boolean))],
    exclude: [...new Set(rule.exclude.map((item) => item.trim()).filter(Boolean))],
  }));
}

function RuleCard({
  index,
  total,
  rule,
  groups,
  sources,
  sourceGroups,
  onPatch,
  onMove,
  onDelete,
  onNewGroup,
  open,
  onToggle,
  issue,
}: {
  index: number;
  total: number;
  rule: GroupMatchRule;
  groups: GroupMatchGroup[];
  sources: GroupMatchSource[];
  sourceGroups: Record<string, GroupMatchSourceGroup[]>;
  onPatch: (next: Partial<GroupMatchRule>) => void;
  onMove: (to: number, intent: string) => void;
  onDelete: () => void;
  onNewGroup: (name: string) => Promise<GroupMatchGroup | null>;
  open: boolean;
  onToggle: () => void;
  issue?: GroupMatchSaveIssue | null;
}) {
  const [newGroupOpen, setNewGroupOpen] = useState(false);
  const [newGroupName, setNewGroupName] = useState('');
  const [newGroupError, setNewGroupError] = useState('');
  const [newGroupBusy, setNewGroupBusy] = useState(false);
  const manual = groups.filter((group) => group.origin !== 'sync');
  const missingTarget =
    rule.target_group.trim() !== '' && !manual.some((group) => group.id === rule.target_group);
  const options = [
    ...manual.map((group) => ({
      value: group.id,
      label: group.name,
      desc: '手工分组',
    })),
    ...(missingTarget
      ? [{ value: rule.target_group, label: '目标分组已删除或不可用' }]
      : []),
    { value: '__new__', label: '新建分组…', desc: '立即创建手工分组' },
  ];
  const usableSources = sources.filter((source) => source.enabled && source.mode === 'sync');
  const invalidSources = rule.sources
    .filter((id) => !usableSources.some((source) => source.id === id))
    .map(
      (id) =>
        sources.find((source) => source.id === id) ?? {
          id,
          name: id,
          enabled: false,
          mode: '',
        },
    );
  const patternTotal = rule.include.length + rule.exclude.length;
  const allowedSourceIds =
    rule.source_scope === 'all'
      ? usableSources.map((source) => source.id)
      : usableSources
          .filter((source) => rule.sources.includes(source.id))
          .map((source) => source.id);
  const groupCounts = new Map<string, number>();
  for (const sourceId of allowedSourceIds) {
    for (const item of sourceGroups[sourceId] ?? []) {
      groupCounts.set(item.name, (groupCounts.get(item.name) ?? 0) + item.count);
    }
  }
  const groupSuggestions = [...groupCounts.entries()]
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([name, count]) => ({ name, count, groups: [] as string[] }));

  const createGroup = async () => {
    const name = newGroupName.trim();
    if (!name) {
      setNewGroupError('分组名称不能为空');
      return;
    }
    if (controlOf(name) || byteLength(name) > 512) {
      setNewGroupError('分组名称包含控制字符或超过 512 字节');
      return;
    }
    setNewGroupBusy(true);
    setNewGroupError('');
    try {
      const created = await onNewGroup(name);
      if (!created) return;
      onPatch({ target_group: created.id });
      setNewGroupOpen(false);
      setNewGroupName('');
    } catch (cause) {
      setNewGroupError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setNewGroupBusy(false);
    }
  };

  return (
    <div
      className="name-rules"
      role="group"
      aria-label={`第 ${index + 1} 条全局频道匹配规则`}
      data-rule-card={rule.id}
    >
      <div className="row between name-rules-head">
        <div className="row">
          <button
            type="button"
            className="ghost"
            aria-expanded={open}
            aria-label={`展开或收起第 ${index + 1} 条规则`}
            data-rule-id={rule.id}
            data-action="expand"
            onClick={onToggle}
          >
            {open ? '收起' : '展开'}
          </button>
          <strong>规则 {index + 1}</strong>
          <label className="row" title="打开时，这条规则参与匹配。关闭时，保留规则，规则不参与匹配。">
            <input
              type="checkbox"
              aria-label={`启用第 ${index + 1} 条规则`}
              checked={rule.enabled}
              onChange={(event) => onPatch({ enabled: event.target.checked })}
            />
            <span>启用</span>
          </label>
          {!open ? (
            <>
              <span className="muted">
                {manual.find((group) => group.id === rule.target_group)?.name ?? '目标分组已删除'}
              </span>
              <Badge tone={rule.enabled ? 'info' : 'muted'}>
                {rule.include.slice(0, 2).join('、') || '未设置模式'}
                {rule.include.length > 2 ? ` 等 ${rule.include.length} 条` : ''}
              </Badge>
            </>
          ) : null}
        </div>
        <div className="row">
          <button
            type="button"
            className="chip"
            title="把第 N 条规则移到最前"
            aria-label={`把第 ${index + 1} 条规则移到最前`}
            disabled={index === 0}
            data-rule-id={rule.id}
            data-action="first"
            onClick={() => onMove(0, 'first')}
          >
            移到最前
          </button>
          <button
            type="button"
            className="chip"
            title="把第 N 条规则上移一位"
            aria-label={`把第 ${index + 1} 条规则上移一位`}
            disabled={index === 0}
            data-rule-id={rule.id}
            data-action="up"
            onClick={() => onMove(index - 1, 'up')}
          >
            上移
          </button>
          <button
            type="button"
            className="chip"
            title="把第 N 条规则下移一位"
            aria-label={`把第 ${index + 1} 条规则下移一位`}
            disabled={index === total - 1}
            data-rule-id={rule.id}
            data-action="down"
            onClick={() => onMove(index + 1, 'down')}
          >
            下移
          </button>
          <button
            type="button"
            className="chip"
            title="把第 N 条规则移到最后"
            aria-label={`把第 ${index + 1} 条规则移到最后`}
            disabled={index === total - 1}
            data-rule-id={rule.id}
            data-action="last"
            onClick={() => onMove(total - 1, 'last')}
          >
            移到最后
          </button>
          <button
            type="button"
            className="chip danger-text"
            title="删除规则"
            aria-label={`删除第 ${index + 1} 条规则`}
            onClick={onDelete}
          >
            删除
          </button>
        </div>
      </div>
      {open ? (
        <>
          {issue &&
          !['target_group', 'include', 'exclude', 'groups', 'sources', 'source_scope'].includes(
            issue.field ?? '',
          ) ? (
            <p className="field-error" role="alert">
              {issue.message}
            </p>
          ) : null}
          <Field
            label="目标分组"
            tip="命中的频道最终只进入这一个分组。请选择手工分组。"
            hint={
              missingTarget
                ? '原目标分组已删除或已不可用。规则已停用。请选择新的手工分组，再打开规则。'
                : '只能选择手工分组。同步分组由订阅源管理，不参与选择。' 
            }
          >
            <div data-rule-id={rule.id} data-field="target">
            <Select
              ariaLabel="目标分组"
              value={rule.target_group}
              options={options}
              searchable
              searchPlaceholder="搜索分组"
              onChange={(value) => {
                if (value === '__new__') {
                  setNewGroupOpen(true);
                  return;
                }
                onPatch({ target_group: value });
              }}
            />
            </div>
            {issue?.field === 'target_group' ? (
              <p className="field-error" role="alert">
                {issue.message}
              </p>
            ) : null}
          </Field>
          <Field
            label="参与源"
            tip="选择这条规则检查哪些托管源。聚合源不参与全局频道匹配。"
            hint={
              rule.source_scope === 'all'
                ? '规则匹配所有已启用的托管源。新增的已启用托管源也参与匹配。'
                : '规则只匹配选中的源。你未选择源时，规则不匹配任何频道。'
            }
          >
            <Select
              ariaLabel="参与源"
              value={rule.source_scope}
              options={[
                { value: 'all', label: '全部已启用的托管源' },
                { value: 'selected', label: '选择源' },
              ]}
              onChange={(value) => onPatch({ source_scope: value })}
            />
          </Field>
          {issue && (issue.field === 'sources' || issue.field === 'source_scope') ? (
            <p className="field-error" role="alert">
              {issue.message}
            </p>
          ) : null}
          {rule.source_scope === 'selected' ? (
            <div className="fields">
              <Field
                label="选择源"
                tip="规则只匹配选中的托管源。停用的源和聚合源不参与匹配。"
              >
                <div className="chip-list">
                  {usableSources.map((source) => {
                    const checked = rule.sources.includes(source.id);
                    return (
                      <label className="chip" key={source.id}>
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={(event) =>
                            onPatch({
                              sources: event.target.checked
                                ? [...rule.sources, source.id]
                                : rule.sources.filter((id) => id !== source.id),
                            })
                          }
                        />
                        <span>{source.name}</span>
                      </label>
                    );
                  })}
                  {usableSources.length === 0 ? (
                    <span className="muted">没有可选的已启用托管源。</span>
                  ) : null}
                </div>
              </Field>
              {rule.sources.length === 0 ? (
                <p className="field-error" role="status">
                  规则不匹配任何频道。请选择至少一个源。
                </p>
              ) : null}
              {invalidSources.length > 0 ? (
                <p className="name-rule-error" role="status">
                  源已失效：
                  {invalidSources.map((source) => (
                    <button
                      key={source.id}
                      type="button"
                      className="chip danger-text"
                      title="移除失效源"
                      aria-label={`移除失效源 ${source.name}`}
                      onClick={() =>
                        onPatch({
                          sources: rule.sources.filter((id) => id !== source.id),
                        })
                      }
                    >
                      {source.name} ×
                    </button>
                  ))}
                </p>
              ) : null}
            </div>
          ) : null}
          <Field
            label="参与分组"
            tip="选择这条规则检查哪些上游分组。留空时检查全部上游分组。系统使用上游原分组名，不使用分组映射后的目标名。"
          >
            <PatternListEditor
              label="参与分组"
              noun="上游分组"
              hideHead
              value={rule.groups ?? []}
              onChange={(groups) => onPatch({ groups })}
              error={issue?.field === 'groups' ? issue.message : undefined}
              placeholder="输入上游分组名，然后按回车添加"
              hint="留空时匹配全部上游分组。例：央视频道、卫生频道。"
              suggestions={groupSuggestions}
              suggestionEmpty="没有匹配的已加载上游分组；按回车添加当前输入。"
              max={200}
            />
          </Field>
          <Field label="匹配频道" tip="频道命中任意一条匹配模式时，改派到目标分组。系统按上游频道名匹配。系统不使用改名后的频道名。">
            <PatternListEditor
              label="匹配频道"
              noun="匹配模式"
              hideHead
              required
              value={rule.include}
              onChange={(include) => onPatch({ include })}
              error={
                issue?.field === 'include'
                  ? issue.message
                  : rule.include.length === 0
                    ? '请至少添加一条匹配模式。没有匹配模式时，规则不命中任何频道。'
                    : undefined
              }
              placeholder="输入频道名、前缀或通配符，然后按回车添加"
              hint="模式不含 * 或 ? 时，系统按包含匹配。例：卫生、健康*、group:卫健、name:某频道。"
              max={MAX_PER_LIST}
            />
          </Field>
          <Field label="跳过本规则" tip="频道命中任意一条匹配模式时，本规则跳过该频道。系统继续检查下一条规则。本规则不把频道从订阅中排除。">
            <PatternListEditor
              label="跳过本规则"
              noun="匹配模式"
              hideHead
              value={rule.exclude}
              onChange={(exclude) => onPatch({ exclude })}
              error={issue?.field === 'exclude' ? issue.message : undefined}
              placeholder="输入要跳过的模式，然后按回车添加"
              hint="例：*回放*、*测试*。留空时，本规则不跳过频道。"
              max={MAX_PER_LIST}
            />
          </Field>
          <p className="hint">
            命中后改派到：{manual.find((group) => group.id === rule.target_group)?.name ?? '（目标分组已删除）'}
            · 本条规则模式数：{patternTotal} · 固定频道不会被移动。
          </p>
        </>
      ) : null}
      {newGroupOpen ? createPortal(
        <Modal
          title="新建分组"
          onClose={() => setNewGroupOpen(false)}
          footer={
            <>
              <button className="ghost" onClick={() => setNewGroupOpen(false)} disabled={newGroupBusy}>
                取消
              </button>
              <button onClick={() => void createGroup()} disabled={newGroupBusy}>
                {newGroupBusy ? '创建中…' : '创建'}
              </button>
            </>
          }
        >
          <Field
            label="分组名称"
            tip="系统立即创建手工分组，并选中这个分组。规则未保存时，新分组仍然保留。"
            hint="分组名显示在面板和播放器中。创建后，你可以在分组管理中改名。"
          >
            <input
              autoFocus
              value={newGroupName}
              placeholder="如 卫生频道"
              aria-label="分组名称"
              aria-invalid={newGroupError ? true : undefined}
              onChange={(event) => setNewGroupName(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === 'Enter') {
                  event.preventDefault();
                  void createGroup();
                }
              }}
            />
          </Field>
          {newGroupError ? (
            <p className="name-rule-error" role="alert">
              {newGroupError}
            </p>
          ) : null}
        </Modal>,
        document.body,
      ) : null}
    </div>
  );
}

function PreviewModal({
  rules,
  sources,
  onClose,
}: {
  rules: GroupMatchRule[];
  sources: GroupMatchSource[];
  onClose: () => void;
}) {
  const [state, setState] = useState<'loading' | 'ok' | 'error'>('loading');
  const [error, setError] = useState('');
  const [result, setResult] = useState<PreviewResult | null>(null);
  const [retrying, setRetrying] = useState('');
  const abortRef = useRef<AbortController | null>(null);
  const sequenceRef = useRef(0);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const liveRef = useRef<HTMLDivElement>(null);
  const resultRef = useRef<PreviewResult | null>(null);
  resultRef.current = result;

  const load = (only?: string[]) => {
    abortRef.current?.abort();
    const controller = new AbortController();
    abortRef.current = controller;
    const seq = ++sequenceRef.current;
    const available = only
      ? only
      : sources
          .filter((source) => source.enabled && source.mode === 'sync')
          .map((source) => source.id);
    if (available.length === 0) {
      setResult(null);
      setError('没有可用源。请先启用托管源。');
      setState('error');
      setRetrying('');
      return;
    }
    if (!only && available.length > 50) {
      setResult(null);
      setError('启用的托管源超过 50 个。请减少参与源后再预览。');
      setState('error');
      setRetrying('');
      return;
    }
    const previousResult = resultRef.current;
    setRetrying(only?.join(',') ?? '');
    if (!only || !previousResult) setState('loading');
    setError('');
    api<PreviewResult>('POST', '/playlist/group-matches/preview', { rules, source_ids: available }, { signal: controller.signal })
      .then((next) => {
        if (seq !== sequenceRef.current) return;
        if (!only || !previousResult) {
          setResult(next);
        } else {
          setResult(mergePreviewRetry(previousResult, next, only));
        }
        setState('ok');
      })
      .catch((cause) => {
        if (controller.signal.aborted || seq !== sequenceRef.current) return;
        const message = cause instanceof Error ? cause.message : String(cause);
        if (only && previousResult) {
          const merged = previousResult.sources.map((item) =>
            only.includes(item.source_id)
              ? { ...item, status: 'failed' as const, error: message, counts: null, rows: [] }
              : item,
          );
          setResult({ ...previousResult, sources: merged });
          setState('ok');
        } else {
          setError(message);
          setState('error');
        }
      })
      .finally(() => {
        if (seq === sequenceRef.current) setRetrying('');
      });
  };

  useEffect(() => {
    load();
    return () => abortRef.current?.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (state === 'ok') {
      headingRef.current?.focus({ preventScroll: true });
      if (liveRef.current && result) {
        liveRef.current.textContent = `预览完成，共 ${result.total} 条需要处理的频道。`;
      }
    }
  }, [state, result]);

  const failed = result?.sources.filter((item) => item.status === 'failed') ?? [];
  const ruleNumber = (id: string) => {
    const index = rules.findIndex((rule) => rule.id === id);
    return index >= 0 ? index + 1 : 0;
  };

  return (
    <Modal
      title="全局频道匹配预览"
      className="modal-wide"
      onClose={onClose}
      footer={
        <button className="ghost" onClick={onClose}>
          关闭
        </button>
      }
    >
      {state === 'loading' ? (
        <div className="row">
          <Loading compact text={retrying ? '重新抓取失败的源…' : '抓取参与源…'} />
          <button
            className="ghost"
            onClick={() => {
              abortRef.current?.abort();
              onClose();
            }}
          >
            取消
          </button>
        </div>
      ) : null}
      {state === 'error' ? (
        <div className="row">
          <p className="name-rule-error" role="alert">
            {error}
          </p>
          <button onClick={() => load()}>重试</button>
        </div>
      ) : null}
      {state === 'ok' && result ? (
        <>
          <div className="row" aria-live="polite">
            <Badge tone="info">可改派 {result.sources.reduce((sum, item) => sum + (item.counts?.move ?? 0), 0)}</Badge>
            <Badge tone="muted">固定 {result.sources.reduce((sum, item) => sum + (item.counts?.fixed ?? 0), 0)}</Badge>
            <Badge tone="warn">已阻止 {result.sources.reduce((sum, item) => sum + (item.counts?.blocked ?? 0), 0)}</Badge>
            <Badge tone="muted">重复 {result.sources.reduce((sum, item) => sum + (item.counts?.duplicate ?? 0), 0)}</Badge>
            <Badge tone="muted">已在目标组 {result.sources.reduce((sum, item) => sum + (item.counts?.already ?? 0), 0)}</Badge>
            <Badge tone="muted">未命中 {result.sources.reduce((sum, item) => sum + (item.counts?.stay ?? 0), 0)}</Badge>
            {failed.length > 0 ? <Badge tone="danger">失败源 {failed.length}</Badge> : null}
          </div>
          <div ref={liveRef} className="sr-only" aria-live="polite" />
          <h3 ref={headingRef} tabIndex={-1}>
            预览结果
          </h3>
          {result.warnings.length > 0 ? (
            <div className="name-rule-error" role="status">
              {result.warnings.map((warning) => (
                <p key={`${warning.rule_id}-${warning.code}`}>
                  规则 {ruleNumber(warning.rule_id) || warning.rule_id}：{warning.message}
                </p>
              ))}
            </div>
          ) : null}
          {failed.length > 0 && failed.length === result.sources.length ? (
            <div className="row" role="alert">
              <p className="name-rule-error">全部源抓取失败。</p>
              <button onClick={() => load()}>重试</button>
            </div>
          ) : null}
          {result.total === 0 && failed.length === 0 ? (
            <p className="muted">没有命中频道。请调整匹配模式。</p>
          ) : null}
          {result.sources.map((source) => (
            <section key={source.source_id} aria-label={source.source_name}>
              <h4>
                {source.source_name}
                {source.status === 'failed' ? (
                  <>
                    <Badge tone="danger">失败</Badge>
                    <button
                      className="chip"
                      disabled={retrying !== ''}
                      title="系统只重新抓取这个失败的源。其他源结果保持不变。"
                      onClick={() => load([source.source_id])}
                    >
                      仅重试该源
                    </button>
                  </>
                ) : (
                  <span className="muted"> 可改派 {source.counts?.move ?? 0} · 未命中 {source.counts?.stay ?? 0}</span>
                )}
              </h4>
              {source.status === 'failed' ? (
                <p className="name-rule-error">{source.error || '抓取失败'}</p>
              ) : (
                <>
                  {source.rows.length === 0 ? (
                    <p className="muted">这个源没有需要处理的频道。</p>
                  ) : (
                    <div
                      className="table-wrap"
                      tabIndex={0}
                      aria-label={`${source.source_name} 预览结果表格，可横向滚动`}
                    >
                      <table className="table" style={{ minWidth: 720 }}>
                        <thead>
                          <tr>
                            <th scope="col" title="上游清单中的原始分组名。">原分组</th>
                            <th scope="col" title="上游清单中的频道名。">频道名</th>
                            <th scope="col" title="系统显示按顺序第一条满足条件的规则。">命中规则</th>
                            <th scope="col" title="同步后频道所在的分组。">目标分组</th>
                            <th scope="col" title="状态表示同步后频道的处理结果。">状态</th>
                            <th scope="col" title="原因说明频道被阻止或判为重复的条件。">原因</th>
                          </tr>
                        </thead>
                        <tbody>
                          {source.rows.map((row) => (
                            <tr key={`${source.source_id}-${row.key}-${row.status}`}>
                              <td>{row.original_group}</td>
                              <td>{row.name}</td>
                              <td>规则 {ruleNumber(row.rule_id) || row.rule_id}</td>
                              <td>{row.target_name}</td>
                              <td>
                                <Badge tone={row.status === 'move' ? 'info' : 'muted'}>
                                  {STATUS_TEXT[row.status] ?? row.status}
                                </Badge>
                              </td>
                              <td>{reasonText(row.reason)}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                  {source.rows_truncated ? (
                    <p className="hint" title="每个源最多显示 200 条需要处理的频道。其他频道只计入数量。">
                      仅显示前 200 行，其余 {source.rows_remaining ?? 0} 条未显示。
                    </p>
                  ) : null}
                </>
              )}
            </section>
          ))}
        </>
      ) : null}
    </Modal>
  );
}

export function GroupMatchesEditor({
  rules,
  onChange,
  groups,
  sources,
  sourceGroups = {},
  onGroupsRefresh,
  saveIssue,
}: {
  rules: GroupMatchRule[];
  onChange: (next: GroupMatchRule[]) => void;
  groups: GroupMatchGroup[];
  sources: GroupMatchSource[];
  sourceGroups?: Record<string, GroupMatchSourceGroup[]>;
  onGroupsRefresh: () => Promise<void>;
  saveIssue?: GroupMatchSaveIssue | null;
}) {
  const [openIds, setOpenIds] = useState<string[]>([]);
  const [deleteIndex, setDeleteIndex] = useState<number | null>(null);
  const [deleteNeighbor, setDeleteNeighbor] = useState<string | null>(null);
  const [pendingFocus, setPendingFocus] = useState<{
    id?: string;
    action?: string;
    add?: boolean;
  } | null>(null);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [notice, setNotice] = useState('');
  const [createdGroups, setCreatedGroups] = useState<GroupMatchGroup[]>([]);
  const effectiveGroups = [
    ...groups,
    ...createdGroups.filter((group) => !groups.some((item) => item.id === group.id)),
  ];

  const totalPatterns = useMemo(
    () => rules.reduce((sum, rule) => sum + rule.include.length + rule.exclude.length, 0),
    [rules],
  );
  const enabledCount = rules.filter((rule) => rule.enabled).length;
  const error = groupMatchError(rules);

  const addRule = () => {
    if (rules.length >= MAX_RULES) return;
    const id = ruleId();
    const firstManual = groups.find((group) => group.origin !== 'sync');
    const next: GroupMatchRule = {
      id,
      enabled: true,
      source_scope: 'all',
      sources: [],
      groups: [],
      target_group: firstManual?.id ?? '',
      include: [],
      exclude: [],
    };
    onChange([...rules, next]);
    setOpenIds((current) => [...current, id]);
    setPendingFocus({ id, action: 'target' });
    setNotice(`已添加第 ${rules.length + 1} 条规则`);
  };

  const patchRule = (index: number, patch: Partial<GroupMatchRule>) => {
    onChange(rules.map((rule, current) => (current === index ? { ...rule, ...patch } : rule)));
  };

  const moveRule = (from: number, to: number, intent: string) => {
    if (from === to) return;
    const next = [...rules];
    const [item] = next.splice(from, 1);
    next.splice(to, 0, item);
    onChange(next);
    let action = intent;
    if (intent === 'up' || intent === 'first') {
      action = to === 0 ? 'down' : 'up';
    } else {
      action = to === next.length - 1 ? 'up' : 'down';
    }
    setPendingFocus({ id: item.id, action });
    setNotice(`规则已移到第 ${to + 1} 条`);
  };

  useEffect(() => {
    if (!pendingFocus) return;
    const frame = requestAnimationFrame(() => {
      let node: HTMLElement | null = null;
      if (pendingFocus.add) {
        node = document.querySelector<HTMLElement>('[data-role="add-rule"]');
      } else if (pendingFocus.action === 'target' && pendingFocus.id) {
        node = document.querySelector<HTMLElement>(
          `[data-field="target"][data-rule-id="${pendingFocus.id}"] button`,
        );
      } else if (pendingFocus.id && pendingFocus.action) {
        node = document.querySelector<HTMLElement>(
          `[data-rule-id="${pendingFocus.id}"][data-action="${pendingFocus.action}"]`,
        );
      }
      if (!node && pendingFocus.id) {
        node = document.querySelector<HTMLElement>(
          `[data-rule-id="${pendingFocus.id}"][data-action="expand"]`,
        );
      }
      node?.scrollIntoView({ block: 'nearest' });
      node?.focus({ preventScroll: true });
      setPendingFocus(null);
    });
    return () => cancelAnimationFrame(frame);
  }, [pendingFocus]);

  const saveRuleId =
    saveIssue?.ruleIndex !== undefined ? rules[saveIssue.ruleIndex]?.id : undefined;
  useEffect(() => {
    if (!saveRuleId) return;
    setOpenIds((current) =>
      current.includes(saveRuleId) ? current : [...current, saveRuleId],
    );
    const frame = requestAnimationFrame(() => {
      document
        .querySelector<HTMLElement>(`[data-rule-card="${saveRuleId}"]`)
        ?.scrollIntoView({ block: 'nearest' });
    });
    return () => cancelAnimationFrame(frame);
  }, [saveRuleId]);

  const createGroup = async (name: string): Promise<GroupMatchGroup | null> => {
    const result = await api<{ group: GroupMatchGroup }>('POST', '/groups', {
      name,
      mode: 'proxy',
      format: 'hls',
    });
    const created = {
      id: result.group.id,
      name: result.group.name ?? name,
      origin: result.group.origin ?? 'manual',
    };
    setCreatedGroups((current) => [...current, created]);
    await onGroupsRefresh();
    return created;
  };

  const usableSourceCount = sources.filter((source) => source.enabled && source.mode === 'sync').length;
  const previewDisabled = rules.length === 0 || enabledCount === 0 || Boolean(error);
  const previewTitle =
    rules.length === 0
      ? '请先添加规则。'
      : enabledCount === 0
        ? '请先启用至少一条规则。'
        : '系统用当前规则草稿模拟匹配。系统抓取参与源的频道。预览不保存规则。';

  return (
    <>
      {error ? (
        <p className="field-error" role="alert">
          {error}
        </p>
      ) : null}
      {saveIssue && saveIssue.ruleIndex === undefined ? (
        <p className="field-error" role="alert">
          {saveIssue.message}
        </p>
      ) : null}
      <details className="global-name-rules">
        <summary>
          全局频道匹配 · {rules.length} 条（启用 {enabledCount} 条）
          <Tip text="规则在全局设置中维护，不进入分组管理。系统按顺序匹配，第一条命中的规则生效。" />
        </summary>
        <div className="row between" style={{ marginTop: 8 }}>
          <span className="muted">
            模式总数 {totalPatterns} / {MAX_PATTERNS_TOTAL} · 可用托管源 {usableSourceCount} 个
          </span>
          <div className="row">
            <button
              type="button"
              className="chip"
              title={previewTitle}
              disabled={previewDisabled}
              onClick={() => setPreviewOpen(true)}
            >
              预览匹配
            </button>
            <button
              type="button"
              className="chip"
              data-role="add-rule"
              title="系统添加一条规则。新规则放在列表末尾。你可以调整规则顺序。"
              disabled={rules.length >= MAX_RULES}
              onClick={addRule}
            >
              添加规则
            </button>
          </div>
        </div>
        {rules.length === 0 ? (
          <p className="hint" style={{ marginTop: 8 }}>
            还没有全局频道匹配规则。点「添加规则」按频道名把订阅源频道改派到分组。
          </p>
        ) : null}
        {rules.length > 0 && enabledCount === 0 ? (
          <p className="hint" style={{ marginTop: 8 }}>
            没有启用的规则。请先启用至少一条规则，再预览匹配。
          </p>
        ) : null}
        <div className="name-rules" style={{ marginTop: 8 }}>
          {rules.map((rule, index) => (
            <RuleCard
              key={rule.id}
              index={index}
              total={rules.length}
              rule={rule}
              groups={effectiveGroups}
              sources={sources}
              sourceGroups={sourceGroups}
              open={openIds.includes(rule.id)}
              onToggle={() =>
                setOpenIds((current) =>
                  current.includes(rule.id)
                    ? current.filter((id) => id !== rule.id)
                    : [...current, rule.id],
                )
              }
              onPatch={(patch) => patchRule(index, patch)}
              onMove={(to, intent) => moveRule(index, to, intent)}
              onDelete={() => {
                const neighbor = rules[index - 1]?.id ?? rules[index + 1]?.id ?? null;
                setDeleteNeighbor(neighbor);
                setDeleteIndex(index);
              }}
              onNewGroup={createGroup}
              issue={saveIssue?.ruleIndex === index ? saveIssue : null}
            />
          ))}
        </div>
        <span className="sr-only" aria-live="polite">
          {notice}
        </span>
      </details>
      {deleteIndex !== null ? (
        <Modal
          title="删除规则"
          onClose={() => setDeleteIndex(null)}
          footer={
            <>
              <button className="ghost" onClick={() => setDeleteIndex(null)}>
                取消
              </button>
              <button
                className="danger"
                onClick={() => {
                  const next = rules.filter((_, index) => index !== deleteIndex);
                  onChange(next);
                  setNotice(`已删除第 ${deleteIndex + 1} 条规则`);
                  setPendingFocus(
                    deleteNeighbor
                      ? { id: deleteNeighbor, action: 'expand' }
                      : { add: true },
                  );
                  setDeleteIndex(null);
                }}
              >
                删除
              </button>
            </>
          }
        >
          <p className="muted">
            删除后，这条规则不再改派频道。系统在下一次同步时重新处理已改派的频道。这些频道进入后续规则或源分组目标。
          </p>
        </Modal>
      ) : null}
      {previewOpen ? (
        <PreviewModal
          rules={cleanRules(rules)}
          sources={sources}
          onClose={() => setPreviewOpen(false)}
        />
      ) : null}
    </>
  );
}
