import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const { outputText } = ts.transpileModule(
  readFileSync(new URL("../src/utils/importRules.ts", import.meta.url), "utf8"),
  { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2021 } },
);
const { canAutoImport, ensureMysteryTag } = await import("data:text/javascript;base64," + Buffer.from(outputText).toString("base64"));

test("仅唯一中文匹配允许自动导入，多结果同名仍需选择", () => {
  const book = { title: "书名", is_chinese: true, search_results: 1, matched: { title: "书名" } };
  assert.ok(canAutoImport(book));
  for (const change of [
    { search_results: 2 }, { search_results: 0 }, { matched: null },
    { is_chinese: false }, { matched: { title: "English" } },
  ]) assert.ok(!canAutoImport({ ...book, ...change }));
});

test("自定义固定标签不会顶掉推理小说，也不会重复添加", () => {
  assert.deepEqual(ensureMysteryTag([" 本格 ", ""], ["本格", "小说"]), ["本格", "小说", "推理小说"]);
  assert.deepEqual(ensureMysteryTag(["推理小说"], ["推理小说"]), ["推理小说"]);
});
