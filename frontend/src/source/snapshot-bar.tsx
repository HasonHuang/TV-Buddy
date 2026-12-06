/** 订阅源快照状态条。 */

import { Badge } from '../ui';
import { scopeKey, type SnapshotStatus, type StoredSnapshot } from './model';

function clock(value: number): string {
  if (!value) return '—';
  return new Date(value * 1000).toLocaleTimeString([], {
    hour: '2-digit',
    minute: '2-digit',
  });
}

export function SnapshotBar({
  status,
  snapshot,
  reading,
  pending,
  error,
  onRead,
}: {
  status: SnapshotStatus;
  snapshot: StoredSnapshot | null;
  reading: boolean;
  pending: boolean;
  error: string;
  onRead: () => void;
}) {
  const all = snapshot?.scopes.get(scopeKey(null));
  const total = snapshot?.channelTotal ?? 0;
  const loaded = all?.rows.length ?? 0;
  const truncated = all?.truncated ?? false;
  const readLabel = reading ? '读取中…' : status === 'none' ? '读取频道' : '重新读取';
  const disabled = reading;

  let text = '未读取频道。点「读取频道」后才会回源。';
  let tone = 'muted';
  if (status === 'ready' && snapshot) {
    text = `读取于 ${clock(snapshot.fetchedAt)} · ${total} 条`;
    if (truncated) text += ` · 前 ${loaded} 行`;
    tone = 'info';
  } else if (status === 'stale') {
    text = '地址、请求头、代理或模式已变。请重新读取频道。';
    tone = 'warn';
  } else if (status === 'expired') {
    text = '频道快照已过期。旧数据仅供参考，请重新读取。';
    tone = 'warn';
  } else if (status === 'uncached') {
    text = '源过大，未缓存快照。只能使用本次读取的行；修改后需重读。';
    tone = 'warn';
  } else if (status === 'error') {
    text = error || '读取失败。请重试。';
    tone = 'danger';
  } else if (status === 'reading') {
    text = '正在读取上游频道…';
    tone = 'info';
  }

  return (
    <div className={`snapshot-bar ${tone}`}>
      <div className="snapshot-text" role="status" aria-live="polite">
        <Badge tone={tone}>{status === 'ready' ? '快照' : '频道'}</Badge>
        <span>{text}</span>
        {pending ? <span className="snapshot-pending">更新中…</span> : null}
      </div>
      <div className="snapshot-actions">
        {error &&
        status !== 'error' &&
        status !== 'expired' &&
        status !== 'stale' &&
        status !== 'reading' ? (
          <span className="msg danger">{error}</span>
        ) : null}
        <button className="ghost" disabled={disabled} onClick={onRead}>
          {readLabel}
        </button>
      </div>
    </div>
  );
}
