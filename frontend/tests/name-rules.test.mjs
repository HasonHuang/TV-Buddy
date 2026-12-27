import assert from 'node:assert/strict';
import test from 'node:test';

import {
  MAX_VALUES_TOTAL,
  adjacentSameNameRuns,
  applyBulkValuesToRule,
  applyImportPlan,
  buildWireRule,
  cleanWireRule,
  countNameValues,
  firstNameRuleError,
  mergeAdjacentRules,
  mergeRunAt,
  nonAdjacentSameName,
  parseRuleTable,
  parseValueLines,
  planImport,
  wireRuleValues,
} from '../src/source/nameRulesCore.js';

const makeId = () => {
  let n = 0;
  return () => `id-${++n}`;
};

const rule = (values, replacement) => ({
  uid: `uid-${replacement || 'empty'}-${values.length}`,
  values: values.map((value, index) => ({
    id: `v-${replacement || 'empty'}-${values.length}-${index}`,
    kind: value.kind ?? 'literal',
    pattern: value.pattern,
  })),
  replacement,
});

test('wireRuleValues 读取旧单值与新多值', () => {
  assert.deepEqual(wireRuleValues({ kind: 'regex', pattern: '^a$', replacement: 'b' }), [
    { kind: 'regex', pattern: '^a$' },
  ]);
  assert.deepEqual(
    wireRuleValues({
      values: [
        { kind: 'literal', pattern: 'A' },
        { kind: 'regex', pattern: '^B$' },
      ],
      replacement: 'X',
    }),
    [
      { kind: 'literal', pattern: 'A' },
      { kind: 'regex', pattern: '^B$' },
    ],
  );
  assert.deepEqual(wireRuleValues({ values: [], replacement: '' }), []);
});

test('buildWireRule 单值写旧形态，多值写 values', () => {
  assert.deepEqual(
    buildWireRule([{ kind: '', pattern: 'A' }], 'B'),
    { kind: 'literal', pattern: 'A', replacement: 'B' },
  );
  assert.deepEqual(
    buildWireRule(
      [
        { kind: 'literal', pattern: 'A' },
        { kind: 'regex', pattern: '^B$' },
      ],
      'C',
    ),
    {
      values: [
        { kind: 'literal', pattern: 'A' },
        { kind: 'regex', pattern: '^B$' },
      ],
      replacement: 'C',
    },
  );
  assert.deepEqual(cleanWireRule({ kind: ' REGEX ', pattern: 'a\u0001', replacement: 'x' }), {
    kind: 'regex',
    pattern: 'a',
    replacement: 'x',
  });
});

test('firstNameRuleError 带规则与匹配值序号', () => {
  const rules = [
    rule([{ kind: 'literal', pattern: 'A' }], 'X'),
    rule([{ kind: 'literal', pattern: 'B' }, { kind: 'regex', pattern: '' }], 'Y'),
  ];
  const error = firstNameRuleError(rules, '名称规则');
  assert.match(error, /第 2 条名称规则的第 2 个匹配值/);
  assert.match(error, /匹配模式不能为空/);

  const global = firstNameRuleError(
    [rule([{ kind: 'bad', pattern: 'A' }], 'X')],
    '全局名称规则',
  );
  assert.match(global, /第 1 条全局名称规则的第 1 个匹配值/);
  assert.match(global, /不支持的类型/);
});

test('firstNameRuleError 检查上限与总匹配值', () => {
  const tooManyRules = Array.from({ length: 65 }, () => rule([], 'X'));
  assert.match(firstNameRuleError(tooManyRules, '名称规则'), /超过 64 条/);

  const values = Array.from({ length: MAX_VALUES_TOTAL + 1 }, (_, index) => ({
    kind: 'literal',
    pattern: `P${index}`,
  }));
  assert.match(firstNameRuleError([rule(values, 'X')], '名称规则'), /总数超过 256 个/);
  const ok = values.slice(0, MAX_VALUES_TOTAL);
  assert.equal(firstNameRuleError([rule(ok, 'X')], '名称规则'), '');
});

test('parseValueLines 去空行、trim、去重与去控制字符', () => {
  const parsed = parseValueLines('  A \n\nB\t\nA\n\u0001C');
  assert.deepEqual(parsed.values, ['A', 'B', 'C']);
  assert.equal(parsed.duplicates, 1);

  const folded = parseValueLines('CCTV1\ncctv1');
  assert.deepEqual(folded.values, ['CCTV1']);
  assert.equal(folded.duplicates, 1, '匹配不区分大小写，去重也不区分');
});

test('parseRuleTable 按新名称分组并保留首次顺序', () => {
  const parsed = parseRuleTable(
    [
      'CCTV-1 综合\tCCTV1',
      'CCTV-5 体育\tCCTV5',
      '视频1\tCCTV1',
      '^CCTV-(\\d+)$\tCCTV$1\tregex',
    ].join('\n'),
  );
  assert.deepEqual(parsed.errors, []);
  assert.deepEqual(
    parsed.groups.map((group) => [group.replacement, group.values.map((value) => value.pattern)]),
    [
      ['CCTV1', ['CCTV-1 综合', '视频1']],
      ['CCTV5', ['CCTV-5 体育']],
      ['CCTV$1', ['^CCTV-(\\d+)$']],
    ],
  );
  assert.equal(parsed.groups[2].values[0].kind, 'regex');
  assert.equal(parsed.totalValues, 4);
});

test('parseRuleTable 接受箭头分隔与空新名称', () => {
  const parsed = parseRuleTable('高清 => \n备注 → 新名');
  assert.deepEqual(parsed.errors, []);
  assert.equal(parsed.groups[0].replacement, '');
  assert.equal(parsed.groups[0].values[0].pattern, '高清');
  assert.equal(parsed.groups[1].replacement, '新名');
});

test('parseRuleTable 报告行号、重复与跨目标冲突', () => {
  const parsed = parseRuleTable(
    [
      'A\tX',
      'A\tX',
      'B',
      'C\tY\tunknown',
      '\tZ',
      'A\tY',
    ].join('\n'),
  );
  assert.equal(parsed.duplicates, 1);
  assert.deepEqual(
    parsed.errors.map((item) => item.line),
    [3, 4, 5],
  );
  assert.equal(parsed.conflicts.length, 1);
  assert.equal(parsed.conflicts[0].line, 6);
  assert.equal(parsed.conflicts[0].earlierLine, 1);
});

test('planImport 并入最后一条同名规则并跳过重复', () => {
  const rules = [rule([{ kind: 'literal', pattern: '已有' }], '目标')];
  const plan = planImport(rules, [
    {
      replacement: '目标',
      values: [
        { kind: 'literal', pattern: '已有' },
        { kind: 'regex', pattern: '^A$' },
        { kind: 'regex', pattern: '^A$' },
      ],
    },
  ]);
  assert.equal(plan.appendToLast?.ruleIndex, 0);
  assert.deepEqual(plan.appendToLast?.values, [{ kind: 'regex', pattern: '^A$' }]);
  assert.equal(plan.addedRules, 0);
  assert.equal(plan.addedValues, 1);
  assert.equal(plan.skippedDuplicates, 2);

  const next = applyImportPlan(rules, plan, makeId());
  assert.equal(next[0].values.length, 2);
  assert.equal(next[0].values[1].pattern, '^A$');
});

test('planImport 新建规则按组顺序追加', () => {
  const plan = planImport([], [
    {
      replacement: '甲',
      values: [{ kind: 'literal', pattern: 'A' }],
    },
    {
      replacement: '乙',
      values: [
        { kind: 'contains', pattern: 'B' },
        { kind: 'regex', pattern: '^C$' },
      ],
    },
  ]);
  assert.equal(plan.addedRules, 2);
  assert.equal(plan.addedValues, 3);
  const next = applyImportPlan([], plan, makeId());
  assert.deepEqual(
    next.map((item) => [item.replacement, item.values.map((value) => value.kind)]),
    [
      ['甲', ['literal']],
      ['乙', ['contains', 'regex']],
    ],
  );
  assert.equal(countNameValues(next), 3);
});

test('applyBulkValuesToRule 追加并跳过重复', () => {
  const existing = rule([{ kind: 'literal', pattern: 'A' }], 'X');
  const result = applyBulkValuesToRule(
    existing,
    'literal',
    'A\nB\nB\nC',
    makeId(),
  );
  assert.equal(result.added, 2);
  assert.equal(result.skipped, 2);
  assert.deepEqual(
    result.rule.values.map((value) => value.pattern),
    ['A', 'B', 'C'],
  );

  const folded = applyBulkValuesToRule(existing, 'literal', 'a', makeId());
  assert.equal(folded.added, 0, '大小写不同的同值视为重复');
  assert.equal(folded.skipped, 1);
});

test('adjacentSameNameRuns 只找相邻同名称组', () => {
  const rules = [
    rule([{ pattern: 'A' }], 'X'),
    rule([{ pattern: 'B' }], 'X'),
    rule([{ pattern: 'C' }], 'Y'),
    rule([{ pattern: 'D' }], 'X'),
  ];
  assert.deepEqual(adjacentSameNameRuns(rules), [{ start: 0, end: 1, count: 2 }]);
});

test('mergeAdjacentRules 保持顺序、去重并删除多余规则', () => {
  const rules = [
    rule([{ kind: 'literal', pattern: 'A' }, { kind: 'regex', pattern: '^B$' }], 'X'),
    rule([{ kind: 'regex', pattern: '^B$' }, { kind: 'contains', pattern: 'C' }], 'X'),
    rule([{ kind: 'literal', pattern: 'D' }], 'Y'),
  ];
  const result = mergeAdjacentRules(rules);
  assert.equal(result.mergedRuns, 1);
  assert.equal(result.removedRules, 1);
  assert.equal(result.skippedDuplicates, 1);
  assert.equal(result.rules.length, 2);
  assert.deepEqual(
    result.rules[0].values.map((value) => [value.kind, value.pattern]),
    [
      ['literal', 'A'],
      ['regex', '^B$'],
      ['contains', 'C'],
    ],
  );
  assert.equal(result.rules[1].replacement, 'Y');
  assert.equal(result.rules[0].uid, rules[0].uid);
});

test('mergeRunAt 只合并指定组', () => {
  const rules = [
    rule([{ pattern: 'A' }], 'X'),
    rule([{ pattern: 'B' }], 'X'),
    rule([{ pattern: 'C' }], 'Y'),
    rule([{ pattern: 'D' }], 'Y'),
  ];
  const result = mergeRunAt(rules, 2);
  assert.equal(result.removedRules, 1);
  assert.equal(result.rules.length, 3);
  assert.equal(result.rules[0].replacement, 'X');
  assert.equal(result.rules[0].values.length, 1);
  assert.equal(result.rules[1].replacement, 'X');
  assert.equal(result.rules[1].values.length, 1);
  assert.equal(result.rules[2].replacement, 'Y');
  assert.equal(result.rules[2].values.length, 2);
  assert.equal(mergeRunAt(rules, 1).mergedRuns, 0);
});

test('nonAdjacentSameName 提示不相邻的同名称规则', () => {
  const rules = [
    rule([{ pattern: 'A' }], 'X'),
    rule([{ pattern: 'B' }], 'Y'),
    rule([{ pattern: 'C' }], 'X'),
  ];
  const hints = nonAdjacentSameName(rules);
  assert.deepEqual(hints, [
    { ruleIndex: 0, others: [2] },
    { ruleIndex: 2, others: [0] },
  ]);

  const adjacent = [
    rule([{ pattern: 'A' }], 'X'),
    rule([{ pattern: 'B' }], 'X'),
  ];
  assert.deepEqual(nonAdjacentSameName(adjacent), []);
});
