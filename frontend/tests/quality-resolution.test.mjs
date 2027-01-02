import assert from 'node:assert/strict';
import test from 'node:test';

import {
  CUSTOM_RESOLUTION,
  RESOLUTION_OPTIONS,
  recommendedMinSpeed,
} from '../src/quality-resolution.js';

test('预置分辨率显示对应推荐最低速率', () => {
  assert.equal(recommendedMinSpeed('640x360'), 0.3);
  assert.equal(recommendedMinSpeed('854x480'), 0.4);
  assert.equal(recommendedMinSpeed('1280x720'), 0.5);
  assert.equal(recommendedMinSpeed('1920x1080'), 0.8);
  assert.equal(recommendedMinSpeed('2560x1440'), 1.2);
  assert.equal(recommendedMinSpeed('3840x2160'), 2);
});

test('自定义分辨率按像素档位给出推荐值', () => {
  assert.equal(recommendedMinSpeed('1920x800'), 0.8);
  assert.equal(recommendedMinSpeed('1920X1200'), 1.2);
  assert.equal(recommendedMinSpeed('1920×1200'), 1.2);
  assert.equal(recommendedMinSpeed('4096x2160'), 2);
  assert.equal(recommendedMinSpeed(' 1280x720 '), 0.5);
});

test('空值或非法分辨率不显示推荐值', () => {
  assert.equal(recommendedMinSpeed(''), null);
  assert.equal(recommendedMinSpeed('   '), null);
  assert.equal(recommendedMinSpeed('abc'), null);
  assert.equal(recommendedMinSpeed('0x720'), null);
});

test('分辨率下拉包含预置项与自定义项', () => {
  assert.deepEqual(
    RESOLUTION_OPTIONS.map((item) => item.value),
    ['640x360', '854x480', '1280x720', '1920x1080', '2560x1440', '3840x2160', CUSTOM_RESOLUTION],
  );
});
