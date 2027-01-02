import assert from 'node:assert/strict';
import test from 'node:test';

import { deselectGroupChannels, selectGroupChannels } from '../src/group-selection.js';

test('全选分组频道：去重并保留其他分组选择', () => {
  const selected = [{ gid: 'g1', cid: 'c2' }, { gid: 'g2', cid: 'x' }];
  const next = selectGroupChannels(selected, 'g1', ['c1', 'c2', 'c3']);
  assert.deepEqual(next, [
    { gid: 'g1', cid: 'c2' },
    { gid: 'g2', cid: 'x' },
    { gid: 'g1', cid: 'c1' },
    { gid: 'g1', cid: 'c3' },
  ]);
});

test('全选分组频道：已经全选时返回原数组', () => {
  const selected = [{ gid: 'g1', cid: 'c1' }, { gid: 'g1', cid: 'c2' }];
  assert.equal(selectGroupChannels(selected, 'g1', ['c1', 'c2']), selected);
  assert.equal(selectGroupChannels(selected, 'g1', []), selected);
});

test('取消全选只移除目标分组', () => {
  const selected = [
    { gid: 'g1', cid: 'c1' },
    { gid: 'g2', cid: 'x' },
    { gid: 'g1', cid: 'c2' },
  ];
  assert.deepEqual(deselectGroupChannels(selected, 'g1'), [{ gid: 'g2', cid: 'x' }]);
});

test('取消全选没有匹配项时返回原数组', () => {
  const selected = [{ gid: 'g2', cid: 'x' }];
  assert.equal(deselectGroupChannels(selected, 'g1'), selected);
});
