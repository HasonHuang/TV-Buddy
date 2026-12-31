/** 过滤模式列表：chip 编辑、建议与批量粘贴。 */

import { useEffect, useId, useMemo, useRef, useState } from 'react';

import { Icon } from './icons';
import type { NameSuggestion } from './source/name-suggest';

function cleanPatterns(values: string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of values) {
    const value = raw.trim();
    if (!value || seen.has(value)) continue;
    seen.add(value);
    out.push(value);
  }
  return out;
}

export function PatternListEditor({
  label,
  hint,
  value,
  onChange,
  disabled,
  max,
  suggestions,
  suggestionPrefix = '',
  suggestionHint,
  suggestionEmpty = '没有匹配的已加载频道；按回车添加当前输入。',
  hideHead = false,
  placeholder = '输入名称、前缀或通配符，回车添加',
  error,
  describedBy,
  required,
  noun = '规则',
}: {
  label: string;
  hint?: string;
  value: string[];
  onChange: (next: string[]) => void;
  disabled?: boolean;
  max?: number;
  /** 已读取的频道。点击建议会插入精确规则。 */
  suggestions?: NameSuggestion[];
  /** 建议插入的前缀，例如 `name:`。 */
  suggestionPrefix?: string;
  suggestionHint?: string;
  /** 建议列表为空时的说明文本。 */
  suggestionEmpty?: string;
  /** 外层已有标题时隐藏内部标题与计数。 */
  hideHead?: boolean;
  placeholder?: string;
  /** 字段级错误。显示在下方并关联输入框。 */
  error?: string;
  /** 外部提示元素的 id，追加到 `aria-describedby`。 */
  describedBy?: string;
  required?: boolean;
  /** 列表条目名称。默认「规则」。 */
  noun?: string;
}) {
  const id = useId();
  const listId = `${id}-list`;
  const addRef = useRef<HTMLInputElement>(null);
  const wrapRef = useRef<HTMLDivElement>(null);
  const [draft, setDraft] = useState('');
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(-1);
  const [bulk, setBulk] = useState(value.join('\n'));
  const [bulkDirty, setBulkDirty] = useState(false);
  const [notice, setNotice] = useState('');

  const usableSuggestions = suggestions ?? [];

  useEffect(() => {
    // 用户有未应用的内容时不覆盖；应用后 dirty 清零，再跟随外部值。
    if (!bulkDirty) setBulk(value.join('\n'));
  }, [value, bulkDirty]);

  useEffect(() => {
    if (!open) return;
    const onPointer = (event: PointerEvent) => {
      if (!wrapRef.current?.contains(event.target as Node)) {
        setOpen(false);
        setActive(-1);
      }
    };
    document.addEventListener('pointerdown', onPointer);
    return () => document.removeEventListener('pointerdown', onPointer);
  }, [open]);

  const filtered = useMemo(() => {
    const needle = draft.trim().toLowerCase();
    const list = needle
      ? usableSuggestions.filter((item) => item.name.toLowerCase().includes(needle))
      : usableSuggestions;
    return [...list]
      .sort((left, right) => right.count - left.count || left.name.localeCompare(right.name))
      .slice(0, 8);
  }, [usableSuggestions, draft]);

  const addValue = (raw: string) => {
    const pattern = raw.trim();
    if (!pattern) {
      setDraft('');
      return;
    }
    if (value.includes(pattern)) {
      setNotice(`已存在：${pattern}`);
      setDraft('');
      setOpen(false);
      setActive(-1);
      return;
    }
    if (max !== undefined && value.length >= max) {
      setNotice(`${label}最多 ${max} 条`);
      return;
    }
    onChange([...value, pattern]);
    setDraft('');
    setOpen(false);
    setActive(-1);
    setNotice(`已添加：${pattern}`);
    addRef.current?.focus();
  };

  const add = () => addValue(draft);

  const applyBulk = (): boolean => {
    const next = cleanPatterns(bulk.split('\n'));
    if (max !== undefined && next.length > max) {
      setNotice(`${label}最多 ${max} 条`);
      return false;
    }
    onChange(next);
    setBulk(next.join('\n'));
    setBulkDirty(false);
    setNotice(`已应用 ${next.length} 条${label}${noun}`);
    return true;
  };

  const choose = (index: number) => {
    const item = filtered[index];
    if (!item) return;
    addValue(`${suggestionPrefix}${item.name}`);
  };

  return (
    <div className="pattern-editor">
      {hideHead ? null : (
        <div className="pattern-editor-head">
          <strong>{label}</strong>
          <span className="muted">{value.length} 条</span>
        </div>
      )}
      {hint ? <p className="hint">{hint}</p> : null}
      <div className="pattern-chips" aria-label={`${label}${noun}`}>
        {value.map((pattern, index) => (
          <span className="pattern-chip" key={`${id}-${pattern}`}>
            <span className="pattern-text" dir="auto" title={pattern}>
              {pattern}
            </span>
            <button
              type="button"
              className="pattern-chip-remove"
              aria-label={`移除${label}${noun} ${index + 1}：${pattern}`}
              title={`移除这条${noun}`}
              disabled={disabled}
              onClick={() => {
                onChange(value.filter((_, current) => current !== index));
                setNotice(`已删除：${pattern}`);
                addRef.current?.focus();
              }}
            >
              <Icon name="close" size={11} />
            </button>
          </span>
        ))}
        {value.length === 0 ? (
          <span className="muted">
            {required ? `至少添加一条${noun}。` : `还没有${noun}。`}
          </span>
        ) : null}
      </div>
      <div className="pattern-add">
        <div className="pattern-suggest" ref={wrapRef}>
          <input
            ref={addRef}
            value={draft}
            disabled={disabled}
            placeholder={placeholder}
            aria-label={`添加${label}${noun}`}
            aria-invalid={error ? true : undefined}
            aria-describedby={[describedBy, error ? `${id}-error` : ''].filter(Boolean).join(' ') || undefined}
            aria-autocomplete={usableSuggestions.length > 0 ? 'list' : undefined}
            aria-expanded={usableSuggestions.length > 0 ? open : undefined}
            aria-controls={usableSuggestions.length > 0 ? listId : undefined}
            aria-activedescendant={
              open && active >= 0 && filtered[active]
                ? `${listId}-${active}`
                : undefined
            }
            role={usableSuggestions.length > 0 ? 'combobox' : undefined}
            spellCheck={false}
            onChange={(event) => {
              setDraft(event.target.value);
              setActive(-1);
              setOpen(true);
            }}
            onFocus={() => {
              if (usableSuggestions.length > 0) setOpen(true);
            }}
            onKeyDown={(event) => {
              if (event.key === 'ArrowDown' && usableSuggestions.length > 0) {
                event.preventDefault();
                setOpen(true);
                setActive((current) =>
                  Math.min(current + 1, Math.max(filtered.length - 1, 0)),
                );
              } else if (event.key === 'ArrowUp' && usableSuggestions.length > 0) {
                event.preventDefault();
                setOpen(true);
                setActive((current) => Math.max(current - 1, 0));
              } else if (event.key === 'Enter') {
                event.preventDefault();
                if (open && active >= 0 && filtered[active]) choose(active);
                else add();
              } else if (event.key === 'Escape') {
                setOpen(false);
                setActive(-1);
              } else if (event.key === 'Tab') {
                setOpen(false);
                setActive(-1);
              }
            }}
          />
          {open && usableSuggestions.length > 0 ? (
            <div
              className="name-suggest-menu"
              id={listId}
              role="listbox"
              aria-label={`${label}建议`}
            >
              {filtered.length === 0 ? (
                <div className="name-suggest-empty">{suggestionEmpty}</div>
              ) : (
                filtered.map((item, index) => (
                  <button
                    key={`${item.name}-${index}`}
                    id={`${listId}-${index}`}
                    type="button"
                    role="option"
                    aria-selected={index === active}
                    className={`name-suggest-option${index === active ? ' active' : ''}`}
                    onMouseDown={(event) => event.preventDefault()}
                    onMouseEnter={() => setActive(index)}
                    onClick={() => choose(index)}
                  >
                    <span className="name-suggest-name" dir="auto">
                      {item.name}
                    </span>
                    <span className="name-suggest-meta">
                      {suggestionPrefix ? '精确原名 · ' : ''}
                      {item.count} 个频道
                      {item.groups.length > 0
                        ? ` · ${item.groups.slice(0, 2).join('/')}`
                        : ''}
                    </span>
                  </button>
                ))
              )}
            </div>
          ) : null}
        </div>
        <button
          type="button"
          className="ghost"
          disabled={disabled || !draft.trim() || (max !== undefined && value.length >= max)}
          onClick={add}
        >
          添加
        </button>
      </div>
      {suggestionHint ? <p className="hint">{suggestionHint}</p> : null}
      {error ? (
        <p className="field-error" id={`${id}-error`} role="alert">
          {error}
        </p>
      ) : null}
      <details className="pattern-bulk">
        <summary>批量编辑</summary>
        <p className="hint">每行一条；失焦或点「应用批量{noun}」即生效。</p>
        <textarea
          className="multiline"
          aria-label={`${label}批量${noun}`}
          spellCheck={false}
          value={bulk}
          disabled={disabled}
          onChange={(event) => {
            setBulk(event.target.value);
            setBulkDirty(true);
          }}
          onBlur={() => {
            if (bulkDirty) applyBulk();
          }}
        />
        <div className="row">
          <button
            type="button"
            className="ghost"
            disabled={disabled}
            onMouseDown={(event) => event.preventDefault()}
            onClick={() => applyBulk()}
          >
            应用批量{noun}
          </button>
          {bulkDirty ? <span className="hint">有未应用的修改。</span> : null}
        </div>
      </details>
      <span className="sr-only" aria-live="polite">
        {notice}
      </span>
    </div>
  );
}
