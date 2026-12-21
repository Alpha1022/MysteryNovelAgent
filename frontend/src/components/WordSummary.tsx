import { useId, useState } from "react";
import type { BookCard } from "../types";
import { exactWords, shortWords, wordSummary, type WordCounts } from "../utils/wordCounts";

/** 随书架搜索及筛选同步更新的字数摘要。 */
export default function WordSummary({ books, counts }: { books: BookCard[]; counts: WordCounts }) {
  const [expanded, setExpanded] = useState(false);
  const panelId = useId();
  const { total, known, pending, unavailable, groups } = wordSummary(books, counts);
  if (!books.length) return <div className="sub">0 册</div>;
  return (
    <div className="shelf-stats">
      <button
        type="button"
        className="shelf-stats-toggle"
        aria-expanded={expanded}
        aria-controls={panelId}
        onClick={() => setExpanded((open) => !open)}
        title="展开或收起当前书目的字数统计"
      >
        <span>{books.length} 册</span>
        <span aria-hidden="true">·</span>
        <strong>{known > 0 ? shortWords(total) : pending ? "统计中…" : "字数未知"}</strong>
        {pending > 0 && <span className="word-progress">已统计 {known}/{books.length}</span>}
        {pending === 0 && unavailable > 0 && <span className="word-progress">{unavailable} 册未计入</span>}
        <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true">
          <path d="m3 6 5 5 5-5" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      </button>
      <div className="shelf-stats-panel" hidden={!expanded} id={panelId}>
        <div className="word-total">
          <span>当前书目</span>
          <strong>{known ? exactWords(total) : "—"}</strong>
          {known > 0 && <span>平均每册 {shortWords(Math.round(total / known))}</span>}
        </div>
        {total > 0 && (
          <div className="word-bar" aria-hidden="true">
            {groups.map((g) => g.words > 0 && (
              <span key={g.status} style={{ flex: g.words, background: g.color }} />
            ))}
          </div>
        )}
        <div className="word-breakdown">
          {groups.map((g) => (
            <div key={g.status}>
              <span><i style={{ background: g.color }} />{g.status} · {g.books} 册</span>
              {g.books > 0 && !g.known
                ? <strong>—</strong>
                : <strong title={exactWords(g.words)}>{shortWords(g.words)}</strong>}
            </div>
          ))}
        </div>
        <p>按 EPUB 正文统计。汉字逐字计，英文和数字按词计，忽略标点和空白。</p>
        {(unavailable > 0 || pending > 0) && <p>已有 {known} 册计入总数及均值{pending > 0 && `，${pending} 册统计中`}{unavailable > 0 && `，${unavailable} 册无法读取`}。</p>}
      </div>
    </div>
  );
}
