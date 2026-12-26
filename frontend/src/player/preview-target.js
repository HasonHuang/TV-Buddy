/** 预览目标校验：请求前拦截归档、空地址与非法地址。 */

import { classifyError } from './telemetry-core.js';

function inspectPreviewUrl(raw) {
  const text = typeof raw === 'string' ? raw.trim() : '';
  if (text === '') return { reason: 'missing_url', message: '请输入播放地址' };
  let parsed;
  try {
    parsed = new URL(text);
  } catch {
    return {
      reason: 'invalid_url',
      message: '地址格式不正确，请填写 http:// 或 https:// 开头的完整地址',
    };
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    return { reason: 'unsupported_scheme', message: '只支持 http 或 https 地址' };
  }
  if (parsed.hostname === '') {
    return { reason: 'invalid_url', message: '地址缺少主机名' };
  }
  return { reason: '', message: '' };
}

/** 校验预览地址：仅允许 http/https 且必须有主机名。 */
export function validatePreviewUrl(raw) {
  return inspectPreviewUrl(raw).message;
}

/** 返回预览请求的本地拦截原因；可发起时返回 null。 */
export function previewRequestIssue(request) {
  if (!request || typeof request !== 'object') return null;
  if (request.kind === 'channel' && request.archived === true) {
    return { reason: 'archived', ...classifyError({ reason: 'archived' }) };
  }
  if (request.kind === 'url') {
    const { reason } = inspectPreviewUrl(request.url);
    if (reason !== '') return { reason, ...classifyError({ reason }) };
  }
  return null;
}
