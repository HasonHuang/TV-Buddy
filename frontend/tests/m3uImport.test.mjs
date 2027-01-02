import test from 'node:test';
import assert from 'node:assert/strict';

import {
  isDashUrl,
  looksLikeM3u,
  looksLikeTvlist,
  planSentence,
  previewImport,
} from '../src/m3uImportCore.js';

test('空文本与无法识别的文本没有频道', () => {
  const empty = previewImport('   \n', [], 'append');
  assert.equal(empty.format, 'empty');
  assert.equal(empty.channels, 0);
  assert.equal(planSentence(empty), '');

  const unknown = previewImport('随便写点东西', [], 'append');
  assert.equal(unknown.format, 'unknown');
  assert.equal(unknown.channels, 0);
  assert.equal(unknown.warnings.length, 1);
});

test('解析 M3U 分组、默认分组与 DASH 地址', () => {
  const text = [
    '#EXTM3U',
    '#EXTINF:-1 tvg-id="c1" group-title="央视",CCTV-1',
    'http://up/1.m3u8',
    '#EXTINF:-1 group-title="央视频道" http-referer="http://ref/",CCTV-2',
    'http://up/2.mpd?token=1',
    '#EXTINF:-1 group-title="   ",无分组',
    'http://up/3.m3u8',
    '#EXTINF:-1,没有地址',
  ].join('\n');
  assert.equal(looksLikeM3u(text), true);
  const preview = previewImport(text, [], 'append');
  assert.equal(preview.format, 'm3u');
  assert.equal(preview.formatLabel, 'M3U 清单');
  assert.equal(preview.channels, 3);
  assert.equal(preview.hasDash, true);
  assert.equal(preview.hasHls, true);
  assert.deepEqual(
    preview.groups.map((group) => [group.name, group.count, group.dashCount, group.action]),
    [
      ['央视', 1, 0, 'add'],
      ['央视频道', 1, 1, 'add'],
      ['Default', 1, 0, 'add'],
    ],
  );
  assert.deepEqual(preview.counts, { add: 3, skip: 0, merge: 0, replace: 0 });
});

test('解析 TXT 分组行与多地址', () => {
  const text = [
    '央视频道,#genre#',
    'CCTV-1,http://up/1.m3u8#http://up/1b.m3u8',
    'CCTV-2,http://up/2.mpd#frag',
    '无效行',
    '其他,#genre#',
    '频道三,http://up/3.ts',
  ].join('\n');
  assert.equal(looksLikeTvlist(text), true);
  const preview = previewImport(text, [], 'append');
  assert.equal(preview.format, 'txt');
  assert.equal(preview.formatLabel, 'TXT 列表');
  assert.equal(preview.channels, 4);
  assert.deepEqual(
    preview.groups.map((group) => [group.name, group.count, group.dashCount]),
    [
      ['央视频道', 3, 1],
      ['其他', 1, 0],
    ],
  );
});

test('按名称键匹配已有分组并按策略给出动作', () => {
  const existing = [
    { id: 'a', name: 'CCTV', source_id: '' },
    { id: 'b', name: '同步组', source_id: 's1' },
  ];
  const text = [
    '#EXTM3U',
    '#EXTINF:-1 group-title="cctv",1',
    'http://up/1.m3u8',
    '#EXTINF:-1 group-title="同步组",2',
    'http://up/2.m3u8',
    '#EXTINF:-1 group-title="新组",3',
    'http://up/3.m3u8',
  ].join('\n');

  const append = previewImport(text, existing, 'append');
  assert.deepEqual(
    append.groups.map((group) => group.action),
    ['skip', 'skip', 'add'],
  );
  assert.deepEqual(append.counts, { add: 1, skip: 2, merge: 0, replace: 0 });
  assert.equal(planSentence(append), '按当前策略将新建 1 组、跳过 2 组。');

  const merge = previewImport(text, existing, 'merge');
  assert.deepEqual(
    merge.groups.map((group) => group.action),
    ['merge', 'merge', 'add'],
  );
  assert.deepEqual(merge.counts, { add: 1, skip: 0, merge: 2, replace: 0 });

  const replace = previewImport(text, existing, 'replace');
  assert.deepEqual(
    replace.groups.map((group) => group.action),
    ['replace', 'skip-synced', 'add'],
  );
  assert.deepEqual(replace.counts, { add: 1, skip: 1, merge: 0, replace: 1 });
  assert.equal(replace.groups[1].synced, true);
  assert.equal(replace.warnings.length, 1);
  assert.match(replace.warnings[0], /替换 1 个同名分组/);
});

test('DASH 地址判断与后端一致', () => {
  assert.equal(isDashUrl('http://up/live.mpd'), true);
  assert.equal(isDashUrl('http://up/live.MPD?token=1#x'), true);
  assert.equal(isDashUrl('http://up/live.m3u8?next=live.mpd'), false);
});

test('指定目标分组时所有频道合并到该分组', () => {
  const existing = [
    { id: 'tv', name: '央视频道', channel_total: 2 },
    { id: 'sync', name: '同步组', source_id: 's1', channel_total: 1 },
  ];
  const text = [
    '#EXTM3U',
    '#EXTINF:-1 tvg-id="a" group-title="源组 A",频道一',
    'http://up/1.m3u8',
    '#EXTINF:-1 tvg-id="b" group-title="源组 B",频道二',
    'http://up/2.mpd',
  ].join('\n');

  const merge = previewImport(text, existing, 'merge', 'tv');
  assert.deepEqual(merge.groups, [
    {
      name: '央视频道',
      count: 2,
      dashCount: 1,
      exists: true,
      synced: false,
      action: 'merge',
    },
  ]);
  assert.deepEqual(merge.counts, { add: 0, skip: 0, merge: 1, replace: 0 });
  assert.equal(merge.warnings.length, 0);

  const append = previewImport(text, existing, 'append', 'tv');
  assert.equal(append.groups[0].action, 'merge');
  assert.deepEqual(append.counts, { add: 0, skip: 0, merge: 1, replace: 0 });

  const replace = previewImport(text, existing, 'replace', 'tv');
  assert.equal(replace.groups[0].action, 'replace');
  assert.deepEqual(replace.counts, { add: 0, skip: 0, merge: 0, replace: 1 });
  assert.match(replace.warnings[0], /目标分组「央视频道」/);

  const synced = previewImport(text, existing, 'replace', 'sync');
  assert.equal(synced.groups[0].action, 'skip-synced');
  assert.deepEqual(synced.counts, { add: 0, skip: 1, merge: 0, replace: 0 });
  assert.match(synced.warnings[0], /同步/);

  const missing = previewImport(text, existing, 'merge', 'nope');
  assert.match(missing.warnings[0], /目标分组不存在/);
  assert.equal(missing.groups.length, 2);
});

test('仅大小写或 ASCII 空白不同的分组标题合并为一组', () => {
  const text = [
    '#EXTM3U',
    '#EXTINF:-1 tvg-id="a" group-title="News",频道一',
    'http://up/1.m3u8',
    '#EXTINF:-1 tvg-id="b" group-title="news",频道二',
    'http://up/2.m3u8',
    '#EXTINF:-1 tvg-id="c" group-title="News  ",频道三',
    'http://up/3.m3u8',
  ].join('\n');
  const preview = previewImport(text, [], 'append');
  assert.equal(preview.channels, 3);
  assert.equal(preview.groups.length, 1);
  assert.equal(preview.groups[0].name, 'News');
  assert.equal(preview.groups[0].count, 3);
  assert.deepEqual(preview.counts, { add: 1, skip: 0, merge: 0, replace: 0 });
});

test('只有 source_id 非空才算同步分组', () => {
  const existing = [
    { id: 'o', name: '来源组', origin: 'sync', channel_total: 0 },
    { id: 's', name: '同步组', origin: 'sync', source_id: 's1', channel_total: 0 },
  ];
  const text = '#EXTM3U\n#EXTINF:-1 group-title="来源组",一\nhttp://up/1.m3u8\n';
  const auto = previewImport(text, existing, 'replace');
  assert.equal(auto.groups[0].action, 'replace');
  const sync = previewImport(
    '#EXTM3U\n#EXTINF:-1 group-title="同步组",一\nhttp://up/1.m3u8\n',
    existing,
    'replace',
  );
  assert.equal(sync.groups[0].action, 'skip-synced');
});
