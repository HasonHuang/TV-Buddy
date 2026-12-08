/** 每天多个时间点。编辑期间保持顺序，保存前由模型归一。 */

import { useEffect, useId, useRef, useState } from 'react';

const DEFAULT_MAX = 24;

function nextUnusedTime(value: string[]): string {
  const used = new Set(value);
  for (let hour = 3; hour < 27; hour += 1) {
    const candidate = `${String(hour % 24).padStart(2, '0')}:30`;
    if (!used.has(candidate)) return candidate;
  }
  return '';
}

export function DailyTimesInput({
  value,
  onChange,
  disabled,
  max = DEFAULT_MAX,
  ariaLabel = '每天时间',
  emptyHint,
}: {
  value: string[];
  onChange: (next: string[]) => void;
  disabled?: boolean;
  max?: number;
  ariaLabel?: string;
  emptyHint?: string;
}) {
  const id = useId();
  const inputs = useRef<(HTMLInputElement | null)[]>([]);
  const addRef = useRef<HTMLButtonElement>(null);
  const [focusIndex, setFocusIndex] = useState<number | null>(null);
  const [notice, setNotice] = useState('');
  const duplicate = value.find((time, index) => value.indexOf(time) !== index) ?? '';

  useEffect(() => {
    if (focusIndex === null) return;
    const input = inputs.current[focusIndex];
    if (input) input.focus();
    else addRef.current?.focus();
    setFocusIndex(null);
  }, [focusIndex, value.length]);

  const update = (index: number, next: string) => {
    const copy = [...value];
    copy[index] = next;
    onChange(copy);
  };

  const remove = (index: number) => {
    const copy = value.filter((_, current) => current !== index);
    onChange(copy);
    setNotice(`已删除第 ${index + 1} 个时间`);
    setFocusIndex(Math.min(index, copy.length - 1));
  };

  const add = () => {
    if (value.length >= max) return;
    onChange([...value, nextUnusedTime(value)]);
    setNotice(`已添加第 ${value.length + 1} 个时间`);
    setFocusIndex(value.length);
  };

  return (
    <div className="daily-times" role="group" aria-label={ariaLabel}>
      {value.length === 0 ? (
        <p className="hint">{emptyHint ?? '还没有时间点。'}</p>
      ) : (
        <div className="daily-time-list">
          {value.map((time, index) => (
            <div className="daily-time-row" key={`${id}-${index}`}>
              <label className="daily-time-label" htmlFor={`${id}-${index}`}>
                时间 {index + 1}
              </label>
              <input
                id={`${id}-${index}`}
                ref={(element) => {
                  inputs.current[index] = element;
                }}
                type="time"
                value={time}
                disabled={disabled}
                aria-label={`${ariaLabel} ${index + 1}`}
                onChange={(event) => update(index, event.target.value)}
              />
              <button
                type="button"
                className="ghost icon-button"
                aria-label={`删除${ariaLabel} ${index + 1}`}
                title={`删除${ariaLabel} ${index + 1}`}
                disabled={disabled}
                onClick={() => remove(index)}
              >
                删除
              </button>
            </div>
          ))}
        </div>
      )}
      <div className="daily-time-actions">
        <button
          ref={addRef}
          type="button"
          className="ghost"
          disabled={disabled || value.length >= max}
          onClick={add}
        >
          添加时间
        </button>
        <span className="muted">{value.length}/{max}</span>
      </div>
      {duplicate ? <p className="msg warn">时间重复：{duplicate}。保存时会去重。</p> : null}
      {value.length >= max ? <p className="hint">最多 {max} 个时间点。</p> : null}
      <span className="sr-only" aria-live="polite">
        {notice}
      </span>
    </div>
  );
}
