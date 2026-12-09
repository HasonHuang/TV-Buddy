/** 分组与频道融合视图。 */

import { useEffect, useMemo, useState } from 'react';

import type { ChannelOverride, PreviewChannel, PreviewGroup } from '../api';
import { Icon } from '../icons';
import { Badge, Confirm, Field, Loading, QualityChoice, Select } from '../ui';
import {
  displayGroupOf,
  groupModeOf,
  mapText,
  ownValue,
  parseMap,
  setQualityToggle,
  targetModeOf,
  unlistedModeOf,
  type EditableSource,
  type ExistingGroupOption,
} from './model';
import { ChannelTable } from './channel-table';
import { baseOverride } from './channel-view';
import { PatternListEditor } from '../pattern-list';

type ProcessMode = 'default' | 'map' | 'new' | 'existing';

/** 映射文本。编辑期间保留空行，避免回车即被解析结果抹掉。 */
function MapEditor({
  value,
  onChange,
}: {
  value: Record<string, string>;
  onChange: (next: Record<string, string>) => void;
}) {
  const [text, setText] = useState(() => mapText(value));
  const [editing, setEditing] = useState(false);
  useEffect(() => {
    if (!editing) setText(mapText(value));
  }, [value, editing]);
  return (
    <textarea
      className="multiline"
      aria-label="分组批量映射"
      spellCheck={false}
      value={text}
      onFocus={() => setEditing(true)}
      onChange={(event) => {
        setText(event.target.value);
        onChange(parseMap(event.target.value));
      }}
      onBlur={() => setEditing(false)}
    />
  );
}

export function GroupsChannels({
  draft,
  groups,
  rows,
  total,
  truncated,
  loadingRows,
  overrides,
  existingGroups,
  selected,
  disabled,
  onSelect,
  onDraft,
  onOverrides,
  qualityGroups,
  qualityChannels,
  onQualityGroups,
  onQualityChannels,
  qualityReadOnly,
  onNotice,
  onError,
}: {
  draft: EditableSource;
  groups: PreviewGroup[];
  rows: PreviewChannel[];
  total: number;
  truncated: boolean;
  loadingRows: boolean;
  overrides: Record<string, ChannelOverride>;
  existingGroups: ExistingGroupOption[];
  selected: string | null;
  disabled?: boolean;
  onSelect: (group: string | null) => void;
  onDraft: (patch: Partial<EditableSource>) => void;
  onOverrides: (next: Record<string, ChannelOverride>) => void;
  /** 源分组 → 参与 / 免检。缺键 = 继承。 */
  qualityGroups: Record<string, boolean>;
  /** 源频道规则键 → 参与 / 免检。缺键 = 继承。 */
  qualityChannels: Record<string, boolean>;
  onQualityGroups: (next: Record<string, boolean>) => void;
  onQualityChannels: (next: Record<string, boolean>) => void;
  /** 聚合源只读。 */
  qualityReadOnly?: boolean;
  onNotice: (message: string) => void;
  onError: (message: string) => void;
}) {
  const [groupQuery, setGroupQuery] = useState('');
  const [pendingMap, setPendingMap] = useState<string | null>(null);
  const [groupSelected, setGroupSelected] = useState<Set<string>>(new Set());

  const displayGroups = useMemo(
    () => buildDisplayGroups(draft, groups, existingGroups),
    [draft, groups, existingGroups],
  );

  const selectedGroup = selected
    ? groups.find((group) => group.original === selected)
    : null;
  const selectedMode: ProcessMode = selected
    ? targetModeOf(draft, selected) !== 'default'
      ? (targetModeOf(draft, selected) as ProcessMode)
      : groupModeOf(draft) === 'map' &&
          Object.prototype.hasOwnProperty.call(draft.group_map, selected)
        ? 'map'
        : 'default'
    : 'default';
  const selectedDisplay = selected ? displayGroups.get(selected) : undefined;
  const filteredGroups = groups.filter((group) => {
    const needle = groupQuery.trim().toLowerCase();
    if (!needle) return true;
    const target = displayGroups.get(group.original) ?? '丢弃';
    return `${group.original} ${target}`.toLowerCase().includes(needle);
  });

  const affected = groups.filter((group) => group.original !== selected);
  const affectedChannels = affected.reduce((sum, group) => sum + group.members, 0);
  const dropAll =
    groups.length > 0 &&
    groups.every((group) => displayGroups.get(group.original) === null);

  // 分组集合变化时，丢弃已不存在的选择。
  useEffect(() => {
    setGroupSelected((current) => {
      if (current.size === 0) return current;
      const valid = new Set(groups.map((group) => group.original));
      const next = new Set<string>();
      for (const key of current) if (valid.has(key)) next.add(key);
      return next.size === current.size ? current : next;
    });
  }, [groups]);

  const qualityOfGroup = (key: string): boolean | undefined =>
    Object.prototype.hasOwnProperty.call(qualityGroups, key) ? qualityGroups[key] : undefined;

  const qualityModeOfGroup = (key: string): '' | 'on' | 'off' => {
    const value = qualityOfGroup(key);
    return value === true ? 'on' : value === false ? 'off' : '';
  };

  const toggleGroupSelected = (key: string) => {
    setGroupSelected((current) => {
      const next = new Set(current);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const applyGroupQuality = (value: boolean | null) => {
    if (qualityReadOnly) {
      onError('聚合源不使用质量检测；切换到托管后生效。');
      return;
    }
    if (groupSelected.size === 0) return;
    const count = groupSelected.size;
    let next = { ...qualityGroups };
    for (const key of groupSelected) next = setQualityToggle(next, key, value);
    if (value !== null && Object.keys(next).length > 2000) {
      onError('源分组质量设置将超过 2000 条，已取消。请减少选择。');
      return;
    }
    onQualityGroups(next);
    setGroupSelected(new Set());
    const label = value === false ? '免检' : value === true ? '强制参与检测' : '恢复继承';
    onNotice(`分组质量检测已设为${label}：${count} 组`);
  };

  const deleteGroupKeys = (name: string, source: EditableSource): EditableSource => {
    const groupMap = { ...source.group_map };
    const mergeInto = { ...source.merge_into };
    const mergeNew = { ...source.merge_new };
    delete groupMap[name];
    delete mergeInto[name];
    delete mergeNew[name];
    return { ...source, group_map: groupMap, merge_into: mergeInto, merge_new: mergeNew };
  };

  const writeMode = (mode: ProcessMode) => {
    if (!selected) return;
    const base = deleteGroupKeys(selected, draft);
    if (mode === 'default') {
      onDraft({
        group_map: base.group_map,
        merge_into: base.merge_into,
        merge_new: base.merge_new,
      });
      return;
    }
    if (mode === 'map') {
      const current = ownValue(draft.group_map, selected);
      onDraft({
        group_mode: 'map',
        group_map: { ...base.group_map, [selected]: current || selected },
        merge_into: base.merge_into,
        merge_new: base.merge_new,
      });
      return;
    }
    if (mode === 'existing') {
      onDraft({
        group_map: base.group_map,
        merge_into: { ...base.merge_into, [selected]: ownValue(draft.merge_into, selected) },
        merge_new: base.merge_new,
      });
      return;
    }
    onDraft({
      group_map: base.group_map,
      merge_into: base.merge_into,
      merge_new: { ...base.merge_new, [selected]: ownValue(draft.merge_new, selected) || selected },
    });
  };

  const changeMode = (next: ProcessMode) => {
    if (disabled) return;
    if (next === 'map' && groupModeOf(draft) !== 'map') {
      setPendingMap(selected);
      return;
    }
    writeMode(next);
  };

  const options = [
    { value: 'default', label: '跟随默认', desc: '使用全局分组规则。' },
    { value: 'map', label: '映射为', desc: '写入映射表；会切换全局映射模式。' },
    ...(draft.mode === 'sync'
      ? [
          { value: 'existing', label: '并入已有组', desc: '保留目标组的名称与设置。' },
          { value: 'new', label: '新建组', desc: '写入新组名；同名会合并。' },
        ]
      : []),
  ];

  return (
    <div className="groups-channels">
      <details className="group-defaults">
        <summary>
          分组默认 · {groupModeOf(draft) === 'keep' ? '保留原名' : groupModeOf(draft) === 'map' ? '按映射改名' : '全部并成一组'}
          {' · '}映射外{unlistedModeOf(draft) === 'drop' ? '丢弃' : '保留'}
        </summary>
        <div className="form-grid group-defaults-grid">
          <Field label="分组方式" tip="未单独设置目标的分组使用这条规则。">
            <Select
              ariaLabel="分组方式"
              value={groupModeOf(draft)}
              options={[
                { value: 'keep', label: '保留原名', desc: '分组名不变。' },
                { value: 'map', label: '按映射改名', desc: '按映射表更换分组名。' },
                { value: 'merge', label: '全部并成一组', desc: '所有分组放进同一个分组。' },
              ]}
              onChange={(next) => onDraft({ group_mode: next })}
              compact
            />
          </Field>
          {groupModeOf(draft) === 'merge' ? (
            <Field label="合并到分组" hint="未单独设置目标的分组都放进这个分组。">
              <input
                value={draft.merge_group}
                placeholder="目标分组名"
                onChange={(event) => onDraft({ merge_group: event.target.value })}
              />
            </Field>
          ) : null}
          <Field label="映射外分组" hint="没有写进映射表的分组怎么处理。">
            <Select
              ariaLabel="映射外分组"
              value={unlistedModeOf(draft)}
              options={[
                { value: 'drop', label: '丢弃', desc: '不导入这些分组。' },
                { value: 'keep', label: '保留', desc: '按原样或合并规则导入。' },
              ]}
              onChange={(next) => onDraft({ unlisted_groups: next })}
              compact
            />
          </Field>
          {draft.mode === 'sync' ? (
            <Field label="分组名前缀" hint="只影响托管源新建的分组显示名；并入已有组时不加。">
              <input
                value={draft.group_prefix}
                placeholder="留空则保留原名"
                onChange={(event) => onDraft({ group_prefix: event.target.value })}
              />
            </Field>
          ) : null}
        </div>
        <p className="hint">
          映射表的键同时是分组选择集。映射外分组按上面的设置处理。
        </p>
        <details className="group-bulk-map">
          <summary>高级：批量映射</summary>
          <p className="hint">
            每行「源组=目标组」。应用后会切换为「按映射改名」；逐组控件与这里是同一份数据。
          </p>
          <MapEditor
            value={draft.group_map}
            onChange={(next) => onDraft({ group_map: next })}
          />
          <div className="row">
            <button
              className="ghost"
              onClick={() => {
                onDraft({ group_mode: 'map' });
                onNotice('已切换为按映射改名');
              }}
            >
              应用批量映射
            </button>
          </div>
        </details>
        {dropAll ? (
          <p className="msg warn">
            当前设置会丢弃所有分组，不会导入任何频道。请检查分组方式、映射表与「映射外分组」。
          </p>
        ) : null}
      </details>

      <details className="source-filters">
        <summary>
          源级过滤（作用于整个源） · 只保留 {draft.include.length} / 排除 {draft.exclude.length}
        </summary>
        <div className="source-filter-grid">
          <PatternListEditor
            label="源级只保留"
            hint="留空 = 全部保留；任一条命中即保留。支持 *、? 与 group:、id:、idname:、url:、name:、key: 前缀。"
            value={draft.include}
            onChange={(include) => onDraft({ include })}
            disabled={disabled}
          />
          <PatternListEditor
            label="源级排除"
            hint="留空 = 不排除；命中优先于只保留。支持同样的前缀与通配符。"
            value={draft.exclude}
            onChange={(exclude) => onDraft({ exclude })}
            disabled={disabled}
          />
        </div>
        <p className="hint">
          顺序：分组丢弃 → 全局排除 → 源级只保留 → 源级排除 → 组内只保留 → 频道动作。
          组内只保留只能进一步收窄；频道级「保留」可救回源级/组内过滤。
        </p>
        <p className="hint">
          过滤按上游原名/原分组匹配，不按改名后的名称；name: 与 key: 是精确匹配。
          全局排除在全局设置中维护。
        </p>
      </details>

      <div className="groups-split">
        <aside className="group-list" aria-label="源分组">
          <input
            type="search"
            aria-label="搜索分组"
            placeholder="搜索分组"
            value={groupQuery}
            onChange={(event) => setGroupQuery(event.target.value)}
          />
          <button
            className={`group-item all${selected === null ? ' active' : ''}`}
            aria-pressed={selected === null}
            onClick={() => onSelect(null)}
          >
            <span>全部频道</span>
            <span className="group-count">{groups.reduce((sum, group) => sum + group.total, 0)}</span>
          </button>
          {groupSelected.size > 0 ? (
            <div className="batch-bar group-batch" role="region" aria-label="分组批量操作">
              <div className="batch-info">
                <Icon name="check" size={14} />
                <span aria-live="polite">已选 {groupSelected.size} 组</span>
              </div>
              <div className="batch-row">
                <button
                  className="chip"
                  disabled={disabled || qualityReadOnly}
                  onClick={() => applyGroupQuality(false)}
                >
                  免检所选
                </button>
                <button
                  className="chip"
                  disabled={disabled || qualityReadOnly}
                  onClick={() => applyGroupQuality(true)}
                >
                  强制参与所选
                </button>
                <button
                  className="chip"
                  disabled={disabled || qualityReadOnly}
                  onClick={() => applyGroupQuality(null)}
                >
                  恢复继承
                </button>
                <button className="chip" onClick={() => setGroupSelected(new Set())}>
                  清除选择
                </button>
              </div>
              {qualityReadOnly ? (
                <p className="hint">聚合源不使用质量检测；切换到托管后生效。</p>
              ) : null}
            </div>
          ) : null}
          {filteredGroups.map((group) => {
            const target = displayGroups.get(group.original);
            const label = group.original.trim() || '（无分组）';
            const targetLabel = target === null ? '丢弃' : target ?? '—';
            const mapped = target !== null && target !== group.original;
            const primary = mapped ? targetLabel : label;
            const whitelist = draft.group_include[group.original]?.length ?? 0;
            const quality = qualityOfGroup(group.original);
            const title = mapped
              ? `${label} → ${targetLabel}${whitelist > 0 ? `（白名单 ${whitelist} 条）` : ''}`
              : target === null
                ? `${label}（丢弃）`
                : `${label}${whitelist > 0 ? `（白名单 ${whitelist} 条）` : ''}`;
            return (
              <div
                className={`group-row${selected === group.original ? ' active' : ''}`}
                key={group.original}
              >
                <input
                  type="checkbox"
                  className="group-check"
                  aria-label={`批量选择分组 ${label}（${group.total} 个频道）`}
                  checked={groupSelected.has(group.original)}
                  disabled={disabled || qualityReadOnly}
                  onChange={() => toggleGroupSelected(group.original)}
                />
                <button
                  className={`group-item${selected === group.original ? ' active' : ''}`}
                  aria-pressed={selected === group.original}
                  aria-label={`${label}，最终分组：${targetLabel}，${group.total} 条${
                    whitelist > 0 ? `，组内白名单 ${whitelist} 条` : ''
                  }`}
                  onClick={() => onSelect(group.original)}
                >
                  <span className="group-name" title={title} dir="auto">
                    {primary}
                  </span>
                  <span className="group-tail">
                    {whitelist > 0 ? (
                      <span className="group-flag" title={`组内白名单 ${whitelist} 条规则`}>
                        白
                      </span>
                    ) : null}
                    {target === null ? <Badge tone="warn">丢弃</Badge> : null}
                    <span className="group-count">{group.total}</span>
                  </span>
                </button>
                {quality === false ? (
                  <Badge tone="muted">免检</Badge>
                ) : quality === true ? (
                  <Badge tone="info">参与检测</Badge>
                ) : null}
              </div>
            );
          })}
          {groups.length === 0 ? <p className="muted">读取频道后显示分组。</p> : null}
        </aside>

        <section className="group-main" aria-label={selected ? `分组 ${selected}` : '全部频道'}>
          {selectedGroup ? (
            <div className="group-process">
              <div className="group-process-head">
                <strong dir="auto">{selectedGroup.original}</strong>
                <span className="muted">
                  组内 {selectedGroup.total} · 命中 {selectedGroup.after_group_include} · 组内过滤{' '}
                  {selectedGroup.group_not_in_include} · 救回 {selectedGroup.kept_rescued} · 可见{' '}
                  {selectedGroup.visible}
                </span>
              </div>
              <div className="group-quality-row">
                <span className="group-quality-label">质量检测</span>
                <QualityChoice
                  value={qualityModeOfGroup(selectedGroup.original)}
                  disabled={disabled || qualityReadOnly}
                  descriptions={{
                    '': '跟随源级与全局设置。',
                    on: '本组频道参与检测，覆盖源级免检。',
                    off: '本组频道免检。更具体的频道仍可强制参与。',
                  }}
                  onChange={(next) =>
                    onQualityGroups(
                      setQualityToggle(
                        qualityGroups,
                        selectedGroup.original,
                        next === '' ? null : next === 'on',
                      ),
                    )
                  }
                />
              </div>
              {qualityReadOnly ? (
                <p className="hint">聚合源不使用质量检测；切换到托管后生效。</p>
              ) : null}
              <div className="group-process-controls">
                <Select
                  ariaLabel={`${selectedGroup.original} 目标方式`}
                  value={selectedMode}
                  options={options}
                  onChange={(next) => changeMode(next as ProcessMode)}
                  disabled={disabled}
                  compact
                />
                {selectedMode === 'map' ? (
                  <input
                    aria-label={`${selectedGroup.original} 映射目标`}
                    value={ownValue(draft.group_map, selectedGroup.original)}
                    placeholder="目标分组名"
                    disabled={disabled}
                    onChange={(event) =>
                      onDraft({
                        group_map: {
                          ...draft.group_map,
                          [selectedGroup.original]: event.target.value,
                        },
                      })
                    }
                  />
                ) : null}
                {selectedMode === 'existing' ? (
                  <Select
                    ariaLabel={`${selectedGroup.original} 并入分组`}
                    value={ownValue(draft.merge_into, selectedGroup.original)}
                    placeholder="选择已有分组"
                    options={[
                      { value: '', label: '选择已有分组' },
                      ...existingGroups.map((group) => ({
                        value: group.id,
                        label: group.name,
                      })),
                    ]}
                    disabled={disabled}
                    onChange={(next) =>
                      onDraft({
                        merge_into: {
                          ...draft.merge_into,
                          [selectedGroup.original]: next,
                        },
                      })
                    }
                    compact
                  />
                ) : null}
                {selectedMode === 'new' ? (
                  <input
                    aria-label={`${selectedGroup.original} 新组名`}
                    value={ownValue(draft.merge_new, selectedGroup.original)}
                    placeholder="新组名"
                    disabled={disabled}
                    onChange={(event) =>
                      onDraft({
                        merge_new: {
                          ...draft.merge_new,
                          [selectedGroup.original]: event.target.value,
                        },
                      })
                    }
                  />
                ) : null}
              </div>
              <div className="group-whitelist">
                <div className="row between">
                  <strong>组内只保留</strong>
                  <span className="muted">
                    {(draft.group_include[selectedGroup.original] ?? []).length > 0
                      ? `白名单 ${(draft.group_include[selectedGroup.original] ?? []).length} 条规则`
                      : '全部保留'}
                  </span>
                </div>
                {selectedDisplay === null ? (
                  <p className="hint">分组目标为「丢弃」，不会导入；白名单暂不生效。</p>
                ) : (
                  <PatternListEditor
                    label={`${selectedGroup.original} 组内白名单`}
                    hint="留空 = 全部保留；未匹配频道不导入；以后新增频道默认不保留；源级过滤仍会生效。"
                    value={draft.group_include[selectedGroup.original] ?? []}
                    onChange={(patterns) => {
                      const next = { ...draft.group_include };
                      if (patterns.length > 0) next[selectedGroup.original] = patterns;
                      else delete next[selectedGroup.original];
                      onDraft({ group_include: next });
                    }}
                    disabled={disabled}
                  />
                )}
              </div>
              <p className="hint">
                最终分组：
                <span dir="auto">{selectedDisplay === null ? '丢弃' : selectedDisplay ?? '—'}</span>。
                组内白名单只作用于这个上游分组；映射到同一目标的其他分组不受影响。
              </p>
            </div>
          ) : (
            <div className="group-process">
              <strong>全部频道</strong>
              <span className="muted">选择左侧分组可处理该组；全选只作用于当前筛选结果。</span>
            </div>
          )}

          {loadingRows ? (
            <Loading text="正在加载当前分组…" compact />
          ) : (
            <ChannelTable
              rows={rows}
              total={total}
              truncated={truncated}
              overrides={overrides}
              displayGroups={displayGroups}
              scopeKey={selected ?? 'all'}
              groupKey={selected}
              disabled={disabled}
              onChange={onOverrides}
              onWhitelist={(patterns, keepKeys) => {
                const next = { ...draft.group_include };
                if (patterns.length > 0) next[selected ?? ''] = patterns;
                else delete next[selected ?? ''];
                onDraft({ group_include: next });
                if (keepKeys.length > 0) {
                  const nextOverrides = { ...overrides };
                  for (const key of keepKeys) {
                    const row = rows.find((item) => item.key === key);
                    if (row) {
                      nextOverrides[key] = {
                        ...baseOverride(row, nextOverrides[key]),
                        action: 'keep',
                      };
                    }
                  }
                  onOverrides(nextOverrides);
                }
              }}
              onNotice={onNotice}
              qualityChannels={qualityChannels}
              onQualityChannels={onQualityChannels}
              qualityReadOnly={qualityReadOnly}
              onError={onError}
            />
          )}
        </section>
      </div>

      {pendingMap ? (
        <Confirm
          title="切换为映射模式？"
          text={`当前分组方式是「${
            groupModeOf(draft) === 'merge' ? '全部并成一组' : '保留原名'
          }」。切换后，未映射的分组将按「映射外分组：${
            unlistedModeOf(draft) === 'drop' ? '丢弃' : '保留'
          }」处理。影响 ${affected.length} 个其他分组、约 ${affectedChannels} 个频道。`}
          confirmText="切换并映射"
          tone="primary"
          onCancel={() => setPendingMap(null)}
          onConfirm={() => {
            writeMode('map');
            setPendingMap(null);
          }}
        />
      ) : null}
    </div>
  );
}

/** 供工作台构建最终分组显示。 */
export function buildDisplayGroups(
  draft: EditableSource,
  groups: PreviewGroup[],
  existingGroups: ExistingGroupOption[],
): Map<string, string | null> {
  const resolve = (id: string) =>
    existingGroups.find((group) => group.id === id)?.name ?? '（目标分组已删除）';
  const map = new Map<string, string | null>();
  for (const group of groups) {
    map.set(
      group.original,
      displayGroupOf(draft, group.original, resolve, unlistedModeOf(draft) === 'drop'),
    );
  }
  return map;
}
