/** 频道预览弹窗：申请临时会话，播放或显示错误卡片。 */

import { useEffect, useRef, useState } from 'react';

import { copyText } from '../api';
import { Icon } from '../icons';
import { Badge, Loading, Modal } from '../ui';
import { PlayerStage } from './PlayerStage';
import type { PreviewRequest } from './PreviewButton';
import {
  createPreviewSession,
  deletePreviewSession,
  errorReason,
  openPreviewWindow,
  type PreviewSession,
  type PreviewTarget,
} from './session';
import { classifyError } from './telemetry-core.js';
import { previewRequestIssue } from './preview-target.js';

type PreviewError = {
  title: string;
  hint: string;
  detail?: string;
};

function targetOf(request: PreviewRequest): PreviewTarget {
  if (request.kind === 'channel') {
    return { kind: 'channel', gid: request.gid, cid: request.cid };
  }
  return { kind: 'url', url: request.url, sourceId: request.sourceId };
}

function DelayedPreviewLoading() {
  const [visible, setVisible] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setVisible(true), 180);
    return () => window.clearTimeout(timer);
  }, []);
  return (
    <div className="player-surface-wrap">
      <div
        className={`player-placeholder${visible ? ' player-placeholder-on' : ''}`}
      >
        {visible ? <Loading compact text="正在创建预览会话…" /> : null}
      </div>
    </div>
  );
}

/** 频道/地址预览弹窗。`request` 为空时不渲染。 */
export function ChannelPreviewModal({
  request,
  onClose,
}: {
  request: PreviewRequest | null;
  onClose: () => void;
}) {
  const [status, setStatus] = useState<'creating' | 'ready' | 'error'>(
    'creating',
  );
  const [session, setSession] = useState<PreviewSession | null>(null);
  const [error, setError] = useState<PreviewError | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);
  const [copied, setCopied] = useState(false);
  /** 会话已交给新窗口；本弹窗卸载时不再删除。 */
  const transferredRef = useRef(false);

  useEffect(() => {
    setCopied(false);
    transferredRef.current = false;
    if (!request) {
      setSession(null);
      setError(null);
      setStatus('creating');
      return;
    }
    const local = previewRequestIssue(request);
    if (local) {
      setSession(null);
      setError({ title: local.title, hint: local.hint });
      setStatus('error');
      return;
    }
    let active = true;
    let createdId: string | null = null;
    setSession(null);
    setError(null);
    setStatus('creating');
    createPreviewSession(targetOf(request))
      .then((next) => {
        if (!active) {
          void deletePreviewSession(next.id);
          return;
        }
        createdId = next.id;
        setSession(next);
        setStatus('ready');
      })
      .catch((reason: unknown) => {
        if (!active) return;
        const info = errorReason(reason);
        const classified = classifyError({
          status: info.status,
          reason: info.reason,
          message: info.message,
        });
        setError({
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
  }, [request, reloadNonce]);

  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1500);
    return () => window.clearTimeout(timer);
  }, [copied]);

  if (!request) return null;

  const reload = () => setReloadNonce((value) => value + 1);
  const openWindow = () => {
    if (!session) return;
    if (openPreviewWindow(session, request.name)) {
      transferredRef.current = true;
    }
  };
  const copyPlayUrl = async () => {
    if (!session) return;
    if (await copyText(session.playUrl)) setCopied(true);
  };

  const headMeta =
    request.kind === 'channel' ? (
      <>
        <span className="mono">
          [{request.gid}/{request.cid}]
        </span>
        {request.groupName ? (
          <span className="muted">{request.groupName}</span>
        ) : null}
      </>
    ) : request.sourceName ? (
      <span className="muted">来源：{request.sourceName}</span>
    ) : (
      <span className="muted">URL 预览</span>
    );

  const modeBadge =
    request.kind === 'channel' && request.mode ? (
      <Badge tone="muted">{request.mode.toUpperCase()}</Badge>
    ) : null;

  return (
    <Modal
      title={`预览 · ${request.name}`}
      onClose={onClose}
      className="preview-modal"
      hideFooter
      headMeta={headMeta}
      actions={
        <>
          {modeBadge}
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
          <button
            type="button"
            className="chip"
            onClick={() => void copyPlayUrl()}
            disabled={!session}
            title="复制播放地址"
          >
            <Icon name="copy" size={13} />
            {copied ? '已复制' : '复制地址'}
          </button>
          <button
            type="button"
            className="chip"
            onClick={reload}
            disabled={status === 'creating'}
            title="重新加载预览"
          >
            <Icon name="refresh" size={13} />
            重新加载
          </button>
        </>
      }
    >
      {status === 'creating' ? <DelayedPreviewLoading /> : null}
      {status === 'ready' && session ? (
        <PlayerStage
          session={session}
          title={request.name}
          onRetry={reload}
          onCopyUrl={() => void copyPlayUrl()}
          compact
        />
      ) : null}
      {status === 'error' && error ? (
        <div className="player-surface-wrap">
          <div className="player-error" role="alert">
            <div className="player-error-card">
              <div className="player-error-head">
                <Icon name="activity" size={16} />
                <strong>{error.title}</strong>
              </div>
              <p className="player-error-hint">{error.hint}</p>
              {error.detail ? (
                <p className="player-error-detail mono">{error.detail}</p>
              ) : null}
              <div className="player-error-actions">
                <button type="button" className="chip" onClick={reload}>
                  <Icon name="refresh" size={13} />
                  重试
                </button>
                {request.kind === 'url' && request.url.trim() !== '' ? (
                  <button
                    type="button"
                    className="chip"
                    onClick={() => void copyText(request.url)}
                  >
                    <Icon name="copy" size={13} />
                    复制地址
                  </button>
                ) : null}
                <button type="button" className="chip" onClick={onClose}>
                  关闭
                </button>
              </div>
            </div>
          </div>
        </div>
      ) : null}
    </Modal>
  );
}
