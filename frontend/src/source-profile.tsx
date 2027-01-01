/**
 * 订阅源配置档案的导出与导入向导。
 *
 * 档案由所选订阅源与全局 `[playlist]` 设置组成。导入分步处理冲突、
 * 全局设置与分组引用，最后整批提交。
 */

import { useMemo, useRef, useState, type ChangeEvent, type ReactNode } from 'react';

import { api } from './api';
import { Badge, Field, Modal, Select } from './ui';

export type ProfileExportSource = {
  id: string;
  name: string;
  mode: string;
  url: string;
};

export type ProfileGroupOption = {
  id: string;
  name: string;
  origin?: string;
};

type InspectExisting = {
  id: string;
  name: string;
  mode: string;
  enabled: boolean;
  channels: number;
  leaves_sync: boolean;
  keep_content_required: boolean;
};

type InspectSource = {
  index: number;
  id: string;
  name: string;
  url: string;
  mode: string;
  enabled: boolean;
  conflict: boolean;
  existing?: InspectExisting | null;
};

type InspectProfile = {
  name_rules: number;
  group_matches: number;
  global_exclude: number;
  sync_enabled: boolean;
  sync_schedule: string;
  sync_interval_secs: number;
  sync_daily_times: string[];
  merge_position: string;
  merge_ttl_secs: number;
};

type GroupRefOwner = {
  kind: string;
  source_id?: string;
  source_name?: string;
  rule_id?: string;
  label: string;
};

type InspectGroupRef = {
  group_id: string;
  bundle?: { name: string; origin: string } | null;
  local?: { name: string; origin: string } | null;
  refs: GroupRefOwner[];
};

type InspectReport = {
  format: string;
  version: number;
  app_version?: string;
  exported_at?: number;
  sources: InspectSource[];
  profile?: InspectProfile | null;
  group_refs: InspectGroupRef[];
  missing_source_refs: { rule_id: string; source_id: string }[];
};

type ImportResult = {
  ok: boolean;
  imported: number;
  overwritten: number;
  skipped: number;
  new_ids: { old_id: string; new_id: string; name: string }[];
  applied_profile: boolean;
  disabled_rules: string[];
  mapped_groups: number;
  detached_channels?: number;
};

type DecisionAction = 'create' | 'skip' | 'overwrite' | 'new_id';
type Decision = { action: DecisionAction; keep_content: boolean };

type Step = 'choose' | 'options' | 'refs' | 'confirm' | 'done';

function modeBadge(mode: string) {
  return mode === 'sync' ? <Badge tone="info">托管</Badge> : <Badge tone="muted">聚合</Badge>;
}

function profileScheduleText(profile: InspectProfile): string {
  if (profile.sync_schedule === 'daily') {
    return `每天定时 ${profile.sync_daily_times.join('、') || '未设置'}`;
  }
  return `间隔同步 ${profile.sync_interval_secs} 秒`;
}

function ownerText(owner: GroupRefOwner): string {
  const sourceName = owner.source_name || owner.source_id || '未知源';
  if (owner.kind === 'merge_into') {
    return `源「${sourceName}」的上游分组「${owner.label}」并入该分组`;
  }
  if (owner.kind === 'channel_target') {
    return `源「${sourceName}」的频道覆盖 ${owner.label} 指向该分组`;
  }
  return `全局匹配规则 ${owner.rule_id || owner.label}`;
}

function refNeedsAction(ref: InspectGroupRef, applyProfile: boolean): boolean {
  const hasRule = ref.refs.some((owner) => owner.kind === 'group_match');
  const hasSource = ref.refs.some((owner) => owner.kind !== 'group_match');
  const ruleBroken =
    applyProfile && hasRule && (!ref.local || ref.local.origin === 'sync');
  const sourceBroken = hasSource && !ref.local;
  return ruleBroken || sourceBroken;
}

/** 导出订阅源配置档案。选择源后下载 JSON。 */
export function SourceExportDialog({
  sources,
  onClose,
  onExported,
  onError,
}: {
  sources: ProfileExportSource[];
  onClose: () => void;
  onExported: (count: number) => void;
  onError: (message: string) => void;
}) {
  const [selected, setSelected] = useState<Set<string>>(
    () => new Set(sources.map((source) => source.id)),
  );
  const [busy, setBusy] = useState(false);

  const toggle = (id: string) => {
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const exportSelected = async () => {
    const ids = sources.filter((source) => selected.has(source.id)).map((source) => source.id);
    if (ids.length === 0) return;
    setBusy(true);
    try {
      const query = ids.map((id) => `ids=${encodeURIComponent(id)}`).join('&');
      const data = await api<unknown>('GET', `/playlist/profile/export?${query}`);
      const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = 'tv-buddy-sources.json';
      anchor.click();
      URL.revokeObjectURL(url);
      onExported(ids.length);
      onClose();
    } catch (error) {
      onError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      title="导出订阅源配置"
      onClose={() => {
        if (!busy) onClose();
      }}
      footer={
        <>
          <button className="ghost" disabled={busy} onClick={onClose}>
            取消
          </button>
          <button disabled={busy || selected.size === 0} onClick={() => void exportSelected()}>
            {busy ? '导出中…' : `导出 ${selected.size} 个源`}
          </button>
        </>
      }
    >
      <p className="hint">
        档案包含所选订阅源与当前全局配置档案（全局名称规则、全局匹配规则、全局同步与聚合设置）。导出的是已保存配置。
      </p>
      <p className="msg warn">档案包含请求头、代理密码与源地址，请妥善保管。</p>
      <div className="profile-actions">
        <button
          className="ghost"
          type="button"
          onClick={() => setSelected(new Set(sources.map((source) => source.id)))}
        >
          全选
        </button>
        <button className="ghost" type="button" onClick={() => setSelected(new Set())}>
          全不选
        </button>
        <span className="muted">
          已选 {selected.size} / {sources.length}
        </span>
      </div>
      <div className="checkbox-list profile-source-list">
        {sources.map((source) => (
          <label className="check" key={source.id}>
            <input
              type="checkbox"
              checked={selected.has(source.id)}
              onChange={() => toggle(source.id)}
            />
            <span>{source.name || source.id}</span>
            {modeBadge(source.mode)}
            <span className="profile-item-sub mono">{source.url}</span>
          </label>
        ))}
      </div>
    </Modal>
  );
}

/** 导入订阅源配置档案的向导。 */
export function SourceImportWizard({
  groups,
  globalDirty,
  onClose,
  onImported,
}: {
  groups: ProfileGroupOption[];
  globalDirty: boolean;
  onClose: () => void;
  onImported: (appliedProfile: boolean) => void;
}) {
  const [step, setStep] = useState<Step>('choose');
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [profileValue, setProfileValue] = useState<Record<string, unknown> | null>(null);
  const [report, setReport] = useState<InspectReport | null>(null);
  const [decisions, setDecisions] = useState<Record<number, Decision>>({});
  const [applyProfile, setApplyProfile] = useState(true);
  const [groupMap, setGroupMap] = useState<Record<string, string>>({});
  const [result, setResult] = useState<ImportResult | null>(null);
  const fileRef = useRef<HTMLInputElement>(null);

  const actionableRefs = useMemo(
    () => (report ? report.group_refs.filter((ref) => refNeedsAction(ref, applyProfile)) : []),
    [report, applyProfile],
  );

  const updateDecision = (index: number, patch: Partial<Decision>) => {
    setDecisions((current) => ({
      ...current,
      [index]: {
        ...(current[index] ?? { action: 'create', keep_content: true }),
        ...patch,
      },
    }));
  };

  const setAllConflicts = (action: DecisionAction) => {
    if (!report) return;
    setDecisions((current) => {
      const next = { ...current };
      for (const item of report.sources) {
        if (!item.conflict) continue;
        next[item.index] = {
          ...(current[item.index] ?? { action: 'create', keep_content: true }),
          action,
        };
      }
      return next;
    });
  };

  const chooseFile = async (event: ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0];
    event.target.value = '';
    if (!file) return;
    try {
      setText(await file.text());
      setError('');
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const inspect = async () => {
    setBusy(true);
    setError('');
    try {
      let parsed: unknown;
      try {
        parsed = JSON.parse(text);
      } catch {
        throw new Error('档案不是合法 JSON');
      }
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        throw new Error('配置档案必须是 JSON 对象');
      }
      const nextReport = await api<InspectReport>('POST', '/playlist/profile/inspect', parsed);
      const nextDecisions: Record<number, Decision> = {};
      for (const item of nextReport.sources) {
        nextDecisions[item.index] = {
          action: item.conflict ? 'skip' : 'create',
          keep_content: true,
        };
      }
      setProfileValue(parsed as Record<string, unknown>);
      setReport(nextReport);
      setDecisions(nextDecisions);
      setApplyProfile(Boolean(nextReport.profile));
      setGroupMap({});
      setStep('options');
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const nextFromOptions = () => {
    setError('');
    setStep(actionableRefs.length > 0 ? 'refs' : 'confirm');
  };

  const submit = async () => {
    if (!report || !profileValue) return;
    setBusy(true);
    setError('');
    try {
      const payload = {
        profile: profileValue,
        decisions: report.sources.map(
          (item) => decisions[item.index] ?? { action: 'create', keep_content: true },
        ),
        apply_profile: Boolean(report.profile) && applyProfile,
        group_map: Object.fromEntries(
          Object.entries(groupMap).filter(([, value]) => value !== ''),
        ),
      };
      const response = await api<ImportResult>('POST', '/playlist/profile/import', payload);
      setResult(response);
      setStep('done');
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const close = () => {
    if (!busy) onClose();
  };

  const counts = useMemo(() => {
    const next = { create: 0, newId: 0, overwrite: 0, skip: 0 };
    if (!report) return next;
    for (const item of report.sources) {
      const decision = decisions[item.index];
      if (!item.conflict) {
        next.create += 1;
      } else if (decision?.action === 'skip') {
        next.skip += 1;
      } else if (decision?.action === 'overwrite') {
        next.overwrite += 1;
      } else if (decision?.action === 'new_id') {
        next.newId += 1;
      } else {
        next.create += 1;
      }
    }
    return next;
  }, [report, decisions]);

  const missingSourceLines = useMemo(() => {
    if (!report) return [];
    const byRule = new Map<string, string[]>();
    for (const item of report.missing_source_refs) {
      const list = byRule.get(item.rule_id) ?? [];
      list.push(item.source_id);
      byRule.set(item.rule_id, list);
    }
    return [...byRule.entries()].map(
      ([ruleId, sourceIds]) => `${ruleId} → ${sourceIds.join('、')}`,
    );
  }, [report]);

  const stepLabels = useMemo(() => {
    const labels = ['源与全局'];
    if (actionableRefs.length > 0) labels.push('分组引用');
    labels.push('确认');
    return labels;
  }, [actionableRefs.length]);

  const currentStepIndex =
    step === 'options' ? 0 : step === 'refs' ? 1 : step === 'confirm' ? stepLabels.length - 1 : -1;

  const profileBlock = report?.profile ? (
    <div className="profile-block">
      <label className="check">
        <input
          type="checkbox"
          checked={applyProfile}
          onChange={(event) => {
            setApplyProfile(event.target.checked);
            setGroupMap({});
          }}
        />
        <span>应用档案中的全局配置</span>
      </label>
      <p className="hint">
        全局名称规则 {report.profile.name_rules} 条 · 全局匹配规则{' '}
        {report.profile.group_matches} 条 · 全局排除 {report.profile.global_exclude} 条 ·{' '}
        {profileScheduleText(report.profile)}
      </p>
      {applyProfile ? (
        <p className="msg warn">
          会覆盖本机现有全局设置{globalDirty ? '；当前未保存的全局设置修改也会丢失' : ''}。
        </p>
      ) : (
        <p className="hint">只导入订阅源，保留本机全局设置。</p>
      )}
    </div>
  ) : null;

  let footer: ReactNode;
  if (step === 'choose') {
    footer = (
      <>
        <button className="ghost" disabled={busy} onClick={close}>
          取消
        </button>
        <button disabled={busy || text.trim() === ''} onClick={() => void inspect()}>
          {busy ? '检查中…' : '下一步'}
        </button>
      </>
    );
  } else if (step === 'options') {
    footer = (
      <>
        <button className="ghost" disabled={busy} onClick={() => setStep('choose')}>
          上一步
        </button>
        <button onClick={nextFromOptions}>下一步</button>
      </>
    );
  } else if (step === 'refs') {
    footer = (
      <>
        <button className="ghost" disabled={busy} onClick={() => setStep('options')}>
          上一步
        </button>
        <button onClick={() => setStep('confirm')}>下一步</button>
      </>
    );
  } else if (step === 'confirm') {
    footer = (
      <>
        <button
          className="ghost"
          disabled={busy}
          onClick={() => setStep(actionableRefs.length > 0 ? 'refs' : 'options')}
        >
          上一步
        </button>
        <button disabled={busy} onClick={() => void submit()}>
          {busy ? '导入中…' : '导入'}
        </button>
      </>
    );
  } else {
    footer = (
      <button
        onClick={() => {
          if (result) onImported(Boolean(result.applied_profile));
          onClose();
        }}
      >
        完成
      </button>
    );
  }

  return (
    <Modal
      title="导入订阅源配置"
      className="profile-wizard-modal"
      onClose={close}
      footer={footer}
    >
      {report && step !== 'done' ? (
        <ol className="profile-steps" aria-label="导入步骤">
          {stepLabels.map((label, index) => (
            <li
              key={label}
              className={
                index === currentStepIndex
                  ? 'profile-step active'
                  : index < currentStepIndex
                    ? 'profile-step done'
                    : 'profile-step'
              }
              aria-current={index === currentStepIndex ? 'step' : undefined}
            >
              <span className="profile-step-number">{index + 1}</span>
              {label}
            </li>
          ))}
        </ol>
      ) : null}

      {error ? (
        <p className="msg danger" role="alert">
          {error}
        </p>
      ) : null}

      {step === 'choose' ? (
        <>
          <p className="hint">
            粘贴配置档案 JSON，或选择之前导出的文件。档案由本面板的「导出」生成。
          </p>
          <div className="profile-actions">
            <input
              ref={fileRef}
              type="file"
              accept=".json,application/json"
              hidden
              onChange={(event) => void chooseFile(event)}
            />
            <button
              className="ghost"
              type="button"
              onClick={() => fileRef.current?.click()}
            >
              选择文件
            </button>
          </div>
          <Field
            label="配置档案 JSON"
            tip="包含订阅源配置与全局配置档案。导入前不会修改任何设置。"
          >
            <textarea
              className="multiline profile-json"
              aria-label="配置档案 JSON"
              spellCheck={false}
              placeholder='{"format":"tv-buddy-source-profile","version":1,"sources":[…]}'
              value={text}
              onChange={(event) => setText(event.target.value)}
            />
          </Field>
          <p className="msg warn">
            档案包含请求头、代理密码与源地址。只导入可信文件；导入会保留这些值。
          </p>
        </>
      ) : null}

      {step === 'options' && report ? (
        <>
          {profileBlock}
          {report.sources.length === 0 ? (
            <p className="hint">档案不含订阅源。</p>
          ) : (
            <>
              {report.sources.some((item) => item.conflict) ? (
                <div className="profile-actions">
                  <span className="muted">冲突处理</span>
                  <button
                    className="ghost"
                    type="button"
                    onClick={() => setAllConflicts('skip')}
                  >
                    全部跳过
                  </button>
                  <button
                    className="ghost"
                    type="button"
                    onClick={() => setAllConflicts('overwrite')}
                  >
                    全部覆盖
                  </button>
                  <button
                    className="ghost"
                    type="button"
                    onClick={() => setAllConflicts('new_id')}
                  >
                    全部新建 ID
                  </button>
                </div>
              ) : null}
              <div className="profile-list">
                {report.sources.map((item) => {
                  const decision = decisions[item.index] ?? {
                    action: 'create' as DecisionAction,
                    keep_content: true,
                  };
                  const existing = item.existing;
                  return (
                    <div className="profile-item" key={item.index}>
                      <div className="profile-item-head">
                        <strong>{item.name || item.id || '未命名源'}</strong>
                        {modeBadge(item.mode)}
                        <Badge tone={item.conflict ? 'warn' : 'ok'}>
                          {item.conflict ? '本机已有同 ID' : '新增'}
                        </Badge>
                      </div>
                      <div className="profile-item-sub mono">
                        {item.id || '（空 ID，将生成 UUID）'}
                        {item.url ? ` · ${item.url}` : ''}
                      </div>
                      {item.conflict && existing ? (
                        <>
                          <div className="profile-item-sub">
                            本机已有「{existing.name || existing.id}」· {existing.enabled ? '启用' : '停用'}
                            {' '}· 频道 {existing.channels}
                          </div>
                          <div
                            className="profile-choice"
                            role="radiogroup"
                            aria-label={`${item.name || item.id} 的冲突处理`}
                          >
                            <label className="check">
                              <input
                                type="radio"
                                name={`profile-action-${item.index}`}
                                checked={decision.action === 'skip'}
                                onChange={() => updateDecision(item.index, { action: 'skip' })}
                              />
                              <span>跳过</span>
                            </label>
                            <label className="check">
                              <input
                                type="radio"
                                name={`profile-action-${item.index}`}
                                checked={decision.action === 'overwrite'}
                                onChange={() => updateDecision(item.index, { action: 'overwrite' })}
                              />
                              <span>覆盖</span>
                            </label>
                            <label className="check">
                              <input
                                type="radio"
                                name={`profile-action-${item.index}`}
                                checked={decision.action === 'new_id'}
                                onChange={() => updateDecision(item.index, { action: 'new_id' })}
                              />
                              <span>新建 ID</span>
                            </label>
                          </div>
                          {decision.action === 'overwrite' && existing.keep_content_required ? (
                            <div
                              className="profile-choice"
                              role="radiogroup"
                              aria-label={`${item.name || item.id} 覆盖后的频道处理`}
                            >
                              <span className="muted">
                                覆盖后离开托管，已有 {existing.channels} 个频道：
                              </span>
                              <label className="check">
                                <input
                                  type="radio"
                                  name={`profile-keep-${item.index}`}
                                  checked={decision.keep_content}
                                  onChange={() =>
                                    updateDecision(item.index, { keep_content: true })
                                  }
                                />
                                <span>保留为手工频道</span>
                              </label>
                              <label className="check">
                                <input
                                  type="radio"
                                  name={`profile-keep-${item.index}`}
                                  checked={!decision.keep_content}
                                  onChange={() =>
                                    updateDecision(item.index, { keep_content: false })
                                  }
                                />
                                <span>一并删除</span>
                              </label>
                            </div>
                          ) : null}
                        </>
                      ) : null}
                    </div>
                  );
                })}
              </div>
            </>
          )}
          {applyProfile && missingSourceLines.length > 0 ? (
            <p className="msg warn">
              档案的全局匹配规则引用了未在本机或档案中找到的源：{missingSourceLines.join('；')}。
              相关规则会匹配不到源。
            </p>
          ) : null}
        </>
      ) : null}

      {step === 'refs' && report ? (
        <>
          <p className="hint">
            档案引用的分组在本机不存在或不适用。可映射到本地分组；不映射时，源级引用在同步时按上游分组名新建分组，全局匹配规则的目标无效时会停用。
          </p>
          <div className="profile-list">
            {actionableRefs.map((ref) => {
              const hasRule = Boolean(
                applyProfile && ref.refs.some((owner) => owner.kind === 'group_match'),
              );
              const hasSource = ref.refs.some((owner) => owner.kind !== 'group_match');
              const keepLabel = hasRule
                ? hasSource
                  ? '不映射（源引用保持原样；相关规则停用）'
                  : '不映射（相关规则停用）'
                : '不映射（同步时按上游分组名新建）';
              const candidates = hasRule
                ? groups.filter((group) => (group.origin ?? 'manual') !== 'sync')
                : groups;
              const options = [
                { value: '', label: keepLabel },
                ...candidates.map((group) => ({
                  value: group.id,
                  label: `${group.name || group.id}（${
                    (group.origin ?? 'manual') === 'sync' ? '同步分组' : '手工分组'
                  }）`,
                })),
              ];
              const missingLocal = !ref.local;
              return (
                <div className="profile-item" key={ref.group_id}>
                  <div className="profile-item-head">
                    <strong>{ref.bundle?.name || ref.group_id}</strong>
                    <span className="profile-item-sub mono">{ref.group_id}</span>
                  </div>
                  <ul className="profile-ref-list">
                    {ref.refs.map((owner, index) => (
                      <li key={`${owner.kind}-${owner.source_id || owner.rule_id || ''}-${index}`}>
                        {ownerText(owner)}
                      </li>
                    ))}
                  </ul>
                  {ref.local ? (
                    <div className="profile-item-sub">
                      本机分组：{ref.local.name}（
                      {ref.local.origin === 'sync' ? '同步分组，不能作为规则目标' : '手工分组'}）
                    </div>
                  ) : null}
                  {hasRule && (!ref.local || ref.local.origin === 'sync') ? (
                    <p className="hint">不映射时，相关全局匹配规则导入后停用。</p>
                  ) : null}
                  {hasSource && missingLocal ? (
                    <p className="hint">不映射时，源级引用在同步时按上游分组名新建分组。</p>
                  ) : null}
                  <Field label="映射到本地分组">
                    <Select
                      ariaLabel={`映射 ${ref.group_id}`}
                      value={groupMap[ref.group_id] ?? ''}
                      options={options}
                      onChange={(next) =>
                        setGroupMap((current) => {
                          const updated = { ...current };
                          if (next) updated[ref.group_id] = next;
                          else delete updated[ref.group_id];
                          return updated;
                        })
                      }
                      width={320}
                      searchable={candidates.length > 8}
                    />
                  </Field>
                </div>
              );
            })}
          </div>
        </>
      ) : null}

      {step === 'confirm' && report ? (
        <>
          <div className="profile-summary">
            <p>
              源：新增 {counts.create} 个，覆盖 {counts.overwrite} 个，新建 ID {counts.newId} 个，跳过{' '}
              {counts.skip} 个。
            </p>
            <p>
              {report.profile
                ? applyProfile
                  ? '应用档案全局配置，覆盖本机现有全局设置。'
                  : '不应用档案全局配置，保留本机全局设置。'
                : '档案不含全局配置。'}
            </p>
            {Object.values(groupMap).some(Boolean) ? (
              <p>
                分组映射：
                {Object.entries(groupMap)
                  .filter(([, value]) => value !== '')
                  .map(([old, next]) => {
                    const target = groups.find((group) => group.id === next);
                    return `${old} → ${target?.name || next}`;
                  })
                  .join('；')}
              </p>
            ) : null}
          </div>
          {actionableRefs.some((ref) => !groupMap[ref.group_id]) ? (
            <p className="hint">
              有 {actionableRefs.filter((ref) => !groupMap[ref.group_id]).length} 个分组引用未映射。
              源级引用在同步时按上游分组名新建分组；全局匹配规则的目标无效时会停用。
            </p>
          ) : null}
          {counts.overwrite > 0 ? (
            <p className="hint">覆盖会替换本机同 ID 源的配置。已有频道是否保留按覆盖项的选择处理。</p>
          ) : null}
        </>
      ) : null}

      {step === 'done' && result ? (
        <>
          <p>
            已导入 {result.imported} 个源，覆盖 {result.overwritten} 个，跳过 {result.skipped} 个。
          </p>
          <p className="hint">
            {result.applied_profile ? '已应用档案中的全局配置。' : '未应用档案全局配置。'}
          </p>
          {result.new_ids.length > 0 ? (
            <>
              <h4>新建 ID</h4>
              <ul className="profile-ref-list">
                {result.new_ids.map((item) => (
                  <li key={item.new_id}>
                    <code>{item.old_id}</code> → <code>{item.new_id}</code>（
                    {item.name || '未命名'}）
                  </li>
                ))}
              </ul>
            </>
          ) : null}
          {result.disabled_rules.length > 0 ? (
            <p className="hint">
              因目标分组无效而停用的全局匹配规则：{result.disabled_rules.join('、')}
            </p>
          ) : null}
          {(result.detached_channels ?? 0) > 0 ? (
            <p className="hint">覆盖时处理了 {result.detached_channels} 个原有频道。</p>
          ) : null}
        </>
      ) : null}
    </Modal>
  );
}
