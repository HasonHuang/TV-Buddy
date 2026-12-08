/** 过滤模式列表：chip 编辑与批量粘贴。 */

import { useEffect, useId, useRef, useState } from 'react';

import { Icon } from './icons';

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
  placeholder = '输入名称、前缀或通配符，回车添加',
}: {
  label: string;
  hint?: string;
  value: string[];
  onChange: (next: string[]) => void;
  disabled?: boolean;
  max?: number;
  placeholder?: string;
}) {
  const id = useId();
  const addRef = useRef<HTMLInputElement>(null);
  const [draft, setDraft] = useState('');
  const [bulk, setBulk] = useState(value.join('\n'));
  const [editingBulk, setEditingBulk] = useState(false);
  const [notice, setNotice] = useState('');

  useEffect(() => {
    if (!editingBulk) setBulk(value.join('\n'));
  }, [value, editingBulk]);

  const add = () => {
    const next = cleanPatterns([...value, draft]);
    if (next.length === value.length) {
      setDraft('');
      return;
    }
    if (max !== undefined && next.length > max) {
      setNotice(`${label}最多 ${max} 条`);
      return;
    }
    onChange(next);
    setDraft('');
    setNotice(`已添加：${draft.trim()}`);
    addRef.current?.focus();
  };

  const remove = (index: number) => {
    const next = value.filter((_, current) => current !== index);
    onChange(next);
    setNotice(`已删除：${value[index]}`);
    addRef.current?.focus();
  };

  return (
    <div className="pattern-editor">
      <div className="pattern-editor-head">
        <strong>{label}</strong>
        <span className="muted">{value.length} 条</span>
      </div>
      {hint ? <p className="hint">{hint}</p> : null}
      <div className="pattern-chips" aria-label={`${label}规则`}>
        {value.map((pattern, index) => (
          <span className="pattern-chip" key={`${id}-${pattern}`}>
            <span className="pattern-text" dir="auto" title={pattern}>
              {pattern}
            </span>
            <button
              type="button"
              className="ghost icon-button"
              aria-label={`删除${label}规则 ${index + 1}：${pattern}`}
              title={`删除${label}规则 ${index + 1}`}
              disabled={disabled}
              onClick={() => remove(index)}
            >
              <Icon name="close" size={11} />
            </button>
          </span>
        ))}
        {value.length === 0 ? <span className="muted">还没有规则。</span> : null}
      </div>
      <div className="pattern-add">
        <input
          ref={addRef}
          value={draft}
          disabled={disabled}
          placeholder={placeholder}
          aria-label={`添加${label}规则`}
          spellCheck={false}
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === 'Enter') {
              event.preventDefault();
              add();
            }
          }}
        />
        <button
          type="button"
          className="ghost"
          disabled={disabled || !draft.trim() || (max !== undefined && value.length >= max)}
          onClick={add}
        >
          添加
        </button>
      </div>
      <details className="pattern-bulk">
        <summary>批量编辑</summary>
        <p className="hint">每行一条；批量应用会替换上面的规则。</p>
        <textarea
          className="multiline"
          aria-label={`${label}批量规则`}
          spellCheck={false}
          value={bulk}
          disabled={disabled}
          onFocus={() => setEditingBulk(true)}
          onChange={(event) => setBulk(event.target.value)}
          onBlur={() => setEditingBulk(false)}
        />
        <div className="row">
          <button
            type="button"
            className="ghost"
            disabled={disabled}
            onClick={() => {
              const next = cleanPatterns(bulk.split('\n'));
              if (max !== undefined && next.length > max) {
                setNotice(`${label}最多 ${max} 条`);
                return;
              }
              onChange(next);
              setEditingBulk(false);
              setBulk(next.join('\n'));
              setNotice(`已应用 ${next.length} 条${label}规则`);
            }}
          >
            应用批量规则
          </button>
        </div>
      </details>
      <span className="sr-only" aria-live="polite">
        {notice}
      </span>
    </div>
  );
}
