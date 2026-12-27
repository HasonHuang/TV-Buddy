import assert from 'node:assert/strict';
import test from 'node:test';

import {
  buildPreviewTabUrl,
  parsePreviewTab,
} from '../src/player/preview-tab.js';

const SESSION = {
  id: '0123456789abcdef0123456789abcdef',
  playUrl: 'https://tv.example/api/preview/0123456789abcdef0123456789abcdef.m3u8',
  protocol: 'hls',
  expiresAt: 1700000000,
  note: '临时预览，不修改配置',
};

test('buildPreviewTabUrl 保留面板路径并写入会话参数', () => {
  const url = new URL(
    buildPreviewTabUrl(SESSION, '频道 A', 'https://tv.example/panel#/groups'),
  );
  assert.equal(url.pathname, '/panel');
  assert.ok(url.hash.startsWith('#/play?'));
  const built = buildPreviewTabUrl(
    SESSION,
    '频道 A',
    'https://tv.example/panel#/groups',
  );
  assert.equal(
    built,
    'https://tv.example/panel#/play?session=0123456789abcdef0123456789abcdef&play_url=https%3A%2F%2Ftv.example%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8&protocol=hls&expires_at=1700000000&title=%E9%A2%91%E9%81%93+A',
  );
});

test('parsePreviewTab 还原共享会话', () => {
  const built = buildPreviewTabUrl(
    SESSION,
    '频道 A',
    'https://tv.example/panel#/groups',
  );
  const parsed = parsePreviewTab(new URL(built).hash, 'https://tv.example');
  assert.deepEqual(parsed, { session: SESSION, title: '频道 A' });
  const bare = parsePreviewTab(
    '#/play?session=0123456789abcdef0123456789abcdef&play_url=%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8&protocol=hls',
    'https://tv.example',
  );
  assert.equal(bare?.session.playUrl, SESSION.playUrl);
  assert.equal(bare?.title, '');
});

test('parsePreviewTab 拒绝非法输入', () => {
  const ok =
    '#/play?session=0123456789abcdef0123456789abcdef&play_url=https%3A%2F%2Ftv.example%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8&protocol=hls';
  assert.equal(
    parsePreviewTab(ok, 'https://evil.example'),
    null,
    '不同源拒绝',
  );
  assert.equal(
    parsePreviewTab(
      ok.replace('0123456789abcdef0123456789abcdef', 'XYZ'),
      'https://tv.example',
    ),
    null,
    '非法会话号拒绝',
  );
  assert.equal(
    parsePreviewTab(
      ok.replace(
        'https%3A%2F%2Ftv.example%2Fapi%2Fpreview%2F0123456789abcdef0123456789abcdef.m3u8',
        'https%3A%2F%2Ftv.example%2Fother.m3u8',
      ),
      'https://tv.example',
    ),
    null,
    '非预览路径拒绝',
  );
  assert.equal(parsePreviewTab('#/groups?session=x', 'https://tv.example'), null);
  assert.equal(parsePreviewTab('', 'https://tv.example'), null);
});
