import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const { outputText } = ts.transpileModule(
  readFileSync(new URL("../src/utils/wordCounts.ts", import.meta.url), "utf8"),
  { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2021 } },
);
const { compareWords, exactWords, shortWords, wordSummary } = await import(
  `data:text/javascript;base64,${Buffer.from(outputText).toString("base64")}`
);

test("书架简写万字，单本详情保留精确字数", () => {
  assert.equal(shortWords(0), "0 字");
  assert.equal(shortWords(9999), "9,999 字");
  assert.equal(shortWords(10000), "1 万字");
  assert.equal(shortWords(127698), "12.8 万字");
  assert.equal(exactWords(127698), "127,698 字");
});

test("汇总只包括当前筛选结果，区分无文件、统计中与零字", () => {
  const books = [
    { id: 1, status: "已读" },
    { id: 2, status: "在读" },
    { id: 3, status: "想读" },
    { id: 4, status: "" },
    { id: 5, status: "已读" },
  ];
  const counts = new Map([[1, 0], [2, null], [4, 200], [5, 1000], [6, 9999]]);
  const { groups, ...summary } = wordSummary(books, counts);
  assert.deepEqual(summary, { total: 1200, known: 3, pending: 1, unavailable: 1 });
  assert.deepEqual(groups.map((g) => [g.status, g.books, g.known, g.words]), [
    ["已读", 2, 2, 1000], ["在读", 1, 0, 0], ["想读", 2, 1, 200],
  ]);
  assert.equal(wordSummary(books.slice(0, 2), counts).total, 0);
});

test("长短排序保持相同字数的原次序，未统计和不可读的都放最后", () => {
  const counts = new Map([[1, 0], [2, 100], [3, 100], [4, null]]);
  const sorted = (desc) => [4, 3, 5, 1, 2].sort((a, b) => compareWords(counts, a, b, desc));
  assert.deepEqual(sorted(false), [1, 3, 2, 4, 5]);
  assert.deepEqual(sorted(true), [3, 2, 1, 4, 5]);
});
