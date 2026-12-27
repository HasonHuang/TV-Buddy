import { useEffect, useRef, useState } from 'react';

import type { PreviewRuleStat } from './api';
import { Icon } from './icons';
import { Select } from './ui';
import type { EditableRule } from './source/model';
import { newUid } from './source/model';
import { NameSuggestInput, type NameSuggestion } from './source/name-suggest';

const KIND_OPTIONS = [
  {
    value: 'literal',
    label: '整名',
    desc: '整名精确匹配，替换为完整新名。',
  },
  {
    value: 'contains',
    label: '包含',
    desc: '按子串匹配，只替换第一处。',
  },
  {
    value: 'wildcard',
    label: '通配',
    desc: '整名匹配。* 任意长度，? 一个字符；替换可用 $1..$n。',
  },
  {
    value: 'regex',
    label: '正则',
    desc: '正则匹配，默认不区分大小写；替换可用 $1 捕获。',
  },
];

const EXAMPLES: Record<
  string,
  { pattern: string; replacement: string; note: string }
> = {
  literal: {
    pattern: 'CCTV-1 综合',
    replacement: 'CCTV1',
    note: '整名精确匹配，不区分大小写。示例：CCTV-1 综合 → CCTV1。',
  },
  contains: {
    pattern: '高清',
    replacement: '',
    note: '子串匹配，只替换第一处。示例：高清 →（空）表示删除「高清」。',
  },
  wildcard: {
    pattern: 'CCTV-*',
    replacement: '央视-$1',
    note: '整名匹配；* 任意长度，? 一个字符。示例：CCTV-* → 央视-$1。',
  },
  regex: {
    pattern: '^CCTV[- ]?(\\d+).*$',
    replacement: 'CCTV$1',
    note: '支持 lookaround 与反向引用，默认不区分大小写；$1 是捕获组。示例：^CCTV[- ]?(\\d+)(?= HD$) → CCTV$1。回溯超限按不命中处理。',
  },
};

const MAX_RULES = 64;

/** 名称规则编辑器。按顺序执行，首条命中生效。 */
export function NameRuleEditor({
  rules,
  hits,
  stats,
  pending,
  suggestions,
  disabled,
  scope = 'source',
  onChange,
}: {
  rules: EditableRule[];
  /** 兼容旧字段；有 stats 时优先用 stats。 */
  hits?: number[];
  stats?: PreviewRuleStat[];
  pending?: boolean;
  /** 有快照时传入已加载频道建议；无快照时保持普通输入。 */
  suggestions?: NameSuggestion[];
  disabled?: boolean;
  scope?: 'source' | 'global';
  onChange: (rules: EditableRule[]) => void;
}) {
  const [sample, setSample] = useState<string | null>(null);
  const [focusUid, setFocusUid] = useState('');
  const rowRefs = useRef(new Map<string, HTMLDivElement>());

  useEffect(() => {
    if (!focusUid) return;
    const node = rowRefs.current.get(focusUid);
    node?.focus();
    node?.scrollIntoView({ block: 'nearest' });
    setFocusUid('');
  }, [focusUid, rules]);

  const update = (uid: string, patch: Partial<EditableRule>) => {
    onChange(rules.map((rule) => (rule.uid === uid ? { ...rule, ...patch } : rule)));
  };
  const move = (index: number, delta: number) => {
    const target = index + delta;
    if (target < 0 || target >= rules.length) return;
    const next = [...rules];
    [next[index], next[target]] = [next[target], next[index]];
    onChange(next);
  };
  const remove = (index: number) => {
    const next = rules.filter((_, at) => at !== index);
    onChange(next);
    const focus = next[index] ?? next[index - 1] ?? next[0];
    if (focus) setFocusUid(focus.uid);
  };
  const add = () => {
    if (rules.length >= MAX_RULES) return;
    const rule = { kind: 'literal', pattern: '', replacement: '', uid: newUid() };
    onChange([...rules, rule]);
    setFocusUid(rule.uid);
  };

  return (
    <div className="name-rules">
      <div className="row name-rules-head">
        <span className="hint">
          {scope === 'global'
            ? '全局规则在源级规则未命中时生效；频道级改名优先。只改显示名，不删除频道。'
            : '按顺序匹配上游原名，首条命中生效。只改显示名，不删除频道；频道级改名优先。'}
        </span>
      </div>
      {rules.length >= MAX_RULES ? (
        <p className="hint">
          {scope === 'global' ? '全局' : '每个源'}最多 {MAX_RULES} 条名称规则。
        </p>
      ) : null}

      {rules.length === 0 && <p className="muted">还没有名称规则。</p>}

      {rules.map((rule, index) => {
        const kind = rule.kind || 'literal';
        const invalid = !rule.pattern.trim();
        const errorId = `name-rule-error-${rule.uid}`;
        const stat = stats?.find((item) => item.index === index);
        const hit = stat?.hits ?? hits?.[index];
        const example = EXAMPLES[kind] ?? EXAMPLES.literal;
        const openSample = sample === rule.uid;
        return (
          <div
            className="name-rule-row"
            role="group"
            aria-label={`第 ${index + 1} 条名称规则（改名）`}
            key={rule.uid}
            ref={(node) => {
              if (node) rowRefs.current.set(rule.uid, node);
              else rowRefs.current.delete(rule.uid);
            }}
            tabIndex={-1}
          >
            <span className="name-rule-index" aria-hidden>
              {index + 1}
            </span>
            <div className="name-rule-kind">
              <Select
                ariaLabel={`第 ${index + 1} 条规则类型`}
                value={kind}
                options={KIND_OPTIONS}
                onChange={(next) => update(rule.uid, { kind: next })}
                disabled={disabled}
                compact
              />
            </div>
            <div className="name-rule-pattern">
              {kind === 'literal' && suggestions ? (
                <NameSuggestInput
                  ariaLabel={`第 ${index + 1} 条规则要匹配的频道原名`}
                  value={rule.pattern}
                  suggestions={suggestions}
                  disabled={disabled}
                  invalid={invalid}
                  describedBy={invalid ? errorId : undefined}
                  onChange={(next) => update(rule.uid, { pattern: next })}
                />
              ) : (
                <input
                  aria-label={`第 ${index + 1} 条规则要匹配的频道原名`}
                  aria-invalid={invalid}
                  aria-describedby={invalid ? errorId : undefined}
                  value={rule.pattern}
                  disabled={disabled}
                  placeholder={kind === 'literal' ? '完整频道名' : '匹配模式'}
                  spellCheck={false}
                  onChange={(event) => update(rule.uid, { pattern: event.target.value })}
                />
              )}
              {kind === 'literal' && !suggestions && scope === 'source' ? (
                <span className="hint">读取频道后显示建议；也可以直接输入完整名称。</span>
              ) : null}
            </div>
            <span className="name-rule-arrow" aria-hidden>
              →
            </span>
            <input
              className="name-rule-replacement"
              aria-label={`第 ${index + 1} 条规则的新名称`}
              value={rule.replacement}
              disabled={disabled}
              placeholder="新名称（可空）"
              spellCheck={false}
              onChange={(event) => update(rule.uid, { replacement: event.target.value })}
            />
            <div className="name-rule-actions">
              <button
                className="icon-btn"
                aria-label={`第 ${index + 1} 条规则上移`}
                title="上移"
                disabled={disabled || index === 0}
                onClick={() => move(index, -1)}
              >
                <Icon name="up" size={13} />
              </button>
              <button
                className="icon-btn"
                aria-label={`第 ${index + 1} 条规则下移`}
                title="下移"
                disabled={disabled || index === rules.length - 1}
                onClick={() => move(index, 1)}
              >
                <Icon name="down" size={13} />
              </button>
              <button
                className="chip danger-text name-rule-delete"
                aria-label={`删除第 ${index + 1} 条名称规则`}
                title="删除"
                disabled={disabled}
                onClick={() => remove(index)}
              >
                <Icon name="trash" size={13} />
                删除
              </button>
            </div>

            <div className="name-rule-meta">
              <span className="hint">
                {example.note}
              </span>
              {!rule.pattern.trim() && (
                <button
                  className="ghost"
                  disabled={disabled}
                  onClick={() =>
                    update(rule.uid, {
                      pattern: example.pattern,
                      replacement: example.replacement,
                    })
                  }
                >
                  填入示例
                </button>
              )}
              <span className="name-rule-hit">
                {pending ? '计算中…' : hit === undefined ? '命中 —' : `命中 ${hit}`}
              </span>
              {stat && (
                <button
                  className="ghost"
                  disabled={disabled}
                  onClick={() => setSample(openSample ? null : rule.uid)}
                >
                  {openSample ? '收起样例' : '样例'}
                </button>
              )}
            </div>

            {openSample && stat && (
              <div className="name-rule-samples" role="region" aria-label="规则命中样例">
                {stat.samples.length === 0 ? (
                  <p className="muted">暂无命中样例。</p>
                ) : (
                  stat.samples.map((item, at) => (
                    <div className="name-rule-sample" key={`${item.raw_name}-${at}`}>
                      <span dir="auto">{item.raw_name}</span>
                      <span aria-hidden>→</span>
                      <span dir="auto">{item.final_name || '（空，回退原名）'}</span>
                      <span className="muted" dir="auto">{item.group}</span>
                      {item.from_override ? <span className="badge warn">频道改名优先</span> : null}
                    </div>
                  ))
                )}
              </div>
            )}

            {invalid && (
              <p className="msg danger name-rule-error" id={errorId} role="alert">
                要匹配的频道原名或模式不能为空。
              </p>
            )}
          </div>
        );
      })}

      <button
        className="name-rule-add"
        disabled={disabled || rules.length >= MAX_RULES}
        onClick={add}
      >
        <Icon name="plus" size={13} />
        添加规则
      </button>

      <details className="pattern-help">
        <summary>规则说明</summary>
        <p className="hint">
          整名：完整名称精确匹配；包含：子串替换第一处；通配：* 与 ?，替换可用 $1..$n；
          正则：$1 捕获。结果为空时保留原名。
        </p>
      </details>
    </div>
  );
}
