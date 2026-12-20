//! 只在回环地址和临时书库中跑完整 WebDAV 推拉，包括数据库快照。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mystery_novel_agent::config::{AppConfig, WebDavConfig, set_data_dir_override};
use mystery_novel_agent::db;
use mystery_novel_agent::webdav::{LibrarySyncCtx, SyncCancel, pull_library, push_library};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct MockDav {
  files: HashMap<String, Vec<u8>>,
  version: usize,
  fail_get: bool,
  mkcols: Vec<String>,
  missing_dirs: bool,
  gets: Vec<String>,
  puts: Vec<String>,
}

impl MockDav {
  // 封面目录模拟不提供 ETag 的服务端。根目录提供与内容摘要无关的版本号。
  fn etag(&self, path: &str) -> Option<String> {
    (!path.contains("/covers/")).then(|| format!("\"v{}\"", self.version))
  }

  fn respond(&mut self, method: &str, path: &str, bytes: Vec<u8>) -> (u16, Vec<u8>) {
    match method {
      "MKCOL" => {
        self.mkcols.push(path.into());
        (201, vec![])
      }
      "PROPFIND" => {
        if self.missing_dirs && !self.mkcols.iter().any(|p| p == path) {
          return (404, vec![]);
        }
        let mut xml = String::from(r#"<D:multistatus xmlns:D="DAV:">"#);
        for (file, data) in &self.files {
          if file.rsplit_once('/').unwrap().0 != path {
            continue;
          }
          let tag = self.etag(file).unwrap_or_default().replace('"', "&quot;");
          xml += &format!(
            "<D:response><D:href>{file}</D:href><D:propstat><D:prop>\
            <D:getcontentlength>{}</D:getcontentlength><D:getetag>{tag}</D:getetag>\
            </D:prop></D:propstat></D:response>",
            data.len()
          );
        }
        xml += "</D:multistatus>";
        (207, xml.into_bytes())
      }
      "GET" => {
        self.gets.push(path.into());
        if self.fail_get {
          return (503, vec![]);
        }
        (200, self.files[path].clone())
      }
      "PUT" => {
        self.puts.push(path.into());
        self.files.insert(path.into(), bytes);
        (201, vec![])
      }
      _ => (405, vec![]),
    }
  }
}

async fn serve(socket: TcpStream, server: &Mutex<MockDav>) {
  let mut input = BufReader::new(socket);
  let mut request = String::new();
  input.read_line(&mut request).await.unwrap();
  let mut parts = request.split_whitespace();
  let method = parts.next().unwrap();
  let path = parts.next().unwrap();
  let mut size = 0;
  loop {
    let mut line = String::new();
    let n = input.read_line(&mut line).await.unwrap();
    if n == 0 || line == "\r\n" {
      break;
    }
    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
      size = value.trim().parse().unwrap();
    }
  }
  let mut bytes = vec![0; size];
  input.read_exact(&mut bytes).await.unwrap();
  let (status, body) = server.lock().unwrap().respond(method, path, bytes);
  let etag = server
    .lock()
    .unwrap()
    .etag(path)
    .map(|value| format!("ETag: {value}\r\n"))
    .unwrap_or_default();
  let headers = format!(
    "HTTP/1.1 {status} Test\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n",
    body.len()
  );
  input.get_mut().write_all(headers.as_bytes()).await.unwrap();
  input.get_mut().write_all(&body).await.unwrap();
}

#[tokio::test]
async fn same_length_changes_sync_both_ways_and_verified_matches_are_skipped() {
  let dir = tempfile::tempdir().unwrap();
  set_data_dir_override(dir.path().to_owned());
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let cfg = WebDavConfig {
    enabled: true,
    url: format!("http://{}", listener.local_addr().unwrap()),
    ..Default::default()
  };
  let ctx = LibrarySyncCtx {
    library_id: "local",
    name: "books",
    library_dir: dir.path(),
    covers_dir: dir.path().join("covers"),
    default_tags: &[],
  };
  let book = dir.path().join("test book.epub");
  let cover = ctx.covers_dir.join("test.jpg");
  std::fs::create_dir_all(&ctx.covers_dir).unwrap();
  std::fs::write(&book, b"book1").unwrap();
  std::fs::write(&cover, b"cover1").unwrap();
  let conn = db::open_db(&AppConfig::load().database_file().to_string_lossy()).unwrap();
  let id = db::insert_book(&conn, "测试", "", "推理小说", "", "[]").unwrap();
  db::set_book_library(&conn, id, ctx.library_id).unwrap();
  db::update_book_enrichment(
    &conn,
    id,
    None,
    cover.to_str(),
    None,
    None,
    Some("test book.epub"),
    None,
  )
  .unwrap();
  drop(conn);

  let server = Arc::new(Mutex::new(MockDav::default()));
  let remote = Arc::clone(&server);
  let task = tokio::spawn(async move {
    while let Ok((socket, _)) = listener.accept().await {
      serve(socket, &remote).await;
    }
  });
  let cancel = SyncCancel::new();
  let epub = "/books/test%20book.epub";
  let jpg = "/books/covers/test.jpg";
  let snapshot = "/books/mystery_novel.db";
  {
    let mut dav = server.lock().unwrap();
    dav.files.insert(epub.into(), b"book0".to_vec());
    dav.files.insert(jpg.into(), b"cover0".to_vec());
  }

  // 旧书库没有缓存。文件名和长度相同仍需覆盖。
  let report = push_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!(
    (report.uploaded, report.skipped, report.failed),
    (3, 0, 0),
    "{:?}",
    report.errors
  );
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.files[epub], b"book1");
    assert_eq!(dav.files[jpg], b"cover1");
    dav.gets.clear();
    dav.puts.clear();
  }
  let report = push_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.uploaded, report.skipped, report.cache_hits), (1, 1, 1));
  assert!(server.lock().unwrap().mkcols.is_empty(), "已有目录不重复 MKCOL");
  {
    let dav = server.lock().unwrap();
    assert_eq!(dav.gets, [jpg]); // 强 ETag 命中时无需再读 EPUB
    assert_eq!(dav.puts, [snapshot]);
  }

  // 远端未变、本地等长改动也必须重算本地摘要。
  std::fs::write(&book, b"book2").unwrap();
  let report = push_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.uploaded, report.skipped), (2, 0));
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.files[epub], b"book2");
    dav.files.insert(epub.into(), b"book3".to_vec());
    dav.files.insert(jpg.into(), b"cover3".to_vec());
    dav.version += 1;
    dav.gets.clear();
  }

  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!(
    (report.downloaded, report.skipped, report.failed),
    (3, 0, 0),
    "{:?}",
    report.errors
  );
  assert_eq!(std::fs::read(&book).unwrap(), b"book3");
  assert_eq!(std::fs::read(&cover).unwrap(), b"cover3");
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.gets.pop().as_deref(), Some(snapshot));
    dav.gets.sort();
    assert_eq!(dav.gets, [jpg, epub]); // 文件并行传输，校验后不重复 GET
    dav.gets.clear();
  }
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.downloaded, report.skipped, report.cache_hits), (1, 1, 1));
  assert_eq!(server.lock().unwrap().gets, [jpg, snapshot]);

  std::fs::write(&book, b"book4").unwrap();
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.downloaded, report.skipped), (2, 0));
  assert_eq!(std::fs::read(&book).unwrap(), b"book3");
  // 校验失败不能当作相同，也不能删除其他书或用不完整状态覆盖数据库。
  let local_only = dir.path().join("local-only.epub");
  std::fs::write(&local_only, b"keep").unwrap();
  {
    let mut dav = server.lock().unwrap();
    dav.fail_get = true;
    dav.version += 1;
    dav.puts.clear();
  }
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.failed, report.skipped, report.deleted), (2, 0, 0));
  assert_eq!(std::fs::read(&local_only).unwrap(), b"keep");
  assert_eq!(std::fs::read(&book).unwrap(), b"book3");
  std::fs::remove_file(&local_only).unwrap();
  let report = push_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.failed, report.skipped, report.uploaded), (2, 0, 0));
  assert!(server.lock().unwrap().puts.is_empty());
  // 只有缺失目录才建目录。云端无快照时，文件名排序决定新增记录的顺序。
  {
    let mut dav = server.lock().unwrap();
    dav.missing_dirs = true;
    dav.fail_get = false;
    dav.files.clear();
  }
  mystery_novel_agent::webdav::test_connection(&cfg, ctx.name).await.unwrap();
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.mkcols, ["/books", "/books/covers"]);
    for name in ["z.epub", "b.epub", "a.epub"] {
      dav.files.insert(format!("/books/{name}"), vec![0]);
    }
  }
  for _ in 0..2 {
    let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
    assert_eq!(report.failed, 0);
    let conn = db::open_db(&AppConfig::load().database_file().to_string_lossy()).unwrap();
    let titles: Vec<_> = db::get_book_cards(&conn, None, None, Some(ctx.library_id))
      .unwrap().into_iter().map(|book| book.title).collect();
    assert_eq!(titles, ["测试", "a", "b", "z"]);
  }
  let cancelled = SyncCancel::new();
  cancelled.cancel();
  assert!(push_library(&cfg, &ctx, &cancelled, |_| {}).await.is_err());
  task.abort();
}
