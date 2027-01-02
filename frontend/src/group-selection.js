/** 分组频道多选的纯函数。 */

/** 把频道加入当前选择。按分组与频道去重，保持原有顺序。 */
export function selectGroupChannels(selected, gid, channelIds) {
  const known = new Set(
    selected.filter((item) => item.gid === gid).map((item) => item.cid),
  );
  const additions = [];
  for (const cid of channelIds) {
    if (known.has(cid)) continue;
    known.add(cid);
    additions.push({ gid, cid });
  }
  return additions.length === 0 ? selected : [...selected, ...additions];
}

/** 移除一个分组里的全部频道选择。 */
export function deselectGroupChannels(selected, gid) {
  const next = selected.filter((item) => item.gid !== gid);
  return next.length === selected.length ? selected : next;
}
