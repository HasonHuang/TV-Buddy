/**
 * 名称规则的纯逻辑：线格式归一、校验、批量解析与同名规则整理。
 *
 * 规则必须与后端 `src/naming.rs` 保持一致：每个列表最多 64 条规则、
 * 256 个匹配值；单值规则写 `kind` + `pattern`，多值规则写 `values`。
 */

export const MAX_NAME_RULES = 64;
export const MAX_VALUES_TOTAL = 256;
export const MAX_PATTERN_BYTES = 512;
export const MAX_REPLACEMENT_BYTES = 1024;
export const NAME_KINDS = ['literal', 'contains', 'wildcard', 'regex'];

const CONTROL_RE = /[\u0000-\u001f\u007f-\u009f]/g;
const CONTROL_TEST = /[\u0000-\u001f\u007f-\u009f]/;

/** 去掉控制字符。与后端 `char::is_control` 的范围一致。 */
export function stripControls(text) {
  return String(text ?? '').replace(CONTROL_RE, '');
}

/** 是否含控制字符。 */
export function hasControl(text) {
  return CONTROL_TEST.test(String(text ?? ''));
}

/** UTF-8 字节数。 */
export function byteLength(text) {
  return new TextEncoder().encode(String(text ?? '')).length;
}

/** 归一规则类型。空值按 `literal`。 */
export function normalizeKind(kind) {
  const clean = stripControls(String(kind ?? '').trim()).toLowerCase();
  return clean || 'literal';
}

/** 读取线格式规则的匹配值。有 `values` 时优先，否则读取旧 `kind` + `pattern`。 */
export function wireRuleValues(rule) {
  if (!rule) return [];
  if (Array.isArray(rule.values)) {
    return rule.values.map((value) => ({
      kind: normalizeKind(value?.kind),
      pattern: stripControls(value?.pattern),
    }));
  }
  return [
    {
      kind: normalizeKind(rule.kind),
      pattern: stripControls(rule.pattern),
    },
  ];
}

/** 生成线格式规则。单值写 `kind` + `pattern`，其他写 `values`。 */
export function buildWireRule(values, replacement) {
  const cleanValues = (values ?? []).map((value) => ({
    kind: normalizeKind(value?.kind),
    pattern: stripControls(value?.pattern),
  }));
  const cleanReplacement = stripControls(replacement);
  if (cleanValues.length === 1) {
    return {
      kind: cleanValues[0].kind,
      pattern: cleanValues[0].pattern,
      replacement: cleanReplacement,
    };
  }
  return { values: cleanValues, replacement: cleanReplacement };
}

/** 清理一条线格式规则，输出规范形态。 */
export function cleanWireRule(rule) {
  return buildWireRule(wireRuleValues(rule), rule?.replacement);
}

/** 匹配值的唯一键。类型与模式都计入。模式不区分大小写。 */
export function valueKey(value) {
  return `${normalizeKind(value?.kind)}\u0000${stripControls(value?.pattern).toLowerCase()}`;
}

/** 规则列表的匹配值总数。 */
export function countNameValues(rules) {
  return (rules ?? []).reduce((sum, rule) => sum + (rule?.values?.length ?? 0), 0);
}

/** 是否有空模式或无匹配值的规则。用于阻止预检重算。 */
export function hasEmptyNameValue(rules) {
  return (rules ?? []).some(
    (rule) =>
      !Array.isArray(rule?.values) ||
      rule.values.length === 0 ||
      rule.values.some((value) => !String(value?.pattern ?? '').trim()),
  );
}

/** 单个匹配值的错误。返回空串表示通过。 */
export function valueError(value) {
  const rawKind = String(value?.kind ?? '');
  const kind = normalizeKind(rawKind);
  if (!NAME_KINDS.includes(kind)) return `不支持的类型 ${stripControls(rawKind).trim()}`;
  const pattern = String(value?.pattern ?? '');
  if (!pattern.trim()) return '匹配模式不能为空';
  if (hasControl(pattern)) return '匹配模式不能包含控制字符';
  if (byteLength(pattern) > MAX_PATTERN_BYTES) {
    return `匹配模式超过 ${MAX_PATTERN_BYTES} 字节`;
  }
  return '';
}

/** 返回第一条规则错误。`label` 例如「名称规则」或「全局名称规则」。 */
export function firstNameRuleError(rules, label = '名称规则') {
  const list = rules ?? [];
  if (list.length > MAX_NAME_RULES) return `${label}超过 ${MAX_NAME_RULES} 条`;
  const total = countNameValues(list);
  if (total > MAX_VALUES_TOTAL) {
    return `${label}的匹配值总数超过 ${MAX_VALUES_TOTAL} 个（当前 ${total} 个）`;
  }
  for (let index = 0; index < list.length; index += 1) {
    const rule = list[index];
    const prefix = `第 ${index + 1} 条${label}`;
    const values = Array.isArray(rule?.values) ? rule.values : [];
    if (values.length === 0) return `${prefix}：至少需要一个匹配值`;
    const replacement = String(rule?.replacement ?? '');
    if (hasControl(replacement)) return `${prefix}：替换内容不能包含控制字符`;
    if (byteLength(replacement) > MAX_REPLACEMENT_BYTES) {
      return `${prefix}：替换内容超过 ${MAX_REPLACEMENT_BYTES} 字节`;
    }
    for (let at = 0; at < values.length; at += 1) {
      const error = valueError(values[at]);
      if (error) return `${prefix}的第 ${at + 1} 个匹配值：${error}`;
    }
  }
  return '';
}

/** 解析多行匹配值：每行一个；去空行、去重、去控制字符。 */
export function parseValueLines(text) {
  const seen = new Set();
  const values = [];
  let duplicates = 0;
  for (const raw of String(text ?? '').split(/\r?\n/)) {
    const value = stripControls(raw).trim();
    if (!value) continue;
    const key = value.toLowerCase();
    if (seen.has(key)) {
      duplicates += 1;
      continue;
    }
    seen.add(key);
    values.push(value);
  }
  return { values, duplicates };
}

/** 解析按表格导入的改名表。
 *
 * 每行 `匹配值<TAB>新名称[<TAB>类型]`，也接受 `=>` 与 `→` 分隔。
 * 同一个新名称的行合成一组，按首次出现顺序保留。
 */
export function parseRuleTable(text) {
  const errors = [];
  const conflicts = [];
  const groups = [];
  const groupByReplacement = new Map();
  const firstSeen = new Map();
  let duplicates = 0;
  let totalValues = 0;
  const lines = String(text ?? '').split(/\r?\n/);

  for (let index = 0; index < lines.length; index += 1) {
    const lineNo = index + 1;
    const rawLine = lines[index];
    if (!rawLine.trim()) continue;

    let columns;
    if (rawLine.includes('\t')) {
      columns = rawLine.split('\t').map((part) => part.trim());
    } else {
      const separator = rawLine.includes('=>') ? '=>' : rawLine.includes('→') ? '→' : '';
      if (!separator) {
        errors.push({ line: lineNo, message: '每行需要两列：匹配值、新名称' });
        continue;
      }
      columns = rawLine.split(separator).map((part) => part.trim());
    }
    while (columns.length > 3 && columns[columns.length - 1] === '') columns.pop();
    if (columns.length < 2 || columns.length > 3) {
      errors.push({ line: lineNo, message: '每行需要两列或三列：匹配值、新名称、类型' });
      continue;
    }
    const pattern = stripControls(columns[0]).trim();
    if (!pattern) {
      errors.push({ line: lineNo, message: '匹配值不能为空' });
      continue;
    }
    const replacement = stripControls(columns[1]).trim();
    const kindText = columns.length === 3 ? columns[2].trim().toLowerCase() : '';
    const kind = kindText || 'literal';
    if (!NAME_KINDS.includes(kind)) {
      errors.push({ line: lineNo, message: `不支持的类型 ${columns[2]}` });
      continue;
    }

    let group = groupByReplacement.get(replacement);
    if (!group) {
      group = { replacement, values: [] };
      groupByReplacement.set(replacement, group);
      groups.push(group);
    }
    const key = valueKey({ kind, pattern });
    if (group.values.some((value) => valueKey(value) === key)) {
      duplicates += 1;
      continue;
    }
    group.values.push({ kind, pattern });
    totalValues += 1;

    const earlier = firstSeen.get(key);
    if (!earlier) {
      firstSeen.set(key, { replacement, line: lineNo });
    } else if (earlier.replacement !== replacement) {
      conflicts.push({
        line: lineNo,
        pattern,
        replacement,
        earlierReplacement: earlier.replacement,
        earlierLine: earlier.line,
      });
    }
  }

  return { groups, errors, conflicts, duplicates, totalValues };
}

/** 预演批量导入。只与最后一条同名规则合并；新规则按组顺序追加。 */
export function planImport(rules, groups) {
  let addedRules = 0;
  let addedValues = 0;
  let skippedDuplicates = 0;
  let appendToLast = null;
  let lastRuleIndex = (rules ?? []).length - 1;
  let lastRule = lastRuleIndex >= 0 ? rules[lastRuleIndex] : null;
  let lastKeys = lastRule ? new Set(lastRule.values.map(valueKey)) : null;
  const newGroups = [];

  for (const group of groups ?? []) {
    const replacement = stripControls(group?.replacement ?? '');
    const seen = new Set();
    const values = [];
    for (const raw of group?.values ?? []) {
      const value = {
        kind: normalizeKind(raw?.kind),
        pattern: stripControls(raw?.pattern),
      };
      const key = valueKey(value);
      if (seen.has(key)) {
        skippedDuplicates += 1;
        continue;
      }
      seen.add(key);
      if (lastRule && lastKeys && lastRule.replacement === replacement) {
        if (lastKeys.has(key)) {
          skippedDuplicates += 1;
          continue;
        }
        if (!appendToLast) appendToLast = { ruleIndex: lastRuleIndex, values: [] };
        appendToLast.values.push(value);
        lastKeys.add(key);
        addedValues += 1;
      } else {
        values.push(value);
      }
    }
    if (values.length > 0) {
      newGroups.push({ replacement, values });
      addedRules += 1;
      addedValues += values.length;
      lastRule = null;
      lastKeys = null;
    }
  }

  return { appendToLast, newGroups, addedRules, addedValues, skippedDuplicates };
}

/** 执行预演计划。`makeId` 生成规则与值的 id。 */
export function applyImportPlan(rules, plan, makeId) {
  const next = (rules ?? []).map((rule) => ({
    ...rule,
    values: (rule.values ?? []).map((value) => ({ ...value })),
  }));
  if (plan.appendToLast) {
    const target = next[plan.appendToLast.ruleIndex];
    if (target) {
      for (const value of plan.appendToLast.values) {
        target.values.push({ id: makeId(), ...value });
      }
    }
  }
  for (const group of plan.newGroups) {
    next.push({
      uid: makeId(),
      values: group.values.map((value) => ({ id: makeId(), ...value })),
      replacement: group.replacement,
    });
  }
  return next;
}

/** 向一条规则批量追加值。返回新规则、新增数、跳过数。 */
export function applyBulkValuesToRule(rule, kind, text, makeId) {
  const parsed = parseValueLines(text);
  const normalized = normalizeKind(kind);
  const seen = new Set((rule.values ?? []).map(valueKey));
  const added = [];
  let skipped = parsed.duplicates;
  for (const pattern of parsed.values) {
    const value = { kind: normalized, pattern };
    const key = valueKey(value);
    if (seen.has(key)) {
      skipped += 1;
      continue;
    }
    seen.add(key);
    added.push({ id: makeId(), ...value });
  }
  return {
    rule: { ...rule, values: [...(rule.values ?? []), ...added] },
    added: added.length,
    skipped,
  };
}

/** 相邻且新名称相同的规则组。每组至少 2 条。 */
export function adjacentSameNameRuns(rules) {
  const list = rules ?? [];
  const runs = [];
  let start = 0;
  for (let index = 1; index <= list.length; index += 1) {
    const boundary =
      index === list.length || list[index].replacement !== list[start].replacement;
    if (boundary) {
      if (index - start > 1) runs.push({ start, end: index - 1, count: index - start });
      start = index;
    }
  }
  return runs;
}

function mergeRuns(rules, runs) {
  if (runs.length === 0) {
    return { rules, mergedRuns: 0, removedRules: 0, skippedDuplicates: 0 };
  }
  const byStart = new Map(runs.map((run) => [run.start, run]));
  const next = [];
  let removedRules = 0;
  let skippedDuplicates = 0;
  for (let index = 0; index < rules.length; index += 1) {
    const run = byStart.get(index);
    if (!run) {
      next.push(rules[index]);
      continue;
    }
    const first = {
      ...rules[index],
      values: (rules[index].values ?? []).map((value) => ({ ...value })),
    };
    const seen = new Set(first.values.map(valueKey));
    for (let at = index + 1; at <= run.end; at += 1) {
      for (const value of rules[at].values ?? []) {
        const key = valueKey(value);
        if (seen.has(key)) {
          skippedDuplicates += 1;
          continue;
        }
        seen.add(key);
        first.values.push({ ...value });
      }
      removedRules += 1;
    }
    next.push(first);
    index = run.end;
  }
  return { rules: next, mergedRuns: runs.length, removedRules, skippedDuplicates };
}

/** 合并全部相邻同名规则。匹配顺序不变。 */
export function mergeAdjacentRules(rules) {
  return mergeRuns(rules, adjacentSameNameRuns(rules));
}

/** 只合并从 `start` 开始的一组相邻同名规则。 */
export function mergeRunAt(rules, start) {
  const run = adjacentSameNameRuns(rules).find((item) => item.start === start);
  if (!run) return { rules, mergedRuns: 0, removedRules: 0, skippedDuplicates: 0 };
  return mergeRuns(rules, [run]);
}

/** 找出与新名称相同、但不在同一相邻组里的规则。 */
export function nonAdjacentSameName(rules) {
  const list = rules ?? [];
  const runs = adjacentSameNameRuns(list);
  const runOf = new Array(list.length).fill(-1);
  runs.forEach((run, runIndex) => {
    for (let index = run.start; index <= run.end; index += 1) runOf[index] = runIndex;
  });
  const result = [];
  for (let index = 0; index < list.length; index += 1) {
    const others = [];
    for (let other = 0; other < list.length; other += 1) {
      if (other === index) continue;
      if (list[other].replacement !== list[index].replacement) continue;
      if (runOf[index] >= 0 && runOf[index] === runOf[other]) continue;
      others.push(other);
    }
    if (others.length > 0) result.push({ ruleIndex: index, others });
  }
  return result;
}
