/** 名称规则的类型选项与示例文案。全局与源级共用。 */

export const KIND_OPTIONS = [
  {
    value: 'literal',
    label: '整名',
    desc: '整名精确匹配，替换为完整新名。',
  },
  {
    value: 'contains',
    label: '包含',
    desc: '按子串匹配，只替换第一处。',
  },
  {
    value: 'wildcard',
    label: '通配',
    desc: '整名匹配。* 任意长度，? 一个字符；替换可用 $1..$n。',
  },
  {
    value: 'regex',
    label: '正则',
    desc: '正则匹配，默认不区分大小写；替换可用 $1 捕获。',
  },
];

export const EXAMPLES: Record<
  string,
  { pattern: string; replacement: string; note: string }
> = {
  literal: {
    pattern: 'CCTV-1 综合',
    replacement: 'CCTV1',
    note: '整名精确匹配，不区分大小写。示例：CCTV-1 综合 → CCTV1。',
  },
  contains: {
    pattern: '高清',
    replacement: '',
    note: '子串匹配，只替换第一处。示例：高清 →（空）表示删除「高清」。',
  },
  wildcard: {
    pattern: 'CCTV-*',
    replacement: '央视-$1',
    note: '整名匹配；* 任意长度，? 一个字符。示例：CCTV-* → 央视-$1。',
  },
  regex: {
    pattern: '^CCTV[- ]?(\\d+).*$',
    replacement: 'CCTV$1',
    note: '支持 lookaround 与反向引用，默认不区分大小写；$1 是捕获组。示例：^CCTV[- ]?(\\d+)(?= HD$) → CCTV$1。回溯超限按不命中处理。',
  },
};
