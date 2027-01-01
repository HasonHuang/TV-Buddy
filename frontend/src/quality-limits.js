/** 质量检测时长的联动建议。
 *
 * 方案 B：`timeout_secs` 是单频道总时长；`speed_timeout_secs` 与
 * `sample_secs` 都受剩余时间限制。这里只做纯计算，不读写界面状态。
 */

export const QUALITY_LIMIT_MAX_SECS = 120;
export const QUALITY_SAMPLE_BUFFER_SECS = 5;
export const QUALITY_MIN_SAMPLE_SECS = 0.5;

function nonNegative(value, fallback = 0) {
  return Number.isFinite(value) && value >= 0 ? value : fallback;
}

/** 把 0.5 秒步进向零取整。 */
function floorHalfSecond(value) {
  return Math.floor(value * 2) / 2;
}

export function qualityLimitAdvice(inputs) {
  const sampling = inputs.probeMode === 'speed' || inputs.probeMode === 'full';
  const sampleSecs = Math.max(
    QUALITY_MIN_SAMPLE_SECS,
    nonNegative(inputs.sampleSecs, 2),
  );
  const sampleSegments = Math.max(1, Math.round(nonNegative(inputs.sampleSegments, 1)));
  const sampleBytesKb = Math.max(0, Math.round(nonNegative(inputs.sampleBytesKb)));
  const timeoutSecs = nonNegative(inputs.timeoutSecs);
  const speedTimeoutSecs = nonNegative(inputs.speedTimeoutSecs);
  const ffprobeReserveSecs =
    inputs.probeMode === 'full' && inputs.ffprobe
      ? nonNegative(inputs.ffprobeTimeoutSecs)
      : 0;

  const continuousTimeoutSecs = sampling
    ? Math.ceil(sampleSecs + QUALITY_SAMPLE_BUFFER_SECS + ffprobeReserveSecs)
    : 0;
  const hlsTimeoutSecs = sampling
    ? Math.ceil(
        sampleSecs * sampleSegments +
          QUALITY_SAMPLE_BUFFER_SECS +
          ffprobeReserveSecs,
      )
    : 0;
  const suggestedChannelTimeoutSecs = Math.max(continuousTimeoutSecs, hlsTimeoutSecs);
  const suggestedSpeedTimeoutSecs = sampling
    ? Math.ceil(sampleSecs + QUALITY_SAMPLE_BUFFER_SECS)
    : 0;

  const timeoutShort =
    sampling && timeoutSecs < suggestedChannelTimeoutSecs;
  const speedTimeoutShort =
    sampling && speedTimeoutSecs < suggestedSpeedTimeoutSecs;
  const speedTimeoutExceedsChannel =
    inputs.probeMode !== 'reachability' &&
    timeoutSecs > 0 &&
    speedTimeoutSecs > timeoutSecs;

  const suggestedChannelWithinMax =
    suggestedChannelTimeoutSecs <= QUALITY_LIMIT_MAX_SECS;
  const suggestedSpeedWithinMax =
    suggestedSpeedTimeoutSecs <= QUALITY_LIMIT_MAX_SECS;

  let suggestedSampleSecs = null;
  if (sampling && timeoutShort) {
    const available =
      timeoutSecs - QUALITY_SAMPLE_BUFFER_SECS - ffprobeReserveSecs;
    if (available > 0) {
      const candidate = floorHalfSecond(available / sampleSegments);
      if (candidate >= QUALITY_MIN_SAMPLE_SECS) {
        suggestedSampleSecs = Math.min(30, candidate);
      }
    }
  }

  const canApply =
    (timeoutShort || speedTimeoutShort) &&
    suggestedChannelWithinMax &&
    suggestedSpeedWithinMax &&
    (timeoutSecs !== suggestedChannelTimeoutSecs ||
      speedTimeoutSecs !== suggestedSpeedTimeoutSecs);

  return {
    sampling,
    sampleSecs,
    sampleSegments,
    ffprobeReserveSecs,
    suggestedSpeedTimeoutSecs,
    suggestedChannelTimeoutSecs,
    continuousTimeoutSecs,
    suggestedSpeedWithinMax,
    suggestedChannelWithinMax,
    suggestedSampleSecs,
    maxContinuousBytesKb: sampleBytesKb,
    maxHlsBytesKb: sampleBytesKb * sampleSegments,
    timeoutShort,
    speedTimeoutShort,
    speedTimeoutExceedsChannel,
    canApply,
    hasWarning:
      timeoutShort ||
      speedTimeoutShort ||
      speedTimeoutExceedsChannel ||
      (sampling && !suggestedChannelWithinMax),
  };
}

/** 只改低于建议值的字段。 */
export function appliedLimitValues(current, advice) {
  return {
    timeoutSecs: advice.timeoutShort
      ? advice.suggestedChannelTimeoutSecs
      : current.timeoutSecs,
    speedTimeoutSecs: advice.speedTimeoutShort
      ? advice.suggestedSpeedTimeoutSecs
      : current.speedTimeoutSecs,
  };
}

/** 把 KiB 格式化为 MiB 或 KiB，供提示文本使用。 */
export function formatSampleSize(kib) {
  if (kib >= 1024) {
    const mib = kib / 1024;
    return `${Number.isInteger(mib) ? mib : mib.toFixed(1)} MiB`;
  }
  return `${kib} KiB`;
}
