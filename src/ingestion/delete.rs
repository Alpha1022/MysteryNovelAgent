//! 书架与详情页共用的删除流程。只有明确属于书库的副本才允许删除。

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

use super::edit::{copy_path, overlaps_original};
use crate::{config::AppConfig, db::{self, BookDetailRow}};

// 旧版 GUI 合集把生成路径同时记成了 file_path。仅在记录和文件都能证明
// 这是应用生成的合集时兼容它，不能仅凭一个从快照导入的 merged_from 放行。
fn generated_collection(book: &BookDetailRow, path: &Path) -> bool {
  let Some(ids) = book.merged_from.as_deref()
    .and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok()) else { return false };
  if ids.len() < 2 || !ids.iter().all(|&id| id > 0) {
    return false;
  }
  let Ok(epub) = rbook::Epub::open(path) else { return false };
  epub.metadata().identifier().is_some_and(|id| {
    id.value().strip_prefix("urn:mystery-agent:merged:")
      .is_some_and(|suffix| suffix.parse::<u64>().is_ok())
  })
}

fn check_copy(path: &Path, book: &BookDetailRow, shared_access: bool) -> Result<bool> {
  // Android 分区存储可能对不可见的文件返回 ENOENT。不能把撤销权限误判为已删除。
  if !shared_access && (path.starts_with("/storage") || path.starts_with("/sdcard")) {
    anyhow::bail!("无法访问公共书库，请在系统设置中授予「所有文件访问」权限后重试");
  }
  match path.symlink_metadata() {
    Ok(meta) => ensure!(meta.is_file(), "书库副本是符号链接或非普通文件，已停止删除"),
    Err(e) if e.kind() == ErrorKind::NotFound => {
      // 仅目录确实可访问时，才允许清掉已经手工删掉副本的书架记录。
      fs::read_dir(path.parent().context("书库目录无效")?).context("无法访问书库目录")?;
      return Ok(false);
    }
    Err(e) => return Err(e).context("无法检查书库副本"),
  }
  ensure!(!overlaps_original(path, book)? || generated_collection(book, path),
    "书库副本与原始文件重合，为保护原件已停止删除");
  Ok(true)
}

// Unix 上打开的句柄在 unlink 后仍可读取，正常删除无需额外复制整个 EPUB。
// Windows 删除挂起的文件会占用原文件名，先用独立的临时文件保存回滚数据。
fn rollback_source(path: &Path) -> io::Result<File> {
  let file = File::open(path)?;
  #[cfg(windows)]
  {
    use std::io::Seek;
    let mut saved = tempfile::tempfile()?;
    io::copy(&mut &file, &mut saved)?;
    saved.rewind()?;
    Ok(saved)
  }
  #[cfg(not(windows))]
  Ok(file)
}

/// 删除书籍及其书库副本，返回提交成功后才可释放的无引用封面路径。
/// shared_access 表示 Android 公共存储访问权限，其他平台传 true。
pub fn delete_library_book(
  conn: &Connection, cfg: &AppConfig, id: i64, shared_access: bool,
) -> Result<Vec<String>> {
  let tx = conn.unchecked_transaction()?;
  let book = db::get_book_detail(&tx, id)?.context("书籍不存在")?;
  let copy = copy_path(cfg, &book)?;
  let orphaned = db::delete_book(&tx, id).context("删除书架记录失败")?;
  if let Some(path) = copy && check_copy(&path, &book, shared_access)? {
    let mut saved = rollback_source(&path).context("无法打开书库副本")?;
    fs::remove_file(&path).context("删除 EPUB 失败，请检查书库权限或关闭占用文件的阅读器")?;
    if let Err(error) = tx.commit() {
      // 不覆盖在这期间出现的同名新文件。
      let mut restored = File::create_new(&path).context("数据库提交失败，无法恢复书库副本")?;
      io::copy(&mut saved, &mut restored).context("数据库提交失败，恢复书库副本失败")?;
      return Err(error).context("数据库提交失败，已恢复书库副本");
    }
  } else {
    tx.commit()?;
  }
  Ok(orphaned)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fixture() -> (tempfile::TempDir, AppConfig, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("shelf");
    fs::create_dir(&library).unwrap();
    let cfg = toml::from_str(&format!(
      "current_library='A'\n[[libraries]]\nid='A'\npath='{}'\n[[libraries]]\nid='B'\npath='{}'",
      dir.path().display(), library.display()
    )).unwrap();
    let conn = db::open_db(":memory:").unwrap();
    let original = dir.path().join("book.epub");
    fs::write(&original, b"original").unwrap();
    fs::write(library.join("book.epub"), b"copy").unwrap();
    conn.execute("INSERT INTO books (id,title,library_id,library_file,file_path,cover_path)
      VALUES (1,'测试','B','book.epub',?1,'cover.jpg')", [original.to_str()]).unwrap();
    db::cover_ref_add(&conn, "cover.jpg").unwrap();
    db::insert_my_comment(&conn, 1, "保留评论").unwrap();
    (dir, cfg, conn)
  }

  fn assert_intact(conn: &Connection) {
    assert!(db::get_book_detail(conn, 1).unwrap().is_some());
    assert_eq!(db::get_comments_for_book(conn, 1).unwrap().len(), 1);
    assert!(db::cover_has_ref(conn, "cover.jpg").unwrap());
  }

  #[test]
  fn mobile_library_without_legacy_path_deletes_only_its_copy() {
    let (dir, cfg, conn) = fixture();
    assert!(cfg.library_path.is_none());
    assert_eq!(delete_library_book(&conn, &cfg, 1, true).unwrap(), ["cover.jpg"]);
    assert!(!dir.path().join("shelf/book.epub").exists());
    assert_eq!(fs::read(dir.path().join("book.epub")).unwrap(), b"original");
    assert!(db::get_book_detail(&conn, 1).unwrap().is_none());
    assert!(db::get_comments_for_book(&conn, 1).unwrap().is_empty());
    assert!(!db::cover_has_ref(&conn, "cover.jpg").unwrap());
  }

  #[test]
  fn inaccessible_or_unsafe_copies_preserve_the_whole_record() {
    let (dir, mut cfg, conn) = fixture();
    let copy = dir.path().join("shelf/book.epub");
    let original = dir.path().join("book.epub");
    for (owner, name) in [("missing", "book.epub"), ("B", "../book.epub"), ("A", "book.epub")] {
      conn.execute("UPDATE books SET library_id=?1, library_file=?2", [owner, name]).unwrap();
      assert!(delete_library_book(&conn, &cfg, 1, true).is_err());
      assert_intact(&conn);
    }
    conn.execute("UPDATE books SET library_id='B', merged_from='[2,3]', file_path=?1",
      [copy.to_str()]).unwrap();
    assert!(delete_library_book(&conn, &cfg, 1, true).is_err());
    assert_intact(&conn);
    assert_eq!(fs::read(&copy).unwrap(), b"copy");
    assert_eq!(fs::read(&original).unwrap(), b"original");
    cfg.libraries[1].path = "/storage/emulated/0/Books".into();
    let error = delete_library_book(&conn, &cfg, 1, false).unwrap_err();
    assert!(error.to_string().contains("所有文件访问"));
    assert_intact(&conn);
  }

  #[test]
  fn missing_copy_is_distinct_from_missing_or_inaccessible_directory() {
    let (dir, mut cfg, conn) = fixture();
    let path = cfg.libraries[1].path.clone();
    cfg.libraries[1].path = path.join("offline");
    assert!(delete_library_book(&conn, &cfg, 1, true).is_err());
    assert_intact(&conn);
    cfg.libraries[1].path = path;
    let copy = dir.path().join("shelf/book.epub");
    fs::remove_file(&copy).unwrap();
    fs::create_dir(&copy).unwrap();
    assert!(delete_library_book(&conn, &cfg, 1, true).is_err());
    assert_intact(&conn);
    fs::remove_dir(&copy).unwrap();
    delete_library_book(&conn, &cfg, 1, true).unwrap();
    assert_eq!(fs::read(dir.path().join("book.epub")).unwrap(), b"original");
  }

  #[test]
  fn failed_commit_restores_copy_and_related_records() {
    let (dir, cfg, conn) = fixture();
    conn.execute_batch("PRAGMA foreign_keys=ON;
      CREATE TABLE guard (book_id INTEGER REFERENCES books(id) DEFERRABLE INITIALLY DEFERRED);
      INSERT INTO guard VALUES (1);").unwrap();
    let error = delete_library_book(&conn, &cfg, 1, true).unwrap_err();
    assert!(error.to_string().contains("已恢复"));
    assert_intact(&conn);
    assert_eq!(fs::read(dir.path().join("shelf/book.epub")).unwrap(), b"copy");
  }

  #[cfg(windows)]
  #[test]
  fn locked_epub_rolls_back_then_can_be_deleted_on_retry() {
    use std::os::windows::fs::OpenOptionsExt;
    let (dir, cfg, conn) = fixture();
    let path = dir.path().join("shelf/book.epub");
    // 允许其他程序读，但不共享删除权限，模拟正在占用 EPUB 的阅读器。
    let reader = File::options().read(true).share_mode(1).open(&path).unwrap();
    let error = delete_library_book(&conn, &cfg, 1, true).unwrap_err();
    assert!(error.to_string().contains("删除 EPUB 失败"));
    assert_intact(&conn);
    assert_eq!(fs::read(&path).unwrap(), b"copy");
    drop(reader);
    delete_library_book(&conn, &cfg, 1, true).unwrap();
    assert!(!path.exists());
  }

  #[test]
  fn old_local_collection_requires_both_generated_id_and_merge_record() {
    let (dir, cfg, conn) = fixture();
    let path = dir.path().join("shelf/generated.epub");
    rbook::Epub::builder().identifier("urn:mystery-agent:merged:123").title("合集").language("zh")
      .chapter(rbook::epub::EpubChapter::new("chapter").xhtml_body("<p>正文</p>"))
      .write().save(&path).unwrap();
    conn.execute("UPDATE books SET file_path=?1, library_file='generated.epub'", [path.to_str()]).unwrap();
    assert!(delete_library_book(&conn, &cfg, 1, true).is_err());
    assert_intact(&conn);
    conn.execute("UPDATE books SET merged_from='[2,3]'", []).unwrap();
    delete_library_book(&conn, &cfg, 1, true).unwrap();
    assert!(!path.exists());
  }
}
