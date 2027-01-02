import test from 'node:test';
import assert from 'node:assert/strict';
import {
  addableNameGroups,
  limitMode,
  normalizePolicy,
  policySignature,
  reasonDetail,
  resolvePolicy,
  sameNameBadge,
  sameNameInfoText,
  unmatchedOverrides,
} from '../src/sameNameCore.js';

test('空规则归一为 null', () => {
  assert.equal(normalizePolicy(null), null);
  assert.equal(normalizePolicy({ order: 'base', limit: 0, overrides: [] }), null);
  assert.equal(policySignature({ order: '', limit: 0 }), 'null');
});

test('覆盖项缺省字段继承默认，显式 0 保留为不限制', () => {
  const policy = {
    order: 'speed',
    limit: 2,
    overrides: [{ key: 'cctv-1', name: 'CCTV-1', limit: 0 }],
  };
  assert.deepEqual(normalizePolicy(policy), {
    order: 'speed',
    limit: 2,
    overrides: [{ key: 'cctv-1', name: 'CCTV-1', limit: 0 }],
  });
  assert.deepEqual(resolvePolicy(policy, 'cctv-1'), {
    order: 'speed',
    limit: 0,
    inheritedOrder: true,
    inheritedLimit: false,
  });
  assert.equal(limitMode(policy.overrides[0]), 'unlimited');
  assert.equal(limitMode({}), 'inherit');
  assert.equal(limitMode({ limit: 3 }), 'custom');
});

test('覆盖项可覆盖排序并保留继承上限', () => {
  const resolved = resolvePolicy(
    {
      order: 'speed',
      limit: 2,
      overrides: [{ key: 'cctv-5', name: 'CCTV-5', order: 'base' }],
    },
    'cctv-5',
  );
  assert.deepEqual(resolved, {
    order: 'base',
    limit: 2,
    inheritedOrder: false,
    inheritedLimit: true,
  });
});

test('未匹配覆盖与可添加名称分组', () => {
  const policy = {
    order: 'base',
    limit: 0,
    overrides: [
      { key: 'a', name: 'A', limit: 1 },
      { key: 'gone', name: 'Gone', order: 'speed' },
    ],
  };
  const groups = [
    { key: 'a', name: 'A', channels: [{ id: 'a1' }, { id: 'a2' }] },
  ];
  assert.deepEqual(
    unmatchedOverrides(policy, groups).map((item) => item.key),
    ['gone'],
  );

  const addable = addableNameGroups(
    [
      { id: 'a1', name: 'A', source_id: 's1' },
      { id: 'a2', name: 'A', source_id: 's2' },
      { id: 'b1', name: 'B', source_id: 's1' },
      { id: 'c1', name: 'C', source_id: 's1' },
      { id: 'e1', name: '   ', source_id: 's1' },
    ],
    new Set(['a']),
  );
  assert.deepEqual(
    addable.map((item) => item.name),
    ['B', 'C'],
  );
});

test('摘要、排名与原因文案', () => {
  assert.equal(
    sameNameBadge({
      configured: true,
      order: 'speed',
      limit: 2,
      override_count: 1,
    }),
    '同名规则：测速 · 最多 2 条 · 1 项覆盖',
  );
  assert.equal(
    sameNameBadge({ configured: true, order: 'base', limit: 0, override_count: 0 }),
    '同名规则：已设置',
  );
  assert.equal(sameNameBadge({ configured: false, order: 'base', limit: 0 }), '');

  assert.equal(
    sameNameInfoText({ order: 'resolution', limit: 2, rank: 1, candidates: 3 }),
    '同名 1 / 3 · 分辨率 · 最多 2 条',
  );
  assert.equal(
    reasonDetail({
      reason: 'same_name_limit',
      same_name: { order: 'speed', limit: 2, rank: 3, candidates: 3 },
    }),
    '只保留前 2 条；本条排第 3 / 3 条。',
  );
});
