import assert from 'node:assert/strict';
import test from 'node:test';

import {
  buildPreviewWindowUrl,
  parsePreviewWindow,
} from '../src/player/preview-window.js';

const SESSION = {
  id: '0123456789abcdef0123456789abcdef',
  playUrl: 'https://tv.example/api/preview/0123456789abcdef0123456789abcdef.m3u8',
  protocol: 'hls',
  expiresAt: 1700000000,
  note: '临时预览，不修改配置',
};

test('buildPreviewWindowUrl 保留面板路径并写入会话参数', () => {
  const url = new URL(
    buildPreviewWindowUrl(SESSION, '频道 A', 'https://tv.example/panel#/groups'),
  );
  assert.equal(url.pathname, '/panel');
  assert.ok(url.hash.startsWith('#/play?'));
  const built = buildPreviewWindowUrl(
    SESSION,
    '频道 A',
    'https://tv.example/panel#/groups',
  );
  assert.equal(
    built,
    'https://tv.example/panel#/play?session=0123456789abcdef0123456789abcdef&play_url=https%3A%2F%2Ftv.example%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8&protocol=hls&expires_at=1700000000&title=%E9%A2%91%E9%81%93+A',
  );
});

test('parsePreviewWindow 还原共享会话', () => {
  const built = buildPreviewWindowUrl(
    SESSION,
    '频道 A',
    'https://tv.example/panel#/groups',
  );
  const parsed = parsePreviewWindow(new URL(built).hash, 'https://tv.example');
  assert.deepEqual(parsed, { session: SESSION, title: '频道 A' });
  const bare = parsePreviewWindow(
    '#/play?session=0123456789abcdef0123456789abcdef&play_url=%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8&protocol=hls',
    'https://tv.example',
  );
  assert.equal(bare?.session.playUrl, SESSION.playUrl);
  assert.equal(bare?.title, '');
});

test('parsePreviewWindow 拒绝非法输入', () => {
  const ok =
    '#/play?session=0123456789abcdef0123456789abcdef&play_url=https%3A%2F%2Ftv.example%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8&protocol=hls';
  assert.equal(
    parsePreviewWindow(ok, 'https://evil.example'),
    null,
    '不同源拒绝',
  );
  assert.equal(
    parsePreviewWindow(
      ok.replace('0123456789abcdef0123456789abcdef', 'XYZ'),
      'https://tv.example',
    ),
    null,
    '非法会话号拒绝',
  );
  assert.equal(
    parsePreviewWindow(
      ok.replace(
        'https%3A%2F%2Ftv.example%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8',
        'https%3A%2F%2Ftv.example%2Fother.m3u8',
      ),
      'https://tv.example',
    ),
    null,
    '非预览路径拒绝',
  );
  assert.equal(parsePreviewWindow('#/groups?session=x', 'https://tv.example'), null);
  assert.equal(parsePreviewWindow('', 'https://tv.example'), null);
});
