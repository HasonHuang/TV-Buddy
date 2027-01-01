/** 手动质量检测共用的忽略缓存选项与入队提示。 */

/** 手动检测的「忽略缓存」选项。默认勾选。 */
export function BypassCacheOption({
  checked,
  onChange,
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <>
      <label className="check">
        <input
          type="checkbox"
          checked={checked}
          onChange={(event) => onChange(event.target.checked)}
        />
        <span>忽略缓存</span>
      </label>
      <p className="hint">
        {checked
          ? '绕过探测缓存与账本复用，本次做真实探测。'
          : '允许复用短时间内通过的测量；失败判定仍会真实探测。'}
      </p>
    </>
  );
}

/** 手动检测入队后的提示，带队列位置。 */
export function manualRunMessage(result: {
  measure_only: boolean;
  position: number;
  queued: number;
}): string {
  const base = result.measure_only ? '质量检测已关闭，本次只测量，不改分组与订阅' : '已排入手动检测';
  if (result.position > 0) {
    return `${base}：队列第 ${result.position} 位，前方 ${result.queued} 个任务`;
  }
  return result.measure_only ? base : `${base}，已开始运行`;
}
