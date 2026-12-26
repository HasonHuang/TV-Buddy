import assert from 'node:assert/strict';
import test from 'node:test';

import {
  classifyError,
  formatBytes,
  formatDuration,
  formatRate,
  pushCapped,
  redactPlayUrl,
} from '../src/player/telemetry-core.js';
import { parseHeaderText } from '../src/player/headers.js';
import { previewRequestIssue, validatePreviewUrl } from '../src/player/preview-target.js';

test('pushCapped 截断并保留最后 N 条', () => {
  const list = [];
  for (let index = 0; index < 5; index += 1) {
    pushCapped(list, index, 3);
  }
  assert.deepEqual(list, [2, 3, 4]);
  pushCapped(list, 5, 0);
  assert.deepEqual(list, [2, 3, 4]);
});

test('redactPlayUrl 覆盖令牌路径、签名路径与查询参数', () => {
  assert.equal(
    redactPlayUrl('https://tv.example/api/play/token/secret-123/pg/c1.m3u8?x=1'),
    'https://tv.example/api/play/token/***/pg/c1.m3u8?x=1',
  );
  assert.equal(
    redactPlayUrl('http://tv.example/media/pg/c1/l/1700000000/ab12cd/seg.jpg'),
    'http://tv.example/media/pg/c1/l/***/***/seg.jpg',
  );
  assert.equal(
    redactPlayUrl('https://cdn.example/live.m3u8?token=abc&quality=high'),
    'https://cdn.example/live.m3u8?token=***&quality=high',
  );
  assert.equal(
    redactPlayUrl('https://cdn.example/live.m3u8?foo=1&token=abc#frag'),
    'https://cdn.example/live.m3u8?foo=1&token=***#frag',
  );
  assert.equal(
    redactPlayUrl('https://tv.example/api/play/preview/0123456789abcdef0123456789abcdef/live.m3u8'),
    'https://tv.example/api/play/preview/***/live.m3u8',
  );
  assert.equal(
    redactPlayUrl('https://tv.example/media/preview/0123456789abcdef0123456789abcdef/seg.ts'),
    'https://tv.example/media/preview/***/seg.ts',
  );
});

test('classifyError 映射常见状态与原因', () => {
  const rate = classifyError({ status: 429 });
  assert.equal(rate.kind, 'rate_limit');
  assert.ok(rate.title && rate.hint);

  const upstream = classifyError({ status: 502 });
  assert.equal(upstream.kind, 'upstream');

  assert.equal(classifyError({ reason: 'unsupported_scheme' }).kind, 'unsupported_scheme');
  assert.equal(classifyError({ reason: 'archived' }).kind, 'archived');
  assert.equal(classifyError({ reason: 'not_found' }).kind, 'not_found');
  assert.equal(classifyError({ details: 'manifestLoadError' }).kind, 'network');
  assert.equal(classifyError({ details: 'fragParsingError' }).kind, 'decode');
  assert.equal(classifyError({ details: 'fragLoadTimeOut' }).kind, 'timeout');
  assert.equal(classifyError({ message: '未知错误' }).kind, 'unknown');
  assert.equal(classifyError(null).kind, 'unknown');
});

test('formatBytes、formatRate 与 formatDuration 边界', () => {
  assert.equal(formatBytes(0), '0 B');
  assert.equal(formatBytes(512), '512 B');
  assert.equal(formatBytes(1536), '1.5 KiB');
  assert.equal(formatBytes(1.2 * 1024 * 1024), '1.2 MiB');

  assert.equal(formatRate(0), '0 B/s');
  assert.equal(formatRate(1536), '1.5 KiB/s');

  assert.equal(formatDuration(0), '0s');
  assert.equal(formatDuration(1.5), '1.5s');
  assert.equal(formatDuration(65), '1m 5s');
  assert.equal(formatDuration(-1), '0s');
});


test('parseHeaderText 解析多行请求头并定位错误', () => {
  assert.deepEqual(parseHeaderText('  \nX-A: 1\n\nX-B: two : three\n'), {
    headers: { 'X-A': '1', 'X-B': 'two : three' },
    error: '',
  });
  assert.deepEqual(parseHeaderText('X-A: 1\nX-A: 2'), {
    headers: { 'X-A': '2' },
    error: '',
  });
  assert.deepEqual(parseHeaderText(''), { headers: {}, error: '' });
  assert.match(parseHeaderText('bad line').error, /第 1 行/);
  assert.match(parseHeaderText('X-A: 1\nBad Name: v').error, /第 2 行/);
  assert.match(parseHeaderText('X-A: ').error, /第 1 行/);
});


test('classifyError 映射地址与权限原因', () => {
  for (const reason of ['invalid_url', 'missing_url', 'resolver_failed', 'forbidden']) {
    const info = classifyError({ reason });
    assert.equal(info.kind, reason);
    assert.ok(info.title && info.hint, reason);
  }
});

test('previewRequestIssue 拦截归档、空地址与非法地址', () => {
  assert.equal(
    previewRequestIssue({
      kind: 'channel',
      gid: 'g',
      cid: 'c',
      name: '归档',
      archived: true,
    }).reason,
    'archived',
  );
  assert.equal(
    previewRequestIssue({ kind: 'url', url: '   ', name: '空' }).reason,
    'missing_url',
  );
  assert.equal(
    previewRequestIssue({ kind: 'url', url: 'ftp://example.com/a', name: '协议' }).reason,
    'unsupported_scheme',
  );
  assert.equal(
    previewRequestIssue({ kind: 'url', url: 'not a url', name: '格式' }).reason,
    'invalid_url',
  );
  assert.equal(
    previewRequestIssue({ kind: 'url', url: 'http://127.0.0.1/live.m3u8', name: '正常' }),
    null,
  );
  assert.equal(validatePreviewUrl('https://example.com/live.m3u8'), '');
  assert.notEqual(validatePreviewUrl('ftp://example.com/live.m3u8'), '');
});
