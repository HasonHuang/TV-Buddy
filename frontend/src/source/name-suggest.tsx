/** 整名规则的频道名输入 + 建议。 */

import { useEffect, useId, useMemo, useRef, useState, type Ref } from 'react';

export type NameSuggestion = {
  name: string;
  count: number;
  groups: string[];
};

export function NameSuggestInput({
  value,
  suggestions,
  onChange,
  disabled,
  ariaLabel,
  invalid,
  describedBy,
  placeholder = '匹配原名',
  inputRef,
  onBlur,
}: {
  value: string;
  suggestions: NameSuggestion[];
  onChange: (next: string) => void;
  disabled?: boolean;
  ariaLabel: string;
  invalid?: boolean;
  describedBy?: string;
  placeholder?: string;
  inputRef?: Ref<HTMLInputElement>;
  onBlur?: () => void;
}) {
  const listId = useId();
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  const wrapRef = useRef<HTMLDivElement>(null);

  const filtered = useMemo(() => {
    const needle = value.trim().toLowerCase();
    const list = needle
      ? suggestions.filter((item) => item.name.toLowerCase().includes(needle))
      : suggestions;
    const rank = (name: string) => {
      if (!needle) return 0;
      const lower = name.toLowerCase();
      if (lower === needle) return 0;
      if (lower.startsWith(needle)) return 1;
      return 2;
    };
    return [...list]
      .sort(
        (left, right) =>
          rank(left.name) - rank(right.name) ||
          right.count - left.count ||
          left.name.localeCompare(right.name),
      )
      .slice(0, 8);
  }, [suggestions, value]);

  useEffect(() => {
    setActive(0);
  }, [value]);

  useEffect(() => {
    if (!open) return;
    const onPointer = (event: PointerEvent) => {
      if (!wrapRef.current?.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener('pointerdown', onPointer);
    return () => document.removeEventListener('pointerdown', onPointer);
  }, [open]);

  const choose = (index: number) => {
    const item = filtered[index];
    if (!item) return;
    onChange(item.name);
    setOpen(false);
  };

  return (
    <div className="name-suggest" ref={wrapRef}>
      <input
        ref={inputRef}
        className="name-suggest-input"
        role="combobox"
        aria-label={ariaLabel}
        aria-autocomplete="list"
        aria-expanded={open}
        aria-controls={listId}
        aria-activedescendant={open && filtered[active] ? `${listId}-${active}` : undefined}
        aria-invalid={invalid || undefined}
        aria-describedby={describedBy}
        value={value}
        disabled={disabled}
        placeholder={placeholder}
        spellCheck={false}
        onChange={(event) => {
          onChange(event.target.value);
          setOpen(true);
        }}
        onBlur={onBlur}
        onFocus={() => {
          if (suggestions.length > 0) setOpen(true);
        }}
        onKeyDown={(event) => {
          if (event.key === 'ArrowDown') {
            event.preventDefault();
            setOpen(true);
            setActive((current) => Math.min(current + 1, Math.max(filtered.length - 1, 0)));
          } else if (event.key === 'ArrowUp') {
            event.preventDefault();
            setOpen(true);
            setActive((current) => Math.max(current - 1, 0));
          } else if (event.key === 'Enter' && open && filtered[active]) {
            event.preventDefault();
            choose(active);
          } else if (event.key === 'Escape') {
            setOpen(false);
          } else if (event.key === 'Tab') {
            setOpen(false);
          }
        }}
      />
      {open && filtered.length > 0 ? (
        <div className="name-suggest-menu" id={listId} role="listbox" aria-label="已读取的频道名">
          {filtered.map((item, index) => (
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
              <span className="name-suggest-name">{item.name}</span>
              <span className="name-suggest-meta">
                {item.count} 个频道
                {item.groups.length > 0 ? ` · ${item.groups.slice(0, 2).join('/')}` : ''}
              </span>
            </button>
          ))}
        </div>
      ) : null}
      {open && value.trim() && filtered.length === 0 ? (
        <div className="name-suggest-menu" id={listId} role="listbox" aria-label="已读取的频道名">
          <div className="name-suggest-empty">没有匹配的已加载频道；可直接使用整名。</div>
        </div>
      ) : null}
    </div>
  );
}
