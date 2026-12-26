/** Video.js 10 播放器壳，由 PlayerStage 动态导入。 */

import '@videojs/react/video/neutral-skin.css';

import { useCallback, useEffect, useMemo, useState } from 'react';
import type { HlsJsAdapter } from '@videojs/react/media/hlsjs-video';
import { HlsJsVideo } from '@videojs/react/media/hlsjs-video';
import {
  NeutralVideoSkin,
  Video,
  VideoPlayer,
  usePlayer,
} from '@videojs/react/video';

export type PlayerSurfaceProps = {
  playUrl: string;
  protocol: 'hls' | 'native';
  onAdapter: (adapter: HlsJsAdapter | null) => void;
  onVideo: (video: HTMLVideoElement | null) => void;
  onError: (message: string) => void;
};

function PlaybackErrorReporter({
  onError,
}: {
  onError: (message: string) => void;
}) {
  const error = usePlayer((state) => state.error) as
    | { code?: number; message?: string }
    | null
    | undefined;
  useEffect(() => {
    if (!error) return;
    const message =
      typeof error.message === 'string' && error.message !== ''
        ? error.message
        : `播放器错误（代码 ${error.code ?? '未知'}）`;
    onError(message);
  }, [error, onError]);
  return null;
}

/** Video.js 10 播放器。默认导出供 React.lazy 使用。 */
export default function PlayerSurface({
  playUrl,
  protocol,
  onAdapter,
  onVideo,
  onError,
}: PlayerSurfaceProps) {
  const [armed, setArmed] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setArmed(true), 100);
    return () => window.clearTimeout(timer);
  }, []);

  const hlsSource = useMemo(
    () => ({
      src: playUrl,
      type: 'application/vnd.apple.mpegurl' as const,
      preferPlayback: 'mse' as const,
      engine: {
        hlsJs: {
          enableWorker: true,
          maxBufferLength: 30,
          backBufferLength: 15,
        },
      },
    }),
    [playUrl],
  );

  const videoRef = useCallback(
    (node: HTMLVideoElement | null) => {
      onVideo(node);
    },
    [onVideo],
  );

  const mediaRef = useCallback(
    (media: HlsJsAdapter | null) => {
      onAdapter(media);
    },
    [onAdapter],
  );

  useEffect(() => {
    if (protocol === 'native') onAdapter(null);
  }, [protocol, onAdapter]);

  useEffect(
    () => () => {
      onAdapter(null);
      onVideo(null);
    },
    [onAdapter, onVideo],
  );

  return (
    <div className="player-surface">
      <VideoPlayer>
        <NeutralVideoSkin className="player-skin">
          {protocol === 'hls' ? (
            <HlsJsVideo
              source={armed ? hlsSource : null}
              autoPlay
              playsInline
              preload="auto"
              ref={videoRef}
              mediaRef={mediaRef}
            />
          ) : (
            <Video
              src={playUrl}
              autoPlay
              playsInline
              preload="auto"
              ref={videoRef}
            />
          )}
        </NeutralVideoSkin>
        <PlaybackErrorReporter onError={onError} />
      </VideoPlayer>
    </div>
  );
}
