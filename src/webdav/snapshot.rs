//! 只上传当前书库的数据。独立的文件名清单用于在覆盖前检查目录完整性，不能代替 SHA-256。

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};

use super::{DB_FILE_NAME, LibrarySyncCtx, Listing, with_local_db};
use crate::db;

fn cover_names(conn: &Connection) -> Result<HashSet<String>> {
  let mut stmt = conn.prepare("SELECT path FROM cover_refs WHERE refs > 0")?;
  let mut names = HashSet::new();
  for path in stmt.query_map([], |row| row.get::<_, String>(0))? {
    if let Some(name) = path?.rsplit(['/', '\\']).next() {
      names.insert(name.to_string());
    }
  }
  Ok(names)
}

fn create(
  conn: &Connection, path: &Path, library_id: &str, books: &HashSet<String>, covers: &mut HashSet<String>,
) -> Result<()> {
  conn.execute("VACUUM INTO ?1", [path.to_string_lossy().as_ref()])
    .context("创建一致性快照失败，已保留原云端数据库")?;
  let copy = Connection::open(path)?;
  let tx = copy.unchecked_transaction()?;
  let all_covers = cover_names(&tx)?;
  // 其他书库可能有完全相同的 library_file。跨设备 ID 不同，只能在源设备按归属筛选。
  for table in ["comments", "sources", "embeddings"] {
    tx.execute(&format!("DELETE FROM {table} WHERE book_id IS NULL OR book_id NOT IN
        (SELECT id FROM books WHERE library_id=?1)"), [library_id])?;
  }
  tx.execute("DELETE FROM books WHERE library_id IS NOT ?1", [library_id])?;
  tx.execute("DELETE FROM llm_usage", [])?;
  db::seed_cover_refs(&tx)?;
  let owned = cover_names(&tx)?;
  // 手机和自定义缓存目录可能由多个书库共用。排除仅由其他书库引用的封面。
  covers.retain(|name| !all_covers.contains(name) || owned.contains(name));
  tx.execute_batch(
    "DROP TABLE IF EXISTS mna_inventory_v1;
     CREATE TABLE mna_inventory_v1(cover INTEGER NOT NULL, name TEXT NOT NULL,
       PRIMARY KEY(cover,name)) WITHOUT ROWID;",
  )?;
  {
    let mut add = tx.prepare("INSERT INTO mna_inventory_v1(cover,name) VALUES (?1,?2)")?;
    for (cover, names) in [(false, books), (true, &*covers)] {
      for name in names {
        add.execute(params![cover, name])?;
      }
    }
  }
  ensure!(!books.is_empty() || !tx.query_row(
    "SELECT EXISTS(SELECT 1 FROM books WHERE COALESCE(library_file,'') <> '')",
    [], |r| r.get::<_, bool>(0),
  )?, "书架中有书，但本地目录未找到 EPUB，已停止推送。请检查书库路径和存储权限");
  tx.commit()?;
  // 回收已删除数据的页，上传的副本不含其他书库残留的记录。
  copy.execute_batch("VACUUM")?;
  Ok(())
}

/// 在上传、删除任何书籍之前准备快照。不能回退读取正在使用的数据库主文件。
pub(super) fn prepare(
  library_id: &str, books: &HashSet<String>, covers: &mut HashSet<String>,
) -> Result<Vec<u8>> {
  let tmp = tempfile::tempdir_in(crate::config::temp_dir())?;
  let path = tmp.path().join(DB_FILE_NAME);
  with_local_db(|conn| create(conn, &path, library_id, books, covers))?;
  std::fs::read(path).context("快照文件读取失败")
}

fn verify(conn: &Connection, books: &HashSet<String>, covers: &Listing) -> Result<()> {
  let ok: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
  ensure!(ok == "ok", "云端数据库完整性检查失败");
  let has_inventory: bool = conn.query_row(
    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='mna_inventory_v1')",
    [], |r| r.get(0),
  )?;
  if has_inventory {
    let mut stmt = conn.prepare("SELECT cover,name FROM mna_inventory_v1")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
      let cover: bool = row.get(0)?;
      let name: String = row.get(1)?;
      let found = if cover { covers.contains_key(&name) } else { books.contains(&name) };
      ensure!(found, "云端列表缺少快照记录的文件 {name}，已跳过数据库覆盖和本地清理，请从完整书库重新推送");
    }
  } else if books.is_empty() {
    let has_books: bool = conn.query_row(
      "SELECT EXISTS(SELECT 1 FROM books WHERE COALESCE(library_file,'') <> '')",
      [], |r| r.get(0),
    )?;
    ensure!(!has_books, "旧版云端快照中有书，目录却没有 EPUB，已停止同步，请检查远端目录");
  }
  // 无清单的旧快照可能包含多个书库，遇到重名不能按最后一条覆盖。
  let mut stmt = conn.prepare("SELECT library_file FROM books WHERE library_file IS NOT NULL
    GROUP BY library_file HAVING COUNT(*) > 1")?;
  for name in stmt.query_map([], |row| row.get::<_, String>(0))? {
    let name = name?;
    ensure!(!books.contains(&name), "云端快照包含同名书籍 {name}，请用新版从来源书库重新推送");
  }
  Ok(())
}

/// 在首本 EPUB 落盘前校验快照。跨网络请求仅保留私有临时目录，取消或失败时自动清理。
pub(super) struct Verified(tempfile::TempDir);

impl Verified {
  pub(super) fn stage(bytes: &[u8], books: &HashSet<String>, covers: &Listing) -> Result<Self> {
    let tmp = tempfile::tempdir_in(crate::config::temp_dir())?;
    let path = tmp.path().join(DB_FILE_NAME);
    std::fs::write(&path, bytes).context("云端数据库缓存写入失败")?;
    let remote = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    verify(&remote, books, covers)?;
    Ok(Self(tmp))
  }

  /// 传输成功后读取之前验证的同一份快照，无需第二次下载。
  pub(super) fn apply(self, ctx: &LibrarySyncCtx<'_>, books: &HashSet<String>) -> Result<db::ReplaceStats> {
    let path = self.0.path().join(DB_FILE_NAME);
    let remote = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    with_local_db(|conn| {
      Ok(db::replace_library_from_remote(conn, &remote, ctx.library_id, &ctx.covers_dir, books)?)
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn legacy_database_with_books_cannot_clear_an_empty_listing() {
    let conn = db::open_db(":memory:").unwrap();
    let empty = HashSet::new();
    let covers = Listing::default();
    verify(&conn, &empty, &covers).unwrap();
    let book = db::insert_book(&conn, "书", "作者", "推理小说", "", "[]").unwrap();
    db::update_book_enrichment(&conn, book, None, None, None, None, Some("book.epub"), None).unwrap();
    assert!(verify(&conn, &empty, &covers).unwrap_err().to_string().contains("没有 EPUB"));
    verify(&conn, &HashSet::from(["book.epub".into()]), &covers).unwrap();
  }

  #[test]
  fn scopes_database_before_matching_and_detects_missing_shards() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open_db(":memory:").unwrap();
    for id in ["one", "two"] {
      let book = db::insert_book(&conn, id, "作家", "推理小说", "", "[]").unwrap();
      db::set_book_library(&conn, book, id).unwrap();
      db::update_book_enrichment(&conn, book, None, None, None, None, Some("same.epub"), None).unwrap();
      db::insert_comment(&conn, book, None, id, 1, "豆瓣", None).unwrap();
      db::update_book_cover(&conn, book, &format!("covers/{id}.jpg")).unwrap();
    }
    let books = HashSet::from(["same.epub".into()]);
    let covers = Listing::default();
    assert!(verify(&conn, &books, &covers).is_err());
    let path = tmp.path().join("copy.db");
    let mut names = HashSet::from(["one.jpg".to_string(), "two.jpg".to_string()]);
    create(&conn, &path, "one", &books, &mut names).unwrap();
    assert_eq!(names, HashSet::from(["one.jpg".into()]));
    let mut covers = Listing::default();
    covers.files.insert("one.jpg".into(), Default::default());
    let copy = Connection::open(&path).unwrap();
    verify(&copy, &books, &covers).unwrap();
    assert!(verify(&copy, &HashSet::new(), &covers).is_err());
    for (table, key) in [("books", "title"), ("comments", "content")] {
      let sql = format!("SELECT group_concat({key}) FROM {table}");
      assert_eq!(copy.query_row(&sql, [], |r| r.get::<_, String>(0)).unwrap(), "one");
      assert_eq!(conn.query_row(&sql, [], |r| r.get::<_, String>(0)).unwrap(), "one,two");
    }
    assert!(create(&conn, &tmp.path().join("empty.db"), "one", &HashSet::new(), &mut HashSet::new()).is_err());
  }
}
