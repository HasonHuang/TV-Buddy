import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';

import type { PreviewRuleStat } from './api';
import { Icon } from './icons';
import { Select } from './ui';
import type { EditableRule, EditableValue } from './source/model';
import { newUid, stableStringify } from './source/model';
import { NameSuggestInput, type NameSuggestion } from './source/name-suggest';
import { EXAMPLES, KIND_OPTIONS } from './name-rules-kinds';
import { ChannelPickerModal, BulkImportModal, type ImportSummary } from './name-rules-dialogs';
import {
  MAX_NAME_RULES,
  MAX_VALUES_TOTAL,
  adjacentSameNameRuns,
  applyBulkValuesToRule,
  countNameValues,
  mergeAdjacentRules,
  mergeRunAt,
  nonAdjacentSameName,
  normalizeKind,
  parseValueLines,
  stripControls,
} from './source/nameRulesCore.js';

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
  const [focusTarget, setFocusTarget] = useState('');
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const [query, setQuery] = useState('');
  const [notice, setNotice] = useState<{ text: string; undo: EditableRule[] } | null>(null);
  const [bulkPasteRule, setBulkPasteRule] = useState<string | null>(null);
  const [bulkImportOpen, setBulkImportOpen] = useState(false);
  const [pickerRuleUid, setPickerRuleUid] = useState<string | null>(null);
  const rowRefs = useRef(new Map<string, HTMLElement>());
  const inputRefs = useRef(new Map<string, HTMLInputElement>());
  const skipClearRef = useRef(false);
  const rulesSig = useMemo(() => stableStringify(rules), [rules]);

  useEffect(() => {
    if (!focusTarget) return;
    const node = inputRefs.current.get(focusTarget) ?? rowRefs.current.get(focusTarget);
    if (node) {
      node.focus();
      node.scrollIntoView({ block: 'nearest' });
    }
    setFocusTarget('');
  }, [focusTarget, rules]);

  useEffect(() => {
    if (skipClearRef.current) {
      skipClearRef.current = false;
      return;
    }
    setNotice((current) => (current ? null : current));
  }, [rulesSig]);

  const registerRow = (uid: string, node: HTMLElement | null) => {
    if (node) rowRefs.current.set(uid, node);
    else rowRefs.current.delete(uid);
  };
  const registerInput = (id: string, node: HTMLInputElement | null) => {
    if (node) inputRefs.current.set(id, node);
    else inputRefs.current.delete(id);
  };

  const totalValues = countNameValues(rules);
  const atValueLimit = totalValues >= MAX_VALUES_TOTAL;
  const needle = query.trim().toLowerCase();
  const searchActive = needle !== '';
  const indexedRules = useMemo(
    () => rules.map((rule, index) => ({ rule, index })),
    [rules],
  );
  const visibleRules = useMemo(() => {
    if (!needle) return indexedRules;
    return indexedRules.filter(
      ({ rule }) =>
        rule.replacement.toLowerCase().includes(needle) ||
        rule.values.some((value) => value.pattern.toLowerCase().includes(needle)),
    );
  }, [indexedRules, needle]);
  const runs = useMemo(() => adjacentSameNameRuns(rules), [rules]);
  const runByStart = useMemo(
    () => new Map(runs.map((run) => [run.start, run])),
    [runs],
  );
  const sameNameHints = useMemo(
    () => new Map(nonAdjacentSameName(rules).map((item) => [item.ruleIndex, item.others])),
    [rules],
  );

  const commit = (next: EditableRule[]) => {
    setNotice(null);
    onChange(next);
  };
  const finishBulk = (next: EditableRule[], text: string) => {
    skipClearRef.current = true;
    setNotice({ text, undo: rules });
    onChange(next);
  };

  const updateRule = (uid: string, patch: Partial<EditableRule>) => {
    commit(rules.map((rule) => (rule.uid === uid ? { ...rule, ...patch } : rule)));
  };
  const updateValue = (
    ruleUid: string,
    valueId: string,
    patch: Partial<EditableValue>,
  ) => {
    commit(
      rules.map((rule) =>
        rule.uid === ruleUid
          ? {
              ...rule,
              values: rule.values.map((value) =>
                value.id === valueId ? { ...value, ...patch } : value,
              ),
            }
          : rule,
      ),
    );
  };
  const moveRule = (index: number, delta: number) => {
    const target = index + delta;
    if (target < 0 || target >= rules.length || searchActive) return;
    const next = [...rules];
    [next[index], next[target]] = [next[target], next[index]];
    commit(next);
  };
  const removeRule = (index: number) => {
    const next = rules.filter((_, at) => at !== index);
    finishBulk(next, `已删除第 ${index + 1} 条名称规则`);
    const focus = next[index] ?? next[index - 1] ?? next[0];
    if (focus) setFocusTarget(`row:${focus.uid}`);
  };
  const addRule = () => {
    if (rules.length >= MAX_NAME_RULES || atValueLimit) return;
    const value: EditableValue = { id: newUid(), kind: 'literal', pattern: '' };
    const rule: EditableRule = { uid: newUid(), values: [value], replacement: '' };
    setQuery('');
    commit([...rules, rule]);
    setFocusTarget(`input:${value.id}`);
  };
  const addValue = (rule: EditableRule) => {
    if (atValueLimit) return;
    const last = rule.values[rule.values.length - 1];
    const value: EditableValue = {
      id: newUid(),
      kind: last?.kind || 'literal',
      pattern: '',
    };
    const next = rules.map((item) =>
      item.uid === rule.uid ? { ...item, values: [...item.values, value] } : item,
    );
    setCollapsed((current) => {
      if (!current.has(rule.uid)) return current;
      const copy = new Set(current);
      copy.delete(rule.uid);
      return copy;
    });
    commit(next);
    setFocusTarget(`input:${value.id}`);
  };
  const removeValue = (rule: EditableRule, valueId: string) => {
    if (rule.values.length <= 1) return;
    const at = rule.values.findIndex((value) => value.id === valueId);
    if (at < 0) return;
    const values = rule.values.filter((value) => value.id !== valueId);
    const next = rules.map((item) =>
      item.uid === rule.uid ? { ...item, values } : item,
    );
    const ruleIndex = rules.findIndex((item) => item.uid === rule.uid);
    finishBulk(
      next,
      `已删除第 ${ruleIndex + 1} 条规则第 ${at + 1} 个匹配值`,
    );
    const focus = values[at] ?? values[at - 1] ?? values[0];
    if (focus) setFocusTarget(`input:${focus.id}`);
  };
  const moveValue = (rule: EditableRule, valueId: string, delta: number) => {
    const at = rule.values.findIndex((value) => value.id === valueId);
    const target = at + delta;
    if (at < 0 || target < 0 || target >= rule.values.length) return;
    const values = [...rule.values];
    [values[at], values[target]] = [values[target], values[at]];
    const next = rules.map((item) =>
      item.uid === rule.uid ? { ...item, values } : item,
    );
    commit(next);
    setFocusTarget(`input:${valueId}`);
  };
  const fillExample = (rule: EditableRule, valueId: string) => {
    const value = rule.values.find((item) => item.id === valueId);
    if (!value) return;
    const example = EXAMPLES[normalizeKind(value.kind)] ?? EXAMPLES.literal;
    const values = rule.values.map((item) =>
      item.id === valueId ? { ...item, pattern: example.pattern } : item,
    );
    const replacement =
      rule.replacement === '' && example.replacement !== ''
        ? example.replacement
        : rule.replacement;
    commit(
      rules.map((item) =>
        item.uid === rule.uid ? { ...item, values, replacement } : item,
      ),
    );
  };

  const applyBulkToRule = (rule: EditableRule, kind: string, text: string): string | null => {
    const result = applyBulkValuesToRule(rule, kind, text, newUid);
    if (result.added === 0) {
      return result.skipped > 0 ? '这些匹配值已经存在。' : '请至少输入一个匹配值。';
    }
    const current = countNameValues(rules);
    if (current + result.added > MAX_VALUES_TOTAL) {
      return `匹配值总数将超过 ${MAX_VALUES_TOTAL} 个（当前 ${current}，新增 ${result.added}）。`;
    }
    const index = rules.findIndex((item) => item.uid === rule.uid);
    const next = rules.map((item) => (item.uid === rule.uid ? result.rule : item));
    finishBulk(
      next,
      `已向第 ${index + 1} 条规则添加 ${result.added} 个匹配值${
        result.skipped > 0 ? `（跳过 ${result.skipped} 个重复）` : ''
      }`,
    );
    return null;
  };

  const applyPickedChannels = (names: string[]): string | null => {
    const rule = rules.find((item) => item.uid === pickerRuleUid);
    if (!rule) return '规则已不存在。';
    const seen = new Set(
      rule.values
        .filter((value) => normalizeKind(value.kind) === 'literal')
        .map((value) => value.pattern.toLowerCase()),
    );
    const added: EditableValue[] = [];
    let skipped = 0;
    for (const raw of names) {
      const name = stripControls(raw).trim();
      if (!name) continue;
      const key = name.toLowerCase();
      if (seen.has(key)) {
        skipped += 1;
        continue;
      }
      seen.add(key);
      added.push({ id: newUid(), kind: 'literal', pattern: name });
    }
    if (added.length === 0) return '所选频道名都已经在该规则中。';
    const current = countNameValues(rules);
    if (current + added.length > MAX_VALUES_TOTAL) {
      return `匹配值总数将超过 ${MAX_VALUES_TOTAL} 个（当前 ${current}，新增 ${added.length}）。`;
    }
    const next = rules.map((item) =>
      item.uid === rule.uid ? { ...item, values: [...item.values, ...added] } : item,
    );
    finishBulk(
      next,
      `已添加 ${added.length} 个整名值${skipped > 0 ? `（跳过 ${skipped} 个已添加）` : ''}`,
    );
    setPickerRuleUid(null);
    return null;
  };

  const mergeAll = () => {
    if (searchActive) return;
    const result = mergeAdjacentRules(rules);
    if (result.mergedRuns === 0) return;
    finishBulk(
      result.rules,
      `已合并 ${result.mergedRuns} 组同名规则，删除 ${result.removedRules} 条规则${
        result.skippedDuplicates > 0
          ? `，去重 ${result.skippedDuplicates} 个值`
          : ''
      }`,
    );
  };
  const mergeAt = (start: number) => {
    if (searchActive) return;
    const result = mergeRunAt(rules, start);
    if (result.mergedRuns === 0) return;
    finishBulk(
      result.rules,
      `已合并第 ${start + 1} 条起的 ${result.removedRules + 1} 条同名规则`,
    );
  };
  const undo = () => {
    if (!notice) return;
    const previous = notice.undo;
    setNotice(null);
    onChange(previous);
  };

  const patternInput = (
    rule: EditableRule,
    value: EditableValue,
    ruleIndex: number,
    valueIndex: number,
    multi: boolean,
  ) => {
    const kind = normalizeKind(value.kind);
    const invalid = !value.pattern.trim();
    const errorId = `name-rule-error-${value.id}`;
    const describedBy = invalid ? errorId : undefined;
    const ariaLabel = multi
      ? `第 ${ruleIndex + 1} 条规则第 ${valueIndex + 1} 个值的匹配模式`
      : `第 ${ruleIndex + 1} 条规则要匹配的频道原名`;
    const ref = (node: HTMLInputElement | null) => registerInput(value.id, node);
    if (kind === 'literal' && suggestions) {
      return (
        <NameSuggestInput
          ariaLabel={ariaLabel}
          value={value.pattern}
          suggestions={suggestions}
          disabled={disabled}
          invalid={invalid}
          describedBy={describedBy}
          inputRef={ref}
          onChange={(next) => updateValue(rule.uid, value.id, { pattern: next })}
        />
      );
    }
    return (
      <input
        ref={ref}
        aria-label={ariaLabel}
        aria-invalid={invalid}
        aria-describedby={describedBy}
        value={value.pattern}
        disabled={disabled}
        placeholder={kind === 'literal' ? '完整频道名' : '匹配模式'}
        spellCheck={false}
        onChange={(event) =>
          updateValue(rule.uid, value.id, { pattern: event.target.value })
        }
      />
    );
  };

  const renderSamples = (rule: EditableRule, stat: PreviewRuleStat) => (
    <div className="name-rule-samples" role="region" aria-label="规则命中样例">
      {stat.samples.length === 0 ? (
        <p className="muted">暂无命中样例。</p>
      ) : (
        stat.samples.map((item, at) => (
          <div className="name-rule-sample" key={`${item.raw_name}-${at}`}>
            {rule.values.length > 1 && item.value_index != null ? (
              <span className="name-rule-sample-value">第 {item.value_index + 1} 个值</span>
            ) : null}
            <span dir="auto">{item.raw_name}</span>
            <span aria-hidden>→</span>
            <span dir="auto">{item.final_name || '（空，回退原名）'}</span>
            <span className="muted" dir="auto">
              {item.group}
            </span>
            {item.from_override ? <span className="badge warn">频道改名优先</span> : null}
          </div>
        ))
      )}
    </div>
  );

  const renderRuleActions = (index: number) => (
    <div className="name-rule-actions">
      <button
        className="icon-btn"
        type="button"
        aria-label={`第 ${index + 1} 条规则上移`}
        title="上移"
        disabled={disabled || searchActive || index === 0}
        onClick={() => moveRule(index, -1)}
      >
        <Icon name="up" size={13} />
      </button>
      <button
        className="icon-btn"
        type="button"
        aria-label={`第 ${index + 1} 条规则下移`}
        title="下移"
        disabled={disabled || searchActive || index === rules.length - 1}
        onClick={() => moveRule(index, 1)}
      >
        <Icon name="down" size={13} />
      </button>
      <button
        className="chip danger-text name-rule-delete"
        type="button"
        aria-label={`删除第 ${index + 1} 条名称规则`}
        title="删除"
        disabled={disabled}
        onClick={() => removeRule(index)}
      >
        <Icon name="trash" size={13} />
        删除
      </button>
    </div>
  );

  const renderTools = (rule: EditableRule, index: number) => (
    <>
      <div className="name-rule-tools">
        <button
          className="ghost"
          type="button"
          disabled={disabled || atValueLimit}
          title={atValueLimit ? `匹配值总数已达 ${MAX_VALUES_TOTAL} 个上限` : undefined}
          onClick={() => addValue(rule)}
        >
          <Icon name="plus" size={13} />
          添加匹配值
        </button>
        <button
          className="ghost"
          type="button"
          disabled={disabled}
          aria-expanded={bulkPasteRule === rule.uid}
          onClick={() =>
            setBulkPasteRule((current) => (current === rule.uid ? null : rule.uid))
          }
        >
          批量粘贴
        </button>
        {scope === 'source' ? (
          <button
            className="ghost"
            type="button"
            disabled={
              disabled || atValueLimit || !suggestions || suggestions.length === 0
            }
            title={
              atValueLimit
                ? `匹配值总数已达 ${MAX_VALUES_TOTAL} 个上限`
                : !suggestions || suggestions.length === 0
                  ? '先读取频道'
                  : undefined
            }
            onClick={() => setPickerRuleUid(rule.uid)}
          >
            从频道选择
          </button>
        ) : null}
      </div>
      {bulkPasteRule === rule.uid ? (
        <RuleBulkPaste
          key={rule.uid}
          ruleIndex={index}
          defaultKind={rule.values[rule.values.length - 1]?.kind ?? 'literal'}
          disabled={disabled}
          onApply={(kind, text) => applyBulkToRule(rule, kind, text)}
        />
      ) : null}
    </>
  );

  return (
    <div className="name-rules">
      <div className="row name-rules-head">
        <span className="hint">
          {scope === 'global'
            ? '全局规则在源级规则未命中时生效；频道级改名优先。只改显示名，不删除频道。'
            : '按顺序匹配上游原名，首条命中生效。只改显示名，不删除频道；频道级改名优先。'}
        </span>
        <span className="name-rule-totals">
          {rules.length} / {MAX_NAME_RULES} 条规则 · {totalValues} / {MAX_VALUES_TOTAL}{' '}
          个匹配值
        </span>
      </div>

      <div className="name-rules-tools">
        {rules.length > 8 || query ? (
          <div className="name-rule-search">
            <Icon name="search" size={14} />
            <input
              type="search"
              aria-label="搜索名称规则"
              placeholder="搜索新名称或匹配值"
              value={query}
              disabled={disabled}
              onChange={(event) => setQuery(event.target.value)}
            />
            {query ? (
              <button
                className="ghost"
                type="button"
                disabled={disabled}
                onClick={() => setQuery('')}
              >
                清除
              </button>
            ) : null}
          </div>
        ) : (
          <span />
        )}
        <button
          className="ghost"
          type="button"
          disabled={disabled}
          onClick={() => setBulkImportOpen(true)}
        >
          <Icon name="upload" size={13} />
          批量导入
        </button>
      </div>

      {notice ? (
        <div className="name-rule-notice" role="status">
          <span>{notice.text}</span>
          <button className="ghost" type="button" disabled={disabled} onClick={undo}>
            撤销
          </button>
        </div>
      ) : null}

      {runs.length > 0 ? (
        <div className="name-rule-merge">
          <span className="hint">
            发现 {runs.length} 组相邻规则改为同一个新名称。
            {searchActive ? '清除搜索后可合并。' : ''}
          </span>
          <button
            className="ghost"
            type="button"
            disabled={disabled || searchActive}
            onClick={mergeAll}
          >
            全部合并
          </button>
        </div>
      ) : null}

      {rules.length === 0 ? (
        <div className="name-rules-empty">
          <p className="muted">还没有名称规则。</p>
          <p className="hint">
            把多个匹配值改成同一个新名称；可以逐条添加，也可以批量粘贴或从频道选择。
          </p>
          <div className="row">
            <button
              className="ghost"
              type="button"
              disabled={disabled || atValueLimit}
              title={atValueLimit ? `匹配值总数已达 ${MAX_VALUES_TOTAL} 个上限` : undefined}
              onClick={addRule}
            >
              <Icon name="plus" size={13} />
              新增规则
            </button>
            <button
              className="ghost"
              type="button"
              disabled={disabled}
              onClick={() => setBulkImportOpen(true)}
            >
              <Icon name="upload" size={13} />
              批量导入
            </button>
          </div>
        </div>
      ) : null}

      {rules.length > 0 && visibleRules.length === 0 ? (
        <p className="muted">没有匹配的规则。</p>
      ) : null}

      {visibleRules.map(({ rule, index }) => {
        const first = rule.values[0];
        if (!first) return null;
        const multi = rule.values.length > 1;
        const isCollapsed = multi && collapsed.has(rule.uid);
        const stat = stats?.find((item) => item.index === index);
        const hit = stat?.hits ?? hits?.[index];
        const openSample = sample === rule.uid;
        const run = runByStart.get(index);
        const sameHint = sameNameHints.get(index);
        const example = EXAMPLES[normalizeKind(first.kind)] ?? EXAMPLES.literal;
        const hitText = pending
          ? '计算中…'
          : hit === undefined
            ? '命中 —'
            : `命中 ${hit}`;
        const toggleCollapse = () =>
          setCollapsed((current) => {
            const copy = new Set(current);
            if (copy.has(rule.uid)) copy.delete(rule.uid);
            else copy.add(rule.uid);
            return copy;
          });

        if (!multi) {
          const invalid = !first.pattern.trim();
          return (
            <div
              className="name-rule-row"
              role="group"
              aria-label={`第 ${index + 1} 条名称规则（改名）`}
              key={rule.uid}
              ref={(node) => registerRow(rule.uid, node)}
              tabIndex={-1}
            >
              <span className="name-rule-index" aria-hidden>
                {index + 1}
              </span>
              <div className="name-rule-kind">
                <Select
                  ariaLabel={`第 ${index + 1} 条规则第 1 个值的类型`}
                  value={normalizeKind(first.kind)}
                  options={KIND_OPTIONS}
                  onChange={(next) => updateValue(rule.uid, first.id, { kind: next })}
                  disabled={disabled}
                  compact
                />
              </div>
              <div className="name-rule-pattern">
                {patternInput(rule, first, index, 0, false)}
                {normalizeKind(first.kind) === 'literal' &&
                !suggestions &&
                scope === 'source' ? (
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
                onChange={(event) =>
                  updateRule(rule.uid, { replacement: event.target.value })
                }
              />
              {renderRuleActions(index)}
              {renderTools(rule, index)}
              <div className="name-rule-meta">
                <span className="hint">{example.note}</span>
                {!first.pattern.trim() ? (
                  <button
                    className="ghost"
                    type="button"
                    disabled={disabled}
                    onClick={() => fillExample(rule, first.id)}
                  >
                    填入示例
                  </button>
                ) : null}
                {run ? (
                  <button
                    className="ghost"
                    type="button"
                    disabled={disabled || searchActive}
                    onClick={() => mergeAt(index)}
                  >
                    合并这 {run.count} 条同名规则
                  </button>
                ) : null}
                {sameHint ? (
                  <span className="hint">
                    与第 {sameHint.map((at) => at + 1).join('、')} 条同名（不相邻，不能自动合并）
                  </span>
                ) : null}
                <span className="name-rule-hit">{hitText}</span>
                {stat ? (
                  <button
                    className="ghost"
                    type="button"
                    disabled={disabled}
                    onClick={() => setSample(openSample ? null : rule.uid)}
                  >
                    {openSample ? '收起样例' : '样例'}
                  </button>
                ) : null}
              </div>
              {openSample && stat ? renderSamples(rule, stat) : null}
              {invalid ? (
                <p
                  className="msg danger name-rule-error"
                  id={`name-rule-error-${first.id}`}
                  role="alert"
                >
                  第 1 个匹配值：匹配模式不能为空。
                </p>
              ) : null}
            </div>
          );
        }

        return (
          <div
            className="name-rule-row name-rule-multi"
            role="group"
            aria-label={`第 ${index + 1} 条名称规则（${rule.values.length} 个匹配值）`}
            key={rule.uid}
            ref={(node) => registerRow(rule.uid, node)}
            tabIndex={-1}
          >
            <div className="name-rule-summary">
              <span className="name-rule-index" aria-hidden>
                {index + 1}
              </span>
              <button
                className="ghost name-rule-toggle"
                type="button"
                aria-expanded={!isCollapsed}
                aria-label={`${isCollapsed ? '展开' : '收起'}第 ${index + 1} 条名称规则`}
                disabled={disabled}
                onClick={toggleCollapse}
              >
                <Icon name={isCollapsed ? 'down' : 'up'} size={13} />
                {isCollapsed ? '展开' : '收起'}
              </button>
              <span className="name-rule-summary-name" dir="auto">
                {rule.replacement || '（空新名称）'}
              </span>
              <span className="hint">{rule.values.length} 个匹配值</span>
              <span className="name-rule-hit">{hitText}</span>
              {renderRuleActions(index)}
            </div>
            {!isCollapsed ? (
              <div className="name-rule-body">
                <label className="name-rule-target">
                  <span>新名称</span>
                  <input
                    className="name-rule-replacement"
                    aria-label={`第 ${index + 1} 条规则的新名称`}
                    value={rule.replacement}
                    disabled={disabled}
                    placeholder="新名称（可空）"
                    spellCheck={false}
                    onChange={(event) =>
                      updateRule(rule.uid, { replacement: event.target.value })
                    }
                  />
                </label>
                <div className="name-rule-values">
                  {rule.values.map((value, valueIndex) => {
                    const valueExample =
                      EXAMPLES[normalizeKind(value.kind)] ?? EXAMPLES.literal;
                    const invalid = !value.pattern.trim();
                    const valueStat = stat?.value_stats?.[valueIndex];
                    const valueHit = pending
                      ? '计算中…'
                      : valueStat
                        ? `命中 ${valueStat.hits}`
                        : '命中 —';
                    return (
                      <div
                        className="name-rule-value"
                        role="group"
                        aria-label={`第 ${index + 1} 条规则第 ${valueIndex + 1} 个匹配值`}
                        key={value.id}
                      >
                        <span className="name-rule-value-index" aria-hidden>
                          {valueIndex + 1}
                        </span>
                        <div className="name-rule-kind">
                          <Select
                            ariaLabel={`第 ${index + 1} 条规则第 ${valueIndex + 1} 个值的类型`}
                            value={normalizeKind(value.kind)}
                            options={KIND_OPTIONS}
                            onChange={(next) =>
                              updateValue(rule.uid, value.id, { kind: next })
                            }
                            disabled={disabled}
                            compact
                          />
                        </div>
                        <div className="name-rule-pattern">
                          {patternInput(rule, value, index, valueIndex, true)}
                        </div>
                        <span className="name-rule-hit">{valueHit}</span>
                        <div className="name-rule-value-actions">
                          <button
                            className="icon-btn"
                            type="button"
                            aria-label={`第 ${index + 1} 条规则第 ${valueIndex + 1} 个值上移`}
                            title="上移"
                            disabled={disabled || valueIndex === 0}
                            onClick={() => moveValue(rule, value.id, -1)}
                          >
                            <Icon name="up" size={13} />
                          </button>
                          <button
                            className="icon-btn"
                            type="button"
                            aria-label={`第 ${index + 1} 条规则第 ${valueIndex + 1} 个值下移`}
                            title="下移"
                            disabled={disabled || valueIndex === rule.values.length - 1}
                            onClick={() => moveValue(rule, value.id, 1)}
                          >
                            <Icon name="down" size={13} />
                          </button>
                          <button
                            className="icon-btn danger-text"
                            type="button"
                            aria-label={`删除第 ${index + 1} 条规则第 ${valueIndex + 1} 个值`}
                            title={rule.values.length <= 1 ? '至少保留一个匹配值' : '删除'}
                            disabled={disabled || rule.values.length <= 1}
                            onClick={() => removeValue(rule, value.id)}
                          >
                            <Icon name="trash" size={13} />
                          </button>
                        </div>
                        {!value.pattern.trim() ? (
                          <div className="name-rule-value-meta">
                            <button
                              className="ghost"
                              type="button"
                              title={valueExample.note}
                              disabled={disabled}
                              onClick={() => fillExample(rule, value.id)}
                            >
                              填入示例
                            </button>
                          </div>
                        ) : null}
                        {invalid ? (
                          <p
                            className="msg danger name-rule-error"
                            id={`name-rule-error-${value.id}`}
                            role="alert"
                          >
                            第 {valueIndex + 1} 个匹配值：匹配模式不能为空。
                          </p>
                        ) : null}
                      </div>
                    );
                  })}
                </div>
                {renderTools(rule, index)}
                <div className="name-rule-meta">
                  <span className="hint">按值顺序匹配，首个命中生效；所有值共用右侧新名称。</span>
                  {run ? (
                    <button
                      className="ghost"
                      type="button"
                      disabled={disabled || searchActive}
                      onClick={() => mergeAt(index)}
                    >
                      合并这 {run.count} 条同名规则
                    </button>
                  ) : null}
                  {sameHint ? (
                    <span className="hint">
                      与第 {sameHint.map((at) => at + 1).join('、')} 条同名（不相邻，不能自动合并）
                    </span>
                  ) : null}
                  <span className="name-rule-hit">{hitText}</span>
                  {stat ? (
                    <button
                      className="ghost"
                      type="button"
                      disabled={disabled}
                      onClick={() => setSample(openSample ? null : rule.uid)}
                    >
                      {openSample ? '收起样例' : '样例'}
                    </button>
                  ) : null}
                </div>
                {openSample && stat ? renderSamples(rule, stat) : null}
              </div>
            ) : null}
          </div>
        );
      })}

      {rules.length > 0 ? (
        <button
          className="name-rule-add"
          type="button"
          disabled={disabled || rules.length >= MAX_NAME_RULES || atValueLimit}
          title={atValueLimit ? `匹配值总数已达 ${MAX_VALUES_TOTAL} 个上限` : undefined}
          onClick={addRule}
        >
          <Icon name="plus" size={13} />
          添加规则
        </button>
      ) : null}
      {rules.length >= MAX_NAME_RULES ? (
        <p className="hint">
          {scope === 'global' ? '全局' : '每个源'}最多 {MAX_NAME_RULES} 条名称规则。
        </p>
      ) : null}

      <details className="pattern-help">
        <summary>规则说明</summary>
        <p className="hint">
          一条规则可以有多个匹配值，每个值可选类型。匹配值按顺序生效，首个命中使用该值的结果；
          整名与包含不展开 $1，通配与正则可以。结果为空时保留原名。整名、包含最常用。
        </p>
      </details>

      {bulkImportOpen
        ? createPortal(
            <BulkImportModal
              rules={rules}
              onApply={(next, summary: ImportSummary) => {
                setQuery('');
                finishBulk(
                  next,
                  `已添加 ${summary.addedRules} 条规则、${summary.addedValues} 个匹配值${
                    summary.skippedDuplicates > 0
                      ? `（跳过 ${summary.skippedDuplicates} 个重复）`
                      : ''
                  }${summary.mergedIntoLast ? '，并并入最后一条同名规则' : ''}`,
                );
              }}
              onClose={() => setBulkImportOpen(false)}
            />,
            document.body,
          )
        : null}

      {(() => {
        const pickerRule = rules.find((rule) => rule.uid === pickerRuleUid);
        if (!pickerRule || !suggestions) return null;
        const index = rules.findIndex((rule) => rule.uid === pickerRule.uid);
        const existing = pickerRule.values
          .filter((value) => normalizeKind(value.kind) === 'literal')
          .map((value) => value.pattern);
        return createPortal(
          <ChannelPickerModal
            ruleIndex={index}
            suggestions={suggestions}
            existing={existing}
            remaining={Math.max(0, MAX_VALUES_TOTAL - countNameValues(rules))}
            onApply={applyPickedChannels}
            onClose={() => setPickerRuleUid(null)}
          />,
          document.body,
        );
      })()}
    </div>
  );
}

/** 规则内批量粘贴匹配值。 */
function RuleBulkPaste({
  ruleIndex,
  defaultKind,
  disabled,
  onApply,
}: {
  ruleIndex: number;
  defaultKind: string;
  disabled?: boolean;
  onApply: (kind: string, text: string) => string | null;
}) {
  const [kind, setKind] = useState(normalizeKind(defaultKind));
  const [text, setText] = useState('');
  const [error, setError] = useState('');
  const parsed = useMemo(() => parseValueLines(text), [text]);

  const apply = () => {
    const problem = onApply(kind, text);
    if (problem) {
      setError(problem);
      return;
    }
    setText('');
    setError('');
  };

  return (
    <div
      className="name-rule-bulk"
      role="group"
      aria-label={`第 ${ruleIndex + 1} 条规则批量粘贴匹配值`}
    >
      <div className="name-rule-bulk-head">
        <span className="hint">每行一个匹配值，按当前类型加入。</span>
        <Select
          ariaLabel={`第 ${ruleIndex + 1} 条规则批量匹配值类型`}
          value={kind}
          options={KIND_OPTIONS}
          onChange={(next) => {
            setKind(next);
            setError('');
          }}
          disabled={disabled}
          compact
        />
      </div>
      <textarea
        className="multiline"
        aria-label={`第 ${ruleIndex + 1} 条规则批量粘贴匹配值`}
        value={text}
        disabled={disabled}
        placeholder={'CCTV-1 综合\nCCTV1\n^CCTV.?1.*$'}
        spellCheck={false}
        onChange={(event) => {
          setText(event.target.value);
          setError('');
        }}
      />
      <div className="row name-rule-bulk-actions">
        <button
          className="ghost"
          type="button"
          disabled={disabled || parsed.values.length === 0}
          onClick={apply}
        >
          添加 {parsed.values.length} 个值
        </button>
        {parsed.duplicates > 0 ? (
          <span className="hint">重复 {parsed.duplicates} 行将跳过</span>
        ) : null}
      </div>
      {error ? (
        <p className="msg danger" role="alert">
          {error}
        </p>
      ) : null}
    </div>
  );
}
