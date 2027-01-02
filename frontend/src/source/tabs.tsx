/** 轻量 ARIA tabs。 */

import { useId, useRef } from 'react';

export type TabItem<T extends string> = { id: T; label: string; badge?: string };

export function Tabs<T extends string>({
  tabs,
  value,
  onChange,
  idPrefix,
  label = '订阅源编辑分区',
}: {
  tabs: TabItem<T>[];
  value: T;
  onChange: (next: T) => void;
  /** 与外部 tabpanel 的 id 前缀。例如 `source-tab` 对应 `source-tab-panel-<id>`。 */
  idPrefix?: string;
  /** tablist 的可读名称。 */
  label?: string;
}) {
  const autoId = useId().replace(/:/g, '');
  const prefix = idPrefix ?? `tabs-${autoId}`;
  const refs = useRef(new Map<T, HTMLButtonElement>());
  const focus = (id: T) => {
    const node = refs.current.get(id);
    node?.focus();
  };
  const move = (index: number, delta: number) => {
    const next = tabs[(index + delta + tabs.length) % tabs.length];
    if (next) {
      onChange(next.id);
      focus(next.id);
    }
  };

  return (
    <div className="tabs" role="tablist" aria-label={label}>
      {tabs.map((tab, index) => {
        const active = tab.id === value;
        return (
          <button
            key={tab.id}
            ref={(node) => {
              if (node) refs.current.set(tab.id, node);
              else refs.current.delete(tab.id);
            }}
            id={`${prefix}-${tab.id}`}
            aria-controls={`${prefix}-panel-${tab.id}`}
            className={`tab${active ? ' active' : ''}`}
            role="tab"
            aria-selected={active}
            tabIndex={active ? 0 : -1}
            onClick={() => onChange(tab.id)}
            onKeyDown={(event) => {
              if (event.key === 'ArrowRight') {
                event.preventDefault();
                move(index, 1);
              } else if (event.key === 'ArrowLeft') {
                event.preventDefault();
                move(index, -1);
              } else if (event.key === 'Home') {
                event.preventDefault();
                onChange(tabs[0].id);
                focus(tabs[0].id);
              } else if (event.key === 'End') {
                event.preventDefault();
                const last = tabs[tabs.length - 1];
                onChange(last.id);
                focus(last.id);
              }
            }}
          >
            {tab.label}
            {tab.badge ? <span className="tab-badge">{tab.badge}</span> : null}
          </button>
        );
      })}
    </div>
  );
}
