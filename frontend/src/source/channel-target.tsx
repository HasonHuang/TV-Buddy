/** 频道单独目标编辑字段与校验。单频道气泡与批量弹窗共用。 */

import { useEffect, useId, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';

import type { ChannelGroupTarget, ChannelOverride, PreviewChannel } from '../api';
import { Field, Modal, Select } from '../ui';
import {
  channelTargetDisplay,
  channelTargetDisplayInGroup,
  channelTargetFromRow,
  channelTargetOf,
  prefixFor,
  unlistedModeOf,
  type EditableSource,
  type ExistingGroupOption,
} from './model';

export type TargetDraft = {
  mode: 'inherit' | 'map' | 'existing' | 'new';
  value: string;
};

function draftFromTarget(target: ChannelGroupTarget | null): TargetDraft {
  if (!target) return { mode: 'inherit', value: '' };
  const mode = target.mode === 'existing' || target.mode === 'new' ? target.mode : 'map';
  return { mode, value: target.value };
}

export function targetDraftOf(override?: ChannelOverride): TargetDraft {
  return draftFromTarget(channelTargetOf(override));
}

export function targetOfDraft(draft: TargetDraft): ChannelGroupTarget | null {
  if (draft.mode === 'inherit') return null;
  return { mode: draft.mode, value: draft.value.trim() };
}

export function validateTargetDraft(draft: TargetDraft, sync: boolean): string {
  if (draft.mode === 'inherit') return '';
  if (!['map', 'existing', 'new'].includes(draft.mode)) return '目标方式无效';
  if (!sync && draft.mode !== 'map') return '聚合源只能使用「映射为」';
  const value = draft.value.trim();
  if (draft.mode === 'map' && !value) return '目标分组名不能为空';
  if (draft.mode === 'new' && !value) return '新组名不能为空';
  if (draft.mode === 'existing' && !value) return '请选择已有分组';
  if (/[\u0000-\u001f\u007f-\u009f]/.test(draft.value)) {
    return '目标分组不能包含控制字符';
  }
  if (new TextEncoder().encode(value).length > 512) {
    return draft.mode === 'new' ? '新组名超过 512 字节' : '目标分组名超过 512 字节';
  }
  return '';
}

export function TargetFields({
  source,
  draft,
  onDraft,
  error,
  existingGroups,
  disabled,
  row,
  override,
  bulk,
  inheritDisplay,
}: {
  source: EditableSource;
  draft: TargetDraft;
  onDraft: (next: TargetDraft) => void;
  error: string;
  existingGroups: ExistingGroupOption[];
  disabled?: boolean;
  row?: PreviewChannel;
  override?: ChannelOverride;
  bulk?: boolean;
  /** 跟随分组目标时的显示值。`null` 表示分组被丢弃。 */
  inheritDisplay?: string | null;
}) {
  const errorId = useId();
  const sync = source.mode === 'sync';
  const prefix = sync ? prefixFor(source.group_prefix) : '';
  const options = [
    {
      value: 'inherit',
      label: bulk ? '跟随分组目标（清除单独目标）' : '跟随分组目标',
      desc: '使用所属分组的目标。',
    },
    {
      value: 'map',
      label: '映射为',
      desc: '只改该频道的目标分组名；不改分组默认方式。',
    },
    ...(sync
      ? [
          { value: 'existing', label: '并入已有组', desc: '进入已有分组，保留目标组的名称与设置。' },
          { value: 'new', label: '新建组', desc: '写入新组名；同名会合并。' },
        ]
      : []),
  ];
  const target = targetOfDraft(draft);
  const resolveExisting = (id: string) =>
    existingGroups.find((group) => group.id === id)?.name ?? '（目标分组已删除）';
  const preview: string | null = target
    ? target.value.trim()
      ? row
        ? channelTargetDisplayInGroup(
            source,
            row.original_group,
            target,
            resolveExisting,
            unlistedModeOf(source) === 'drop',
          )
        : channelTargetDisplay(source, target, resolveExisting)
      : null
    : inheritDisplay === undefined
      ? null
      : inheritDisplay === null
        ? '丢弃'
        : inheritDisplay;

  const existingOptions = useMemo(() => {
    const list = existingGroups.map((group) => ({
      value: group.id,
      label: group.name,
    }));
    if (draft.value && !existingGroups.some((group) => group.id === draft.value)) {
      list.unshift({ value: draft.value, label: '（目标分组已删除）' });
    }
    return list;
  }, [existingGroups, draft.value]);

  const actionNow =
    override !== undefined
      ? String(override.action ?? '').trim().toLowerCase()
      : String(row?.action ?? '').trim().toLowerCase();
  const hints: string[] = [];
  if (
    draft.mode === 'existing' &&
    draft.value.trim() &&
    !existingGroups.some((group) => group.id === draft.value)
  ) {
    hints.push('当前目标分组已不存在；保存后同步会按身份找回或新建。');
  }
  if (row) {
    if (row.base_state === 'group_dropped') {
      hints.push('原分组当前被丢弃；设置单独目标后，该频道会保留。');
    } else if (row.base_state === 'group_not_in_include') {
      hints.push('原分组白名单未保留此频道；设置单独目标后不再受组内白名单影响。');
    }
    if (
      (row.base_state === 'not_in_include' || row.base_state === 'source_excluded') &&
      actionNow !== 'keep'
    ) {
      hints.push('源级过滤仍生效；需要导入时请同时在行内设为「保留」。');
    }
    if (row.fixed) {
      hints.push('固定频道不会随同步移动分组；恢复跟随后生效。');
    }
  }
  if (actionNow === 'exclude') {
    hints.push('频道当前标记为排除；改派不会取消排除。');
  }

  return (
    <div className="channel-target-fields">
      <Field label="目标方式">
        <Select
          ariaLabel="目标方式"
          value={draft.mode}
          options={options}
          onChange={(next) => {
            const mode = next as TargetDraft['mode'];
            let value = draft.value;
            if (mode === 'inherit') {
              value = '';
            } else if (mode !== draft.mode) {
              if (mode === 'existing') {
                value = existingGroups.some((group) => group.id === draft.value)
                  ? draft.value
                  : '';
              } else if (draft.mode === 'existing') {
                value = '';
              }
            }
            onDraft({ mode, value });
          }}
          disabled={disabled}
          describedBy={error ? errorId : undefined}
        />
      </Field>

      {draft.mode === 'map' ? (
        <Field
          label="目标分组名"
          hint="只改这个频道，不改分组默认方式。同名不会自动并入已有分组；要共用请选「并入已有组」，跨原分组共用同名请选「新建组」。"
        >
          <input
            aria-label="目标分组名"
            value={draft.value}
            placeholder="目标分组名"
            disabled={disabled}
            aria-invalid={Boolean(error)}
            aria-describedby={error ? errorId : undefined}
            onChange={(event) => onDraft({ ...draft, value: event.target.value })}
          />
        </Field>
      ) : null}

      {draft.mode === 'existing' ? (
        <Field label="已有分组" hint="保留目标分组的名称与设置。不加分组名前缀。">
          <Select
            ariaLabel="已有分组"
            value={draft.value}
            placeholder="选择已有分组"
            options={existingOptions}
            onChange={(next) => onDraft({ ...draft, value: next })}
            disabled={disabled}
            describedBy={error ? errorId : undefined}
            searchable
          />
        </Field>
      ) : null}

      {draft.mode === 'new' ? (
        <Field
          label="新组名"
          hint={`同名的新组会合并${prefix ? `；显示名会加分组名前缀「${prefix}」` : ''}。`}
        >
          <input
            aria-label="新组名"
            value={draft.value}
            placeholder="新组名"
            disabled={disabled}
            aria-invalid={Boolean(error)}
            aria-describedby={error ? errorId : undefined}
            onChange={(event) => onDraft({ ...draft, value: event.target.value })}
          />
        </Field>
      ) : null}

      {draft.mode === 'inherit' ? (
        <p className="hint">
          使用所属分组的目标。该分组没有单独目标时，频道随分组目标变化。
        </p>
      ) : null}

      {preview ? (
        <p className="hint">
          将进入：<strong dir="auto">{preview}</strong>
        </p>
      ) : null}

      {hints.map((hint) => (
        <p className="hint" key={hint}>
          {hint}
        </p>
      ))}

      {error ? (
        <p className="msg warn" id={errorId} role="alert">
          {error}
        </p>
      ) : null}
    </div>
  );
}

const MARGIN = 8;
const GAP = 6;
const WIDTH = 360;

/** 单频道改派气泡。窄屏改用弹窗，避免贴边裁切。 */
export function ChannelTargetPopover({
  anchor,
  source,
  row,
  override,
  existingGroups,
  inheritDisplay,
  disabled,
  onApply,
  onClose,
}: {
  anchor: HTMLElement;
  source: EditableSource;
  row: PreviewChannel;
  override?: ChannelOverride;
  existingGroups: ExistingGroupOption[];
  inheritDisplay: string | null;
  disabled?: boolean;
  onApply: (target: ChannelGroupTarget | null) => void;
  onClose: () => void;
}) {
  const sync = source.mode === 'sync';
  const currentTarget =
    override !== undefined ? channelTargetOf(override) : channelTargetFromRow(row.channel_target);
  const [draft, setDraft] = useState<TargetDraft>(() => draftFromTarget(currentTarget));
  const [error, setError] = useState('');
  const rootRef = useRef<HTMLDivElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const narrow = typeof window !== 'undefined' && window.innerWidth < 640;
  const pos = useMemo(() => {
    const r = anchor.getBoundingClientRect();
    const maxW = Math.min(WIDTH, window.innerWidth - MARGIN * 2);
    const horizontal =
      r.left + maxW > window.innerWidth - MARGIN
        ? { right: Math.max(MARGIN, window.innerWidth - r.right) }
        : { left: Math.max(MARGIN, r.left) };
    const vertical =
      window.innerHeight - r.bottom < 380
        ? { bottom: Math.max(MARGIN, window.innerHeight - r.top + GAP) }
        : { top: r.bottom + GAP };
    return { ...horizontal, ...vertical, width: maxW };
  }, [anchor]);

  useEffect(() => {
    if (narrow) return;
    const first = rootRef.current?.querySelector<HTMLElement>(
      'button, input, [tabindex]:not([tabindex="-1"])',
    );
    first?.focus({ preventScroll: true });
    const inSelectMenu = (target: EventTarget | null) =>
      target instanceof Element && target.closest('.select-menu') !== null;
    const onDown = (event: MouseEvent) => {
      const target = event.target as Node;
      if (
        rootRef.current?.contains(target) ||
        anchor.contains(target) ||
        inSelectMenu(target)
      ) {
        return;
      }
      onCloseRef.current();
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.stopPropagation();
        onCloseRef.current();
      }
    };
    const onScroll = (event: Event) => {
      if (
        rootRef.current?.contains(event.target as Node) ||
        inSelectMenu(event.target)
      ) {
        return;
      }
      onCloseRef.current();
    };
    document.addEventListener('mousedown', onDown);
    window.addEventListener('keydown', onKey);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('scroll', onScroll, true);
      anchor.focus({ preventScroll: true });
    };
  }, [narrow, anchor]);

  const apply = () => {
    const problem = validateTargetDraft(draft, sync);
    if (problem) {
      setError(problem);
      return;
    }
    setError('');
    onApply(targetOfDraft(draft));
  };

  if (narrow) {
    return (
      <Modal
        title={`设置频道分组目标：${row.raw_name || row.tvg_id || row.key}`}
        onClose={onClose}
        footer={
          <>
            {currentTarget ? (
              <button
                className="ghost"
                type="button"
                disabled={disabled}
                onClick={() => onApply(null)}
              >
                恢复跟随分组
              </button>
            ) : null}
            <button className="ghost" type="button" onClick={onClose}>
              取消
            </button>
            <button className="primary" type="button" disabled={disabled} onClick={apply}>
              应用
            </button>
          </>
        }
      >
        <p className="hint">
          频道：{row.raw_name || row.tvg_id || row.key} · 原分组：
          {row.original_group || '（无分组）'} · 分组目标：{inheritDisplay ?? '丢弃'}
        </p>
        <TargetFields
          source={source}
          draft={draft}
          onDraft={(next) => {
            setDraft(next);
            setError('');
          }}
          error={error}
          existingGroups={existingGroups}
          disabled={disabled}
          row={row}
          override={override}
          inheritDisplay={inheritDisplay}
        />
      </Modal>
    );
  }

  return createPortal(
    <div
      ref={rootRef}
      className="channel-target-popover"
      role="dialog"
      aria-modal="false"
      aria-label={`设置频道分组目标：${row.raw_name || row.tvg_id || row.key}`}
      style={pos}
    >
      <div className="channel-target-head">
        <strong>设置频道分组目标</strong>
        <span className="muted">
          频道：{row.raw_name || row.tvg_id || row.key} · 原分组：
          {row.original_group || '（无分组）'} · 分组目标：{inheritDisplay ?? '丢弃'}
        </span>
      </div>
      <TargetFields
        source={source}
        draft={draft}
        onDraft={(next) => {
          setDraft(next);
          setError('');
        }}
        error={error}
        existingGroups={existingGroups}
        disabled={disabled}
        row={row}
        override={override}
        inheritDisplay={inheritDisplay}
      />
      <div className="channel-target-actions">
        {currentTarget ? (
          <button
            className="ghost"
            type="button"
            disabled={disabled}
            onClick={() => onApply(null)}
          >
            恢复跟随分组
          </button>
        ) : (
          <span />
        )}
        <div className="row">
          <button className="ghost" type="button" onClick={onClose}>
            取消
          </button>
          <button className="primary" type="button" disabled={disabled} onClick={apply}>
            应用
          </button>
        </div>
      </div>
    </div>,
    document.body,
  );
}

/** 批量改派弹窗。 */
export function BulkTargetModal({
  source,
  existingGroups,
  count,
  existingTargets,
  skipped,
  onApply,
  onClose,
}: {
  source: EditableSource;
  existingGroups: ExistingGroupOption[];
  count: number;
  existingTargets: number;
  skipped: number;
  /** 返回错误文本；返回 null 表示成功并关闭。 */
  onApply: (target: ChannelGroupTarget | null) => string | null;
  onClose: () => void;
}) {
  const sync = source.mode === 'sync';
  const [draft, setDraft] = useState<TargetDraft>({ mode: 'map', value: '' });
  const [error, setError] = useState('');
  const apply = () => {
    const problem = validateTargetDraft(draft, sync);
    if (problem) {
      setError(problem);
      return;
    }
    const result = onApply(targetOfDraft(draft));
    if (result) {
      setError(result);
      return;
    }
    onClose();
  };
  return (
    <Modal
      title={`改派所选 ${count} 条频道`}
      onClose={onClose}
      footer={
        <>
          <button className="ghost" type="button" onClick={onClose}>
            取消
          </button>
          <button className="primary" type="button" onClick={apply}>
            应用
          </button>
        </>
      }
    >
      <TargetFields
        source={source}
        draft={draft}
        onDraft={(next) => {
          setDraft(next);
          setError('');
        }}
        error={error}
        existingGroups={existingGroups}
        row={undefined}
        override={undefined}
        bulk
      />
      <p className="hint">
        {existingTargets > 0
          ? `会覆盖所选频道已有的单独目标（其中 ${existingTargets} 条已有目标）。`
          : '所选频道当前没有单独目标。'}
        {skipped > 0 ? `全局排除的 ${skipped} 条将跳过。` : ''}
      </p>
      <p className="hint">单独目标高于原分组丢弃与组内白名单；源级过滤仍生效。</p>
    </Modal>
  );
}
