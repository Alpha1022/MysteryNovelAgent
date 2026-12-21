import type { ClaspMatch, EpubPreview } from "../types";

/** 同名候选只能用于预览。仅中文标题、唯一匹配可以跳过确认。 */
export function canAutoImport(preview: EpubPreview): preview is EpubPreview & { matched: ClaspMatch } {
  return preview.is_chinese && preview.search_results === 1 && !!preview.matched &&
    /[\u4e00-\u9fff]/.test(preview.matched.title.trim() || preview.title);
}

/** 保留自定义固定标签，同时确保有「推理小说」。 */
export function ensureMysteryTag(tags: string[], defaults: string[] = []): string[] {
  return [...new Set([...tags, ...defaults, "推理小说"].map((t) => t.trim()).filter(Boolean))];
}
