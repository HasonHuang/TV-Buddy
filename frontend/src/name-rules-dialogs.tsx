/** 名称规则的批量导入与频道选择弹窗。 */

import { useId, useMemo, useRef, useState } from 'react';

import { KIND_OPTIONS } from './name-rules-kinds';
import type { NameSuggestion } from './source/name-suggest';
import type { EditableRule } from './source/model';
import { newUid } from './source/model';
import {
  MAX_NAME_RULES,
  MAX_VALUES_TOTAL,
  applyImportPlan,
  countNameValues,
  parseRuleTable,
  parseValueLines,
  planImport,
  stripControls,
} from './source/nameRulesCore.js';
import { Badge, Field, Modal, Select } from './ui';

export type ImportSummary = {
  addedRules: number;
  addedValues: number;
  skippedDuplicates: number;
  mergedIntoLast: boolean;
};

/** 批量导入规则。两种方式共用解析、预演与上限检查。 */
export function BulkImportModal({
  rules,
  onApply,
  onClose,
}: {
  rules: EditableRule[];
  onApply: (nextRules: EditableRule[], summary: ImportSummary) => void;
  onClose: () => void;
}) {
  const errorId = useId();
  const errorRef = useRef<HTMLDivElement>(null);
  const [mode, setMode] = useState<'values' | 'table'>('values');
  const [replacement, setReplacement] = useState('');
  const [kind, setKind] = useState('literal');
  const [lines, setLines] = useState('');
  const [tableText, setTableText] = useState('');

  const parsed = useMemo(() => {
    if (mode === 'values') {
      const valueLines = parseValueLines(lines);
      const groups =
        valueLines.values.length > 0
          ? [
              {
                replacement: stripControls(replacement),
                values: valueLines.values.map((pattern) => ({ kind, pattern })),
              },
            ]
          : [];
      return { groups, errors: [], conflicts: [], duplicates: valueLines.duplicates };
    }
    return parseRuleTable(tableText);
  }, [mode, lines, tableText, replacement, kind]);

  const plan = useMemo(() => planImport(rules, parsed.groups), [rules, parsed.groups]);
  const currentValues = countNameValues(rules);
  const totalAfter = currentValues + plan.addedValues;
  const rulesAfter = rules.length + plan.addedRules;
  const overLimit = totalAfter > MAX_VALUES_TOTAL;
  const overRuleLimit = rulesAfter > MAX_NAME_RULES;
  const skipped = parsed.duplicates + plan.skippedDuplicates;
  const canApply =
    parsed.errors.length === 0 && !overLimit && !overRuleLimit && plan.addedValues > 0;

  const apply = () => {
    if (!canApply) {
      errorRef.current?.focus();
      return;
    }
    const next = applyImportPlan(rules, plan, newUid);
    onApply(next, {
      addedRules: plan.addedRules,
      addedValues: plan.addedValues,
      skippedDuplicates: skipped,
      mergedIntoLast: Boolean(plan.appendToLast),
    });
    onClose();
  };

  return (
    <Modal
      title="批量导入名称规则"
      className="modal-wide name-rule-import-modal"
      onClose={onClose}
      footer={
        <>
          <button className="ghost" type="button" onClick={onClose}>
            取消
          </button>
          <button className="primary" type="button" disabled={!canApply} onClick={apply}>
            导入
          </button>
        </>
      }
    >
      <div className="name-rule-import">
        <Field label="导入方式">
          <Select
            ariaLabel="导入方式"
            value={mode}
            options={[
              { value: 'values', label: '多个值改为同一名称' },
              { value: 'table', label: '按表格导入' },
            ]}
            onChange={(next) => setMode(next === 'table' ? 'table' : 'values')}
          />
        </Field>

        {mode === 'values' ? (
          <>
            <div className="name-rule-import-grid">
              <Field label="新名称" hint="可以为空；包含类型可用空值删除子串。">
                <input
                  aria-label="导入规则的新名称"
                  value={replacement}
                  placeholder="例如 CCTV1"
                  spellCheck={false}
                  onChange={(event) => setReplacement(event.target.value)}
                />
              </Field>
              <Field label="这批值的类型">
                <Select
                  ariaLabel="批量匹配值类型"
                  value={kind}
                  options={KIND_OPTIONS}
                  onChange={setKind}
                />
              </Field>
            </div>
            <Field label="匹配值" hint="每行一个匹配值。重复行自动跳过。">
              <textarea
                className="multiline"
                aria-label="批量匹配值"
                value={lines}
                placeholder={'CCTV-1 综合\nCCTV1\n^CCTV.?1.*$'}
                spellCheck={false}
                onChange={(event) => setLines(event.target.value)}
              />
            </Field>
          </>
        ) : (
          <Field
            label="改名表"
            hint="每行：匹配值<TAB>新名称[<TAB>类型]。也接受 → 与 => 分隔。类型默认 literal。相同新名称的行合成一条规则。"
          >
            <textarea
              className="multiline name-rule-import-table"
              aria-label="按表格导入的改名表"
              value={tableText}
              placeholder={'CCTV-1 综合\tCCTV1\nCCTV-1 高清\tCCTV1\n^CCTV-(\\d+)$\tCCTV$1\tregex'}
              spellCheck={false}
              onChange={(event) => setTableText(event.target.value)}
            />
          </Field>
        )}

        {parsed.errors.length > 0 ? (
          <div
            className="name-rule-import-errors msg danger"
            id={errorId}
            ref={errorRef}
            role="alert"
            tabIndex={-1}
          >
            <strong>导入内容有问题</strong>
            <ul>
              {parsed.errors.map((error, index) => (
                <li key={`${error.line}-${index}`}>
                  {error.line > 0 ? `第 ${error.line} 行：` : ''}
                  {error.message}
                </li>
              ))}
            </ul>
          </div>
        ) : null}

        {parsed.conflicts.length > 0 ? (
          <div className="msg warn" role="status">
            有 {parsed.conflicts.length} 个匹配值出现在不同新名称下；靠后的值会被前面的规则遮蔽：
            {parsed.conflicts
              .slice(0, 3)
              .map(
                (item) =>
                  `第 ${item.line} 行「${item.pattern}」与第 ${item.earlierLine} 行冲突`,
              )
              .join('；')}
            {parsed.conflicts.length > 3 ? ` 等 ${parsed.conflicts.length} 处` : ''}
          </div>
        ) : null}

        <div className="name-rule-import-summary" aria-live="polite">
          <span>
            将新增 <strong>{plan.addedRules}</strong> 条规则、<strong>{plan.addedValues}</strong>{' '}
            个匹配值
          </span>
          {plan.appendToLast ? <span className="hint">并入最后一条同名规则</span> : null}
          {skipped > 0 ? <span className="hint">跳过 {skipped} 个重复</span> : null}
          <span className={`hint${overLimit ? ' danger-text' : ''}`}>
            匹配值 {currentValues} / {MAX_VALUES_TOTAL}
          </span>
          <span className={`hint${overRuleLimit ? ' danger-text' : ''}`}>
            规则 {rulesAfter} / {MAX_NAME_RULES}
          </span>
        </div>

        {overLimit ? (
          <p className="msg danger" role="alert">
            匹配值总数将超过 {MAX_VALUES_TOTAL} 个（当前 {currentValues}，新增 {plan.addedValues}
            ）。请减少导入内容。
          </p>
        ) : null}
        {overRuleLimit ? (
          <p className="msg danger" role="alert">
            规则数量将超过 {MAX_NAME_RULES} 条（当前 {rules.length}，新增 {plan.addedRules}
            ）。请减少导入内容。
          </p>
        ) : null}
        {plan.addedValues === 0 && parsed.errors.length === 0 ? (
          <p className="hint">还没有可导入的内容。</p>
        ) : null}
      </div>
    </Modal>
  );
}

const PICKER_VISIBLE_LIMIT = 200;

/** 从已加载的频道原名中多选整名值。 */
export function ChannelPickerModal({
  ruleIndex,
  suggestions,
  existing,
  remaining,
  onApply,
  onClose,
}: {
  ruleIndex: number;
  suggestions: NameSuggestion[];
  existing: string[];
  remaining: number;
  onApply: (names: string[]) => string | null;
  onClose: () => void;
}) {
  const searchId = useId();
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [error, setError] = useState('');

  const existingKeys = useMemo(
    () => new Set(existing.map((name) => name.toLowerCase())),
    [existing],
  );
  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return suggestions;
    return suggestions.filter(
      (item) =>
        item.name.toLowerCase().includes(needle) ||
        item.groups.some((group) => group.toLowerCase().includes(needle)),
    );
  }, [suggestions, query]);
  const visible = filtered.slice(0, PICKER_VISIBLE_LIMIT);
  const selectable = visible.filter((item) => !existingKeys.has(item.name.toLowerCase()));
  const allSelected =
    selectable.length > 0 && selectable.every((item) => selected.has(item.name));
  const overLimit = selected.size > remaining;

  const toggle = (name: string) => {
    const next = new Set(selected);
    if (next.has(name)) next.delete(name);
    else next.add(name);
    setSelected(next);
    setError('');
  };
  const toggleAll = () => {
    const next = new Set(selected);
    for (const item of selectable) {
      if (allSelected) next.delete(item.name);
      else next.add(item.name);
    }
    setSelected(next);
    setError('');
  };
  const apply = () => {
    if (selected.size === 0) {
      setError('先选择至少一个频道名。');
      return;
    }
    if (overLimit) {
      setError(`最多还能添加 ${Math.max(0, remaining)} 个匹配值。`);
      return;
    }
    const problem = onApply([...selected]);
    if (problem) setError(problem);
    else onClose();
  };

  return (
    <Modal
      title={`从频道选择整名值（第 ${ruleIndex + 1} 条规则）`}
      className="modal-wide name-rule-picker-modal"
      onClose={onClose}
      footer={
        <>
          <button className="ghost" type="button" onClick={onClose}>
            取消
          </button>
          <button
            className="primary"
            type="button"
            disabled={selected.size === 0 || overLimit}
            onClick={apply}
          >
            添加 {selected.size} 个值
          </button>
        </>
      }
    >
      <div className="name-rule-picker">
        <label className="name-rule-picker-search" htmlFor={searchId}>
          <span className="sr-only">搜索可选频道名</span>
          <input
            id={searchId}
            value={query}
            placeholder="搜索频道名或分组"
            spellCheck={false}
            onChange={(event) => setQuery(event.target.value)}
          />
        </label>
        <div className="name-rule-picker-bar">
          <span className="hint">
            匹配 {filtered.length} 个
            {filtered.length > PICKER_VISIBLE_LIMIT
              ? `，显示前 ${PICKER_VISIBLE_LIMIT} 个`
              : ''}
            ；已选 {selected.size} 个；还能添加 {Math.max(0, remaining)} 个
          </span>
          <button
            className="ghost"
            type="button"
            disabled={selectable.length === 0}
            onClick={toggleAll}
          >
            {allSelected ? '取消全选当前列表' : '全选当前列表'}
          </button>
        </div>
        {visible.length === 0 ? (
          <p className="muted">没有匹配的频道名。</p>
        ) : (
          <div className="name-rule-picker-list" role="group" aria-label="可选频道名">
            {visible.map((item) => {
              const added = existingKeys.has(item.name.toLowerCase());
              return (
                <label
                  className={`name-rule-picker-item${added ? ' is-added' : ''}`}
                  key={item.name}
                >
                  <input
                    type="checkbox"
                    checked={added || selected.has(item.name)}
                    disabled={added}
                    onChange={() => toggle(item.name)}
                  />
                  <span className="name-rule-picker-name" dir="auto">
                    {item.name}
                  </span>
                  <span className="hint">
                    {item.count} 个频道
                    {item.groups.length > 0 ? ` · ${item.groups.slice(0, 2).join('/')}` : ''}
                  </span>
                  {added ? <Badge tone="muted">已添加</Badge> : null}
                </label>
              );
            })}
          </div>
        )}
        {overLimit ? (
          <p className="msg warn" role="alert">
            所选数量超过剩余容量。请取消部分选择，最多还能添加 {Math.max(0, remaining)} 个。
          </p>
        ) : null}
        {error ? (
          <p className="msg danger" role="alert">
            {error}
          </p>
        ) : null}
      </div>
    </Modal>
  );
}
