/** M3U 导入弹窗：粘贴、拖放或选择文件，实时预览分组与策略结果。 */

import {
  useDeferredValue,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type ChangeEvent as ReactChangeEvent,
  type DragEvent as ReactDragEvent,
} from 'react';

import { api } from './api';
import { formatBytes } from './format';
import { Icon } from './icons';
import { modeOptions } from './modes';
import { planSentence, previewImport } from './m3uImportCore.js';
import { Badge, Field, Modal, Select, Tip } from './ui';

type ImportMode = 'append' | 'merge' | 'replace';

type ImportResult = {
  ok: boolean;
  parsed_groups: number;
  parsed_channels: number;
  added_groups: number;
  merged_channels: number;
  replaced_groups: number;
  skipped_groups: number;
  group_mode: string;
};

type ExistingGroup = {
  id: string;
  name: string;
  channel_total?: number;
  source_id?: string;
  origin?: string;
};

type GroupAction = 'add' | 'merge' | 'replace' | 'skip' | 'skip-synced';

const STRATEGIES: { value: ImportMode; label: string; desc: string }[] = [
  { value: 'append', label: '追加新分组', desc: '同名分组跳过，只加入新分组。' },
  { value: 'merge', label: '补齐已有分组', desc: '保留原频道，只加入缺少的频道。' },
  { value: 'replace', label: '替换同名分组', desc: '用导入内容整体替换同名分组。' },
];

const TARGET_STRATEGIES: { value: ImportMode; label: string; desc: string }[] = [
  { value: 'merge', label: '补齐目标分组', desc: '保留原频道，只加入缺少的频道。' },
  { value: 'replace', label: '替换目标分组', desc: '用导入内容整体替换目标分组的频道。' },
];

const CHANNEL_MODES = [
  { value: 'auto', label: '自动识别', desc: '.mpd 地址用 DASH，其余用改写（Rewrite）。' },
  ...modeOptions(),
];

const ACTION_META: Record<GroupAction, { label: string; tone: string; title: string }> = {
  add: { label: '新建', tone: 'ok', title: '将新建同名分组' },
  merge: { label: '合并', tone: 'info', title: '并入已有分组，只加入缺少的频道' },
  replace: { label: '替换', tone: 'warn', title: '整体替换已有分组的频道' },
  skip: { label: '跳过', tone: 'muted', title: '同名分组跳过' },
  'skip-synced': {
    label: '同步跳过',
    tone: 'muted',
    title: '同步分组默认不覆盖',
  },
};

function hasFiles(data: DataTransfer | null | undefined): boolean {
  return Boolean(data && Array.from(data.types ?? []).includes('Files'));
}

export function M3uImportModal({
  existingGroups,
  onClose,
  onImported,
}: {
  existingGroups: ExistingGroup[];
  onClose: () => void;
  onImported: () => void | Promise<unknown>;
}) {
  const [text, setText] = useState('');
  const [mode, setMode] = useState<ImportMode>('append');
  const [targetGroupId, setTargetGroupId] = useState('');
  const [groupMode, setGroupMode] = useState('auto');
  const [fileName, setFileName] = useState('');
  const [fileSize, setFileSize] = useState(0);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<ImportResult | null>(null);
  const [dragging, setDragging] = useState(false);

  const fileRef = useRef<HTMLInputElement>(null);
  const textRef = useRef<HTMLTextAreaElement>(null);
  const resultRef = useRef<HTMLDivElement>(null);
  const errorRef = useRef<HTMLParagraphElement>(null);
  const dragDepth = useRef(0);
  const resumeFocus = useRef(false);

  const textId = useId();
  const hintId = useId();
  const errorId = useId();
  const previewTitleId = useId();
  const strategyName = useId();

  const deferredText = useDeferredValue(text);
  const targetOptions = useMemo(
    () => [
      {
        value: '',
        label: '自动（按 group-title 分组）',
        desc: '按清单里的分组标题分组；没有标题的归入 Default。',
      },
      ...existingGroups.map((group) => ({
        value: group.id,
        label: group.name,
        desc: [
          group.id,
          `${group.channel_total ?? 0} 个频道`,
          group.source_id || group.origin === 'sync' ? '同步分组' : '',
        ]
          .filter(Boolean)
          .join(' · '),
      })),
    ],
    [existingGroups],
  );
  const selectedTarget = useMemo(
    () => existingGroups.find((group) => group.id === targetGroupId),
    [existingGroups, targetGroupId],
  );
  const effectiveMode: ImportMode =
    targetGroupId && mode === 'append' ? 'merge' : mode;
  const strategyOptions = targetGroupId ? TARGET_STRATEGIES : STRATEGIES;
  const preview = useMemo(
    () =>
      previewImport(
        deferredText,
        existingGroups,
        effectiveMode,
        targetGroupId,
      ),
    [deferredText, existingGroups, effectiveMode, targetGroupId],
  );
  const channelMode = CHANNEL_MODES.find((option) => option.value === groupMode);
  const canSubmit = text.trim() !== '' && !busy;
  const targetHint = selectedTarget
    ? `所有频道导入「${selectedTarget.name}」；忽略 group-title 分组。`
    : '按清单里的 group-title 分组；没有标题的归入 Default。';

  let previewSummary = '粘贴或读取 M3U / TXT 后，这里会显示解析结果。';
  if (preview.format === 'empty') {
    previewSummary = '粘贴或读取 M3U / TXT 后，这里会显示解析结果。';
  } else if (preview.channels === 0) {
    previewSummary = preview.warnings[0] ?? '尚未解析到频道。';
  } else {
    const warnings = preview.warnings.join(' ');
    previewSummary = `${preview.formatLabel}：${preview.groups.length} 个分组、${preview.channels} 个频道。${planSentence(preview)}${warnings ? ` ${warnings}` : ''}`;
  }
  const promptWarn =
    !targetGroupId &&
    preview.channels > 0 &&
    preview.groups.length > 0 &&
    preview.counts.skip === preview.groups.length;

  // 弹窗打开期间拦截文件拖放的浏览器默认跳转，避免误丢文件离开页面。
  useEffect(() => {
    const prevent = (event: DragEvent) => {
      if (hasFiles(event.dataTransfer)) event.preventDefault();
    };
    window.addEventListener('dragover', prevent);
    window.addEventListener('drop', prevent);
    return () => {
      window.removeEventListener('dragover', prevent);
      window.removeEventListener('drop', prevent);
    };
  }, []);

  // 成功状态替换表单后，把焦点移到结果区域，便于读屏与键盘继续操作。
  useEffect(() => {
    if (result) resultRef.current?.focus({ preventScroll: true });
  }, [result]);

  useEffect(() => {
    if (error) errorRef.current?.focus({ preventScroll: true });
  }, [error]);

  useEffect(() => {
    if (!result && !error && resumeFocus.current) {
      resumeFocus.current = false;
      textRef.current?.focus({ preventScroll: true });
    }
  }, [result, error]);

  // 目标分组被删除或列表刷新后不再存在，回到按 group-title 分组。
  useEffect(() => {
    if (
      targetGroupId &&
      !existingGroups.some((group) => group.id === targetGroupId)
    ) {
      setTargetGroupId('');
    }
  }, [existingGroups, targetGroupId]);

  const requestClose = () => {
    if (!busy) onClose();
  };

  const clearError = () => {
    if (error) setError('');
  };

  const applyFile = async (file: File | null | undefined) => {
    if (!file || busy) return;
    try {
      const content = await file.text();
      setText(content);
      setFileName(file.name);
      setFileSize(file.size);
      setError('');
      setResult(null);
      textRef.current?.focus({ preventScroll: true });
    } catch (err) {
      setFileName('');
      setFileSize(0);
      setError(`读取文件失败：${err instanceof Error ? err.message : String(err)}`);
    } finally {
      if (fileRef.current) fileRef.current.value = '';
    }
  };

  const onFileChange = (event: ReactChangeEvent<HTMLInputElement>) => {
    const files = Array.from(event.target.files ?? []);
    if (files.length === 0) return;
    if (files.length > 1) {
      setError('一次只能读取一个文件。');
      if (fileRef.current) fileRef.current.value = '';
      return;
    }
    void applyFile(files[0]);
  };

  const onDragEnter = (event: ReactDragEvent<HTMLDivElement>) => {
    if (!hasFiles(event.dataTransfer) || busy) return;
    event.preventDefault();
    dragDepth.current += 1;
    setDragging(true);
  };

  const onDragOver = (event: ReactDragEvent<HTMLDivElement>) => {
    if (!hasFiles(event.dataTransfer) || busy) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'copy';
  };

  const onDragLeave = () => {
    dragDepth.current = Math.max(0, dragDepth.current - 1);
    if (dragDepth.current === 0) setDragging(false);
  };

  const onDrop = (event: ReactDragEvent<HTMLDivElement>) => {
    if (busy) return;
    event.preventDefault();
    dragDepth.current = 0;
    setDragging(false);
    const files = Array.from(event.dataTransfer.files ?? []);
    if (files.length === 0) return;
    if (files.length > 1) {
      setError('一次只能读取一个文件。');
      return;
    }
    void applyFile(files[0]);
  };

  const clearText = () => {
    setText('');
    setFileName('');
    setFileSize(0);
    setError('');
    if (fileRef.current) fileRef.current.value = '';
    textRef.current?.focus({ preventScroll: true });
  };

  const changeTarget = (next: string) => {
    setTargetGroupId(next);
    if (next && mode === 'append') setMode('merge');
    clearError();
  };

  const submit = async () => {
    if (!canSubmit) return;
    setBusy(true);
    setError('');
    try {
      const payload: Record<string, unknown> = {
        text,
        mode: effectiveMode,
        group_mode: groupMode,
      };
      if (targetGroupId) payload.target_group = targetGroupId;
      const response = await api<ImportResult>('POST', '/groups/import/m3u', payload);
      setResult(response);
      dragDepth.current = 0;
      setDragging(false);
      void Promise.resolve(onImported()).catch(() => undefined);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const continueImport = () => {
    resumeFocus.current = true;
    setText('');
    setFileName('');
    setFileSize(0);
    setError('');
    setResult(null);
    if (fileRef.current) fileRef.current.value = '';
  };

  if (result) {
    return (
      <Modal
        title="M3U 导入"
        headMeta="已完成"
        className="m3u-import-modal"
        onClose={requestClose}
        footer={
          <>
            <button className="ghost" onClick={continueImport}>
              继续导入
            </button>
            <button onClick={onClose}>完成</button>
          </>
        }
      >
        <div
          ref={resultRef}
          className="m3u-import-result"
          tabIndex={-1}
          aria-label="导入结果"
        >
          <div className="msg ok" role="status">
            导入完成：共解析 {result.parsed_groups} 个分组、{result.parsed_channels} 个频道。
          </div>
          <div className="m3u-import-stats">
            <div className="m3u-import-stat">
              <span>新增分组</span>
              <strong>{result.added_groups}</strong>
            </div>
            <div className="m3u-import-stat">
              <span>合并频道</span>
              <strong>{result.merged_channels}</strong>
            </div>
            <div className="m3u-import-stat">
              <span>替换分组</span>
              <strong>{result.replaced_groups}</strong>
            </div>
            <div className="m3u-import-stat">
              <span>跳过分组</span>
              <strong>{result.skipped_groups}</strong>
            </div>
          </div>
          <p className="hint">分组列表已刷新，关闭弹窗后可查看导入结果。</p>
        </div>
      </Modal>
    );
  }

  return (
    <Modal
      title="M3U 导入"
      headMeta="支持 M3U 与 TXT"
      className="m3u-import-modal"
      onClose={requestClose}
      footer={
        <>
          <button className="ghost" onClick={requestClose} disabled={busy}>
            取消
          </button>
          <button
            onClick={() => void submit()}
            disabled={!canSubmit}
            title={preview.channels > 0 ? `按当前设置导入 ${preview.channels} 个频道` : '按当前设置导入'}
          >
            {busy ? '导入中…' : preview.channels > 0 ? `导入 ${preview.channels} 个频道` : '开始导入'}
          </button>
        </>
      }
    >
      <div className="m3u-import-layout">
        <div
          className={`m3u-import-source${dragging ? ' dragging' : ''}`}
          onDragEnter={onDragEnter}
          onDragOver={onDragOver}
          onDragLeave={onDragLeave}
          onDrop={onDrop}
        >
          <div className="m3u-import-source-head">
            <label className="m3u-import-label" htmlFor={textId}>
              M3U / TXT 内容
              <Tip text="支持 M3U 清单（#EXTM3U / #EXTINF）与 TXT 频道列表（频道名,地址）。也可把文件拖到这里。" />
            </label>
            <div className="m3u-import-source-actions">
              {fileName ? (
                <span className="m3u-import-file" title={`已读取 ${fileName}`}>
                  <Icon name="file" size={13} />
                  <span className="m3u-import-file-name">{fileName}</span>
                  <span className="m3u-import-file-size">· {formatBytes(fileSize)}</span>
                </span>
              ) : null}
              {text ? (
                <button
                  type="button"
                  className="ghost"
                  onClick={clearText}
                  disabled={busy}
                  title="清空当前文本与已读取的文件信息"
                >
                  <Icon name="close" size={13} />
                  清空
                </button>
              ) : null}
              <button
                type="button"
                className="ghost"
                onClick={() => fileRef.current?.click()}
                disabled={busy}
                title="读取本机的 M3U 或 TXT 文件"
              >
                <Icon name="upload" size={14} />
                选择文件
              </button>
              <input
                ref={fileRef}
                type="file"
                className="sr-only"
                tabIndex={-1}
                aria-hidden="true"
                accept=".m3u,.m3u8,.txt,audio/x-mpegurl,application/vnd.apple.mpegurl,text/plain"
                onChange={onFileChange}
              />
            </div>
          </div>
          <textarea
            ref={textRef}
            id={textId}
            className="m3u-import-textarea"
            aria-label="M3U 或 TXT 文本"
            aria-invalid={error ? true : undefined}
            aria-describedby={error ? `${errorId} ${hintId}` : hintId}
            disabled={busy}
            spellCheck={false}
            autoCapitalize="off"
            autoCorrect="off"
            placeholder={'#EXTM3U\n#EXTINF:-1 tvg-id="cctv1" group-title="央视频道",CCTV-1\nhttp://example.com/live/cctv1.m3u8'}
            value={text}
            onChange={(event) => {
              setText(event.target.value);
              // 手工编辑后不再代表刚读取的文件。
              setFileName('');
              setFileSize(0);
              clearError();
            }}
          />
          <p className="m3u-import-drop-hint" id={hintId}>
            <Icon name="upload" size={13} />
            也可以把 .m3u / .m3u8 / .txt 文件拖到此处
          </p>
          {error ? (
            <p ref={errorRef} className="msg err" id={errorId} role="alert" tabIndex={-1}>
              {error}
            </p>
          ) : null}
          {dragging ? (
            <div className="m3u-import-drop-overlay" aria-hidden="true">
              <Icon name="upload" size={18} />
              <span>松开以读取文件</span>
            </div>
          ) : null}
        </div>

        <aside className="m3u-import-side">
          <Field
            label="目标分组"
            tip="默认按清单里的 group-title 分组。选择已有分组后，所有频道都导入该分组，忽略 group-title；整合时保留原频道，只补入缺少的频道。"
            hint={targetHint}
          >
            <Select
              aria-label="目标分组"
              value={targetGroupId}
              options={targetOptions}
              onChange={changeTarget}
              disabled={busy}
              searchable
              searchPlaceholder="搜索分组名称或 ID"
            />
          </Field>

          <fieldset className="m3u-import-strategy">
            <legend>导入策略</legend>
            <div className="source-mode-cards m3u-import-strategies">
              {strategyOptions.map((option) => (
                <label
                  key={option.value}
                  className={`source-mode-card${mode === option.value ? ' active' : ''}`}
                >
                  <input
                    type="radio"
                    name={strategyName}
                    value={option.value}
                    checked={mode === option.value}
                    disabled={busy}
                    onChange={() => setMode(option.value)}
                  />
                  <strong>{option.label}</strong>
                  <span>{option.desc}</span>
                </label>
              ))}
            </div>
          </fieldset>

          <Field
            label="频道模式"
            tip="自动识别按每个频道地址判断。显式模式用于新建分组；已有分组保持原模式，替换时按所选模式重建。"
            hint={channelMode?.desc}
          >
            <Select
              aria-label="频道模式"
              value={groupMode}
              options={CHANNEL_MODES}
              onChange={setGroupMode}
              disabled={busy}
            />
          </Field>

          <div className="m3u-import-facts">
            <div className="m3u-import-facts-title">导入说明</div>
            <ul>
              <li>
                未指定目标分组时，<code>group-title</code> 作为分组名；无分组归入{' '}
                <code>Default</code>。
              </li>
              <li>
                <code>tvg-id</code>、<code>tvg-name</code> 与台标写入频道元数据。
              </li>
              <li>
                UA、Referer 与自定义头从 <code>#EXTVLCOPT</code>、<code>#EXTHTTP</code> 读取。
              </li>
              <li>没有 tvg-id 的频道每次导入都会生成新的随机 ID。</li>
            </ul>
          </div>
        </aside>

        <section className="m3u-import-preview" aria-labelledby={previewTitleId}>
          <div className="m3u-import-preview-head">
            <span className="m3u-import-preview-title" id={previewTitleId}>
              解析预览
            </span>
            {preview.channels > 0 ? (
              <span className="m3u-import-preview-meta">
                <Badge tone="muted">{preview.formatLabel}</Badge>
                <span>
                  {preview.groups.length} 个分组 · {preview.channels} 个频道
                </span>
              </span>
            ) : null}
          </div>
          <div
            className={`${preview.channels > 0 && preview.warnings.length > 0 ? 'msg warn ' : ''}m3u-import-summary`}
            role="status"
            aria-live="polite"
            aria-atomic="true"
          >
            {previewSummary}
          </div>
          {promptWarn ? (
            <div className="msg info">
              当前策略下所有分组都会跳过。切换为「补齐已有分组」可加入新频道。
            </div>
          ) : null}
          {preview.groups.length > 0 ? (
            <ul className="m3u-import-groups" aria-label="待导入分组">
              {preview.groups.map((group) => {
                const action =
                  ACTION_META[group.action as GroupAction] ?? ACTION_META.skip;
                return (
                  <li key={group.name} className="m3u-import-group">
                    <span className="m3u-import-group-name" title={group.name}>
                      {group.name}
                    </span>
                    <span className="m3u-import-group-count">{group.count} 频道</span>
                    {group.dashCount > 0 ? (
                      <Badge tone="muted">
                        {group.dashCount === group.count ? 'DASH' : '含 DASH'}
                      </Badge>
                    ) : null}
                    <span title={action.title}>
                      <Badge tone={action.tone}>{action.label}</Badge>
                    </span>
                  </li>
                );
              })}
            </ul>
          ) : null}
        </section>
      </div>
    </Modal>
  );
}
