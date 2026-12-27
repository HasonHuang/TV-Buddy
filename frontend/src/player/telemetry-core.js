/** 调试面板的纯逻辑工具，不依赖浏览器环境。 */

/** 向数组追加一条记录，只保留最后 `max` 条。 */
export function pushCapped(list, item, max) {
  if (!Array.isArray(list) || !Number.isFinite(max) || max <= 0) return list;
  list.push(item);
  if (list.length > max) list.splice(0, list.length - max);
  return list;
}

/** 去掉播放地址里的令牌与签名。 */
export function redactPlayUrl(url) {
  if (typeof url !== 'string') return '';
  return url
    .replace(/\/api\/play\/token\/[^/?#]+\//g, '/api/play/token/***/')
    .replace(/\/api\/preview\/[^/?#]+/g, '/api/preview/***')
    .replace(/\/l\/[^/?#]+\/[^/?#]+\//g, '/l/***/***/')
    .replace(/([?&]token=)[^&#]*/g, '$1***');
}

/** 按 1024 进制格式化字节数。 */
export function formatBytes(bytes) {
  const value = Number(bytes);
  if (!Number.isFinite(value) || value <= 0) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let scaled = value;
  let index = 0;
  while (scaled >= 1024 && index < units.length - 1) {
    scaled /= 1024;
    index += 1;
  }
  if (index === 0) return `${Math.round(scaled)} B`;
  return `${scaled.toFixed(1)} ${units[index]}`;
}

/** 格式化速率。 */
export function formatRate(bytesPerSecond) {
  return `${formatBytes(bytesPerSecond)}/s`;
}

/** 格式化时长：小于一分钟显示秒，超过显示分秒。 */
export function formatDuration(seconds) {
  const value = Number(seconds);
  if (!Number.isFinite(value) || value <= 0) return '0s';
  if (value < 60) {
    return `${Number.isInteger(value) ? value : value.toFixed(1)}s`;
  }
  const minutes = Math.floor(value / 60);
  const rest = value - minutes * 60;
  const restText = Number.isInteger(rest) ? String(rest) : rest.toFixed(1);
  return `${minutes}m ${restText}s`;
}

const ERROR_TEXT = {
  unsupported_scheme: {
    title: '地址协议不支持',
    hint: '只支持 http 或 https 地址。',
  },
  archived: {
    title: '分组已归档',
    hint: '归档分组的频道不能预览。',
  },
  not_found: {
    title: '内容不存在',
    hint: '会话已过期或地址无效，请重新发起预览。',
  },
  invalid_url: {
    title: '地址不可用',
    hint: '请检查地址格式与协议（仅支持 http/https）。',
  },
  encrypted: {
    title: '加密流不支持预览',
    hint: '上游使用 DRM 加密，预览不解密。',
  },
  missing_url: {
    title: '缺少地址',
    hint: '该频道没有地址，请先填写源地址。',
  },
  resolver_failed: {
    title: '解析脚本失败',
    hint: '上游地址解析脚本执行失败，请检查解析配置或源地址。',
  },
  forbidden: {
    title: '没有权限',
    hint: '需要管理员权限才能发起预览。',
  },
  rate_limit: {
    title: '预览会话过多',
    hint: '关闭不用的预览后重试。',
  },
  upstream: {
    title: '上游拉流失败',
    hint: '上游暂时不可用或拒绝访问。',
  },
  network: {
    title: '网络错误',
    hint: '检查网络或稍后重试。',
  },
  decode: {
    title: '解码失败',
    hint: '媒体格式或编码不受支持。',
  },
  timeout: {
    title: '请求超时',
    hint: '上游响应太慢，稍后重试。',
  },
  unknown: {
    title: '播放失败',
    hint: '查看日志了解详情。',
  },
};

const REASON_KINDS = {
  unsupported_scheme: 'unsupported_scheme',
  archived: 'archived',
  not_found: 'not_found',
  invalid_url: 'invalid_url',
  encrypted: 'encrypted',
  missing_url: 'missing_url',
  resolver_failed: 'resolver_failed',
  forbidden: 'forbidden',
  rate_limit: 'rate_limit',
  limit: 'rate_limit',
  upstream_failed: 'upstream',
  upstream_error: 'upstream',
};

/** 把接口错误或 hls.js 错误归类成可展示的标题与提示。 */
export function classifyError(error) {
  let kind = 'unknown';
  if (error && typeof error === 'object') {
    const reason = typeof error.reason === 'string' ? error.reason : '';
    const status = Number(error.status);
    const details = typeof error.details === 'string' ? error.details : '';
    const message = typeof error.message === 'string' ? error.message : '';
    if (REASON_KINDS[reason]) {
      kind = REASON_KINDS[reason];
    } else if (status === 429) {
      kind = 'rate_limit';
    } else if (status === 404) {
      kind = 'not_found';
    } else if (status === 502 || status === 503 || status === 504) {
      kind = 'upstream';
    } else if (/timeout/i.test(details) || /timeout/i.test(message)) {
      kind = 'timeout';
    } else if (/pars|decode|codec|mediaError|bufferAdd/i.test(details)) {
      kind = 'decode';
    } else if (/load|network/i.test(details)) {
      kind = 'network';
    }
  }
  return { kind, ...ERROR_TEXT[kind] };
}
