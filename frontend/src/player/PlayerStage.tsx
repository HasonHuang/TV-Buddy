/** 播放舞台：懒加载播放器、状态条、错误卡片与调试面板。 */

import {
  Component,
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useState,
  type ReactNode,
} from 'react';

import { copyText } from '../api';
import { Icon } from '../icons';
import { Loading } from '../ui';
import { classifyError, formatDuration } from './telemetry-core.js';
import { DebugPanel } from './DebugPanel';
import type { PreviewSession } from './session';
import type { HlsJsAdapter } from '@videojs/react/media/hlsjs-video';
import { usePlayerTelemetry } from './telemetry';

const PlayerSurface = lazy(() => import('./PlayerSurface'));

class PlayerSurfaceBoundary extends Component<
  { onError: (message: string) => void; children: ReactNode },
  { failed: boolean }
> {
  state = { failed: false };

  static getDerivedStateFromError() {
    return { failed: true };
  }

  componentDidCatch(error: unknown) {
    const detail = error instanceof Error ? error.message : '';
    this.props.onError(
      detail ? `播放器模块加载失败：${detail}` : '播放器模块加载失败',
    );
  }

  render() {
    return this.state.failed ? null : this.props.children;
  }
}

export type PlayerStageProps = {
  session: PreviewSession | null;
  title?: string;
  meta?: ReactNode;
  onRetry?: () => void;
  onCopyUrl?: () => void;
  className?: string;
  emptyText?: string;
  compact?: boolean;
};

function DelayedLoading({ text }: { text: string }) {
  const [visible, setVisible] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setVisible(true), 180);
    return () => window.clearTimeout(timer);
  }, []);
  if (!visible) return <div className="player-placeholder" aria-hidden="true" />;
  return (
    <div className="player-placeholder player-placeholder-on">
      <Loading compact text={text} />
    </div>
  );
}

function formatBitrate(kbps: number): string {
  if (!Number.isFinite(kbps) || kbps <= 0) return '—';
  if (kbps >= 1000) return `${(kbps / 1000).toFixed(2)} Mbps`;
  return `${Math.round(kbps)} kbps`;
}

const STATE_LABEL: Record<string, string> = {
  idle: '等待播放',
  playing: '播放中',
  buffering: '缓冲中',
  paused: '暂停',
  error: '错误',
};

function StatusStrip({
  snapshot,
}: {
  snapshot: ReturnType<typeof usePlayerTelemetry>['snapshot'];
}) {
  const lastMetric = snapshot.isLive
    ? `延迟 ${snapshot.latencySecs.toFixed(1)}s`
    : `${formatDuration(snapshot.currentTimeSecs)} / ${formatDuration(
        snapshot.durationSecs,
      )}`;
  return (
    <div className="player-status" aria-label="播放状态">
      <span className={`player-status-item player-status-state state-${snapshot.state}`}>
        <span className="player-status-dot" aria-hidden="true" />
        {STATE_LABEL[snapshot.state] ?? snapshot.state}
      </span>
      <span className="player-status-item">
        <span className="player-status-label">分辨率</span>
        <span className="player-status-value mono">{snapshot.resolution}</span>
      </span>
      <span className="player-status-item">
        <span className="player-status-label">码率</span>
        <span className="player-status-value mono">
          {formatBitrate(snapshot.bitrateKbps)}
        </span>
      </span>
      <span className="player-status-item">
        <span className="player-status-label">缓冲</span>
        <span className="player-status-value mono">
          {snapshot.bufferSecs.toFixed(1)}s
        </span>
      </span>
      <span className="player-status-item">
        <span className="player-status-label">丢帧</span>
        <span className="player-status-value mono">{snapshot.droppedFrames}</span>
      </span>
      <span className="player-status-item">
        <span className="player-status-label">
          {snapshot.isLive ? '延迟' : '时长'}
        </span>
        <span className="player-status-value mono">{lastMetric}</span>
      </span>
    </div>
  );
}

function StageBody({
  session,
  onRetry,
  onCopyUrl,
  compact,
}: {
  session: PreviewSession;
  onRetry?: () => void;
  onCopyUrl?: () => void;
  compact: boolean;
}) {
  const [adapter, setAdapter] = useState<HlsJsAdapter | null>(null);
  const [video, setVideo] = useState<HTMLVideoElement | null>(null);
  const [playbackError, setPlaybackError] = useState<string | null>(null);

  const onAdapter = useCallback((next: HlsJsAdapter | null) => {
    setAdapter(next);
  }, []);
  const onVideo = useCallback((next: HTMLVideoElement | null) => {
    setVideo(next);
  }, []);
  const onSurfaceError = useCallback((message: string) => {
    setPlaybackError(message);
  }, []);

  const telemetry = usePlayerTelemetry(adapter, video, session.protocol);
  const {
    snapshot,
    levels,
    network,
    logs,
    manifests,
    clearNetwork,
    clearLogs,
    copyLogText,
    selectLevel,
  } = telemetry;

  const lastErrorLog = [...logs]
    .reverse()
    .find((entry) => entry.level === 'error')?.text;
  const failure =
    playbackError ??
    (snapshot.state === 'error' ? lastErrorLog ?? '播放失败' : null);
  const classified = failure
    ? classifyError({ message: failure, details: failure })
    : null;

  return (
    <>
      <div
        className={`player-surface-wrap${snapshot.isLive ? ' is-live' : ''}`}
      >
        <PlayerSurfaceBoundary onError={onSurfaceError}>
          <Suspense fallback={<DelayedLoading text="加载播放器…" />}>
            <PlayerSurface
              playUrl={session.playUrl}
              protocol={session.protocol}
              onAdapter={onAdapter}
              onVideo={onVideo}
              onError={onSurfaceError}
            />
          </Suspense>
        </PlayerSurfaceBoundary>
        {failure && classified ? (
          <div className="player-error" role="alert">
            <div className="player-error-card">
              <div className="player-error-head">
                <Icon name="play" size={16} />
                <strong>{classified.title}</strong>
              </div>
              <p className="player-error-hint">{classified.hint}</p>
              <div className="player-error-actions">
                {onRetry ? (
                  <button type="button" className="chip" onClick={onRetry}>
                    <Icon name="refresh" size={13} />
                    重试
                  </button>
                ) : null}
                {onCopyUrl ? (
                  <button type="button" className="chip" onClick={onCopyUrl}>
                    <Icon name="copy" size={13} />
                    复制地址
                  </button>
                ) : null}
                <button
                  type="button"
                  className="chip"
                  onClick={() => {
                    void copyText(copyLogText());
                  }}
                  disabled={logs.length === 0}
                >
                  <Icon name="copy" size={13} />
                  复制日志
                </button>
              </div>
            </div>
          </div>
        ) : null}
      </div>
      <StatusStrip snapshot={snapshot} />
      <DebugPanel
        snapshot={snapshot}
        levels={levels}
        network={network}
        logs={logs}
        manifests={manifests}
        protocol={session.protocol}
        onSelectLevel={selectLevel}
        onClearNetwork={clearNetwork}
        onClearLogs={clearLogs}
        copyLogText={copyLogText}
        compact={compact}
      />
    </>
  );
}

/** 播放舞台。`session` 为空时显示中性空状态。 */
export function PlayerStage({
  session,
  title,
  meta,
  onRetry,
  onCopyUrl,
  className = '',
  emptyText = '粘贴地址开始播放',
  compact = false,
}: PlayerStageProps) {
  const label = title ? `${title} 播放器` : '播放器';
  return (
    <section
      className={`player-stage${className ? ` ${className}` : ''}`}
      aria-label={label}
    >
      {meta ? <div className="player-stage-meta">{meta}</div> : null}
      {session ? (
        <StageBody
          key={session.id}
          session={session}
          onRetry={onRetry}
          onCopyUrl={onCopyUrl}
          compact={compact}
        />
      ) : (
        <>
          <div className="player-surface-wrap">
            <div className="player-empty">
              <Icon name="tv" size={26} />
              <p>{emptyText}</p>
              <span>支持 HLS（.m3u8）、DASH（.mpd）、FLV 直播流与直链媒体</span>
            </div>
          </div>
        </>
      )}
    </section>
  );
}
