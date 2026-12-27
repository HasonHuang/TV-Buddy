/** 临时预览会话接口。 */

import { ApiError, api } from '../api';
import { buildPreviewTabUrl } from './preview-tab.js';

export type PreviewTarget =
  | { kind: 'channel'; gid: string; cid: string }
  | {
      kind: 'url';
      url: string;
      sourceId?: string;
      headers?: Record<string, string>;
    };

export type PreviewSession = {
  id: string;
  playUrl: string;
  protocol: 'hls' | 'native';
  expiresAt: number;
  note: string;
};

/** 把界面目标转换为接口请求体，去掉空字段。 */
export function toSessionPayload(target: PreviewTarget): Record<string, unknown> {
  if (target.kind === 'channel') {
    return { type: 'channel', gid: target.gid, cid: target.cid };
  }
  const payload: Record<string, unknown> = {
    type: 'url',
    url: target.url.trim(),
  };
  if (target.sourceId && target.sourceId.trim() !== '') {
    payload.source_id = target.sourceId.trim();
  }
  if (target.headers) {
    const headers: Record<string, string> = {};
    for (const [name, value] of Object.entries(target.headers)) {
      const key = name.trim();
      const trimmed = value.trim();
      if (key !== '' && trimmed !== '') headers[key] = trimmed;
    }
    if (Object.keys(headers).length > 0) payload.headers = headers;
  }
  return payload;
}

type SessionResponse = {
  id: string;
  play_url: string;
  protocol: 'hls' | 'native';
  expires_at: number;
  note: string;
};

/** 创建临时预览会话。 */
export async function createPreviewSession(
  target: PreviewTarget,
): Promise<PreviewSession> {
  const raw = await api<SessionResponse>('POST', '/play/session', {
    target: toSessionPayload(target),
  });
  return {
    id: raw.id,
    playUrl: raw.play_url,
    protocol: raw.protocol,
    expiresAt: raw.expires_at,
    note: raw.note,
  };
}

/** 删除临时预览会话；关闭或卸载时忽略失败。 */
export async function deletePreviewSession(id: string): Promise<void> {
  try {
    await api('DELETE', `/play/session/${encodeURIComponent(id)}`);
  } catch {
    // 会话可能已过期或已删除。
  }
}

/** 在新标签页打开同一预览会话。弹窗被拦截时返回 `false`。 */
export function openPreviewTab(session: PreviewSession, title?: string): boolean {
  const url = buildPreviewTabUrl(session, title, window.location.href);
  const opened = window.open(url, '_blank');
  if (!opened) return false;
  opened.opener = null;
  return true;
}

/** 提取错误的 HTTP 状态、原因与文案。 */
export function errorReason(error: unknown): {
  status?: number;
  reason?: string;
  message: string;
} {
  if (error instanceof ApiError) {
    const reason = error.reason || error.code || undefined;
    return { status: error.status, reason, message: error.message };
  }
  if (error && typeof error === 'object') {
    const record = error as Record<string, unknown>;
    const status =
      typeof record.status === 'number' && Number.isFinite(record.status)
        ? record.status
        : undefined;
    const rawReason =
      typeof record.reason === 'string'
        ? record.reason
        : typeof record.code === 'string'
          ? record.code
          : '';
    const message =
      typeof record.message === 'string' && record.message !== ''
        ? record.message
        : typeof record.error === 'string' && record.error !== ''
          ? record.error
          : '请求失败';
    return {
      status,
      reason: rawReason || undefined,
      message,
    };
  }
  if (typeof error === 'string' && error !== '') {
    return { message: error };
  }
  return { message: '请求失败' };
}
