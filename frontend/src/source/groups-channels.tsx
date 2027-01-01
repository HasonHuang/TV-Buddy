/** 分组与频道融合视图。 */

import { useEffect, useMemo, useState } from 'react';

import type { ChannelOverride, PreviewChannel, PreviewGroup } from '../api';
import { Badge, Confirm, Field, Loading, QualityChoice, Select } from '../ui';
import {
  displayGroupOf,
  groupModeOf,
  mapText,
  ownValue,
  parseMap,
  prefixFor,
  setQualityToggle,
  targetModeOf,
  unlistedModeOf,
  MAX_CHANNEL_OVERRIDES,
  overrideCount,
  type EditableSource,
  type ExistingGroupOption,
} from './model';
import { ChannelTable } from './channel-table';
import { baseOverride, migrateRowOverride } from './channel-view';
import type { NameSuggestion } from './name-suggest';
import { PatternListEditor } from '../pattern-list';
import type { PreviewRequest } from '../player/PreviewButton';
import type { GlobalQuality } from '../quality-override';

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
  suggestions,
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
  globalQuality,
  onNotice,
  onError,
  onPreview,
}: {
  draft: EditableSource;
  groups: PreviewGroup[];
  rows: PreviewChannel[];
  total: number;
  truncated: boolean;
  loadingRows: boolean;
  overrides: Record<string, ChannelOverride>;
  existingGroups: ExistingGroupOption[];
  /** 已读取的频道名；用于过滤与白名单建议。 */
  suggestions?: NameSuggestion[];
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
  /** 全局质量开关；关闭时本页设置仅保存不生效。 */
  globalQuality?: GlobalQuality;
  onNotice: (message: string) => void;
  onError: (message: string) => void;
  onPreview: (request: PreviewRequest) => void;
}) {
  const [groupQuery, setGroupQuery] = useState('');
  const [pendingMap, setPendingMap] = useState<string | null>(null);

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
  const groupSuggestions = useMemo(
    () =>
      selected && suggestions
        ? suggestions.filter((item) => item.groups.includes(selected))
        : undefined,
    [selected, suggestions],
  );
  const selectedPatterns = selectedGroup
    ? draft.group_include[selectedGroup.original] ?? []
    : [];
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
  const totalChannelTargets = groups.reduce(
    (sum, group) => sum + (group.channel_targets ?? 0),
    0,
  );
  const selectedTargetGroups = selectedGroup
    ? [...(selectedGroup.channel_target_groups ?? [])].sort(
        (left, right) => right.count - left.count || left.name.localeCompare(right.name),
      )
    : [];
  const targetPrefix = draft.mode === 'sync' ? prefixFor(draft.group_prefix) : '';
  const targetGroupName = (item: { name: string; mode: string; inherit?: boolean }) => {
    if (item.inherit) return selectedDisplay ?? item.name;
    return item.mode === 'existing' ? item.name : `${targetPrefix}${item.name}`;
  };
  const selectedTargets = selectedGroup?.channel_targets ?? 0;
  const targetSummaryTitle =
    selectedTargetGroups.length > 3
      ? `单独改派：${selectedTargetGroups
          .map((item) => `${targetGroupName(item)} ${item.count} 条`)
          .join(' · ')}`
      : undefined;
  const selectedAllTargeted =
    Boolean(selectedGroup) &&
    selectedGroup!.total > 0 &&
    selectedTargets >= selectedGroup!.total;


  const qualityOfGroup = (key: string): boolean | undefined =>
    Object.prototype.hasOwnProperty.call(qualityGroups, key) ? qualityGroups[key] : undefined;

  const qualityModeOfGroup = (key: string): '' | 'on' | 'off' => {
    const value = qualityOfGroup(key);
    return value === true ? 'on' : value === false ? 'off' : '';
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
      const target = ownValue(draft.merge_into, selected);
      onDraft({
        // 还没选目标时先保留原组，避免「映射外丢弃」把组立刻丢掉。
        group_map: target
          ? base.group_map
          : { ...base.group_map, [selected]: selected },
        merge_into: { ...base.merge_into, [selected]: target },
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

  const globalQualityOff = globalQuality === 'off';

  return (
    <div className="groups-channels">
      {globalQualityOff ? (
        <p className="hint">全局质量检测已关闭；以下质量设置保存后在开启时生效。</p>
      ) : null}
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
            当前设置会丢弃所有没有单独目标的分组频道。
            {totalChannelTargets > 0
              ? `已有 ${totalChannelTargets} 条频道设置了单独目标（仍受源级与全局过滤影响）。`
              : '不会导入任何频道。'}
            请检查分组方式、映射表与「映射外分组」。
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
            hint="留空 = 全部保留；命中任一条即保留。"
            value={draft.include}
            onChange={(include) => onDraft({ include })}
            suggestions={suggestions}
            disabled={disabled}
          />
          <PatternListEditor
            label="源级排除"
            hint="留空 = 不排除；命中优先于只保留。"
            value={draft.exclude}
            onChange={(exclude) => onDraft({ exclude })}
            suggestions={suggestions}
            disabled={disabled}
          />
        </div>
        <details className="pattern-help">
          <summary>规则说明</summary>
          <p className="hint">
            支持 *、? 与 group:、id:、idname:、url:、name:、key:
            前缀。过滤按上游原名/原分组匹配，不按改名后的名称；name: 与 key: 是精确匹配。
          </p>
          <p className="hint">
            读取频道后可点选频道名；点选添加原名，直接输入片段按包含匹配。
          </p>
          <p className="hint">
            顺序：分组丢弃 → 全局排除 → 源级只保留 → 源级排除 → 组内只保留 → 频道动作。
            组内只保留只能进一步收窄；频道级「保留」可救回源级/组内过滤。
          </p>
        </details>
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
          {filteredGroups.map((group) => {
            const target = displayGroups.get(group.original);
            const label = group.original.trim() || '（无分组）';
            const targetLabel = target === null ? '丢弃' : target ?? '—';
            const mapped = target !== null && target !== group.original;
            const primary = mapped ? targetLabel : label;
            const whitelist = draft.group_include[group.original]?.length ?? 0;
            const quality = qualityOfGroup(group.original);
            const targeted = group.channel_targets ?? 0;
            const globalMatched = group.global_matches ?? 0;
            const title = `${
              mapped
                ? `${label} → ${targetLabel}`
                : target === null
                  ? `${label}（丢弃）`
                  : label
            }${
              whitelist > 0 ? `（白名单 ${whitelist} 条）` : ''
            }${targeted > 0 ? `（改派 ${targeted} 条）` : ''}${
              globalMatched > 0 ? `（全局规则命中 ${globalMatched} 条）` : ''
            }`;
            return (
              <div
                className={`group-row${selected === group.original ? ' active' : ''}`}
                key={group.original}
              >
                <button
                  className={`group-item${selected === group.original ? ' active' : ''}`}
                  aria-pressed={selected === group.original}
                  aria-label={`${label}，最终分组：${targetLabel}，${group.total} 条${
                    whitelist > 0 ? `，组内白名单 ${whitelist} 条` : ''
                  }${targeted > 0 ? `，单独改派 ${targeted} 条` : ''}${
                    globalMatched > 0 ? `，全局规则命中 ${globalMatched} 条` : ''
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
                    {targeted > 0 ? (
                      <span
                        title={`本组 ${targeted} 条频道单独改派到其他分组`}
                        className="group-target-badge"
                      >
                        <Badge tone="info">改派 {targeted}</Badge>
                      </span>
                    ) : null}
                    {globalMatched > 0 ? (
                      <span
                        title={`本组 ${globalMatched} 条频道由全局频道匹配规则改派`}
                        className="group-target-badge"
                      >
                        <Badge tone="info">规则 {globalMatched}</Badge>
                      </span>
                    ) : null}
                    {target === null ? <Badge tone="warn">丢弃</Badge> : null}
                    <span className="group-count">{group.total}</span>
                  </span>
                </button>
                {!globalQualityOff && quality === false ? (
                  <Badge tone="muted">免检</Badge>
                ) : !globalQualityOff && quality === true ? (
                  <Badge tone="info">必检</Badge>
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
                    on: '本组频道必检，覆盖源级免检。',
                    off: '本组频道免检。更具体的频道仍可设为必检。',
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
              {globalQualityOff ? (
                <p className="hint">全局质量检测已关闭；本组设置保存后在开启时生效。</p>
              ) : null}
              <div className="group-process-controls">
                <span className="group-quality-label">分组目标</span>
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
                {selectedMode === 'existing' &&
                ownValue(draft.merge_into, selectedGroup.original).trim() === '' ? (
                  <span className="hint">请选择目标分组；未选择前先按原名保留。</span>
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
              <p className="hint">
                分组内未单独设置的频道使用此目标。频道可在下方单独改派。
              </p>
              {selectedTargets > 0 ? (
                <div className="group-target-summary">
                  <span title={targetSummaryTitle}>
                    单独改派 {selectedTargets} 条：
                    {selectedTargetGroups.slice(0, 3).map((item, index) => (
                      <span key={`${item.name}-${item.mode}-${item.inherit ? '1' : '0'}`}>
                        {index > 0 ? ' · ' : ''}
                        {targetGroupName(item)} {item.count} 条
                      </span>
                    ))}
                    {selectedTargetGroups.length > 3
                      ? ` · 等 ${selectedTargetGroups.length} 个分组`
                      : ''}
                  </span>
                  {selectedAllTargeted ? (
                    <p className="hint">本组全部频道已单独改派，分组目标暂不生效。</p>
                  ) : null}
                  {selectedDisplay === null ? (
                    <p className="msg warn">
                      分组默认丢弃；{selectedTargets} 条频道设置了单独目标（仍受源级与全局过滤影响）。
                    </p>
                  ) : null}
                </div>
              ) : null}
              <div className="group-whitelist">
                <div className="row between">
                  <strong>组内只保留</strong>
                  <span className="muted">
                    {selectedPatterns.length > 0
                      ? `白名单 ${selectedPatterns.length} 条规则${
                          selectedDisplay === null ? '（暂不生效）' : ''
                        }`
                      : selectedDisplay === null
                        ? '分组被丢弃'
                        : '全部保留'}
                  </span>
                </div>
                <PatternListEditor
                  label={`${selectedGroup.original} 组内白名单`}
                  hint={
                    selectedDisplay === null
                      ? '添加规则后自动保留该组；其他频道不导入。'
                      : '留空 = 全部保留；其他频道和新增频道不导入。'
                  }
                  value={selectedPatterns}
                  suggestions={groupSuggestions}
                  suggestionPrefix="name:"
                  hideHead
                  onChange={(patterns) => {
                    const next = { ...draft.group_include };
                    if (patterns.length > 0) next[selectedGroup.original] = patterns;
                    else delete next[selectedGroup.original];
                    const patch: Partial<EditableSource> = { group_include: next };
                    if (patterns.length > 0 && selectedDisplay === null) {
                      // 加入映射表即可取消丢弃；不切换全局分组方式。
                      patch.group_map = {
                        ...draft.group_map,
                        [selectedGroup.original]: selectedGroup.original,
                      };
                    }
                    onDraft(patch);
                  }}
                  disabled={disabled}
                />
              </div>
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
              source={draft}
              existingGroups={existingGroups}
              rows={rows}
              total={total}
              truncated={truncated}
              overrides={overrides}
              displayGroups={displayGroups}
              scopeKey={selected ?? 'all'}
              groupKey={selected}
              disabled={disabled}
              onChange={onOverrides}
              globalQuality={globalQuality}
              onWhitelist={(patterns, keepKeys) => {
                if (!selected) return false;
                let nextOverrides = overrides;
                if (keepKeys.length > 0) {
                  nextOverrides = { ...overrides };
                  for (const key of keepKeys) {
                    const row = rows.find((item) => item.key === key);
                    if (row) {
                      nextOverrides = migrateRowOverride(nextOverrides, row);
                      nextOverrides[key] = {
                        ...baseOverride(row, nextOverrides[key]),
                        action: 'keep',
                      };
                    }
                  }
                  if (overrideCount(nextOverrides) > MAX_CHANNEL_OVERRIDES) {
                    onNotice(
                      `频道覆盖将超过 ${MAX_CHANNEL_OVERRIDES} 条上限，已取消。请减少选择后重试。`,
                    );
                    return false;
                  }
                }
                const next = { ...draft.group_include };
                if (patterns.length > 0) next[selected] = patterns;
                else delete next[selected];
                const patch: Partial<EditableSource> = { group_include: next };
                if (patterns.length > 0 && displayGroups.get(selected) === null) {
                  // 「组内只保留」可直接把被丢弃的分组保留下来；不切换全局分组方式。
                  patch.group_map = { ...draft.group_map, [selected]: selected };
                }
                onDraft(patch);
                if (keepKeys.length > 0) onOverrides(nextOverrides);
                return true;
              }}
              onNotice={onNotice}
              qualityChannels={qualityChannels}
              onQualityChannels={onQualityChannels}
              qualityReadOnly={qualityReadOnly}
              onError={onError}
              onPreview={onPreview}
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
          }」处理。影响 ${affected.length} 个其他分组、约 ${affectedChannels} 个频道。频道单独改派不受影响。`}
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
