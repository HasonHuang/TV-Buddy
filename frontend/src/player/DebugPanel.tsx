/** 自研调试面板：五标签，展示遥测数据。 */

import { useEffect, useId, useRef, useState, type KeyboardEvent } from 'react';

import { copyText } from '../api';
import { Icon } from '../icons';
import {
  formatBytes,
  formatDuration,
  formatRate,
} from './telemetry-core.js';
import type {
  LevelInfo,
  LogEntry,
  ManifestInfo,
  NetworkEntry,
  TelemetrySnapshot,
} from './telemetry';

type DebugPanelProps = {
  snapshot: TelemetrySnapshot;
  levels: LevelInfo[];
  network: NetworkEntry[];
  logs: LogEntry[];
  manifests: ManifestInfo[];
  protocol: 'hls' | 'native';
  onSelectLevel: (index: number | null) => void;
  onClearNetwork: () => void;
  onClearLogs: () => void;
  copyLogText: () => string;
  compact?: boolean;
};

type TabId = 'stats' | 'levels' | 'network' | 'manifests' | 'logs';

const TABS: Array<{ id: TabId; label: string }> = [
  { id: 'stats', label: '统计' },
  { id: 'levels', label: '码率档位' },
  { id: 'network', label: '网络' },
  { id: 'manifests', label: '清单' },
  { id: 'logs', label: '日志' },
];

function formatClock(time: number): string {
  const date = new Date(time);
  const pad = (value: number, width = 2) => String(value).padStart(width, '0');
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(
    date.getSeconds(),
  )}.${pad(date.getMilliseconds(), 3)}`;
}

function formatBitrate(kbps: number): string {
  if (!Number.isFinite(kbps) || kbps <= 0) return '—';
  if (kbps >= 1000) return `${(kbps / 1000).toFixed(2)} Mbps`;
  return `${Math.round(kbps)} kbps`;
}

function formatLevelBitrate(bitrate?: number): string {
  if (!bitrate || bitrate <= 0) return '—';
  return formatBitrate(bitrate / 1000);
}

function manifestLabel(kind: ManifestInfo['kind']): string {
  return kind === 'master' ? '主清单' : '媒体清单';
}

function networkKindLabel(kind: string): string {
  switch (kind) {
    case 'init':
      return '初始化';
    case 'frag':
      return '切片';
    case 'manifest':
      return '清单';
    case 'level':
      return '媒体清单';
    case 'key':
      return '密钥';
    default:
      return kind;
  }
}

function DebugNote({ text }: { text: string }) {
  return <p className="debug-note">{text}</p>;
}

function StatsTab({
  snapshot,
  network,
  protocol,
}: {
  snapshot: TelemetrySnapshot;
  network: NetworkEntry[];
  protocol: 'hls' | 'native';
}) {
  const loadedBytes = network.reduce((sum, entry) => sum + entry.bytes, 0);
  const loadedMs = network.reduce(
    (sum, entry) => sum + (entry.warn ? 0 : entry.durationMs),
    0,
  );
  const throughput = loadedMs > 0 ? loadedBytes / (loadedMs / 1000) : 0;
  const manifestKind =
    snapshot.manifestKind === 'master'
      ? '主清单'
      : snapshot.manifestKind === 'media'
        ? '媒体清单'
        : '—';
  const levelText =
    snapshot.levelIndex >= 0
      ? `${snapshot.autoLevel ? '自动' : '锁定'} · #${snapshot.levelIndex}`
      : '—';
  const items: Array<[string, string]> = [
    ['播放引擎', snapshot.engine],
    ['清单类型', manifestKind],
    ['当前档位', levelText],
    ['分辨率', snapshot.resolution],
    ['当前码率', formatBitrate(snapshot.bitrateKbps)],
    ['估计带宽', formatBitrate(snapshot.bandwidthKbps)],
    ['实测吞吐', throughput > 0 ? formatRate(throughput) : '—'],
    ['缓冲', `${snapshot.bufferSecs.toFixed(1)} s`],
    ['丢帧 / 总帧', `${snapshot.droppedFrames} / ${snapshot.totalFrames}`],
    ['起播耗时', snapshot.startupMs > 0 ? `${snapshot.startupMs} ms` : '—'],
    ['请求数 / 失败数', `${snapshot.requests} / ${snapshot.failedRequests}`],
    ['已下载', formatBytes(snapshot.bytes)],
    [
      '直播',
      protocol === 'native' && !snapshot.isLive ? '否' : snapshot.isLive ? '是' : '否',
    ],
    [
      '当前时间',
      snapshot.isLive
        ? `延迟 ${snapshot.latencySecs.toFixed(1)} s`
        : `${formatDuration(snapshot.currentTimeSecs)} / ${formatDuration(
            snapshot.durationSecs,
          )}`,
    ],
  ];
  return (
    <dl className="debug-stats">
      {items.map(([label, value]) => (
        <div className="debug-stat" key={label}>
          <dt>{label}</dt>
          <dd className="mono">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

function LevelsTab({
  snapshot,
  levels,
  protocol,
  onSelectLevel,
}: {
  snapshot: TelemetrySnapshot;
  levels: LevelInfo[];
  protocol: 'hls' | 'native';
  onSelectLevel: (index: number | null) => void;
}) {
  if (protocol === 'native') {
    return <DebugNote text="原生直链播放不提供码率档位。" />;
  }
  if (levels.length === 0) {
    return <DebugNote text="暂无码率档位信息。流加载后会显示可选档位。" />;
  }
  const autoActive = snapshot.autoLevel;
  return (
    <div className="table-wrap">
      <table className="table debug-table">
        <thead>
          <tr>
            <th>选择</th>
            <th>档位</th>
            <th>分辨率</th>
            <th>码率</th>
            <th>编码</th>
            <th>帧率</th>
          </tr>
        </thead>
        <tbody>
          <tr
            className={autoActive ? 'debug-row-active' : ''}
            onClick={() => onSelectLevel(null)}
          >
            <td>
              <button
                type="button"
                className="chip"
                aria-pressed={autoActive}
                onClick={(event) => {
                  event.stopPropagation();
                  onSelectLevel(null);
                }}
              >
                {autoActive ? '当前' : '自动'}
              </button>
            </td>
            <td>自动</td>
            <td>—</td>
            <td>—</td>
            <td>—</td>
            <td>—</td>
          </tr>
          {levels.map((level) => {
            const active = !snapshot.autoLevel && snapshot.levelIndex === level.index;
            return (
              <tr
                key={level.index}
                className={active ? 'debug-row-active' : ''}
                onClick={() => onSelectLevel(level.index)}
              >
                <td>
                  <button
                    type="button"
                    className="chip"
                    aria-pressed={active}
                    onClick={(event) => {
                      event.stopPropagation();
                      onSelectLevel(level.index);
                    }}
                  >
                    {active ? '当前' : '锁定'}
                  </button>
                </td>
                <td className="mono">#{level.index}</td>
                <td className="mono">
                  {level.width && level.height
                    ? `${level.width}×${level.height}`
                    : '—'}
                </td>
                <td className="mono">{formatLevelBitrate(level.bitrate)}</td>
                <td className="mono">{level.codecs ?? '—'}</td>
                <td className="mono">
                  {level.frameRate ? `${level.frameRate.toFixed(2)} fps` : '—'}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function NetworkTab({ network }: { network: NetworkEntry[] }) {
  if (network.length === 0) {
    return <DebugNote text="暂无网络请求。" />;
  }
  return (
    <div className="table-wrap">
      <table className="table debug-table">
        <thead>
          <tr>
            <th>时间</th>
            <th>类型</th>
            <th>状态</th>
            <th>耗时</th>
            <th>大小</th>
            <th>速度</th>
            <th>片段序号</th>
          </tr>
        </thead>
        <tbody>
          {network.map((entry) => {
            const speed =
              entry.durationMs > 0 && entry.bytes > 0
                ? formatRate(entry.bytes / (entry.durationMs / 1000))
                : '—';
            return (
              <tr
                key={entry.id}
                className={entry.warn ? 'debug-row-warn' : ''}
                title={entry.error ?? entry.url}
              >
                <td className="mono">{formatClock(entry.time)}</td>
                <td>{networkKindLabel(entry.kind)}</td>
                <td className="mono">{entry.status > 0 ? entry.status : '—'}</td>
                <td className="mono">{Math.round(entry.durationMs)} ms</td>
                <td className="mono">{formatBytes(entry.bytes)}</td>
                <td className="mono">{speed}</td>
                <td className="mono">{entry.sn ?? '—'}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function ManifestsTab({
  manifests,
  protocol,
}: {
  manifests: ManifestInfo[];
  protocol: 'hls' | 'native';
}) {
  const [selected, setSelected] = useState(0);
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    setSelected((previous) =>
      manifests.length === 0 ? 0 : Math.min(previous, manifests.length - 1),
    );
  }, [manifests.length]);
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1500);
    return () => window.clearTimeout(timer);
  }, [copied]);
  if (protocol === 'native') {
    return <DebugNote text="原生直链播放不提供清单原文。" />;
  }
  if (manifests.length === 0) {
    return <DebugNote text="暂无清单信息。清单加载后会显示原文。" />;
  }
  const current = manifests[Math.min(selected, manifests.length - 1)];
  const copy = async () => {
    const ok = await copyText(current.text);
    if (ok) setCopied(true);
  };
  return (
    <div className="debug-manifests">
      <div className="debug-manifest-bar">
        {manifests.length > 1 ? (
          <div className="debug-manifest-switch" role="group" aria-label="选择清单">
            {manifests.map((item, index) => (
              <button
                key={`${item.kind}-${index}`}
                type="button"
                className="chip"
                aria-pressed={index === Math.min(selected, manifests.length - 1)}
                onClick={() => setSelected(index)}
              >
                {manifestLabel(item.kind)}
                {manifests.filter((entry) => entry.kind === item.kind).length > 1
                  ? ` ${index + 1}`
                  : ''}
              </button>
            ))}
          </div>
        ) : (
          <span className="debug-manifest-kind">{manifestLabel(current.kind)}</span>
        )}
        <span className="debug-manifest-url mono" title={current.url}>
          {current.url || '—'}
        </span>
        <button
          type="button"
          className="chip"
          onClick={copy}
          disabled={current.text === ''}
        >
          <Icon name="copy" size={13} />
          {copied ? '已复制' : '复制'}
        </button>
      </div>
      {current.text !== '' ? (
        <pre className="debug-manifest mono">{current.text}</pre>
      ) : (
        <DebugNote text="清单已加载，但响应正文不可用。" />
      )}
    </div>
  );
}

function LogsTab({
  logs,
  copyLogText,
  clearLogs,
}: {
  logs: LogEntry[];
  copyLogText: () => string;
  clearLogs: () => void;
}) {
  const listRef = useRef<HTMLDivElement>(null);
  const [stick, setStick] = useState(true);
  useEffect(() => {
    const node = listRef.current;
    if (!node || !stick) return;
    node.scrollTop = node.scrollHeight;
  }, [logs, stick]);
  const onScroll = () => {
    const node = listRef.current;
    if (!node) return;
    const nearBottom =
      node.scrollHeight - node.scrollTop - node.clientHeight < 24;
    setStick(nearBottom);
  };
  const backToLatest = () => {
    const node = listRef.current;
    if (!node) return;
    node.scrollTop = node.scrollHeight;
    setStick(true);
  };
  return (
    <div className="debug-logs-wrap">
      <div className="debug-log-tools">
        <button
          type="button"
          className="chip"
          onClick={clearLogs}
          disabled={logs.length === 0}
        >
          清空日志
        </button>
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
      {logs.length === 0 ? (
        <DebugNote text="暂无日志。" />
      ) : (
        <div className="debug-log-viewport" ref={listRef} onScroll={onScroll}>
          <ol className="debug-log-list">
            {logs.map((entry) => (
              <li className={`debug-log-row level-${entry.level}`} key={entry.id}>
                <span className="debug-log-time mono">
                  {formatClock(entry.time)}
                </span>
                <span className="debug-log-level">
                  {entry.level === 'error'
                    ? '错误'
                    : entry.level === 'warn'
                      ? '警告'
                      : '信息'}
                </span>
                <span className="debug-log-text">{entry.text}</span>
              </li>
            ))}
          </ol>
        </div>
      )}
      {!stick && logs.length > 0 ? (
        <button
          type="button"
          className="chip debug-back-latest"
          onClick={backToLatest}
        >
          回到最新
        </button>
      ) : null}
    </div>
  );
}

/** 五标签调试面板。 */
export function DebugPanel({
  snapshot,
  levels,
  network,
  logs,
  manifests,
  protocol,
  onSelectLevel,
  onClearNetwork,
  onClearLogs,
  copyLogText,
  compact = false,
}: DebugPanelProps) {
  const [active, setActive] = useState<TabId>('stats');
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const baseId = useId();

  const onTabKeyDown = (
    event: KeyboardEvent<HTMLButtonElement>,
    index: number,
  ) => {
    let next = -1;
    if (event.key === 'ArrowRight') next = (index + 1) % TABS.length;
    else if (event.key === 'ArrowLeft')
      next = (index - 1 + TABS.length) % TABS.length;
    else if (event.key === 'Home') next = 0;
    else if (event.key === 'End') next = TABS.length - 1;
    if (next < 0) return;
    event.preventDefault();
    setActive(TABS[next].id);
    tabRefs.current[next]?.focus();
  };

  const warnCount = logs.filter(
    (entry) => entry.level === 'error' || entry.level === 'warn',
  ).length;

  return (
    <section
      className={`debug-panel${compact ? ' compact' : ''}`}
      aria-label="调试信息"
    >
      <div className="debug-tabs" role="tablist" aria-label="调试信息标签">
        {TABS.map((tab, index) => {
          const selected = active === tab.id;
          let count = '';
          if (tab.id === 'network' && network.length > 0) count = ` ${network.length}`;
          if (tab.id === 'logs' && logs.length > 0) count = ` ${logs.length}`;
          return (
            <button
              key={tab.id}
              ref={(node) => {
                tabRefs.current[index] = node;
              }}
              type="button"
              role="tab"
              id={`${baseId}-tab-${tab.id}`}
              aria-selected={selected}
              aria-controls={`${baseId}-panel-${tab.id}`}
              tabIndex={selected ? 0 : -1}
              className="debug-tab"
              onClick={() => setActive(tab.id)}
              onKeyDown={(event) => onTabKeyDown(event, index)}
            >
              {tab.label}
              {count}
              {tab.id === 'logs' && warnCount > 0 ? (
                <span
                  className="debug-tab-warn"
                  title={`${warnCount} 条警告或错误日志`}
                  aria-label={`${warnCount} 条警告或错误日志`}
                >
                  !
                </span>
              ) : null}
            </button>
          );
        })}
        <div className="debug-tab-actions">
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
      <div
        className="debug-panel-body"
        role="tabpanel"
        id={`${baseId}-panel-${active}`}
        aria-labelledby={`${baseId}-tab-${active}`}
        tabIndex={0}
      >
        {active === 'stats' ? (
          <StatsTab snapshot={snapshot} network={network} protocol={protocol} />
        ) : null}
        {active === 'levels' ? (
          <LevelsTab
            snapshot={snapshot}
            levels={levels}
            protocol={protocol}
            onSelectLevel={onSelectLevel}
          />
        ) : null}
        {active === 'network' ? (
          <div className="debug-network">
            <div className="debug-section-tools">
              <button
                type="button"
                className="chip"
                onClick={onClearNetwork}
                disabled={network.length === 0}
              >
                清空网络
              </button>
            </div>
            <NetworkTab network={network} />
          </div>
        ) : null}
        {active === 'manifests' ? (
          <ManifestsTab manifests={manifests} protocol={protocol} />
        ) : null}
        {active === 'logs' ? (
          <LogsTab logs={logs} copyLogText={copyLogText} clearLogs={onClearLogs} />
        ) : null}
      </div>
    </section>
  );
}
