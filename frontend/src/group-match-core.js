/** 全局频道匹配规则的纯校验与预览结果合并逻辑。 */

const MAX_RULES = 64;
const MAX_PATTERNS_TOTAL = 2000;
const MAX_PATTERN_BYTES = 256;
const MAX_PER_LIST = 64;
const MAX_GROUPS = 200;
const MAX_GROUP_BYTES = 512;

function controlOf(text) {
  return /[\u0000-\u001f\u007f-\u009f]/.test(text);
}

function byteLength(text) {
  return new TextEncoder().encode(text).length;
}

/** 返回首条结构校验错误。引用缺失不阻止保存。 */
export function groupMatchError(rules) {
  if (rules.length > MAX_RULES) return `全局频道匹配规则超过 ${MAX_RULES} 条`;
  const ids = new Set();
  let total = 0;
  for (let index = 0; index < rules.length; index += 1) {
    const rule = rules[index];
    const label = `第 ${index + 1} 条规则`;
    if (!/^[A-Za-z0-9_-]{1,64}$/.test(rule.id)) return `${label}的 ID 不合法`;
    if (ids.has(rule.id)) return `${label}的 ID 重复`;
    ids.add(rule.id);
    if (rule.source_scope !== 'all' && rule.source_scope !== 'selected') {
      return `${label}的源范围不合法`;
    }
    if (rule.sources.length > 200) return `${label}的源超过 200 个`;
    for (const sourceId of rule.sources) {
      if (!sourceId.trim() || sourceId.length > 128 || controlOf(sourceId)) {
        return `${label}的源 ID 不合法`;
      }
    }
    const groups = rule.groups ?? [];
    if (groups.length > MAX_GROUPS) return `${label}的上游分组超过 ${MAX_GROUPS} 个`;
    for (const group of groups) {
      if (!group.trim()) return `${label}的上游分组不能为空`;
      if (byteLength(group) > MAX_GROUP_BYTES) {
        return `${label}的上游分组超过 ${MAX_GROUP_BYTES} 字节`;
      }
      if (controlOf(group)) return `${label}的上游分组包含控制字符`;
    }
    if (!rule.target_group.trim()) return `${label}的目标分组不能为空`;
    if (byteLength(rule.target_group) > 512 || controlOf(rule.target_group)) {
      return `${label}的目标分组超过 512 字节或包含控制字符`;
    }
    if (rule.include.length === 0) return `${label}至少需要一条匹配模式`;
    if (rule.include.length > MAX_PER_LIST || rule.exclude.length > MAX_PER_LIST) {
      return `${label}的匹配模式超过 ${MAX_PER_LIST} 条`;
    }
    for (const [field, list] of [
      ['匹配频道', rule.include],
      ['跳过本规则', rule.exclude],
    ]) {
      for (let patternIndex = 0; patternIndex < list.length; patternIndex += 1) {
        const pattern = list[patternIndex];
        if (!pattern.trim()) return `${label}的${field}第 ${patternIndex + 1} 个匹配模式为空`;
        if (byteLength(pattern) > MAX_PATTERN_BYTES) {
          return `${label}的${field}第 ${patternIndex + 1} 个匹配模式超过 ${MAX_PATTERN_BYTES} 字节`;
        }
        if (controlOf(pattern)) {
          return `${label}的${field}第 ${patternIndex + 1} 个匹配模式包含控制字符`;
        }
      }
    }
    total += rule.include.length + rule.exclude.length;
  }
  if (total > MAX_PATTERNS_TOTAL) return `全局频道匹配模式超过 ${MAX_PATTERNS_TOTAL} 条`;
  return '';
}

/** 把预览原因代码转成用户可读文本。 */
export function reasonText(reason) {
  if (!reason) return '—';
  if (reason === 'url_duplicate') return '地址已被其他频道占用';
  const [base, action] = reason.split(':');
  const labels = {
    global_excluded: '被全局排除',
    not_in_include: '不在源级匹配白名单',
    source_excluded: '被源级排除',
    group_not_in_include: '不在组内白名单',
    group_dropped: '原分组丢弃',
    kept: '保留',
    filtered: '被过滤',
    excluded: '频道已排除',
  };
  if (action === 'exclude') return '频道已排除';
  return labels[base] ?? reason;
}

/** 合并单源重试响应。保留其他源结果，并重新计算顶层计数。 */
export function mergePreviewRetry(previous, next, only) {
  const byId = new Map(next.sources.map((item) => [item.source_id, item]));
  const merged = previous.sources
    .map((item) =>
      only.includes(item.source_id)
        ? (byId.get(item.source_id) ?? {
            ...item,
            status: 'failed',
            error: '源已不可用',
            counts: null,
            rows: [],
          })
        : item,
    )
    .concat(
      next.sources.filter(
        (item) => !previous.sources.some((old) => old.source_id === item.source_id),
      ),
    );
  const total = merged.reduce((sum, item) => {
    if (!item.counts) return sum;
    return (
      sum +
      item.counts.move +
      item.counts.fixed +
      item.counts.blocked +
      item.counts.duplicate +
      item.counts.already
    );
  }, 0);
  return {
    ...previous,
    sources: merged,
    total,
    rows_total: total,
  };
}
