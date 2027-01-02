import assert from 'node:assert/strict';
import test from 'node:test';

import {
  channelQualityDisplay,
  exemptLayerLabel,
  qualityScheduleText,
} from '../src/quality-display-core.js';

const effective = (data, extra = {}) => ({
  loading: false,
  error: false,
  data,
  ...extra,
});

test('显式免检优先于全局关闭', () => {
  const out = channelQualityDisplay(false, 'off', effective(null), false);
  assert.equal(out.badge, '免检');
  assert.match(out.summary, /来源：频道/);

  const inherited = channelQualityDisplay(
    false,
    '',
    effective({ exempt: true, exempt_layer: 'group', rules: { enabled: false } }),
    false,
  );
  assert.equal(inherited.badge, '免检');
  assert.match(inherited.summary, /来源：分组/);
});

test('全局关闭时继承与必检显示为已关闭', () => {
  for (const mode of ['', 'on']) {
    const out = channelQualityDisplay(false, mode, effective({ exempt: false, rules: { enabled: false } }), false);
    assert.equal(out.badge, '已关闭');
    assert.match(out.summary, /全局质量检测已关闭/);
  }
  const newChannel = channelQualityDisplay(true, 'on', null, false);
  assert.equal(newChannel.badge, '已关闭');
});

test('继承频道按生效值显示必检或免检', () => {
  const on = channelQualityDisplay(
    false,
    '',
    effective({ exempt: false, source_layer: 'source', rules: { enabled: true } }),
    true,
  );
  assert.equal(on.badge, '必检');
  assert.match(on.summary, /来源：源/);

  const exempt = channelQualityDisplay(
    false,
    '',
    effective({ exempt: true, exempt_layer: 'channel', rules: { enabled: false } }),
    true,
  );
  assert.equal(exempt.badge, '免检');
  assert.match(exempt.summary, /来源：频道/);
});

test('未知全局状态与读取失败不会误报必检', () => {
  const unknown = channelQualityDisplay(false, '', null, null);
  assert.equal(unknown.badge, null);
  assert.match(unknown.summary, /状态未知/);

  const failed = channelQualityDisplay(
    false,
    '',
    { loading: false, error: true, data: null },
    true,
  );
  assert.equal(failed.badge, null);
  assert.match(failed.summary, /读取失败/);

  const pending = channelQualityDisplay(true, '', null, true);
  assert.equal(pending.badge, null);
  assert.match(pending.summary, /继承/);
});

test('显式必检在全局状态未知时仍显示必检', () => {
  const newChannel = channelQualityDisplay(true, 'on', null, null);
  assert.equal(newChannel.badge, '必检');
  assert.match(newChannel.summary, /状态未知/);

  const existing = channelQualityDisplay(false, 'on', null, null);
  assert.equal(existing.badge, '必检');
  assert.match(existing.summary, /状态未知/);
});

test('质量调度文案覆盖间隔、cron 与每天时间', () => {
  assert.equal(
    qualityScheduleText({ mode: 'interval', interval_hours: 6, daily_times: [] }),
    '每 6 小时',
  );
  assert.equal(
    qualityScheduleText({ mode: 'cron', cron: '0 */6 * * *', daily_times: [] }),
    'cron 0 */6 * * *',
  );
  assert.equal(
    qualityScheduleText({ mode: 'daily', daily_times: ['03:30', '18:00'] }),
    '每天 03:30、18:00',
  );
  assert.equal(
    qualityScheduleText({ mode: 'daily', daily_times: ['03:30', '12:00', '18:00'] }),
    '每天 03:30 等 3 个时间点',
  );
  assert.equal(qualityScheduleText({ mode: 'daily', daily_times: [] }), '每天定时');
});

test('免检层展示名不再包含手工失败隐藏', () => {
  assert.equal(exemptLayerLabel('channel'), '频道');
  assert.equal(exemptLayerLabel('source_group'), '源分组');
  assert.equal(exemptLayerLabel('manual_offline'), 'manual_offline');
});
test('草稿修改三态时不沿用旧生效数据', () => {
  const data = { exempt: false, source_layer: 'channel', rules: { enabled: true } };
  const inherit = channelQualityDisplay(false, '', effective(data), true, 'on');
  assert.equal(inherit.badge, null);
  assert.match(inherit.summary, /保存后.*继承/);

  const fromOff = channelQualityDisplay(false, '', effective(data), true, 'off');
  assert.equal(fromOff.badge, null);
  assert.match(fromOff.summary, /保存后.*继承/);

  const mustCheck = channelQualityDisplay(
    false,
    'on',
    effective({ exempt: true, exempt_layer: 'group', rules: { enabled: false } }),
    true,
    '',
  );
  assert.equal(mustCheck.badge, '必检');
  assert.match(mustCheck.summary, /保存后.*必检/);

  const exempt = channelQualityDisplay(false, 'off', effective(data), true, '');
  assert.equal(exempt.badge, '免检');
  assert.match(exempt.summary, /保存后.*免检/);
});
