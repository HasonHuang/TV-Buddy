/** 预览新窗口地址的生成与解析。纯函数，便于测试。 */

const SESSION_ID = /^[0-9a-f]{32}$/;
const SESSION_NOTE = '临时预览，不修改配置';

/** 生成新窗口播放地址：复用同一个预览会话与面板哈希路由。 */
export function buildPreviewWindowUrl(session, title, currentHref) {
  const params = new URLSearchParams();
  params.set('session', session.id);
  params.set('play_url', session.playUrl);
  params.set('protocol', session.protocol);
  params.set('expires_at', String(session.expiresAt ?? 0));
  if (typeof title === 'string' && title.trim() !== '') {
    params.set('title', title.trim());
  }
  const url = new URL(currentHref);
  url.hash = `/play?${params.toString()}`;
  return url.toString();
}

/**
 * 从面板哈希读取共享预览会话。
 *
 * 只接受 32 位小写十六进制会话号与同源预览地址。无效返回 `null`。
 */
export function parsePreviewWindow(hash, origin) {
  const text = typeof hash === 'string' ? hash : '';
  const queryStart = text.indexOf('?');
  if (!text.startsWith('#/play') || queryStart < 0) return null;
  const params = new URLSearchParams(text.slice(queryStart + 1));
  const id = params.get('session') ?? '';
  const playUrl = params.get('play_url') ?? '';
  const protocol = params.get('protocol') ?? '';
  if (!SESSION_ID.test(id)) return null;
  if (protocol !== 'hls' && protocol !== 'native') return null;
  let parsed;
  try {
    parsed = new URL(playUrl, origin);
  } catch {
    return null;
  }
  if (parsed.origin !== origin) return null;
  if (!parsed.pathname.includes(`/api/preview/${id}`)) return null;
  const expiresAt = Number(params.get('expires_at'));
  const title = (params.get('title') ?? '').trim().slice(0, 200);
  return {
    session: {
      id,
      playUrl: parsed.toString(),
      protocol,
      expiresAt: Number.isFinite(expiresAt) ? expiresAt : 0,
      note: SESSION_NOTE,
    },
    title,
  };
}
