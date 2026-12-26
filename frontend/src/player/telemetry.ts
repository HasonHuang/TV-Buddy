/** hls.js 与原生视频元素的遥测采集。 */

import { useCallback, useEffect, useRef, useState } from 'react';
import type { HlsJsAdapter } from '@videojs/react/media/hlsjs-video';

import {
  classifyError,
  pushCapped,
  redactPlayUrl,
} from './telemetry-core.js';

export type TelemetrySnapshot = {
  state: 'idle' | 'playing' | 'buffering' | 'paused' | 'error';
  resolution: string;
  bitrateKbps: number;
  bandwidthKbps: number;
  bufferSecs: number;
  droppedFrames: number;
  totalFrames: number;
  latencySecs: number;
  engine: string;
  manifestKind: 'master' | 'media' | '';
  levelIndex: number;
  autoLevel: boolean;
  isLive: boolean;
  currentTimeSecs: number;
  durationSecs: number;
  startupMs: number;
  requests: number;
  failedRequests: number;
  bytes: number;
};

export type LevelInfo = {
  index: number;
  width?: number;
  height?: number;
  bitrate?: number;
  codecs?: string;
  frameRate?: number;
};

export type NetworkEntry = {
  id: number;
  time: number;
  kind: string;
  status: number;
  url: string;
  durationMs: number;
  bytes: number;
  sn?: number;
  level?: number;
  warn: boolean;
  error?: string;
};

export type LogEntry = {
  id: number;
  time: number;
  level: 'info' | 'warn' | 'error';
  text: string;
};

export type ManifestInfo = {
  kind: 'master' | 'media';
  text: string;
  url: string;
};

export type TelemetryState = {
  snapshot: TelemetrySnapshot;
  levels: LevelInfo[];
  network: NetworkEntry[];
  logs: LogEntry[];
  manifests: ManifestInfo[];
  clearNetwork: () => void;
  clearLogs: () => void;
  copyLogText: () => string;
  selectLevel: (index: number | null) => void;
};

const MAX_NETWORK = 200;
const MAX_LOGS = 500;
const MAX_MANIFESTS = 6;
const MAX_LEVELS = 64;
const MAX_MANIFEST_TEXT = 128 * 1024;

const EVENTS = {
  manifestLoaded: 'hlsManifestLoaded',
  levelLoaded: 'hlsLevelLoaded',
  audioTrackLoaded: 'hlsAudioTrackLoaded',
  subtitleTrackLoaded: 'hlsSubtitleTrackLoaded',
  levelSwitched: 'hlsLevelSwitched',
  fragLoading: 'hlsFragLoading',
  fragLoaded: 'hlsFragLoaded',
  fragLoadError: 'hlsFragLoadError',
  keyLoading: 'hlsKeyLoading',
  keyLoaded: 'hlsKeyLoaded',
  error: 'hlsError',
};

type EngineLike = {
  on?: (event: string, listener: (event: string, data: unknown) => void) => void;
  off?: (event: string, listener: (event: string, data: unknown) => void) => void;
  levels?: unknown[];
  currentLevel?: number;
  autoLevelEnabled?: boolean;
  bandwidthEstimate?: number;
  latency?: number;
};

type Accum = {
  requests: number;
  failedRequests: number;
  bytes: number;
  levelIndex: number;
  autoLevel: boolean;
  manifestKind: 'master' | 'media' | '';
  live: boolean;
  startupMs: number;
  fatal: boolean;
};

function emptySnapshot(protocol: 'hls' | 'native'): TelemetrySnapshot {
  return {
    state: 'idle',
    resolution: '—',
    bitrateKbps: 0,
    bandwidthKbps: 0,
    bufferSecs: 0,
    droppedFrames: 0,
    totalFrames: 0,
    latencySecs: 0,
    engine: protocol === 'native' ? 'native' : '—',
    manifestKind: '',
    levelIndex: -1,
    autoLevel: false,
    isLive: false,
    currentTimeSecs: 0,
    durationSecs: 0,
    startupMs: 0,
    requests: 0,
    failedRequests: 0,
    bytes: 0,
  };
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return value && typeof value === 'object'
    ? (value as Record<string, unknown>)
    : null;
}

function asString(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function asNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined;
}

function responseText(networkDetails: unknown): string {
  const record = asRecord(networkDetails);
  if (!record) return '';
  const text = asString(record.responseText);
  return text.length > MAX_MANIFEST_TEXT ? text.slice(0, MAX_MANIFEST_TEXT) : text;
}

function responseStatus(networkDetails: unknown): number {
  const record = asRecord(networkDetails);
  if (!record) return 0;
  const status = asNumber(record.status);
  if (status !== undefined) return status;
  const code = asNumber(record.code);
  return code ?? 0;
}

function statsDurationMs(stats: unknown): number {
  const loading = asRecord(asRecord(stats)?.loading);
  const start = asNumber(loading?.start);
  const end = asNumber(loading?.end) ?? asNumber(loading?.first);
  if (start === undefined || end === undefined) return 0;
  return round1(Math.max(0, end - start));
}

function statsLoadedBytes(stats: unknown, fallback: number): number {
  const loaded = asNumber(asRecord(stats)?.loaded);
  return loaded !== undefined && loaded > 0 ? loaded : fallback;
}

function keyUriOf(value: Record<string, unknown>): string {
  const frag = asRecord(value.frag) ?? {};
  const fromFrag = asString(asRecord(frag.decryptdata)?.uri);
  if (fromFrag !== '') return fromFrag;
  const keyInfo = asRecord(value.keyInfo) ?? {};
  return asString(asRecord(keyInfo.decryptdata)?.uri);
}

function playlistUrlOf(value: Record<string, unknown>): string {
  const details = asRecord(value.details);
  const track = asRecord(value.track);
  const context = asRecord(value.context);
  return (
    asString(details?.url) ||
    asString(track?.url) ||
    asString(context?.url) ||
    ''
  );
}

function manifestKindOf(text: string): 'master' | 'media' {
  return text.includes('#EXT-X-STREAM-INF') ? 'master' : 'media';
}

function toLevelInfo(level: unknown, index: number): LevelInfo {
  const record = asRecord(level) ?? {};
  const info: LevelInfo = { index };
  const width = asNumber(record.width);
  const height = asNumber(record.height);
  const bitrate = asNumber(record.bitrate);
  const frameRate = asNumber(record.frameRate);
  const codecs = asString(record.codecs) || asString(record.codecSet);
  if (width !== undefined && width > 0) info.width = width;
  if (height !== undefined && height > 0) info.height = height;
  if (bitrate !== undefined && bitrate > 0) info.bitrate = bitrate;
  if (frameRate !== undefined && frameRate > 0) info.frameRate = frameRate;
  if (codecs !== '') info.codecs = codecs;
  return info;
}

function levelsOf(engine: EngineLike): LevelInfo[] {
  const levels: LevelInfo[] = [];
  const raw = Array.isArray(engine.levels) ? engine.levels : [];
  for (let index = 0; index < raw.length && index < MAX_LEVELS; index += 1) {
    pushCapped(levels, toLevelInfo(raw[index], index), MAX_LEVELS);
  }
  return levels;
}

function bufferedAhead(video: HTMLVideoElement): number {
  const ranges = video.buffered;
  const current = video.currentTime;
  for (let index = 0; index < ranges.length; index += 1) {
    const start = ranges.start(index);
    const end = ranges.end(index);
    if (current >= start && current <= end) {
      return Math.max(0, end - current);
    }
  }
  return 0;
}

function round1(value: number): number {
  return Math.round(value * 10) / 10;
}

function formatClock(time: number): string {
  const date = new Date(time);
  const pad = (value: number, width = 2) => String(value).padStart(width, '0');
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}.${pad(
    date.getMilliseconds(),
    3,
  )}`;
}

/** 采集 hls.js 与视频元素状态，供调试面板展示。 */
export function usePlayerTelemetry(
  adapter: HlsJsAdapter | null,
  video: HTMLVideoElement | null,
  protocol: 'hls' | 'native',
): TelemetryState {
  const [snapshot, setSnapshot] = useState<TelemetrySnapshot>(() =>
    emptySnapshot(protocol),
  );
  const [levels, setLevels] = useState<LevelInfo[]>([]);
  const [network, setNetwork] = useState<NetworkEntry[]>([]);
  const [logs, setLogs] = useState<LogEntry[]>([]);
  const [manifests, setManifests] = useState<ManifestInfo[]>([]);

  const accumRef = useRef<Accum>({
    requests: 0,
    failedRequests: 0,
    bytes: 0,
    levelIndex: -1,
    autoLevel: false,
    manifestKind: '',
    live: false,
    startupMs: 0,
    fatal: false,
  });
  const nextIdRef = useRef(1);
  const mountedAtRef = useRef(0);
  const loadingRef = useRef(new Map<string, { at: number; sn?: number; level?: number }>());

  const nextId = useCallback(() => {
    const id = nextIdRef.current;
    nextIdRef.current += 1;
    return id;
  }, []);

  const addLog = useCallback(
    (level: LogEntry['level'], text: string) => {
      const entry: LogEntry = {
        id: nextId(),
        time: Date.now(),
        level,
        text: redactPlayUrl(text),
      };
      setLogs((previous) => {
        const next = [...previous];
        pushCapped(next, entry, MAX_LOGS);
        return next;
      });
    },
    [nextId],
  );

  const addNetwork = useCallback(
    (entry: Omit<NetworkEntry, 'id' | 'time' | 'url'> & { url: string }) => {
      const item: NetworkEntry = {
        ...entry,
        id: nextId(),
        time: Date.now(),
        url: redactPlayUrl(entry.url),
      };
      setNetwork((previous) => {
        const next = [...previous];
        pushCapped(next, item, MAX_NETWORK);
        return next;
      });
    },
    [nextId],
  );

  const pushManifest = useCallback((info: ManifestInfo) => {
    const safe: ManifestInfo = {
      kind: info.kind,
      text: info.text,
      url: redactPlayUrl(info.url),
    };
    setManifests((previous) => {
      const next = [...previous];
      const last = next[next.length - 1];
      if (last && last.kind === safe.kind && last.url === safe.url) {
        next[next.length - 1] = safe;
        return next;
      }
      pushCapped(next, safe, MAX_MANIFESTS);
      return next;
    });
  }, []);

  useEffect(() => {
    setSnapshot(emptySnapshot(protocol));
    setLevels([]);
    setNetwork([]);
    setLogs([]);
    setManifests([]);
    accumRef.current = {
      requests: 0,
      failedRequests: 0,
      bytes: 0,
      levelIndex: -1,
      autoLevel: false,
      manifestKind: '',
      live: false,
      startupMs: 0,
      fatal: false,
    };
    loadingRef.current.clear();
    mountedAtRef.current = performance.now();
  }, [protocol]);

  useEffect(() => {
    if (protocol !== 'hls' || !adapter) return;
    let active = true;
    let engine: EngineLike | null = null;
    let listeners: Array<[string, (event: string, data: unknown) => void]> = [];

    const detach = () => {
      if (engine && typeof engine.off === 'function') {
        for (const [event, listener] of listeners) {
          engine.off(event, listener);
        }
      }
      listeners = [];
      engine = null;
    };

    const attach = (next: EngineLike) => {
      const record = (data: unknown) => {
        const value = asRecord(data);
        return value ?? {};
      };

      const onManifestLoaded = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const text = responseText(value.networkDetails);
        const url = asString(value.url);
        const kind = manifestKindOf(text);
        accumRef.current.manifestKind = kind;
        accumRef.current.fatal = false;
        if (kind === 'media') {
          accumRef.current.live = !text.includes('#EXT-X-ENDLIST');
        }
        pushManifest({ kind, text, url });
        const status = responseStatus(value.networkDetails) || 200;
        const bytes = statsLoadedBytes(value.stats, text.length);
        accumRef.current.requests += 1;
        accumRef.current.bytes += bytes;
        if (url !== '') {
          addNetwork({
            kind: 'manifest',
            status,
            url,
            durationMs: statsDurationMs(value.stats),
            bytes,
            warn: false,
          });
        }
        setLevels(levelsOf(engine ?? next));
        addLog('info', `清单已加载（${kind === 'master' ? '主清单' : '媒体清单'}）`);
      };

      const onLevelLoaded = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const text = responseText(value.networkDetails);
        const details = asRecord(value.details);
        const url = asString(details?.url);
        if (text !== '') {
          if (accumRef.current.manifestKind === '') {
            accumRef.current.manifestKind = 'media';
          }
          accumRef.current.live = !text.includes('#EXT-X-ENDLIST');
          pushManifest({ kind: 'media', text, url });
        }
        const status = responseStatus(value.networkDetails) || 200;
        const bytes = statsLoadedBytes(value.stats, text.length);
        accumRef.current.requests += 1;
        accumRef.current.bytes += bytes;
        if (url !== '') {
          addNetwork({
            kind: 'level',
            status,
            url,
            durationMs: statsDurationMs(value.stats),
            bytes,
            warn: false,
          });
        }
        setLevels(levelsOf(engine ?? next));
        const level = asNumber(value.level);
        if (level !== undefined && level >= 0) {
          accumRef.current.levelIndex = level;
        }
      };

      const onTrackLoaded = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const text = responseText(value.networkDetails);
        const url = playlistUrlOf(value);
        if (url === '') return;
        const status = responseStatus(value.networkDetails) || 200;
        const bytes = statsLoadedBytes(value.stats, text.length);
        accumRef.current.requests += 1;
        accumRef.current.bytes += bytes;
        addNetwork({
          kind: 'level',
          status,
          url,
          durationMs: statsDurationMs(value.stats),
          bytes,
          warn: false,
        });
      };

      const onLevelSwitched = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const level = asNumber(value.level);
        if (level !== undefined) {
          accumRef.current.levelIndex = level;
          addLog('info', `档位切换到 #${level}`);
        }
      };

      const fragKey = (value: Record<string, unknown>) => {
        const frag = asRecord(value.frag) ?? {};
        const url = asString(frag.url);
        const rawSn = frag.sn;
        const isInit = rawSn === 'initSegment';
        const sn = asNumber(rawSn);
        return {
          kind: isInit ? 'init' : 'frag',
          key: url || `sn-${rawSn ?? 'unknown'}`,
          sn,
          level: asNumber(frag.level),
        };
      };

      const onFragLoading = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const { key, sn, level } = fragKey(value);
        loadingRef.current.set(key, { at: performance.now(), sn, level });
        accumRef.current.requests += 1;
      };

      const onFragLoaded = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const frag = asRecord(value.frag) ?? {};
        const url = asString(frag.url);
        const { kind, key, sn, level } = fragKey(value);
        const loading = loadingRef.current.get(key);
        loadingRef.current.delete(key);
        const durationMs = loading
          ? Math.max(0, performance.now() - loading.at)
          : 0;
        const payload = value.payload;
        const payloadBytes =
          payload && typeof payload === 'object' && 'byteLength' in payload
            ? asNumber((payload as { byteLength?: unknown }).byteLength) ?? 0
            : 0;
        const loaded = asNumber(frag.loaded) ?? 0;
        const bytes = loaded > 0 ? loaded : payloadBytes;
        accumRef.current.bytes += bytes;
        addNetwork({
          kind,
          status: 200,
          url,
          durationMs: round1(durationMs),
          bytes,
          sn,
          level,
          warn: false,
        });
      };

      const onFragLoadError = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const frag = asRecord(value.frag) ?? {};
        const url = asString(frag.url);
        const { kind, key, sn, level } = fragKey(value);
        const loading = loadingRef.current.get(key);
        loadingRef.current.delete(key);
        const durationMs = loading
          ? Math.max(0, performance.now() - loading.at)
          : 0;
        const response = asRecord(value.response);
        const status = asNumber(response?.code) ?? responseStatus(value.networkDetails);
        const detail = asString(value.details) || 'fragLoadError';
        accumRef.current.failedRequests += 1;
        addNetwork({
          kind,
          status,
          url,
          durationMs: round1(durationMs),
          bytes: 0,
          sn,
          level,
          warn: true,
          error: detail,
        });
        addLog('warn', `切片加载失败 ${detail}`);
      };

      const onKeyLoading = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const uri = keyUriOf(value);
        if (uri === '') return;
        loadingRef.current.set(`key:${uri}`, { at: performance.now() });
        accumRef.current.requests += 1;
      };

      const onKeyLoaded = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const uri = keyUriOf(value);
        if (uri === '') return;
        const loading = loadingRef.current.get(`key:${uri}`);
        loadingRef.current.delete(`key:${uri}`);
        const durationMs = loading
          ? Math.max(0, performance.now() - loading.at)
          : 0;
        const keyInfo = asRecord(value.keyInfo) ?? {};
        const decrypt = asRecord(keyInfo.decryptdata) ?? {};
        const key = decrypt.key;
        const bytes =
          key && typeof key === 'object' && 'byteLength' in key
            ? asNumber((key as { byteLength?: unknown }).byteLength) ?? 0
            : 0;
        accumRef.current.bytes += bytes;
        addNetwork({
          kind: 'key',
          status: 200,
          url: uri,
          durationMs: round1(durationMs),
          bytes,
          warn: false,
        });
      };

      const onError = (_event: string, data: unknown) => {
        if (!active) return;
        const value = record(data);
        const details = asString(value.details);
        const errorObject = asRecord(value.error);
        const message = asString(errorObject?.message);
        const response = asRecord(value.response);
        const classified = classifyError({
          details,
          message,
          status: asNumber(response?.code),
        });
        const fatal = value.fatal === true;
        if (fatal) accumRef.current.fatal = true;
        const suffix = message !== '' ? `：${redactPlayUrl(message)}` : '';
        addLog(
          fatal ? 'error' : 'warn',
          `${classified.title}（${details || classified.kind}）${suffix}`,
        );
      };

      listeners = [
        [EVENTS.manifestLoaded, onManifestLoaded],
        [EVENTS.levelLoaded, onLevelLoaded],
        [EVENTS.audioTrackLoaded, onTrackLoaded],
        [EVENTS.subtitleTrackLoaded, onTrackLoaded],
        [EVENTS.levelSwitched, onLevelSwitched],
        [EVENTS.fragLoading, onFragLoading],
        [EVENTS.fragLoaded, onFragLoaded],
        [EVENTS.fragLoadError, onFragLoadError],
        [EVENTS.keyLoading, onKeyLoading],
        [EVENTS.keyLoaded, onKeyLoaded],
        [EVENTS.error, onError],
      ];
      if (typeof next.on === 'function') {
        for (const [event, listener] of listeners) {
          next.on(event, listener);
        }
      }
    };

    const sync = () => {
      const current = (adapter as unknown as { engine?: EngineLike | null }).engine ?? null;
      if (current === engine) return;
      detach();
      if (current) {
        attach(current);
        engine = current;
      }
    };
    const adapterEvents = adapter as unknown as {
      addEventListener?: (type: string, listener: () => void) => void;
      removeEventListener?: (type: string, listener: () => void) => void;
    };
    const onLoadStart = () => sync();
    adapterEvents.addEventListener?.('loadstart', onLoadStart);
    sync();
    const engineTimer = window.setInterval(sync, 50);

    return () => {
      active = false;
      window.clearInterval(engineTimer);
      adapterEvents.removeEventListener?.('loadstart', onLoadStart);
      detach();
      loadingRef.current.clear();
    };
  }, [adapter, protocol, addLog, addNetwork, pushManifest]);

  useEffect(() => {
    const sample = () => {
      const activeEngine = adapter
        ? ((adapter as unknown as { engine?: EngineLike | null }).engine ?? null)
        : null;
      if (protocol === 'hls' && !activeEngine && !video) return;
      const accum = accumRef.current;
      let state: TelemetrySnapshot['state'] = 'idle';
      let resolution = '—';
      let bufferSecs = 0;
      let droppedFrames = 0;
      let totalFrames = 0;
      let width = 0;
      let height = 0;
      let currentTimeSecs = 0;
      let durationSecs = 0;
      if (video) {
        currentTimeSecs = Number.isFinite(video.currentTime)
          ? round1(video.currentTime)
          : 0;
        durationSecs = Number.isFinite(video.duration) ? round1(video.duration) : 0;
        if (video.videoWidth > 0 && video.videoHeight > 0) {
          width = video.videoWidth;
          height = video.videoHeight;
          resolution = `${width}×${height}`;
        }
        bufferSecs = round1(bufferedAhead(video));
        const quality =
          typeof video.getVideoPlaybackQuality === 'function'
            ? video.getVideoPlaybackQuality()
            : null;
        if (quality) {
          droppedFrames = quality.droppedVideoFrames;
          totalFrames = quality.totalVideoFrames;
        }
        if (accum.fatal || video.error) {
          state = 'error';
        } else if (video.paused || video.ended) {
          state = video.currentTime > 0 ? 'paused' : 'idle';
        } else {
          state = video.readyState >= 3 ? 'playing' : 'buffering';
        }
        if (state === 'playing' && accum.startupMs === 0) {
          accum.startupMs = Math.round(performance.now() - mountedAtRef.current);
        }
      }
      const levelIndex = asNumber(activeEngine?.currentLevel) ?? -1;
      const bitrate = (() => {
        const list = Array.isArray(activeEngine?.levels) ? activeEngine?.levels : [];
        const selected = levelIndex >= 0 ? asRecord(list[levelIndex]) : null;
        return asNumber(selected?.bitrate) ?? 0;
      })();
      if (resolution === '—' && activeEngine) {
        const list = Array.isArray(activeEngine.levels) ? activeEngine.levels : [];
        const selected = levelIndex >= 0 ? asRecord(list[levelIndex]) : null;
        const lw = asNumber(selected?.width) ?? width;
        const lh = asNumber(selected?.height) ?? height;
        if (lw > 0 && lh > 0) resolution = `${lw}×${lh}`;
      }
      const bandwidth = asNumber(activeEngine?.bandwidthEstimate) ?? 0;
      const latency = asNumber(activeEngine?.latency) ?? 0;
      setSnapshot({
        state,
        resolution,
        bitrateKbps: Math.round(bitrate / 1000),
        bandwidthKbps: Math.round(bandwidth / 1000),
        bufferSecs,
        droppedFrames,
        totalFrames,
        latencySecs: Math.max(0, round1(latency)),
        engine:
          protocol === 'native'
            ? 'native'
            : activeEngine
              ? 'hls.js'
              : '—',
        manifestKind: accum.manifestKind,
        levelIndex,
        autoLevel: activeEngine ? activeEngine.autoLevelEnabled !== false : false,
        isLive:
          protocol === 'native'
            ? Boolean(video && !Number.isFinite(video.duration) && video.duration > 0)
            : accum.live,
        currentTimeSecs,
        durationSecs,
        startupMs: accum.startupMs,
        requests: accum.requests,
        failedRequests: accum.failedRequests,
        bytes: accum.bytes,
      });
    };
    sample();
    const timer = window.setInterval(sample, 1000);
    return () => window.clearInterval(timer);
  }, [adapter, video, protocol]);

  const clearNetwork = useCallback(() => setNetwork([]), []);
  const clearLogs = useCallback(() => setLogs([]), []);
  const selectLevel = useCallback(
    (index: number | null) => {
      const activeEngine = adapter
        ? ((adapter as unknown as { engine?: EngineLike | null }).engine ?? null)
        : null;
      if (!activeEngine) return;
      const target = index === null ? -1 : index;
      try {
        activeEngine.currentLevel = target;
      } catch {
        return;
      }
      accumRef.current.levelIndex = target;
      accumRef.current.autoLevel = index === null;
    },
    [adapter],
  );
  const copyLogText = useCallback(
    () =>
      logs
        .map(
          (entry) =>
            `[${formatClock(entry.time)}] ${entry.level.toUpperCase()} ${entry.text}`,
        )
        .join('\n'),
    [logs],
  );

  return {
    snapshot,
    levels,
    network,
    logs,
    manifests,
    clearNetwork,
    clearLogs,
    copyLogText,
    selectLevel,
  };
}
