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
  fail_file_get: bool,
  omit_put_etag: bool,
  busy_gets: usize,
  busy_status: u16,
  retry_after: Option<u32>,
  reject_manifest: bool,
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
        for dir in &self.mkcols {
          if dir.rsplit_once('/').is_some_and(|(parent, _)| parent == path) {
            xml += &format!("<D:response><D:href>{dir}/</D:href><D:collection/></D:response>");
          }
        }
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
        if self.busy_gets > 0 {
          self.busy_gets -= 1;
          return (self.busy_status, vec![]);
        }
        if self.fail_file_get && !path.ends_with(".db") {
          return (500, vec![]);
        }
        (200, self.files[path].clone())
      }
      "PUT" => {
        self.puts.push(path.into());
        if self.reject_manifest && path.ends_with(".json") {
          return (403, vec![]);
        }
        self.files.insert(path.into(), bytes);
        (201, vec![])
      }
      "DELETE" => {
        self.files.remove(path);
        (204, vec![])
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
  let etag = if method == "PUT" && server.lock().unwrap().omit_put_etag {
    String::new()
  } else {
    etag
  };
  let after = server.lock().unwrap().retry_after
    .map(|n| format!("Retry-After: {n}\r\n")).unwrap_or_default();
  let headers = format!(
    "HTTP/1.1 {status} Test\r\n{etag}{after}Content-Length: {}\r\nConnection: close\r\n\r\n",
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
  let manifest = "/books/mystery_novel.hashes.v1.json";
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
    assert_eq!(dav.puts.last().unwrap(), manifest);
    let index: serde_json::Value = serde_json::from_slice(&dav.files[manifest]).unwrap();
    assert_eq!(index["files"]["test%20book.epub"]["size"], 5);
    assert_eq!(index["files"]["test%20book.epub"]["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(index["files"].as_object().unwrap().len(), 1, "无 ETag 的封面不加入清单");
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

  // 切换本地缓存命名空间模拟新设备，不能继承原有缓存。
  let device = |name: &str| WebDavConfig { username: name.to_owned(), ..cfg.clone() };
  let cold = device("cold");
  {
    let mut dav = server.lock().unwrap();
    dav.gets.clear();
    dav.puts.clear();
  }
  let report = pull_library(&cold, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.cache_hits, report.manifest_hits, report.failed), (1, 1, 0));
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.gets, [snapshot, manifest, jpg]);
    assert!(dav.puts.is_empty(), "拉取不能写入云端");
    dav.gets.clear();
  }
  let report = pull_library(&cold, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.cache_hits, report.manifest_hits), (1, 0));
  assert_eq!(server.lock().unwrap().gets, [snapshot, jpg]);

  // 损坏的清单降级到一次 GET，不能把相同长度当作相同内容。
  let original = {
    let mut dav = server.lock().unwrap();
    dav.gets.clear();
    dav.files.insert(manifest.into(), b"invalid".to_vec()).unwrap()
  };
  std::fs::write(&book, b"local").unwrap();
  let report = pull_library(&device("broken"), &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.failed, report.cache_hits, report.downloaded), (0, 0, 2));
  assert_eq!(report.cache_warnings.len(), 1);
  assert_eq!(std::fs::read(&book).unwrap(), b"book1");
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.gets.iter().filter(|p| *p == epub).count(), 1);
    dav.files.insert(manifest.into(), original);
    dav.gets.clear();
    dav.omit_put_etag = true;
  }

  // 远端未变、本地等长改动也必须重算本地摘要。
  std::fs::write(&book, b"book2").unwrap();
  let report = push_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.uploaded, report.skipped), (2, 0));
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.files[epub], b"book2");
    assert_eq!(dav.gets.iter().filter(|p| *p == epub).count(), 1, "PUT 无 ETag 时只额外回读一次");
    dav.omit_put_etag = false;
    dav.gets.clear();
    dav.puts.clear();
  }
  let report = push_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!(report.cache_hits, 1, "上传后补记的摘要可复用");
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.gets, [manifest, jpg], "上次 PUT 缺标识时校验清单");
    assert_eq!(dav.puts, [snapshot], "不重复 PUT 相同清单");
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
    assert_eq!(dav.gets.remove(0), snapshot);
    dav.gets.sort();
    assert_eq!(dav.gets, [jpg, manifest, epub]); // 文件并行传输，校验后不重复 GET
    dav.gets.clear();
  }
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.downloaded, report.skipped, report.cache_hits), (1, 1, 1));
  assert_eq!(server.lock().unwrap().gets, [snapshot, jpg]);

  std::fs::write(&book, b"book4").unwrap();
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.downloaded, report.skipped), (2, 0));
  assert_eq!(std::fs::read(&book).unwrap(), b"book3");
  // 校验失败不能当作相同，也不能删除其他书或用不完整状态覆盖数据库。
  let local_only = dir.path().join("local-only.epub");
  std::fs::write(&local_only, b"keep").unwrap();
  {
    let mut dav = server.lock().unwrap();
    dav.fail_file_get = true;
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
  // 快照被其他设备更新或损坏时，连同名文件也不应覆盖。
  {
    let mut dav = server.lock().unwrap();
    dav.fail_file_get = false;
    dav.gets.clear();
  }
  std::fs::write(&book, b"local").unwrap();
  let changed = pull_library(&cfg, &ctx, &cancel, |p| {
    if p.current == 0 {
      server.lock().unwrap().version += 1;
    }
  }).await.unwrap();
  assert_eq!(changed.failed, 1);
  assert!(changed.errors[0].contains("版本已变更"));
  assert_eq!(std::fs::read(&book).unwrap(), b"local");
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.gets, [snapshot]);
    dav.gets.clear();
    dav.files.insert(snapshot.into(), b"not a database".to_vec());
  }
  std::fs::write(&local_only, b"keep").unwrap();
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.failed, report.deleted, report.books_imported), (1, 0, 0));
  assert_eq!(std::fs::read(&book).unwrap(), b"local");
  assert_eq!(server.lock().unwrap().gets, [snapshot]);
  assert_eq!(std::fs::read(&local_only).unwrap(), b"keep");
  assert!(report.errors[0].contains("mystery_novel.db"));
  std::fs::remove_file(&local_only).unwrap();

  // 只有缺失目录才建目录。云端无快照时，文件名排序决定新增记录的顺序。
  {
    let mut dav = server.lock().unwrap();
    dav.missing_dirs = true;
    dav.fail_file_get = false;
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
  // 无用的孤立清单不能成为整库清空指令。
  {
    let mut dav = server.lock().unwrap();
    dav.files.clear();
    dav.files.insert(manifest.into(), b"{}".to_vec());
  }
  assert!(pull_library(&cfg, &ctx, &cancel, |_| {}).await.is_err());
  assert!(dir.path().join("a.epub").exists());

  // 模拟手机遇到连续限流，服务端要求长时间等待时不要继续发后面的 270 次请求。
  {
    let mut dav = server.lock().unwrap();
    dav.files.clear();
    dav.gets.clear();
    dav.busy_gets = 300;
    dav.busy_status = 503;
    dav.retry_after = Some(1800);
    for i in 0..270 {
      dav.files.insert(format!("/books/retry{i}.epub"), b"x".to_vec());
    }
  }
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert!(report.paused);
  assert_eq!((report.failed, report.errors.len(), report.deleted, report.retries), (1, 1, 0, 0));
  assert!(report.errors[0].contains("503") && report.errors[0].contains("1800"));
  assert!(dir.path().join("a.epub").exists());
  {
    let mut dav = server.lock().unwrap();
    assert!(dav.gets.len() <= 4);
    dav.gets.clear();
    dav.busy_gets = 300;
    dav.retry_after = None;
  }
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert!(report.paused);
  assert_eq!(report.retries, 2);
  assert!(server.lock().unwrap().gets.len() <= 6);

  // 一次 429 后恢复并正常下载；取消后可以从已落盘的合法缓存续传。
  {
    let mut dav = server.lock().unwrap();
    dav.files.clear();
    dav.gets.clear();
    dav.busy_status = 429;
    dav.busy_gets = 1;
    for i in 0..24 {
      dav.files.insert(format!("/books/retry{i}.epub"), b"x".to_vec());
    }
  }
  let partial = SyncCancel::new();
  let interrupted = pull_library(&cfg, &ctx, &partial, |p| {
    if p.current == 6 {
      partial.cancel();
    }
  }).await;
  assert!(interrupted.is_err());
  let done = std::fs::read_dir(dir.path()).unwrap().flatten()
    .filter(|f| f.file_name().to_string_lossy().starts_with("retry")).count();
  assert!((6..24).contains(&done));
  server.lock().unwrap().gets.clear();
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!((report.cache_hits, report.failed), (done, 0));
  assert_eq!(server.lock().unwrap().gets.len(), 24 - done);

  // 短时 429 后自动恢复，命中数和重试数均需回传界面。
  {
    let mut dav = server.lock().unwrap();
    dav.files.insert("/books/one.epub".into(), b"x".to_vec());
    dav.gets.clear();
    dav.busy_gets = 1;
  }
  let report = pull_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert!(!report.paused);
  assert_eq!((report.retries, report.cache_hits, report.failed), (1, 24, 0));
  assert_eq!(server.lock().unwrap().gets.len(), 2);

  // 同步结果完整时才发布。清单上传失败不撤销已完成的文件和快照。
  server.lock().unwrap().reject_manifest = true;
  let report = push_library(&cfg, &ctx, &cancel, |_| {}).await.unwrap();
  assert_eq!(report.failed, 0);
  assert_eq!(report.cache_warnings.len(), 1);
  assert!(!server.lock().unwrap().files.contains_key(manifest));
  let cancelled = SyncCancel::new();
  cancelled.cancel();
  assert!(push_library(&cfg, &ctx, &cancelled, |_| {}).await.is_err());
  sharded_library_round_trip(&cfg, &server).await;
  task.abort();
}

// 与上面的测试共享回环服务和进程级临时数据目录。保留分目录会让代理端点启用同样的容量限制。
async fn sharded_library_round_trip(cfg: &WebDavConfig, server: &Mutex<MockDav>) {
  let dir = tempfile::tempdir().unwrap();
  let ctx = LibrarySyncCtx {
    library_id: "large",
    name: "large",
    library_dir: dir.path(),
    covers_dir: dir.path().join("covers"),
    default_tags: &[],
  };
  let cancel = SyncCancel::new();
  {
    let mut dav = server.lock().unwrap();
    *dav = MockDav::default();
    dav.mkcols.extend(["/large/mna-part-0001".into(), "/large/covers/mna-part-0001".into()]);
    for n in 0..699 {
      dav.mkcols.push(format!("/large/covers/other-{n}"));
    }
  }
  std::fs::create_dir(&ctx.covers_dir).unwrap();
  std::fs::write(ctx.covers_dir.join("one.jpg"), b"cover").unwrap();
  std::fs::write(dir.path().join(".mna-write-test"), b"untouched").unwrap();
  for i in 0..761 {
    std::fs::write(dir.path().join(format!("book {i:04}.epub")), i.to_string()).unwrap();
  }
  let check = |p: mystery_novel_agent::webdav::SyncProgress| assert!(p.current <= p.total);
  let pushed = push_library(cfg, &ctx, &cancel, check).await.unwrap();
  assert_eq!((pushed.failed, pushed.total), (0, 761), "{:?}", pushed.errors);
  let last = "/large/mna-part-0001/book%200760.epub";
  {
    let mut dav = server.lock().unwrap();
    assert_eq!(dav.files[last], b"760");
    assert_eq!(dav.files["/large/covers/mna-part-0001/one.jpg"], b"cover");
    assert!(dav.files.keys().filter(|k| k.matches('/').count() == 2).count() < 750);
    dav.gets.clear();
    dav.puts.clear();
  }
  let path = dir.path().join("book 0760.epub");
  std::fs::write(&path, b"bad").unwrap();
  let pulled = pull_library(cfg, &ctx, &cancel, check).await.unwrap();
  assert_eq!((pulled.failed, pulled.total, pulled.skipped), (0, 761, 760));
  assert_eq!(std::fs::read(&path).unwrap(), b"760");
  assert_eq!(std::fs::read(dir.path().join(".mna-write-test")).unwrap(), b"untouched");
  assert!(!dir.path().join("mna-part-0001").exists());

  let local_only = dir.path().join("must-survive.epub");
  std::fs::write(&local_only, b"local").unwrap();
  {
    let mut dav = server.lock().unwrap();
    dav.gets.clear();
    for i in 0..50 {
      dav.mkcols.push(format!("/large/covers/extra-{i}"));
    }
  }
  let blocked = pull_library(cfg, &ctx, &cancel, check).await.unwrap_err();
  assert!(blocked.to_string().contains("750"));
  assert!(push_library(cfg, &ctx, &cancel, check).await.is_err());
  assert!(local_only.is_file());
  {
    let mut dav = server.lock().unwrap();
    assert!(dav.gets.is_empty() && dav.puts.is_empty());
    dav.mkcols.retain(|d| !d.contains("extra-"));
    dav.files.insert("/large/book%200760.epub".into(), b"duplicate".to_vec());
  }
  assert!(pull_library(cfg, &ctx, &cancel, check).await.is_err());
  assert!(local_only.is_file());
  let db = "/large/mystery_novel.db";
  let saved = {
    let mut dav = server.lock().unwrap();
    dav.files.remove("/large/book%200760.epub");
    dav.files.remove(db).unwrap()
  };
  let interrupted = pull_library(cfg, &ctx, &cancel, check).await.unwrap_err();
  assert!(interrupted.to_string().contains("快照"));
  assert!(local_only.is_file());
  {
    let mut dav = server.lock().unwrap();
    dav.files.insert(db.into(), saved);
    dav.mkcols.retain(|d| d != "/large/mna-part-0001");
  }
  // 服务端漏掉整个子目录时，列表本身仍是合法 XML，必须再核对快照中的清单。
  let root_book = dir.path().join("book 0000.epub");
  std::fs::write(&root_book, b"local copy").unwrap();
  let partial = pull_library(cfg, &ctx, &cancel, check).await.unwrap();
  assert_eq!((partial.failed, partial.deleted), (1, 0));
  assert!(partial.errors[0].contains("缺少快照记录的文件"));
  assert_eq!(std::fs::read(&root_book).unwrap(), b"local copy");
  assert_eq!(server.lock().unwrap().gets, [db]);
  assert!(local_only.is_file() && path.is_file());
  server.lock().unwrap().mkcols.push("/large/mna-part-0001".into());
  std::fs::remove_file(&path).unwrap();
  let result = push_library(cfg, &ctx, &cancel, check).await.unwrap();
  assert_eq!(result.failed, 0);
  assert!(!server.lock().unwrap().files.contains_key(last));
}
