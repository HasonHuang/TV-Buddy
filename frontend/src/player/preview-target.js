/** 预览目标校验：请求前拦截归档、空地址与非法地址。 */

import { classifyError } from './telemetry-core.js';

/** 校验预览地址：仅允许 http/https 且必须有主机名。 */
export function validatePreviewUrl(raw) {
  const text = typeof raw === 'string' ? raw.trim() : '';
  if (text === '') return '请输入播放地址';
  let parsed;
  try {
    parsed = new URL(text);
  } catch {
    return '地址格式不正确，请填写 http:// 或 https:// 开头的完整地址';
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    return '只支持 http 或 https 地址';
  }
  if (parsed.hostname === '') return '地址缺少主机名';
  return '';
}

/** 返回预览请求的本地拦截原因；可发起时返回 null。 */
export function previewRequestIssue(request) {
  if (!request || typeof request !== 'object') return null;
  if (request.kind === 'channel' && request.archived === true) {
    return { reason: 'archived', ...classifyError({ reason: 'archived' }) };
  }
  if (request.kind === 'url') {
    const text = typeof request.url === 'string' ? request.url.trim() : '';
    const error = validatePreviewUrl(text);
    if (error !== '') {
      const reason = text === '' ? 'missing_url' : 'invalid_url';
      return { reason, ...classifyError({ reason }) };
    }
  }
  return null;
}
