import { useEffect, useMemo, useState } from "react";
import { getWordCounts } from "../api/tauri";
import type { WordCounts } from "./wordCounts";

/** 分批补齐当前页面的字数，翻页/改搜索词后不再请求旧列表。 */
export function useWordCounts(ids: number[], revision: number): WordCounts {
  const key = ids.join(",");
  // 搜索词变化只补算新出现的书。书库切换、导入或同步后按新版本重新校验。
  const cache = useMemo(() => new Map<number, number | null>(), [revision]);
  const [snapshot, setSnapshot] = useState<{ cache: WordCounts; data: WordCounts }>();
  useEffect(() => {
    let cancelled = false;
    const queue = key ? key.split(",").map(Number).filter((id) => !cache.has(id)) : [];
    const run = async () => {
      for (let i = 0; i < queue.length && !cancelled; i += 8) {
        const batch = queue.slice(i, i + 8);
        try {
          const values = await getWordCounts(batch);
          if (cancelled) return;
          for (const [id, words] of values) cache.set(id, words);
        } catch {
          if (cancelled) return;
          for (const id of batch) cache.set(id, null);
        }
        setSnapshot({ cache, data: new Map(cache) });
      }
    };
    // 先绘制首屏，避免 StrictMode 的首次挂载重复读书。
    const timer = window.setTimeout(() => void run(), 0);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [key, cache]);
  return snapshot?.cache === cache ? snapshot.data : cache;
}
