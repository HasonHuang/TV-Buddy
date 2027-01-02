/**
 * 列表分页的纯计算。
 *
 * 页码从 0 开始。`start` 是当前页第一条的 0 基下标，`end` 是结束下标（不含）。
 */

export const PAGE_SIZES = [50, 100, 200];

/**
 * 把任意页码收进当前列表的合法范围，并返回当前页区间。
 *
 * @param {number} total 列表总条数。
 * @param {number} page 请求的页码，从 0 开始。
 * @param {number} pageSize 每页条数。
 * @returns {{ page: number, pages: number, start: number, end: number }}
 */
export function pageWindow(total, page, pageSize) {
  const count = Math.max(0, Math.floor(Number(total) || 0));
  const size = Math.max(1, Math.floor(Number(pageSize) || 1));
  const pages = Math.max(1, Math.ceil(count / size));
  const raw = Number.isFinite(page) ? Math.floor(page) : 0;
  const safe = Math.min(Math.max(0, raw), pages - 1);
  const start = count === 0 ? 0 : safe * size;
  return { page: safe, pages, start, end: Math.min(count, start + size) };
}
