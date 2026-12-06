import type { NameRule } from './api';
import { Icon } from './icons';
import { Select } from './ui';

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

/** 名称规则编辑器。按顺序执行，首条命中生效。 */
export function NameRuleEditor({
  rules,
  hits,
  disabled,
  onChange,
}: {
  rules: NameRule[];
  /** 最近一次预检的逐规则命中数。 */
  hits?: number[];
  disabled?: boolean;
  onChange: (rules: NameRule[]) => void;
}) {
  const update = (index: number, patch: Partial<NameRule>) => {
    onChange(rules.map((rule, at) => (at === index ? { ...rule, ...patch } : rule)));
  };
  const move = (index: number, delta: number) => {
    const target = index + delta;
    if (target < 0 || target >= rules.length) return;
    const next = [...rules];
    [next[index], next[target]] = [next[target], next[index]];
    onChange(next);
  };
  const remove = (index: number) => {
    onChange(rules.filter((_, at) => at !== index));
  };
  const add = () => {
    onChange([...rules, { kind: 'literal', pattern: '', replacement: '' }]);
  };

  return (
    <div className="name-rules">
      <div className="row name-rules-head">
        <span className="hint">
          按顺序匹配上游原名，首条命中生效。频道级名称覆盖优先。
        </span>
        <button className="ghost" disabled={disabled} onClick={add}>
          <Icon name="plus" size={12} />
          添加规则
        </button>
      </div>

      {rules.length === 0 && <p className="muted">还没有名称规则。</p>}

      {rules.map((rule, index) => {
        const invalid = !rule.pattern.trim();
        const errorId = `name-rule-error-${index}`;
        return (
          <div
            className="name-rule-row"
            role="group"
            aria-label={`第 ${index + 1} 条名称规则`}
            key={index}
          >
            <span className="name-rule-index" aria-hidden>
              {index + 1}
            </span>
            <div className="name-rule-kind">
              <Select
                ariaLabel={`第 ${index + 1} 条规则类型`}
                value={rule.kind || 'literal'}
                options={KIND_OPTIONS}
                onChange={(next) => update(index, { kind: next })}
                disabled={disabled}
                compact
              />
            </div>
            <input
              className="name-rule-pattern"
              aria-label={`第 ${index + 1} 条规则的匹配模式`}
              aria-invalid={invalid}
              aria-describedby={invalid ? errorId : undefined}
              value={rule.pattern}
              disabled={disabled}
              placeholder="匹配模式"
              spellCheck={false}
              onChange={(event) => update(index, { pattern: event.target.value })}
            />
            <span className="name-rule-arrow" aria-hidden>
              →
            </span>
            <input
              className="name-rule-replacement"
              aria-label={`第 ${index + 1} 条规则的替换内容`}
              value={rule.replacement}
              disabled={disabled}
              placeholder="替换为（可空）"
              spellCheck={false}
              onChange={(event) => update(index, { replacement: event.target.value })}
            />
            {typeof hits?.[index] === 'number' && (
              <span className="badge muted" title="最近一次预检命中数">
                命中 {hits[index]}
              </span>
            )}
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
                className="icon-btn danger-text"
                aria-label={`删除第 ${index + 1} 条规则`}
                title="删除"
                disabled={disabled}
                onClick={() => remove(index)}
              >
                <Icon name="trash" size={13} />
              </button>
            </div>
            {invalid && (
              <p className="msg danger name-rule-error" id={errorId} role="alert">
                匹配模式不能为空。
              </p>
            )}
          </div>
        );
      })}

      <p className="hint">
        整名：整名匹配。包含：按子串替换第一处。通配：* 与 ?，替换可用 $1..$n。正则：$1
        捕获。结果为空时保留原名。
      </p>
    </div>
  );
}
