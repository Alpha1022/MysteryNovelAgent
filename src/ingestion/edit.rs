use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

use crate::{config::AppConfig, db::{self, BookDetailRow}, library, utils};

/// 仅解析归属目录和单层文件名。读写前仍须检查文件类型和原件路径。
pub(super) fn copy_path(cfg: &AppConfig, book: &BookDetailRow) -> Result<Option<PathBuf>> {
  let Some(file) = book.library_file.as_deref().filter(|f| !f.is_empty()) else {
    return Ok(None);
  };
  ensure!(!file.contains(['/', '\\', ':', '\0']) && file.to_ascii_lowercase().ends_with(".epub"),
    "书库副本文件名无效");
  let owner = book.library_id.as_deref().filter(|s| !s.is_empty());
  let dir = match owner {
    Some(id) => cfg.libraries.iter().find(|lib| lib.id == id).map(|lib| &lib.path),
    None => cfg.current_library().map(|lib| &lib.path),
  }.or_else(|| cfg.library_path.as_ref().filter(|_| owner.is_none() && cfg.libraries.is_empty()))
    .context("找不到书籍所属的书库")?;
  ensure!(!dir.as_os_str().is_empty(), "书库目录为空");
  Ok(Some(dir.join(file)))
}

pub(super) fn overlaps_original(path: &Path, book: &BookDetailRow) -> Result<bool> {
  if let Some(original) = book.file_path.as_deref().filter(|s| !s.is_empty()) {
    if path == Path::new(original) {
      return Ok(true);
    }
    if let Ok(original) = dunce::canonicalize(original) {
      return Ok(dunce::canonicalize(path)? == original);
    }
  }
  Ok(false)
}

/// 只定位可写的书库副本。找不到归属书库时绝不退回另一本同名书或原始 EPUB。
pub fn library_copy(cfg: &AppConfig, book: &BookDetailRow) -> Result<Option<PathBuf>> {
  let Some(path) = copy_path(cfg, book)? else { return Ok(None) };
  let meta = path.symlink_metadata().context("找不到书库副本")?;
  ensure!(meta.is_file(), "跳过符号链接或非普通文件");
  ensure!(!overlaps_original(&path, book)?, "书库副本与原始文件重合，已跳过");
  Ok(Some(path))
}

/// 只向书籍自己的 EPUB 副本写入元数据，可同时替换封面。
pub fn sync_book_copy(cfg: &AppConfig, book: &BookDetailRow, cover: Option<&Path>) -> Result<()> {
  if let Some(path) = library_copy(cfg, book)? {
    super::write_epub_metadata(
      &path, &book.title, &book.author, &utils::split_tags(&book.tags), book.description.as_deref(),
      book.series_name.as_deref().map(|n| (n, book.series_order)), cover,
    ).map_err(anyhow::Error::msg)?;
  }
  Ok(())
}

fn filename(book: &BookDetailRow) -> String {
  library::to_ascii_filename(
    &book.author, &book.title, book.series_name.as_deref().map(|n| (n, book.series_order)),
  )
}

fn rename_copy(conn: &Connection, cfg: &AppConfig, book: &BookDetailRow) -> Result<()> {
  let Some(old) = library_copy(cfg, book)? else { return Ok(()) };
  let name = filename(book);
  if Some(name.as_str()) == book.library_file.as_deref() {
    return Ok(());
  }
  let dir = old.parent().context("书库路径无效")?;
  let dest = library::resolve_collision(dir, &name);
  let file = dest.file_name().and_then(|s| s.to_str()).context("书库文件名无效")?;
  ensure!(!dest.try_exists()?, "书库中已存在同名文件");
  let tx = conn.unchecked_transaction()?;
  ensure!(tx.execute(
    "UPDATE books SET library_file = ?1 WHERE id = ?2 AND library_file = ?3",
    rusqlite::params![file, book.id, book.library_file],
  )? == 1, "书库记录已变化");
  std::fs::rename(&old, &dest).context("重命名书库副本失败")?;
  if let Err(e) = tx.commit() {
    std::fs::rename(&dest, &old).context("书库文件名回滚失败")?;
    return Err(e.into());
  }
  Ok(())
}

/// 手动编辑与采纳来源字段共用保存逻辑。只写发生变化的字段组合，防止无效重写改变阅读器指纹。
/// 数据库提交后若副本不可用，返回可展示的警告，仍保留已保存的字段。
pub fn edit_book(
  conn: &Connection, cfg: &AppConfig, id: i64, edit: impl FnOnce(&mut BookDetailRow),
) -> Result<Option<String>> {
  let tx = conn.unchecked_transaction()?;
  let mut book = db::get_book_detail(&tx, id)?.context("书籍不存在")?;
  let old_name = filename(&book);
  edit(&mut book);
  if book.series_name.is_none() {
    book.series_order = None;
  }
  ensure!(!book.title.trim().is_empty(), "书名不能为空");
  let changed = tx.execute(
    "UPDATE books SET title=?1, author=?2, tags=?3, description=?4, series_name=?5, series_order=?6
     WHERE id=?7 AND (title IS NOT ?1 OR author IS NOT ?2 OR tags IS NOT ?3 OR
       description IS NOT ?4 OR series_name IS NOT ?5 OR series_order IS NOT ?6)",
    rusqlite::params![book.title, book.author, book.tags, book.description, book.series_name,
                      book.series_order, id],
  )? != 0;
  tx.commit()?;
  // 旧版可能给无卷号的书生成了「-1」。显式保存时修正，不批量改动现有书库。
  let legacy = book.series_order.is_none() && book.series_name.as_deref().is_some_and(|name| {
    let wrong = library::to_ascii_filename(&book.author, &book.title, Some((name, Some(1))));
    book.library_file.as_deref() == Some(wrong.as_str())
  });
  let update = || -> Result<()> {
    if changed {
      sync_book_copy(cfg, &book, None)?;
    }
    if legacy || old_name != filename(&book) {
      rename_copy(conn, cfg, &book)?;
    }
    Ok(())
  };
  if let Err(e) = update() {
    let msg = format!("书架信息已保存，EPUB 副本同步失败（{e:#}）");
    tracing::warn!("{msg}");
    return Ok(Some(msg));
  }
  Ok(None)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn edits_follow_owner_and_empty_order_survives_reopen() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("B");
    std::fs::create_dir(&dir).unwrap();
    let cfg: AppConfig = toml::from_str(&format!(
      "current_library = 'A'\n[[libraries]]\nid='A'\npath='{}'\n[[libraries]]\nid='B'\npath='{}'",
      root.path().display(), dir.display(),
    )).unwrap();
    let original = root.path().join("original.epub");
    rbook::Epub::builder().identifier("urn:test").title("旧书名").language("zh")
      .chapter(rbook::epub::EpubChapter::new("ch1").xhtml_body("<p>正文</p>"))
      .write().save(&original).unwrap();
    let before = std::fs::read(&original).unwrap();
    let file = library::copy_into_library(&dir, &original, "Old", "Title", Some(("S", Some(1)))).unwrap();
    std::fs::write(root.path().join(&file), b"other library").unwrap();
    let conn = db::open_db(":memory:").unwrap();
    conn.execute("INSERT INTO books (title,author,tags,library_id,library_file,file_path,series_name,series_order)
      VALUES ('Title','Old','推理小说','B',?1,?2,'S',1)", rusqlite::params![file, original.to_str()]).unwrap();
    let id = conn.last_insert_rowid();
    assert_eq!(edit_book(&conn, &cfg, id, |b| b.series_order = None).unwrap(), None);
    assert_eq!(edit_book(&conn, &cfg, id, |b| b.author = "甲 / 乙".into()).unwrap(), None);
    let mut book = db::get_book_detail(&conn, id).unwrap().unwrap();
    assert_eq!(book.series_order, None);
    assert_eq!(book.library_file.as_deref(), Some("[s] jia-yi-title.epub"));
    let path = library_copy(&cfg, &book).unwrap().unwrap();
    let epub = rbook::Epub::open(&path).unwrap();
    assert_eq!(epub.metadata().creators().next().unwrap().value(), "甲 / 乙");
    assert!(epub.metadata().by_property("calibre:series_index").next().is_none());
    drop(epub);
    let saved = std::fs::read(&path).unwrap();
    edit_book(&conn, &cfg, id, |_| {}).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert_eq!(std::fs::read(&original).unwrap(), before);
    assert_eq!(std::fs::read(root.path().join(&file)).unwrap(), b"other library");
    book.library_file = Some("../original.epub".into());
    assert!(library_copy(&cfg, &book).is_err());
    book.library_file = Some("original.epub".into());
    book.library_id = Some("A".into());
    assert!(library_copy(&cfg, &book).is_err());
    book.library_id = Some("unknown".into());
    assert!(library_copy(&cfg, &book).is_err());
  }
}
