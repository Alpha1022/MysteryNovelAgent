import type { SourceItem } from "../types";

type Source = Pick<SourceItem, "kind" | "ref_key" | "title">;

export interface RefreshOutcome {
  updated: number;
  comments: number;
  kept: number;
  issues: string[];
  stopped: boolean;
}

/** 按来源顺序抓取，单条失败继续。正在写入的来源完成后才允许停止。 */
export async function refreshSources(
  sources: Source[],
  fetchOne: (source: Source) => Promise<[number, string | null]>,
  progress: (index: number, total: number, label: string) => void,
  stopped: () => boolean,
): Promise<RefreshOutcome> {
  const result: RefreshOutcome = { updated: 0, comments: 0, kept: 0, issues: [], stopped: false };
  const queue = [...sources];
  for (const [i, source] of queue.entries()) {
    if (stopped()) {
      result.stopped = true;
      break;
    }
    const label = (source.kind === "clasp" ? "claspclub" : "豆瓣") + " · " +
      (source.title?.trim() || source.ref_key);
    progress(i + 1, queue.length, label);
    try {
      const [count, warning] = await fetchOne(source);
      result.updated++;
      result.comments += count;
      if (count === 0) result.kept++;
      if (warning) result.issues.push(label + " — " + warning);
    } catch (error) {
      result.issues.push(label + " — " + String(error));
    }
  }
  return result;
}
