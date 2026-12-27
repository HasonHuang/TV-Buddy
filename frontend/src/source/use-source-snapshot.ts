/** 预检快照状态：缓存、手动读取、防抖重算与 scope 行加载。 */

import { useCallback, useEffect, useRef, useState } from 'react';

import { ApiError } from '../api';
import {
  cacheSnapshot,
  getCachedSnapshot,
  readSnapshot,
  recalcSnapshot,
  snapshotSignatures,
} from './snapshot';
import type {
  EditableSource,
  SnapshotStatus,
  StoredSnapshot,
  WorkspaceTab,
} from './model';
import { hasEmptyNameValue } from './nameRulesCore.js';
import { scopeKey } from './model';

type RecalcOptions = { withRows: boolean; scope: string | null; delay: number };

export type SnapshotController = {
  status: SnapshotStatus;
  snapshot: StoredSnapshot | null;
  error: string;
  reading: boolean;
  pending: boolean;
  /** 快照计数与当前草稿一致。规则变化或重算中时为 false。 */
  dataCurrent: boolean;
  read: () => Promise<void>;
  loadScope: (scope: string | null, force?: boolean) => void;
  refreshSummary: () => void;
  recalc: (withRows: boolean, scope: string | null) => void;
};

export function useSourceSnapshot(args: {
  source: EditableSource;
  cacheKey: string;
  activeTab: WorkspaceTab;
  scope: string | null;
}): SnapshotController {
  const { source, cacheKey, activeTab, scope } = args;
  const sigs = snapshotSignatures(source);
  const invalid = hasEmptyNameValue(source.name_rules);

  const sourceRef = useRef(source);
  sourceRef.current = source;
  const sigRef = useRef(sigs);
  sigRef.current = sigs;
  const cacheKeyRef = useRef(cacheKey);
  cacheKeyRef.current = cacheKey;
  const activeTabRef = useRef(activeTab);
  activeTabRef.current = activeTab;
  const scopeRef = useRef(scope);
  scopeRef.current = scope;
  const invalidRef = useRef(invalid);
  invalidRef.current = invalid;

  const [snapshot, setSnapshot] = useState<StoredSnapshot | null>(null);
  const snapshotRef = useRef<StoredSnapshot | null>(null);
  const [status, setStatusState] = useState<SnapshotStatus>('none');
  const statusRef = useRef<SnapshotStatus>('none');
  const [error, setError] = useState('');
  const [reading, setReading] = useState(false);
  const readingRef = useRef(false);
  const [pending, setPending] = useState(false);
  const pendingRef = useRef(false);
  const seqRef = useRef(0);
  const timerRef = useRef<number | null>(null);
  const blockedRef = useRef('');
  const aliveRef = useRef(true);

  const setStatus = useCallback((next: SnapshotStatus) => {
    statusRef.current = next;
    setStatusState(next);
  }, []);

  const applySnapshot = useCallback((next: StoredSnapshot | null) => {
    snapshotRef.current = next;
    setSnapshot(next);
  }, []);

  useEffect(
    () => () => {
      aliveRef.current = false;
      seqRef.current += 1;
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    },
    [],
  );

  const recalcNow = useCallback(
    async (options: RecalcOptions) => {
      const snap = snapshotRef.current;
      if (!snap?.serverId) return;
      const sig = sigRef.current;
      if (snap.fetchSignature !== sig.fetch) {
        setStatus('stale');
        return;
      }
      const seq = ++seqRef.current;
      pendingRef.current = true;
      setPending(true);
      setError('');
      try {
        const next = await recalcSnapshot(sourceRef.current, snap, {
          withRows: options.withRows,
          originalGroup: options.scope,
        });
        if (!aliveRef.current || seq !== seqRef.current) return;
        // 响应必须对应当前草稿；否则让下一次防抖重算接管。
        if (next.dataSignature !== sigRef.current.data) return;
        applySnapshot(next);
        cacheSnapshot(cacheKeyRef.current, next);
        setStatus(next.serverId ? 'ready' : 'uncached');
      } catch (error) {
        if (!aliveRef.current || seq !== seqRef.current) return;
        if (error instanceof ApiError && error.code === 'snapshot_expired') {
          blockedRef.current = sig.data;
          setStatus('expired');
          setError(error.message);
          return;
        }
        if (error instanceof ApiError && error.code === 'snapshot_stale') {
          setStatus('stale');
          setError(error.message);
          return;
        }
        if (error instanceof ApiError && error.status === 400) {
          blockedRef.current = sig.data;
          setError(error.message);
          setStatus('error');
          return;
        }
        setError(error instanceof Error ? error.message : String(error));
        setStatus('error');
      } finally {
        if (aliveRef.current && seq === seqRef.current) {
          pendingRef.current = false;
          setPending(false);
        }
      }
    },
    [applySnapshot, setStatus],
  );

  const schedule = useCallback(
    (options: RecalcOptions) => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => {
        timerRef.current = null;
        void recalcNow(options);
      }, options.delay);
    },
    [recalcNow],
  );

  // 打开/切换源：优先前端缓存；过期或抓取参数变化不自动回源。
  useEffect(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    blockedRef.current = '';
    setError('');
    const cached = getCachedSnapshot(cacheKey);
    if (!cached) {
      applySnapshot(null);
      setStatus('none');
      return;
    }
    applySnapshot(cached);
    const sig = sigRef.current;
    if (cached.fetchSignature !== sig.fetch) {
      setStatus('stale');
      return;
    }
    if (cached.expiresAt > 0 && cached.expiresAt * 1000 <= Date.now()) {
      setStatus('expired');
      return;
    }
    if (!cached.serverId) {
      setStatus('uncached');
      return;
    }
    setStatus('ready');
    if (cached.dataSignature !== sig.data && !invalidRef.current) {
      schedule({
        withRows: sig.rows !== cached.rowsSignature && activeTabRef.current === 'channels',
        scope: scopeRef.current,
        delay: 0,
      });
    }
  }, [cacheKey, applySnapshot, schedule, setStatus]);

  // 草稿变化：抓取参数变化只标 stale；其余防抖重算。
  useEffect(() => {
    if (readingRef.current) return;
    const snap = snapshotRef.current;
    if (!snap) return;
    if (sigRef.current.fetch !== snap.fetchSignature) {
      setStatus('stale');
      return;
    }
    if (!snap.serverId) {
      setStatus('uncached');
      return;
    }
    if (statusRef.current === 'expired') return;
    // 空模式是本地校验错误。等用户补全后再重算，避免每次按键都回 400。
    if (invalidRef.current) return;
    if (sigRef.current.data === snap.dataSignature) {
      if (statusRef.current === 'stale') setStatus('ready');
      return;
    }
    if (blockedRef.current === sigRef.current.data) return;
    const rowsChanged = sigRef.current.rows !== snap.rowsSignature;
    if (rowsChanged && snap.scopes.size > 0) {
      const cleared = { ...snap, scopes: new Map() };
      applySnapshot(cleared);
      cacheSnapshot(cacheKeyRef.current, cleared);
    }
    schedule({
      withRows: rowsChanged && activeTabRef.current === 'channels',
      scope: scopeRef.current,
      delay: 400,
    });
  }, [
    sigs.data,
    sigs.rows,
    sigs.fetch,
    activeTab,
    scope,
    applySnapshot,
    schedule,
    setStatus,
  ]);

  // 频道 tab 或分组切换时补齐当前 scope 的行。
  useEffect(() => {
    if (activeTab !== 'channels') return;
    const snap = snapshotRef.current;
    if (!snap?.serverId || readingRef.current || pendingRef.current) return;
    if (statusRef.current === 'expired') return;
    if (sigRef.current.fetch !== snap.fetchSignature) return;
    if (sigRef.current.data !== snap.dataSignature) return;
    const key = scopeKey(scope);
    if (snap.scopes.has(key)) return;
    schedule({ withRows: true, scope, delay: 0 });
  }, [activeTab, scope, snapshot, schedule]);

  const read = useCallback(async () => {
    if (readingRef.current) return;
    // 取消待执行的重算，并让在途重算的响应失效。否则重算会覆盖这次读取。
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    pendingRef.current = false;
    setPending(false);
    readingRef.current = true;
    setReading(true);
    setStatus('reading');
    setError('');
    blockedRef.current = '';
    const seq = ++seqRef.current;
    try {
      const next = await readSnapshot(sourceRef.current);
      if (!aliveRef.current || seq !== seqRef.current) return;
      applySnapshot(next);
      cacheSnapshot(cacheKeyRef.current, next);
      if (next.fetchSignature !== sigRef.current.fetch) {
        setStatus('stale');
      } else if (!next.serverId) {
        setStatus('uncached');
      } else if (next.expiresAt > 0 && next.expiresAt * 1000 <= Date.now()) {
        setStatus('expired');
      } else {
        setStatus('ready');
      }
      if (next.serverId && next.dataSignature !== sigRef.current.data && !invalidRef.current) {
        schedule({
          withRows:
            sigRef.current.rows !== next.rowsSignature &&
            activeTabRef.current === 'channels',
          scope: scopeRef.current,
          delay: 0,
        });
      }
    } catch (error) {
      if (!aliveRef.current || seq !== seqRef.current) return;
      setError(error instanceof Error ? error.message : String(error));
      setStatus('error');
    } finally {
      if (aliveRef.current && seq === seqRef.current) {
        readingRef.current = false;
        setReading(false);
      }
    }
  }, [applySnapshot, setStatus, schedule]);

  const loadScope = useCallback(
    (nextScope: string | null, force = false) => {
      const snap = snapshotRef.current;
      if (!snap?.serverId) return;
      if (sigRef.current.fetch !== snap.fetchSignature) {
        setStatus('stale');
        return;
      }
      if (sigRef.current.data !== snap.dataSignature && !force) return;
      const key = scopeKey(nextScope);
      if (!force && snap.scopes.has(key)) return;
      schedule({ withRows: true, scope: nextScope, delay: 0 });
    },
    [schedule, setStatus],
  );

  const refreshSummary = useCallback(() => {
    if (readingRef.current || pendingRef.current) return;
    schedule({ withRows: false, scope: null, delay: 0 });
  }, [schedule]);

  const recalc = useCallback(
    (withRows: boolean, nextScope: string | null) => {
      schedule({ withRows, scope: nextScope, delay: 0 });
    },
    [schedule],
  );

  return {
    status,
    snapshot,
    error,
    reading,
    pending,
    dataCurrent: snapshot ? snapshot.dataSignature === sigs.data : false,
    read,
    loadScope,
    refreshSummary,
    recalc,
  };
}
