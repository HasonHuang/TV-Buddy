import assert from 'node:assert/strict';
import test from 'node:test';

import {
  appliedLimitValues,
  formatSampleSize,
  qualityLimitAdvice,
} from '../src/quality-limits.js';

test('测速筛查预设满足 10 秒单频道检测时长', () => {
  const advice = qualityLimitAdvice({
    probeMode: 'speed',
    timeoutSecs: 10,
    speedTimeoutSecs: 8,
    sampleSecs: 2.5,
    sampleSegments: 2,
    sampleBytesKb: 8192,
    ffprobe: false,
    ffprobeTimeoutSecs: 5,
  });
  assert.equal(advice.suggestedSpeedTimeoutSecs, 8);
  assert.equal(advice.suggestedChannelTimeoutSecs, 10);
  assert.equal(advice.maxHlsBytesKb, 16384);
  assert.equal(advice.hasWarning, false);
  assert.equal(advice.canApply, false);
});

test('精准测速预设满足 15 秒单频道检测时长', () => {
  const advice = qualityLimitAdvice({
    probeMode: 'speed',
    timeoutSecs: 15,
    speedTimeoutSecs: 9,
    sampleSecs: 4,
    sampleSegments: 2,
    sampleBytesKb: 16384,
    ffprobe: false,
    ffprobeTimeoutSecs: 5,
  });
  assert.equal(advice.suggestedSpeedTimeoutSecs, 9);
  assert.equal(advice.suggestedChannelTimeoutSecs, 13);
  assert.equal(advice.maxHlsBytesKb, 32768);
  assert.equal(advice.hasWarning, false);
  assert.equal(advice.canApply, false);
});

test('完整画质预设为 ffprobe 预留超时', () => {
  const advice = qualityLimitAdvice({
    probeMode: 'full',
    timeoutSecs: 15,
    speedTimeoutSecs: 8,
    sampleSecs: 2.5,
    sampleSegments: 2,
    sampleBytesKb: 8192,
    ffprobe: true,
    ffprobeTimeoutSecs: 5,
  });
  assert.equal(advice.ffprobeReserveSecs, 5);
  assert.equal(advice.suggestedSpeedTimeoutSecs, 8);
  assert.equal(advice.suggestedChannelTimeoutSecs, 15);
  assert.equal(advice.hasWarning, false);
});

test('单频道检测时长不足时给出建议值和可缩短的采样时长', () => {
  const advice = qualityLimitAdvice({
    probeMode: 'speed',
    timeoutSecs: 15,
    speedTimeoutSecs: 10,
    sampleSecs: 10,
    sampleSegments: 4,
    sampleBytesKb: 8192,
    ffprobe: false,
    ffprobeTimeoutSecs: 5,
  });
  assert.equal(advice.suggestedSpeedTimeoutSecs, 15);
  assert.equal(advice.suggestedChannelTimeoutSecs, 45);
  assert.equal(advice.timeoutShort, true);
  assert.equal(advice.speedTimeoutShort, true);
  assert.equal(advice.suggestedSampleSecs, 2.5);
  assert.equal(advice.canApply, true);
  assert.equal(advice.hasWarning, true);
});

test('单次测速请求超时大于单频道检测时长时提醒', () => {
  const advice = qualityLimitAdvice({
    probeMode: 'playlist',
    timeoutSecs: 10,
    speedTimeoutSecs: 15,
    sampleSecs: 2,
    sampleSegments: 2,
    sampleBytesKb: 1024,
    ffprobe: false,
    ffprobeTimeoutSecs: 5,
  });
  assert.equal(advice.sampling, false);
  assert.equal(advice.speedTimeoutExceedsChannel, true);
  assert.equal(advice.hasWarning, true);
  assert.equal(advice.canApply, false);
});

test('建议值超过上限时不可一键填入', () => {
  const advice = qualityLimitAdvice({
    probeMode: 'full',
    timeoutSecs: 120,
    speedTimeoutSecs: 35,
    sampleSecs: 30,
    sampleSegments: 8,
    sampleBytesKb: 8192,
    ffprobe: true,
    ffprobeTimeoutSecs: 30,
  });
  assert.equal(advice.suggestedChannelTimeoutSecs, 275);
  assert.equal(advice.suggestedChannelWithinMax, false);
  assert.equal(advice.hasWarning, true);
  assert.equal(advice.canApply, false);
});

test('只有测速超时偏小时，不改动更大的单频道检测时长', () => {
  const current = { timeoutSecs: 30, speedTimeoutSecs: 2 };
  const advice = qualityLimitAdvice({
    probeMode: 'speed',
    timeoutSecs: current.timeoutSecs,
    speedTimeoutSecs: current.speedTimeoutSecs,
    sampleSecs: 2,
    sampleSegments: 2,
    sampleBytesKb: 2048,
    ffprobe: false,
    ffprobeTimeoutSecs: 5,
  });
  assert.equal(advice.timeoutShort, false);
  assert.equal(advice.speedTimeoutShort, true);
  assert.equal(advice.canApply, true);
  assert.deepEqual(appliedLimitValues(current, advice), {
    timeoutSecs: 30,
    speedTimeoutSecs: 7,
  });
});

test('采样量格式化', () => {
  assert.equal(formatSampleSize(512), '512 KiB');
  assert.equal(formatSampleSize(1536), '1.5 MiB');
  assert.equal(formatSampleSize(2048), '2 MiB');
});
