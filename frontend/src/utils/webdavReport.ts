import type { WebDavReport } from "../types";

/** 书架和设置页共用。跳过按书计数，命中按文件计数，清单命中已计入总数。 */
export function formatWebDavReport(dir: "push" | "pull", report: WebDavReport): string {
  const r = report;
  const status = r.paused ? "已暂停" : r.failed ? "未完成" : "完成";
  const main = dir === "push"
    ? `推送${status}，本地 ${r.total} 本，上传 ${r.uploaded}，删除云端多余 ${r.deleted}`
    : `拉取${status}，云端 ${r.total} 本，下载 ${r.downloaded}，删除本地多余 ${r.deleted}`;
  const parts = [main, `跳过 ${r.skipped} 本`];
  const hits = r.cache_hits ?? 0;
  const cloud = r.manifest_hits ?? 0;
  parts.push(`缓存命中 ${hits} 个文件（含封面，本机 ${hits - cloud}，云端清单 ${cloud}）`);
  if (r.books_imported + r.books_updated + r.books_deleted > 0) {
    parts.push(`入库 ${r.books_imported}，覆盖 ${r.books_updated}，移除 ${r.books_deleted}`);
  }
  if (r.retries > 0) parts.push(`重试 ${r.retries} 次`);
  if (!r.paused && r.failed > 0) parts.push(`失败 ${r.failed}`);
  if (r.errors.length > 0) {
    const more = r.errors.length > 1 ? `（等 ${r.errors.length} 条错误，详见日志）` : "";
    parts.push(r.errors[0] + more);
  }
  return [...parts, ...(r.cache_warnings ?? [])].join("，");
}
