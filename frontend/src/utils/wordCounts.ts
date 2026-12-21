import type { BookCard } from "../types";

/** 未加载为 undefined，无法统计为 null。数字 0 是有效统计。 */
export type WordCounts = ReadonlyMap<number, number | null>;

const numberFormat = new Intl.NumberFormat("zh-CN");
const compactFormat = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 1 });

export function exactWords(n: number) {
  return `${numberFormat.format(n)} 字`;
}

export function shortWords(n: number) {
  return n < 10_000 ? exactWords(n) : `${compactFormat.format(n / 10_000)} 万字`;
}

/** 未知项始终排在末尾，相同字数保留原书架顺序。 */
export function compareWords(counts: WordCounts, a: number, b: number, descending: boolean) {
  const left = counts.get(a);
  const right = counts.get(b);
  if (left == null || right == null) return Number(left == null) - Number(right == null);
  return descending ? right - left : left - right;
}

/** 只统计当前可见书籍，不把缺失文件当作零字。 */
export function wordSummary(books: Pick<BookCard, "id" | "status">[], counts: WordCounts) {
  const groups = [
    { status: "已读", color: "var(--read)", books: 0, known: 0, words: 0 },
    { status: "在读", color: "var(--reading)", books: 0, known: 0, words: 0 },
    { status: "想读", color: "var(--wish)", books: 0, known: 0, words: 0 },
  ];
  let total = 0, known = 0, pending = 0;
  for (const book of books) {
    const words = counts.get(book.id);
    const group = groups.find((g) => g.status === book.status) ?? groups[2];
    group.books++;
    if (words === undefined) pending++;
    if (words == null) continue;
    known++;
    total += words;
    group.known++;
    group.words += words;
  }
  return { total, known, pending, unavailable: books.length - known - pending, groups };
}
