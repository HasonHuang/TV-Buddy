/** 频道质量生效显示状态。供分组页与纯函数测试共用。 */

/**
 * 质量调度的展示文案。
 *
 * @param {{ mode?: string, interval_hours?: number, cron?: string, daily_times?: string[] }} schedule
 * @returns {string}
 */
export function qualityScheduleText(schedule) {
  if (schedule.mode === 'cron') return `cron ${schedule.cron ?? ''}`;
  if (schedule.mode === 'daily') {
    const times = schedule.daily_times ?? [];
    if (times.length === 0) return '每天定时';
    if (times.length <= 2) return `每天 ${times.join('、')}`;
    return `每天 ${times[0]} 等 ${times.length} 个时间点`;
  }
  return `每 ${schedule.interval_hours} 小时`;
}

/** 免检来源层的展示名。未知值原样显示。 */
export function exemptLayerLabel(layer) {
  switch (layer) {
    case 'channel':
      return '频道';
    case 'source_channel':
      return '源频道';
    case 'group':
      return '分组';
    case 'source_group':
      return '源分组';
    case 'source':
      return '源';
    default:
      return layer;
  }
}

/** 阈值来源层的展示名。未知值原样显示。 */
export function sourceLayerLabel(layer) {
  switch (layer) {
    case 'channel':
      return '频道';
    case 'group':
      return '分组';
    case 'source':
      return '源';
    case 'global':
      return '全局';
    default:
      return layer;
  }
}

/**
 * 频道弹窗的生效徽章与说明。显式免检优先于全局关闭。
 *
 * @param {boolean} isNew
 * @param {'' | 'on' | 'off'} mode
 * @param {{ loading: boolean, error: boolean, data: any } | null} effective
 * @param {boolean | null} qualityEnabled
 * @param {'' | 'on' | 'off'} [savedMode] 打开弹窗时的已保存三态。
 * @returns {{ badge: string | null, tone: 'muted' | 'info', summary: string }}
 */
export function channelQualityDisplay(
  isNew,
  mode,
  effective,
  qualityEnabled,
  savedMode = mode,
) {
  if (!isNew && savedMode !== mode) {
    if (mode === 'off') {
      return {
        badge: '免检',
        tone: 'muted',
        summary: '保存后：本频道设为免检（来源：频道）。',
      };
    }
    if (mode === 'on') {
      if (qualityEnabled === false) {
        return {
          badge: '已关闭',
          tone: 'muted',
          summary: '保存后：本频道设为必检，但全局质量检测已关闭，暂不探测。',
        };
      }
      if (qualityEnabled === null) {
        return {
          badge: '必检',
          tone: 'info',
          summary: '保存后：本频道设为必检（全局质量检测状态未知）。',
        };
      }
      return {
        badge: '必检',
        tone: 'info',
        summary: '保存后：本频道设为必检（来源：频道）。',
      };
    }
    if (qualityEnabled === false) {
      return {
        badge: '已关闭',
        tone: 'muted',
        summary: '保存后：全局质量检测已关闭，按继承不探测。',
      };
    }
    if (qualityEnabled === null) {
      return {
        badge: null,
        tone: 'muted',
        summary: '保存后：全局质量检测状态未知，按继承计算。',
      };
    }
    return {
      badge: null,
      tone: 'muted',
      summary: '保存后：清除本频道设置，按继承计算。',
    };
  }
  const data = effective && !effective.loading && !effective.error ? effective.data : null;
  const effectiveClosed = data !== null && !data.exempt && !data.rules.enabled;
  const closed = qualityEnabled === false || effectiveClosed;
  if (mode === 'off') {
    return isNew
      ? { badge: '免检', tone: 'muted', summary: '新建频道：保存后设为免检。' }
      : { badge: '免检', tone: 'muted', summary: '当前：免检（来源：频道）。' };
  }
  if (!isNew && mode !== 'on' && data?.exempt) {
    return {
      badge: '免检',
      tone: 'muted',
      summary: `当前：免检（来源：${exemptLayerLabel(data.exempt_layer ?? '')}）。`,
    };
  }
  if (closed) {
    return isNew
      ? {
          badge: '已关闭',
          tone: 'muted',
          summary: '新建频道：全局质量检测已关闭，保存后不探测。',
        }
      : {
          badge: '已关闭',
          tone: 'muted',
          summary: '当前：不探测（全局质量检测已关闭）。',
        };
  }
  if (isNew) {
    if (mode === 'on') {
      return {
        badge: '必检',
        tone: 'info',
        summary:
          qualityEnabled === null
            ? '新建频道：保存后必检（全局质量检测状态未知）。'
            : '新建频道：保存后必检。',
      };
    }
    if (qualityEnabled === null) {
      return {
        badge: null,
        tone: 'muted',
        summary: '新建频道：全局质量检测状态未知，保存后按继承计算。',
      };
    }
    return {
      badge: null,
      tone: 'muted',
      summary: '新建频道：保存后按继承计算。',
    };
  }
  if (mode === 'on') {
    if (qualityEnabled === null && data === null) {
      return {
        badge: '必检',
        tone: 'info',
        summary: '全局质量检测状态未知；本频道设为必检。',
      };
    }
    return { badge: '必检', tone: 'info', summary: '当前：必检（来源：频道）。' };
  }
  if (effective?.loading) {
    return { badge: null, tone: 'muted', summary: '正在读取生效设置…' };
  }
  if (effective?.error) {
    return {
      badge: null,
      tone: 'muted',
      summary: '生效设置读取失败，无法确定继承结果。',
    };
  }
  if (data) {
    if (data.exempt) {
      return {
        badge: '免检',
        tone: 'muted',
        summary: `当前：免检（来源：${exemptLayerLabel(data.exempt_layer ?? '')}）。`,
      };
    }
    return {
      badge: '必检',
      tone: 'info',
      summary: `当前：必检（来源：${sourceLayerLabel(data.source_layer)}）。`,
    };
  }
  if (qualityEnabled === null) {
    return {
      badge: null,
      tone: 'muted',
      summary: '全局质量检测状态未知。',
    };
  }
  return { badge: null, tone: 'muted', summary: '当前：继承上层设置。' };
}
