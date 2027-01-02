/** 分辨率速率表的预置选项与最低速率推荐值。
 *
 * 推荐值按常见直播码率加余量估算，只作界面提示，不自动写入配置。
 */

export const RESOLUTION_PRESETS = [
  { value: '640x360', label: '640x360（360p）', speed: 0.3 },
  { value: '854x480', label: '854x480（480p）', speed: 0.4 },
  { value: '1280x720', label: '1280x720（720p）', speed: 0.5 },
  { value: '1920x1080', label: '1920x1080（1080p）', speed: 0.8 },
  { value: '2560x1440', label: '2560x1440（1440p）', speed: 1.2 },
  { value: '3840x2160', label: '3840x2160（4K）', speed: 2.0 },
];

export const CUSTOM_RESOLUTION = '__custom__';

export const RESOLUTION_OPTIONS = [
  ...RESOLUTION_PRESETS.map(({ value, label }) => ({ value, label })),
  { value: CUSTOM_RESOLUTION, label: '自定义' },
];

export const PRESET_RESOLUTION_VALUES = new Set(
  RESOLUTION_PRESETS.map((item) => item.value),
);

const TIERS = RESOLUTION_PRESETS.map((item) => {
  const [width, height] = item.value.split('x').map(Number);
  return { maxPixels: width * height, speed: item.speed };
});

/** 返回分辨率对应的推荐最低速率（MiB/s）。无法解析时返回 null。 */
export function recommendedMinSpeed(resolution) {
  const value = String(resolution ?? '')
    .trim()
    .replace(/×/g, 'x')
    .toLowerCase();
  if (value === '') return null;
  const match = /^(\d+)x(\d+)$/.exec(value);
  if (!match) return null;
  const pixels = Number(match[1]) * Number(match[2]);
  if (!Number.isFinite(pixels) || pixels <= 0) return null;
  const tier = TIERS.find((item) => pixels <= item.maxPixels);
  return tier ? tier.speed : TIERS[TIERS.length - 1].speed;
}
