import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const { outputText } = ts.transpileModule(
  readFileSync(new URL("../src/utils/sourceRefresh.ts", import.meta.url), "utf8"),
  { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2021 } },
);
const { refreshSources } = await import("data:text/javascript;base64," + Buffer.from(outputText).toString("base64"));

const sources = [
  { kind: "clasp", ref_key: "a", title: "甲" },
  { kind: "douban", ref_key: "b" },
  { kind: "clasp", ref_key: "c" },
];

test("跨页签顺序更新，区分详情失败和短评失败", async () => {
  const progress = [];
  const result = await refreshSources(sources, async (s) => {
    if (s.ref_key === "a") throw new Error("断网");
    if (s.ref_key === "b") return [0, "短评不可用"];
    return [4, null];
  }, (...args) => progress.push(args), () => false);
  assert.deepEqual(progress.map(([i, n]) => [i, n]), [[1, 3], [2, 3], [3, 3]]);
  assert.equal(result.updated, 2);
  assert.equal(result.kept, 1);
  assert.equal(result.comments, 4);
  assert.match(result.issues[0], /claspclub.*甲.*断网/);
  assert.match(result.issues[1], /豆瓣.*b.*短评不可用/);
  assert.equal(result.stopped, false);
});

test("停止后不再发起下一条请求，保留已完成结果", async () => {
  let stop = false;
  const result = await refreshSources(sources, async () => {
    stop = true;
    return [3, null];
  }, () => {}, () => stop);
  assert.deepEqual(result, { updated: 1, comments: 3, kept: 0, issues: [], stopped: true });
});
