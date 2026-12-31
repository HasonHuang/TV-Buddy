import assert from 'node:assert/strict';
import test from 'node:test';

import {
  groupMatchError,
  mergePreviewRetry,
  reasonText,
} from '../src/group-match-core.js';

const rule = (overrides = {}) => ({
  id: 'gm-1',
  enabled: true,
  source_scope: 'all',
  sources: [],
  groups: [],
  target_group: 'health',
  include: ['卫生'],
  exclude: [],
  ...overrides,
});

test('groupMatchError 校验结构与配额', () => {
  assert.equal(groupMatchError([rule()]), '');
  assert.match(groupMatchError([rule({ include: [] })]), /至少需要一条匹配模式/);
  assert.match(
    groupMatchError([rule(), rule()]),
    /第 2 条规则.*ID 重复/,
  );
  assert.match(
    groupMatchError([rule({ include: ['卫生\u0000'] })]),
    /包含控制字符/,
  );
  assert.match(
    groupMatchError([rule({ id: 'bad id' })]),
    /ID 不合法/,
  );
  const many = Array.from({ length: 32 }, (_, index) => {
    const include = Array.from({ length: 32 }, (__, i) => `名称${index}-${i}`);
    const exclude = Array.from({ length: 32 }, (__, i) => `跳过${index}-${i}`);
    return rule({ id: `gm-${index}`, include, exclude });
  });
  assert.match(groupMatchError(many), /匹配模式超过 2000 条/);
});

test('groupMatchError 校验上游分组', () => {
  assert.equal(groupMatchError([rule({ groups: ['卫生频道'] })]), '');
  assert.match(groupMatchError([rule({ groups: [''] })]), /上游分组不能为空/);
  assert.match(groupMatchError([rule({ groups: ['x'.repeat(513)] })]), /超过 512 字节/);
  assert.match(groupMatchError([rule({ groups: ['卫生\u0000'] })]), /控制字符/);
});

test('mergePreviewRetry 保留其他源并重算计数', () => {
  const previous = {
    total: 2,
    rows_total: 2,
    warnings: [{ rule_id: 'gm-1', code: 'target_deleted', message: 'x' }],
    ignored_sources: [],
    sources: [
      {
        source_id: 'a',
        source_name: 'A',
        status: 'ok',
        counts: { move: 2, fixed: 0, blocked: 0, duplicate: 0, already: 0, stay: 5 },
        rows_truncated: false,
        rows: [],
      },
      {
        source_id: 'b',
        source_name: 'B',
        status: 'failed',
        error: '超时',
        counts: null,
        rows_truncated: false,
        rows: [],
      },
    ],
  };
  const next = {
    total: 0,
    rows_total: 0,
    warnings: [],
    ignored_sources: [],
    sources: [
      {
        source_id: 'b',
        source_name: 'B',
        status: 'ok',
        counts: { move: 1, fixed: 0, blocked: 0, duplicate: 1, already: 0, stay: 3 },
        rows_truncated: false,
        rows: [],
      },
    ],
  };
  const merged = mergePreviewRetry(previous, next, ['b']);
  assert.equal(merged.total, 4);
  assert.equal(merged.rows_total, 4);
  assert.equal(merged.sources[0].status, 'ok');
  assert.equal(merged.sources[1].status, 'ok');
  assert.equal(merged.warnings.length, 1);
});

test('mergePreviewRetry 重试源缺失时保留失败态', () => {
  const previous = {
    total: 1,
    rows_total: 1,
    warnings: [],
    ignored_sources: [],
    sources: [
      {
        source_id: 'a',
        source_name: 'A',
        status: 'failed',
        counts: null,
        rows_truncated: false,
        rows: [],
      },
    ],
  };
  const merged = mergePreviewRetry(previous, { ...previous, sources: [] }, ['a']);
  assert.equal(merged.sources[0].status, 'failed');
  assert.equal(merged.total, 0);
});

test('reasonText 转换预览原因', () => {
  assert.equal(reasonText('url_duplicate'), '地址已被其他频道占用');
  assert.equal(reasonText('global_excluded:default'), '被全局排除');
  assert.equal(reasonText('kept:exclude'), '频道已排除');
});
