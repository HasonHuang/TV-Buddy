/** 在线播放页：粘贴地址创建临时预览会话并播放。 */

import { useEffect, useRef, useState } from 'react';

import { copyText } from './api';
import { Icon } from './icons';
import { Card, Loading, PageHead, useToast } from './ui';
import { parseHeaderText } from './player/headers.js';
import { validatePreviewUrl } from './player/preview-target.js';
import { PlayerStage } from './player/PlayerStage';
import {
  createPreviewSession,
  deletePreviewSession,
  errorReason,
  openPreviewWindow,
  type PreviewSession,
} from './player/session';
import { parsePreviewWindow } from './player/preview-window.js';
import { classifyError } from './player/telemetry-core.js';

const RECENT_KEY = 'tv-buddy.online.recent';
const RECENT_LIMIT = 5;

type PlayRequest = {
  key: number;
  url: string;
  headers: Record<string, string>;
};

type SessionError = {
  title: string;
  hint: string;
  detail?: string;
};

type SharedPlay = {
  session: PreviewSession;
  title: string;
};

/** 从哈希读取共享会话，并把协议收窄为播放器支持的两种。 */
function readSharedPlay(): SharedPlay | null {
  const parsed = parsePreviewWindow(window.location.hash, window.location.origin);
  if (!parsed) return null;
  return {
    session: {
      id: parsed.session.id,
      playUrl: parsed.session.playUrl,
      protocol: parsed.session.protocol === 'native' ? 'native' : 'hls',
      expiresAt: parsed.session.expiresAt,
      note: parsed.session.note,
    },
    title: parsed.title,
  };
}

function readRecent(): string[] {
  try {
    const raw = window.localStorage.getItem(RECENT_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((item): item is string => typeof item === 'string' && item.trim() !== '')
      .slice(0, RECENT_LIMIT);
  } catch {
    return [];
  }
}

function writeRecent(items: string[]): void {
  try {
    window.localStorage.setItem(RECENT_KEY, JSON.stringify(items));
  } catch {
    // 存储不可用时只保留当前会话内的最近记录。
  }
}

function recentName(url: string): string {
  try {
    const parsed = new URL(url);
    const parts = parsed.pathname.split('/').filter(Boolean);
    if (parts.length > 0) return decodeURIComponent(parts[parts.length - 1]);
    return parsed.hostname;
  } catch {
    return url;
  }
}

function DelayedPlayLoading() {
  const [visible, setVisible] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setVisible(true), 180);
    return () => window.clearTimeout(timer);
  }, []);
  return (
    <div className="player-surface-wrap">
      <div className={`player-placeholder${visible ? ' player-placeholder-on' : ''}`}>
        {visible ? <Loading compact text="正在创建预览会话…" /> : null}
      </div>
    </div>
  );
}

/** 在线播放页。 */
export function OnlinePlayPage() {
  const { node, ok, err } = useToast();
  const [url, setUrl] = useState('');
  const [headersText, setHeadersText] = useState('');
  const [urlError, setUrlError] = useState('');
  const [recent, setRecent] = useState<string[]>(() => readRecent());
  const [request, setRequest] = useState<PlayRequest | null>(null);
  const [retryNonce, setRetryNonce] = useState(0);
  const [status, setStatus] = useState<'idle' | 'creating' | 'ready' | 'error'>(
    'idle',
  );
  const [session, setSession] = useState<PreviewSession | null>(null);
  const [sessionError, setSessionError] = useState<SessionError | null>(null);
  const [shared, setShared] = useState<SharedPlay | null>(() => readSharedPlay());
  const [sharedReload, setSharedReload] = useState(0);
  const requestSeqRef = useRef(0);
  const inputRef = useRef<HTMLInputElement>(null);
  /** 会话已交给另一个窗口；本页卸载时不再删除。 */
  const transferredRef = useRef(false);

  const parsedHeaders = parseHeaderText(headersText);
  const headersError = headersText.trim() === '' ? '' : parsedHeaders.error;

  useEffect(() => {
    transferredRef.current = false;
    if (!request) {
      setStatus('idle');
      setSession(null);
      setSessionError(null);
      return;
    }
    let active = true;
    let createdId: string | null = null;
    setStatus('creating');
    setSession(null);
    setSessionError(null);
    createPreviewSession({
      kind: 'url',
      url: request.url,
      headers:
        Object.keys(request.headers).length > 0 ? request.headers : undefined,
    })
      .then((next) => {
        if (!active) {
          void deletePreviewSession(next.id);
          return;
        }
        createdId = next.id;
        setSession(next);
        setStatus('ready');
        setRecent((previous) => {
          const nextRecent = [
            request.url,
            ...previous.filter((item) => item !== request.url),
          ].slice(0, RECENT_LIMIT);
          writeRecent(nextRecent);
          return nextRecent;
        });
      })
      .catch((reason: unknown) => {
        if (!active) return;
        const info = errorReason(reason);
        const classified = classifyError({
          status: info.status,
          reason: info.reason,
          message: info.message,
        });
        setSessionError({
          title: classified.title,
          hint: classified.hint,
          detail: info.message,
        });
        setStatus('error');
      });
    return () => {
      active = false;
      if (createdId && !transferredRef.current) {
        void deletePreviewSession(createdId);
      }
    };
  }, [request, retryNonce]);

  useEffect(() => {
    if (!shared) return;
    transferredRef.current = false;
    setSession(shared.session);
    setStatus('ready');
    setSessionError(null);
    return () => {
      if (!transferredRef.current) {
        void deletePreviewSession(shared.session.id);
      }
    };
  }, [shared]);

  const submit = (event: React.FormEvent) => {
    event.preventDefault();
    const message = validatePreviewUrl(url);
    setUrlError(message);
    if (message !== '' || parsedHeaders.error !== '') {
      if (message !== '') inputRef.current?.focus();
      return;
    }
    requestSeqRef.current += 1;
    setSession(null);
    setSessionError(null);
    setStatus('creating');
    setRequest({
      key: requestSeqRef.current,
      url: url.trim(),
      headers: parsedHeaders.headers,
    });
  };

  const stop = () => {
    setRequest(null);
    setSession(null);
    setSessionError(null);
    setStatus('idle');
  };

  const stopShared = () => {
    setShared(null);
    setSession(null);
    setRequest(null);
    setSessionError(null);
    setStatus('idle');
    window.history.replaceState(null, '', '#/play');
  };

  const clearRecent = () => {
    setRecent([]);
    writeRecent([]);
  };

  const copyPlayUrl = async () => {
    const current = shared?.session ?? session;
    if (!current) return;
    if (await copyText(current.playUrl)) ok('播放地址已复制');
    else err('复制失败，请手动选取');
  };

  const openWindow = () => {
    const current = shared?.session ?? session;
    if (!current) return;
    const title = shared?.title || (request ? recentName(request.url) : '在线播放');
    if (openPreviewWindow(current, title)) transferredRef.current = true;
  };

  if (shared) {
    return (
      <div className="online-page">
        <PageHead
          icon="play"
          title={shared.title ? `预览 · ${shared.title}` : '预览播放'}
          sub="临时预览会话，不修改配置。"
        />
        <Card
          className="online-play-card"
          title="播放器"
          note="临时预览，不修改配置"
          actions={
            <>
              <button
                type="button"
                className="chip"
                onClick={openWindow}
                title="在新窗口播放"
              >
                <Icon name="external" size={13} />
                新窗口播放
              </button>
              <button type="button" className="ghost" onClick={stopShared}>
                <Icon name="close" size={14} />
                停止播放
              </button>
            </>
          }
        >
          <PlayerStage
            key={sharedReload}
            session={shared.session}
            title={shared.title || '预览播放'}
            onRetry={() => setSharedReload((value) => value + 1)}
            onCopyUrl={() => void copyPlayUrl()}
          />
        </Card>
        {node}
      </div>
    );
  }

  return (
    <div className="online-page">
      <PageHead
        icon="play"
        title="在线播放"
        sub="粘贴 HLS、DASH、FLV 直播流或直链媒体地址，在浏览器中预览并查看调试信息。"
      />
      <Card className="online-input-card">
        <form className="online-form" onSubmit={submit} noValidate>
          <div className="online-url-row">
            <input
              ref={inputRef}
              className="online-url-input"
              type="text"
              inputMode="url"
              spellCheck={false}
              autoComplete="off"
              placeholder="https://example.com/live.m3u8"
              aria-label="播放地址"
              aria-invalid={urlError !== ''}
              aria-describedby={urlError ? 'online-url-error' : undefined}
              value={url}
              onChange={(event) => {
                setUrl(event.target.value);
                if (urlError !== '') setUrlError('');
              }}
            />
            <button type="submit">
              <Icon name="play" size={14} />
              播放
            </button>
          </div>
          {urlError ? (
            <p id="online-url-error" className="online-field-error" role="alert">
              {urlError}
            </p>
          ) : null}
          {recent.length > 0 ? (
            <div className="online-recent">
              <span className="online-recent-label">最近</span>
              <div className="online-recent-list">
                {recent.map((item) => (
                  <button
                    key={item}
                    type="button"
                    className="chip online-recent-item"
                    title={item}
                    onClick={() => {
                      setUrl(item);
                      setUrlError('');
                    }}
                  >
                    {recentName(item)}
                  </button>
                ))}
              </div>
              <button
                type="button"
                className="chip"
                onClick={clearRecent}
                title="清空最近播放地址"
              >
                清空
              </button>
            </div>
          ) : null}
          <details className="online-headers">
            <summary>请求头（可选，每行一条 Name: Value）</summary>
            <textarea
              className="online-headers-input"
              aria-label="请求头"
              aria-invalid={headersError !== ''}
              spellCheck={false}
              placeholder={'X-Token: abc123\nReferer: https://example.com/'}
              value={headersText}
              onChange={(event) => setHeadersText(event.target.value)}
            />
            {headersError ? (
              <p className="online-field-error" role="alert">
                {headersError}
              </p>
            ) : (
              <p className="hint">仅随本次预览请求发送，不保存到最近记录。</p>
            )}
          </details>
        </form>
      </Card>

      <Card
        className="online-play-card"
        title="播放器"
        note={session ? '临时预览，不修改配置' : undefined}
        actions={
          request ? (
            <>
              <button
                type="button"
                className="chip"
                onClick={openWindow}
                disabled={!session}
                title="在新窗口播放"
              >
                <Icon name="external" size={13} />
                新窗口播放
              </button>
              <button type="button" className="ghost" onClick={stop}>
                <Icon name="close" size={14} />
                停止播放
              </button>
            </>
          ) : undefined
        }
      >
        {!request ? (
          <PlayerStage
            session={null}
            emptyText="输入地址后点击播放"
          />
        ) : null}
        {request && status === 'creating' ? <DelayedPlayLoading /> : null}
        {request && status === 'error' && sessionError ? (
          <div className="player-surface-wrap">
            <div className="player-error" role="alert">
              <div className="player-error-card">
                <div className="player-error-head">
                  <Icon name="activity" size={16} />
                  <strong>{sessionError.title}</strong>
                </div>
                <p className="player-error-hint">{sessionError.hint}</p>
                {sessionError.detail ? (
                  <p className="player-error-detail mono">{sessionError.detail}</p>
                ) : null}
                <div className="player-error-actions">
                  <button
                    type="button"
                    className="chip"
                    onClick={() => setRetryNonce((value) => value + 1)}
                  >
                    <Icon name="refresh" size={13} />
                    重试
                  </button>
                  <button
                    type="button"
                    className="chip"
                    onClick={() => {
                      void copyText(request.url).then((copied) => {
                        if (copied) ok('地址已复制');
                        else err('复制失败，请手动选取');
                      });
                    }}
                  >
                    <Icon name="copy" size={13} />
                    复制地址
                  </button>
                </div>
              </div>
            </div>
          </div>
        ) : null}
        {request && status === 'ready' && session ? (
          <PlayerStage
            session={session}
            title="在线播放"
            onRetry={() => setRetryNonce((value) => value + 1)}
            onCopyUrl={() => void copyPlayUrl()}
          />
        ) : null}
      </Card>
      {node}
    </div>
  );
}
