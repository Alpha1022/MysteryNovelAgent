import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const { outputText } = ts.transpileModule(
  readFileSync(new URL("../src/utils/webdavReport.ts", import.meta.url), "utf8"),
  { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2021 } },
);
const { formatWebDavReport } = await import(
  `data:text/javascript;base64,${Buffer.from(outputText).toString("base64")}`
);

const base = {
  paused: false, retries: 0, total: 214, uploaded: 1, downloaded: 1, deleted: 0, skipped: 214, failed: 0,
  books_imported: 0, books_updated: 0, books_deleted: 0, errors: [],
  cache_hits: 428, manifest_hits: 400, cache_warnings: [],
};

test("书籍跳过数和含封面的本机、云端命中数分别展示", () => {
  for (const dir of ["push", "pull"]) {
    const result = formatWebDavReport(dir, base);
    assert.match(result, /跳过 214 本，缓存命中 428 个文件（含封面，本机 28，云端清单 400）/);
    assert.doesNotMatch(result, /undefined|NaN/);
  }
});

test("零命中时也显示实际数字，降级提示与传输失败分开", () => {
  const report = { ...base, cache_hits: 0, manifest_hits: 0, cache_warnings: ["云端清单不可用"] };
  const result = formatWebDavReport("pull", report);
  assert.match(result, /缓存命中 0 个文件（含封面，本机 0，云端清单 0）/);
  assert.match(result, /云端清单不可用/);
  assert.doesNotMatch(result, /失败/);
});

test("服务端限流时只显示暂停原因和重试次数", () => {
  const report = { ...base, paused: true, failed: 1, retries: 2, errors: ["HTTP 503，请稍后重试"] };
  const result = formatWebDavReport("pull", report);
  assert.match(result, /拉取已暂停/);
  assert.match(result, /重试 2 次，HTTP 503/);
  assert.doesNotMatch(result, /完成|失败 1/);
});
