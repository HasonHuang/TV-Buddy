import assert from 'node:assert/strict';
import test from 'node:test';

import { PAGE_SIZES, pageWindow } from '../src/pager-core.js';

test('空列表停在第 1 页', () => {
  assert.deepEqual(pageWindow(0, 3, 50), { page: 0, pages: 1, start: 0, end: 0 });
  assert.deepEqual(pageWindow(0, 0, 50), { page: 0, pages: 1, start: 0, end: 0 });
});

test('按每页条数计算页数和范围', () => {
  assert.deepEqual(pageWindow(120, 0, 50), { page: 0, pages: 3, start: 0, end: 50 });
  assert.deepEqual(pageWindow(120, 1, 50), { page: 1, pages: 3, start: 50, end: 100 });
  assert.deepEqual(pageWindow(120, 2, 50), { page: 2, pages: 3, start: 100, end: 120 });
});

test('页码越界时收到合法页', () => {
  assert.deepEqual(pageWindow(120, 9, 50), { page: 2, pages: 3, start: 100, end: 120 });
  assert.deepEqual(pageWindow(120, -2, 50), { page: 0, pages: 3, start: 0, end: 50 });
  assert.deepEqual(pageWindow(120, Number.NaN, 50), { page: 0, pages: 3, start: 0, end: 50 });
});

test('每页条数非法时至少为 1', () => {
  assert.deepEqual(pageWindow(3, 1, 0), { page: 1, pages: 3, start: 1, end: 2 });
  assert.deepEqual(pageWindow(3, 0, -5), { page: 0, pages: 3, start: 0, end: 1 });
});

test('列表只剩一页时页码回到第 1 页', () => {
  assert.deepEqual(pageWindow(20, 2, 50), { page: 0, pages: 1, start: 0, end: 20 });
  assert.deepEqual(pageWindow(50, 1, 100), { page: 0, pages: 1, start: 0, end: 50 });
});

test('每页条数选项固定为 50 / 100 / 200', () => {
  assert.deepEqual(PAGE_SIZES, [50, 100, 200]);
});
