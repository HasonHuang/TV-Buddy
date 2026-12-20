import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import test from 'node:test';

import {
  makeViewItem,
  projectChannels,
  sortKey,
  summarizeView,
  uniqueNameGroups,
  validateView,
} from '../src/sortViewCore.js';

const here = dirname(fileURLToPath(import.meta.url));
const fixture = JSON.parse(
  readFileSync(resolve(here, '../../tests/fixtures/sort-view-vectors.json'), 'utf8'),
);

test('共享向量与 Rust 投影一致', () => {
  for (const caseData of fixture.cases) {
    const { ordered } = projectChannels(caseData.channels, caseData.view);
    assert.deepEqual(
      ordered.map((entry) => entry.channel.id),
      caseData.expected,
      caseData.name,
    );
  }
});

test('sortKey 只折叠 ASCII 空白与 ASCII 大小写', () => {
  assert.equal(sortKey('  CCTV-1  '), 'cctv-1');
  assert.equal(sortKey('CCTV\t - \n1'), 'cctv - 1');
  assert.equal(sortKey('CCTV　1'), 'cctv　1');
  assert.equal(sortKey('Café'), 'café');
  assert.equal(sortKey('   '), '');
});

test('单项置顶/置底与同名分组', () => {
  const channels = [
    { id: 'a', name: 'A' },
    { id: 'x', name: 'X' },
    { id: 'a2', name: 'a' },
  ];
  const top = projectChannels(channels, { items: [makeViewItem('A', 'top')] });
  assert.deepEqual(
    top.ordered.map((entry) => entry.channel.id),
    ['a', 'a2', 'x'],
  );
  const bottom = projectChannels(channels, { items: [makeViewItem('A', 'bottom')] });
  assert.deepEqual(
    bottom.ordered.map((entry) => entry.channel.id),
    ['x', 'a', 'a2'],
  );
});

test('汇总匹配数量并识别未匹配项', () => {
  const channels = [
    { id: 'a', name: 'A' },
    { id: 'a2', name: 'A' },
    { id: 'x', name: 'X' },
  ];
  const view = { items: [makeViewItem('A'), { key: 'z', name: 'Z', zone: 'top' }] };
  const summary = summarizeView(channels, view);
  assert.equal(summary.matchedChannels, 2);
  assert.equal(summary.remainderChannels, 1);
  assert.equal(summary.unmatchedItems, 1);
  assert.equal(summary.items[0].count, 2);
});

test('唯一名称分组按 key 合并且排除空名称', () => {
  const groups = uniqueNameGroups([
    { id: 'a', name: 'CCTV-1' },
    { id: 'b', name: '  cctv-1 ' },
    { id: 'e', name: '   ' },
  ]);
  assert.equal(groups.length, 1);
  assert.equal(groups[0].key, 'cctv-1');
  assert.equal(groups[0].channels.length, 2);
});

test('前端校验与后端规则一致', () => {
  assert.equal(validateView({ items: [makeViewItem('A')] }), '');
  assert.match(validateView({ items: [{ key: 'wrong', name: 'A', zone: 'top' }] }), /不一致/);
  assert.match(validateView({ items: [{ key: 'a', name: 'A', zone: 'middle' }] }), /区/);
  assert.match(
    validateView({ items: [makeViewItem('A'), makeViewItem('a')] }),
    /重复/,
  );
  assert.match(validateView({ items: [makeViewItem(' \t\n')] }), /显示名/);
  assert.equal(validateView({ items: [makeViewItem('　')] }), '', '全角空格按键规则保留');
  assert.equal(validateView({ items: [makeViewItem('\u0085')] }), '', 'U+0085 按键规则保留');
  const longName = 'A'.repeat(201);
  assert.equal(validateView({ items: [makeViewItem(longName)] }), '', '与频道名称一样不设长度上限');
  assert.equal(
    validateView({
      items: [
        makeViewItem('A'),
        makeViewItem('B'),
        { key: 'wrong', name: 'C', zone: 'bottom' },
      ],
    }),
    '置底区第 1 项的匹配键与显示名不一致',
  );
});
