//! 按 EPUB 阅读顺序统计文字。字数缓存独立于主数据库，按文件内容复用。

use std::collections::HashSet;
use std::io::{BufReader, Seek};
use std::path::Path;

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use tracing::warn;

/// 每个后台批次持有一个连接。缓存不可用时仍可从书库副本统计。
pub struct WordCounter {
  cache: Option<Connection>,
}

impl WordCounter {
  /// 打开本机缓存。只保存 EPUB 的 SHA-256 和字数，不缓存正文。
  pub fn open() -> Self {
    let cache = open_cache().map_err(|e| warn!("字数缓存不可用，按需重新统计: {e}")).ok();
    Self { cache }
  }

  /// 使用同一个只读文件句柄计算摘要并解析 EPUB，避免同步替换文件时串用缓存。
  pub fn count(&self, path: &Path) -> anyhow::Result<u64> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    let digest: [u8; 32] = hash.finalize().into();
    if let Some(cache) = &self.cache {
      match cache.query_row("SELECT words FROM counts WHERE digest = ?1", [&digest], |r| r.get(0)).optional() {
        Ok(Some(words)) => return Ok(words),
        Ok(None) => {}
        Err(e) => warn!("读取字数缓存失败，重新统计: {e}"),
      }
    }

    file.rewind()?;
    let epub = rbook::Epub::read(BufReader::new(file)).context("EPUB 解析失败")?;
    let total = count_epub(&epub)?;
    if let Some(cache) = &self.cache
      && let Err(e) = cache.execute(
        "INSERT OR IGNORE INTO counts (digest, words) VALUES (?1, ?2)",
        rusqlite::params![digest, total],
      )
    {
      warn!("写入字数缓存失败: {e}");
    }
    Ok(total)
  }
}

fn open_cache() -> anyhow::Result<Connection> {
  let dir = crate::config::cache_dir().context("找不到缓存目录")?;
  std::fs::create_dir_all(&dir)?;
  let db = Connection::open(dir.join("word-counts-v1.db"))?;
  db.execute(
    "CREATE TABLE IF NOT EXISTS counts (digest BLOB PRIMARY KEY, words INTEGER NOT NULL) WITHOUT ROWID",
    [],
  )?;
  Ok(db)
}

fn count_epub(epub: &rbook::Epub) -> anyhow::Result<u64> {
  let mut seen = HashSet::new();
  let mut dangling = false;
  let mut total = 0;
  for item in epub.spine() {
    let Some(chapter) = item.manifest_entry() else {
      dangling = true;
      continue;
    };
    if seen.insert(chapter.id()) {
      total += count_chapter(&chapter.read_str().context("EPUB 章节读取失败")?);
    }
  }
  anyhow::ensure!(!seen.is_empty(), "EPUB 中没有章节");
  // 某些 EPUB 删除目录页后留下悬空的 idref。只有全部正文都已读到才接受统计。
  if dangling {
    anyhow::ensure!(
      epub.manifest().readable_content().all(|c| seen.contains(c.id())),
      "EPUB 有无效章节引用，无法确认正文完整"
    );
    warn!("EPUB 含无效章节引用，已核对所有正文项目");
  }
  Ok(total)
}

/// 优先按 XHTML 解析，避免 HTML 解析器将自闭合的 <script/> 之后的正文吞掉。
/// 不展开自定义实体，遇到不规范的 HTML 或未知命名实体时改用容错解析器。
fn xhtml_text(html: &str) -> Option<String> {
  use quick_xml::events::Event;
  let mut reader = quick_xml::Reader::from_str(html);
  let mut out = String::new();
  let mut depth = 0usize;
  loop {
    match reader.read_event().ok()? {
      Event::Start(tag) => {
        let local = tag.local_name();
        let name = std::str::from_utf8(local.as_ref()).ok()?;
        let hidden = tag.html_attributes().flatten().any(|a| {
          a.key.as_ref() == b"hidden" || (a.key.as_ref() == b"aria-hidden" && a.value.as_ref() == b"true")
        });
        if super::skip_tag(name, true) || hidden {
          reader.read_to_end(tag.name()).ok()?;
          continue;
        }
        if super::block_tag(name) { out.push('\n'); }
        depth += 1;
      }
      Event::Empty(tag) => {
        if super::block_tag(std::str::from_utf8(tag.local_name().as_ref()).ok()?) { out.push('\n'); }
      }
      Event::End(tag) => {
        if super::block_tag(std::str::from_utf8(tag.local_name().as_ref()).ok()?) { out.push('\n'); }
        depth = depth.checked_sub(1)?;
      }
      Event::Text(s) => out.push_str(&s.decode().ok()?),
      Event::CData(s) => out.push_str(&s.decode().ok()?),
      Event::GeneralRef(r) => {
        if let Some(ch) = r.resolve_char_ref().ok()? {
          out.push(ch);
        } else if &*r == b"nbsp" {
          out.push(' ');
        } else {
          out.push_str(quick_xml::escape::resolve_predefined_entity(&r.decode().ok()?)?);
        }
      }
      Event::Eof => return (depth == 0).then_some(out),
      _ => {}
    }
  }
}

fn count_chapter(html: &str) -> u64 {
  if let Some(text) = xhtml_text(html) {
    return count_text(&text);
  }
  let doc = scraper::Html::parse_document(html);
  let mut text = String::new();
  super::collect_text(doc.root_element(), &mut text, true);
  count_text(&text)
}

/// 汉字、假名和韩文音节逐字计。连续字母或数字计一个词，忽略空白和标点。
fn count_text(text: &str) -> u64 {
  let mut count = 0;
  let mut in_word = false;
  let mut chars = text.chars().peekable();
  while let Some(c) = chars.next() {
    if matches!(c, '\u{3007}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2ee5f}' | '\u{2f800}'..='\u{2fa1f}'
        | '\u{30000}'..='\u{3347f}' | '\u{3041}'..='\u{3096}' | '\u{30a1}'..='\u{30fa}'
        | '\u{30fc}' | '\u{ac00}'..='\u{d7a3}')
    {
      count += 1;
      in_word = false;
    } else if c.is_alphanumeric() {
      count += u64::from(!in_word);
      in_word = true;
    } else if !matches!(c, '\u{0300}'..='\u{036f}') {
      in_word = in_word && matches!(c, '\'' | '’') && chars.peek().is_some_and(|next| next.is_alphabetic());
    }
  }
  count
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn counts_mixed_text_without_markup_punctuation_or_annotations() {
    assert_eq!(count_text(" 夏洛克·福尔摩斯，221B Sherlock Holmes! "), 10);
    assert_eq!(count_text("𠮷野の事件 2026 年 O’Brien"), 8);
    assert_eq!(count_text(" \n…？！🙂"), 0);
    let html = r#"<head><title>不计入</title><style>body {}</style></head>
      <body><nav>目录</nav><p>甲<b>乙</b> &amp; Shel<em>lock</em></p>
      <p><ruby>书<rt>shū</rt></ruby><span hidden>隐</span><span aria-hidden="true">隐</span></p>
      <script>abc</script><p>two<br/>words</p><img alt="封面"/></body>"#;
    assert_eq!(count_chapter(html), 6);
  }

  #[test]
  fn handles_self_closing_kobo_scripts_entities_and_malformed_html() {
    let chapter = r#"<html><head><title>标题</title><script src="kobo.js"/></head>
      <body><p>甲&#x4E59; <span>bo</span>ok&nbsp;two</p><script/>
      <p hidden="hidden">不可见</p><p>三<br/>四</p></body></html>"#;
    assert_eq!(count_chapter(chapter), 6);
    assert_eq!(count_chapter("<p>one<br>two<p>三"), 3);
    assert_eq!(count_chapter("<p>one &amp; two</p>"), 2);
  }

  #[test]
  fn dangling_spine_id_is_safe_only_if_all_documents_were_read() {
    use std::io::{Cursor, Write};
    let build = |spine: &str| {
      let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
      let mut entry = |name: &str, text: &str| {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
      };
      entry("mimetype", "application/epub+zip");
      entry("META-INF/container.xml", r#"<container version="1.0"
        xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles>
        <rootfile full-path="content.opf" media-type="application/oebps-package+xml"/>
        </rootfiles></container>"#);
      entry("content.opf", &format!(r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0"
        unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
        <dc:title>测试</dc:title><dc:identifier id="id">123</dc:identifier>
        <dc:language>zh</dc:language></metadata><manifest>
        <item id="a" href="a.xhtml" media-type="application/xhtml+xml"/>
        <item id="b" href="b.xhtml" media-type="application/xhtml+xml"/>
        </manifest><spine><itemref idref="a"/><itemref idref="missing"/>{spine}</spine></package>"#));
      entry("a.xhtml", "<html><body>甲乙</body></html>");
      entry("b.xhtml", "<html><body>丙</body></html>");
      rbook::Epub::read(Cursor::new(zip.finish().unwrap().into_inner())).unwrap()
    };
    let epub = build(r#"<itemref idref="b"/><itemref idref="a"/>"#);
    assert_eq!(count_epub(&epub).unwrap(), 3);
    assert!(count_epub(&build("")).is_err());
  }

  #[test]
  fn cache_follows_epub_bytes_and_does_not_change_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test.epub");
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("sample");
    let cache = Connection::open_in_memory().unwrap();
    cache.execute("CREATE TABLE counts (digest BLOB PRIMARY KEY, words INTEGER NOT NULL)", []).unwrap();
    let counter = WordCounter { cache: Some(cache) };
    let mut totals = Vec::new();
    for name in ["钟表馆事件.epub", "密室收藏家.epub"] {
      let bytes = std::fs::read(sample.join(name)).unwrap();
      std::fs::write(&file, &bytes).unwrap();
      let n = counter.count(&file).unwrap();
      assert!(n > 1000);
      assert_eq!(counter.count(&file).unwrap(), n);
      assert_eq!(std::fs::read(&file).unwrap(), bytes);
      totals.push(n);
    }
    assert_ne!(totals[0], totals[1]);
    std::fs::write(&file, b"broken").unwrap();
    assert!(counter.count(&file).is_err());
    let rows: i64 = counter.cache.unwrap().query_row("SELECT COUNT(*) FROM counts", [], |r| r.get(0)).unwrap();
    assert_eq!(rows, 2);
  }
}
