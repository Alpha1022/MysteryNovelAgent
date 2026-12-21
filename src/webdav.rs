//! WebDav 同步：本地书库 ⇄ 云端（按书库名远程子目录归档，手动推送/拉取）
//!
//! 远端布局：`{url}/{remote_dir}/{书库名}/`
//! - `*.epub`：书籍文件
//! - `covers/`：封面缓存（文件名为内容哈希，跨设备天然一致）
//! - 坚果云根目录与封面目录分别按需使用 `mna-part-NNNN/`，本地保持平铺
//! - `mystery_novel.db`：数据库快照（推送时以 VACUUM INTO 生成一致性快照上传）
//! - `mystery_novel.hashes.v1.json`：可重建的远端版本与 SHA-256 对照表
//!
//! 同步语义（无自动同步，全部由用户在 GUI 手动触发）：
//! - **同步到云端**（[`push_library`]）：本地书库完整覆盖云端 —— 按 SHA-256 校验并上传变更的 EPUB/封面，
//!   删除云端多出的文件，数据库快照整份覆盖上传
//! - **从云端同步**（[`pull_library`]）：云端完整覆盖本地 —— 按 SHA-256 校验并下载变更的 EPUB/封面，
//!   删除本地多出的文件，数据库快照按目标书库整库覆盖（含短评/来源）

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Context};
use reqwest::{Method, StatusCode};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::io::Write;
use tracing::{info, warn};

use crate::config::WebDavConfig;
use crate::db::is_cover_name;

mod layout;
mod manifest;
mod retry;
mod snapshot;
use manifest::{HashManifest, MANIFEST_NAME};
use layout::{Listing, file_key};

/// 远端数据库快照文件名（与本地 `AppConfig::database_file` 文件名一致）
const DB_FILE_NAME: &str = "mystery_novel.db";

/// 远端封面缓存子目录名
const COVERS_DIR: &str = "covers";

/// 同步取消令牌（GUI「打断」按钮置位；各文件间检查，进行中的单个请求完成后停止）
#[derive(Clone, Default)]
pub struct SyncCancel(Arc<AtomicBool>);

impl SyncCancel {
  pub fn new() -> Self {
    Self::default()
  }

  /// 置位取消信号
  pub fn cancel(&self) {
    self.0.store(true, Ordering::Relaxed);
  }

  pub fn is_cancelled(&self) -> bool {
    self.0.load(Ordering::Relaxed)
  }

  /// 已取消时返回错误（统一中断标记）
  fn check(&self) -> anyhow::Result<()> {
    if self.is_cancelled() {
      anyhow::bail!("已取消");
    }
    Ok(())
  }
}

/// 同步进度（GUI 通过 task-progress 事件实时渲染；字段与前端 TaskProgressEvent 对齐）
#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncProgress {
  /// 事件类型前缀：webdav-push（同步到云端）/ webdav-pull（从云端同步），
  /// 具体动作与文件名见 message
  pub phase: String,
  pub current: i64,
  pub total: i64,
  pub message: String,
}

/// 同步结果（GUI 展示用）
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct SyncReport {
  /// 书籍 EPUB 总数（推送 = 本地数，拉取 = 云端数）
  pub total: usize,
  /// 本次上传数（书籍 + 封面 + 快照）
  pub uploaded: usize,
  /// 本次下载数（书籍 + 封面 + 快照）
  pub downloaded: usize,
  /// 本次删除的远端/本地多余文件数（完整覆盖语义）
  pub deleted: usize,
  /// 内容已一致而跳过数（仅统计 EPUB）
  pub skipped: usize,
  /// 用远端版本命中已验证摘要、本地 SHA-256 也一致的文件数（含封面）
  pub cache_hits: usize,
  /// 缓存命中中来自云端清单的文件数（其余来自本机）
  pub manifest_hits: usize,
  /// 缓存读写不影响书库文件同步，单独报告降级原因
  pub cache_warnings: Vec<String>,
  /// 遇到 429/503 后真实重试的次数
  pub retries: usize,
  /// 服务端持续繁忙，已保留进度并停止发出后续请求
  pub paused: bool,
  /// 失败数
  pub failed: usize,
  /// 数据库覆盖：远端有而本地无 → 并入
  pub books_imported: usize,
  /// 数据库覆盖：本地有 → 用云端数据覆盖
  pub books_updated: usize,
  /// 数据库覆盖：本地有而云端无 → 删除
  pub books_deleted: usize,
  /// 失败明细
  pub errors: Vec<String>,
}

/// 单书库同步上下文
pub struct LibrarySyncCtx<'a> {
  /// 书库 ID（云端快照书籍归属的本地书库）
  pub library_id: &'a str,
  /// 书库名（远程子目录名，[A-Za-z0-9_]）
  pub name: &'a str,
  /// 本地书库根目录（EPUB 存放处）
  pub library_dir: &'a Path,
  /// 封面缓存目录（移动端为应用私有目录，可与书库目录不同）
  pub covers_dir: PathBuf,
  /// 云端无数据库快照时的降级登记标签
  pub default_tags: &'a [String],
}

/// 校验书库可同步并构建上下文（推送/拉取共用入口校验）
///
/// `covers_dir` 由调用方经 `AppConfig::covers_dir()` 取得
/// （移动端为应用私有目录，桌面端为 `{library_path}/covers`）。
pub fn ensure_ctx(
  lib: &crate::config::LibraryConfig,
  covers_dir: PathBuf,
) -> anyhow::Result<LibrarySyncCtx<'_>> {
  if !lib.webdav.enabled {
    anyhow::bail!("该书库未启用 WebDav 同步，请先在 WebDav 页签启用并保存");
  }
  if !crate::config::is_valid_library_name(&lib.name) {
    anyhow::bail!("书库名非法（仅大小写字母/数字/下划线）：{}", lib.name);
  }
  Ok(LibrarySyncCtx {
    library_id: &lib.id,
    name: &lib.name,
    library_dir: &lib.path,
    covers_dir,
    default_tags: &lib.default_tags,
  })
}

/// 长度只能排除相等。ETag 是版本标识，不能直接当作文件的哈希。
#[derive(Debug, Default, Clone)]
struct RemoteFile {
  size: Option<u64>,
  etag: Option<String>,
  part: Option<String>,
}

/// 仅在坚果云官方 HTTPS 端点兼容其未加引号的版本号，其他站点仍要求标准强 ETag。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EtagFormat {
  Standard,
  Jianguoyun,
}

impl EtagFormat {
  fn for_url(url: &reqwest::Url) -> Self {
    if url.scheme() == "https" && url.host_str() == Some("dav.jianguoyun.com") && url.port().is_none() {
      Self::Jianguoyun
    } else {
      Self::Standard
    }
  }

  fn parse(self, value: &str) -> Option<String> {
    let value = value.trim();
    // 坚果云的 PROPFIND 和 HTTP 响应都可能返回 22 位裸标识。统一加引号，
    // 不解释其编码，也不把版本号用作内容摘要。弱 ETag 一律不能复用摘要。
    if self == Self::Jianguoyun && value.len() == 22
      && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
      return Some(format!("\"{value}\""));
    }
    let opaque = value.strip_prefix('"')?.strip_suffix('"')?;
    (!opaque.is_empty() && opaque.bytes().all(|c| c >= 0x21 && c != b'"' && c != 0x7f))
      .then(|| value.to_owned())
  }
}

fn response_etag(response: &reqwest::Response) -> Option<String> {
  let value = response.headers().get(reqwest::header::ETAG)?.to_str().ok()?;
  EtagFormat::for_url(response.url()).parse(value)
}

type FileHash = [u8; 32];
type RemoteFiles = HashMap<String, RemoteFile>;

/// 只缓存已读到的远端字节或成功 PUT 的字节与同一响应的强 ETag 的对应关系。
/// 每次都重算本地 SHA-256。远端版本未知时重新 GET，绝不按长度猜测。
#[derive(Default)]
struct HashCache {
  path: Option<PathBuf>,
  entries: HashMap<String, (String, FileHash)>,
  pending: usize,
  last_save: Option<std::time::Instant>,
}

impl HashCache {
  fn load(client: &DavClient) -> Self {
    let scope = Sha256::digest(format!("{}\0{}", client.base, client.username));
    let path = crate::config::cache_dir().map(|p| p.join(format!("webdav-{scope:x}.json")));
    let entries = path.as_ref()
      .and_then(|p| std::fs::read(p).ok())
      .and_then(|b| serde_json::from_slice(&b).ok())
      .unwrap_or_default();
    Self { path, entries, ..Self::default() }
  }

  fn lookup(&self, key: &str, remote: &RemoteFile) -> Option<FileHash> {
    let (etag, hash) = self.entries.get(key)?;
    (remote.etag.as_ref()? == etag).then_some(*hash)
  }

  fn record(&mut self, key: &str, etag: Option<String>, hash: FileHash) {
    let changed = match etag {
      Some(tag) => {
        if self.entries.get(key).is_some_and(|(old, h)| *old == tag && *h == hash) {
          return;
        }
        self.entries.insert(key.into(), (tag, hash));
        true
      }
      None => self.entries.remove(key).is_some(),
    };
    if changed {
      self.pending += 1;
    }
  }

  /// 首条立即保存，之后每 16 条或距上次写入满 2 秒时保存。只在有变更时写盘。
  fn checkpoint(&mut self, force: bool, report: &mut SyncReport) {
    if self.pending == 0 || (!force && self.pending < 16
      && self.last_save.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2)))
    {
      return;
    }
    self.last_save = Some(std::time::Instant::now());
    const MESSAGE: &str = "本机哈希缓存保存失败，下次可能需要重新校验";
    if let Err(e) = self.save() {
      // 出错时保留脏标记，结束/取消时会再试一次。避免后续每本书都重试。
      self.pending = 1;
      if !report.cache_warnings.iter().any(|s| s == MESSAGE) {
        warn!("WebDav {MESSAGE}: {e}");
        report.cache_warnings.push(MESSAGE.into());
      }
    } else {
      self.pending = 0;
      report.cache_warnings.retain(|s| s != MESSAGE);
    }
  }

  fn save(&self) -> anyhow::Result<()> {
    let path = self.path.as_ref().context("找不到缓存目录")?;
    write_atomic(path, &serde_json::to_vec(&self.entries)?)
  }
}

/// 先在同目录写完再替换，避免写入中断时截断已有书籍。
fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
  let parent = path.parent().context("缺少目标目录")?;
  std::fs::create_dir_all(parent)?;
  let mut file = tempfile::NamedTempFile::new_in(parent)?;
  file.write_all(bytes)?;
  file.persist(path)?;
  Ok(())
}

/// WebDav 客户端（基础认证 + 通用方法）
struct DavClient {
  /// 远端书库目录 URL（`{url}/{remote_dir}/{书库名}`，无尾斜杠）
  base: String,
  http: reqwest::Client,
  username: String,
  password: String,
  gate: retry::RetryGate,
  cancel: SyncCancel,
}

impl DavClient {
  fn new(cfg: &WebDavConfig, name: &str, cancel: &SyncCancel) -> anyhow::Result<Self> {
    let url = cfg.url.trim().trim_end_matches('/');
    if url.is_empty() {
      return Err(anyhow!("WebDav 服务器地址为空"));
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
      return Err(anyhow!("WebDav 地址需以 http(s):// 开头"));
    }
    let dir = cfg.remote_dir.trim().trim_matches('/');
    // 逐段编码（书库名仅 [A-Za-z0-9_]，编码为恒等）
    let mut segments: Vec<String> = dir
      .split('/')
      .filter(|s| !s.is_empty())
      .map(encode_seg)
      .collect();
    segments.push(encode_seg(name));
    let base = format!("{url}/{}", segments.join("/"));
    let http = crate::config::AppConfig::load().http_client_builder()
      .timeout(std::time::Duration::from_secs(120))
      .connect_timeout(std::time::Duration::from_secs(10))
      .build()?;
    Ok(Self {
      base,
      http,
      username: cfg.username.trim().to_string(),
      password: cfg.password.clone(),
      gate: retry::RetryGate::default(),
      cancel: cancel.clone(),
    })
  }

  async fn send(&self, req: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
    self.gate.send(req, &self.cancel).await
  }

  /// 带基础认证的请求构造（reqwest 0.12 的 basic_auth 在 RequestBuilder 上）
  fn req(&self, method: Method, url: &str) -> reqwest::RequestBuilder {
    self
      .http
      .request(method, url)
      .basic_auth(self.username.clone(), Some(self.password.clone()))
  }

  /// 逐级 MKCOL 创建远程目录（405/301/409 = 已存在或中间目录已建）
  async fn ensure_dir(&self) -> anyhow::Result<()> {
    let (scheme_rest, rest) = self
      .base
      .split_once("://")
      .context("WebDav 地址缺少 scheme")?;
    let (host, dirpath) = rest.split_once('/').unwrap_or((rest, ""));
    let mut current = format!("{scheme_rest}://{host}");
    for seg in dirpath.split('/').filter(|s| !s.is_empty()) {
      current = format!("{current}/{seg}");
      let resp = self.send(self.req(dav_method("MKCOL")?, &current)).await?;
      let status = resp.status();
      if !(status.is_success() || is_dir_exists_status(status)) {
        return Err(anyhow!("创建远程目录失败: HTTP {status}（请检查地址与账号权限）"));
      }
    }
    Ok(())
  }

  /// 确保相对子目录存在（如 covers）
  async fn ensure_subdir(&self, sub: &str) -> anyhow::Result<()> {
    let url = format!("{}/{}", self.base, encode_seg(sub));
    let resp = self.send(self.req(dav_method("MKCOL")?, &url)).await?;
    let status = resp.status();
    if !(status.is_success() || is_dir_exists_status(status)) {
      return Err(anyhow!("创建远程子目录 {sub} 失败: HTTP {status}"));
    }
    Ok(())
  }

  /// 区分目录不存在和已有空目录，已存在时省去逐级 MKCOL。
  async fn list_dir(&self, url: &str) -> anyhow::Result<Option<Listing>> {
    let req = self
      .req(dav_method("PROPFIND")?, url)
      .header("Depth", "1")
      .header("Content-Type", "application/xml; charset=utf-8")
      .body(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:getcontentlength/><d:getetag/><d:resourcetype/></d:prop></d:propfind>"#,
      );
    let resp = self.send(req).await?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
      return Ok(None);
    }
    if !status.is_success() {
      return Err(anyhow!("读取远程目录失败: HTTP {status}（401/403 请检查账号密码）"));
    }
    if status == StatusCode::PARTIAL_CONTENT || resp.headers().get_all(reqwest::header::LINK)
      .iter().filter_map(|v| v.to_str().ok()).any(|s| {
        let link = s.to_ascii_lowercase();
        link.contains("rel=\"next\"") || link.contains("rel=next")
      })
    {
      anyhow::bail!("云端只返回了部分目录，已停止同步以保护书库");
    }
    let format = EtagFormat::for_url(resp.url());
    let limited = [resp.url().host_str(), reqwest::Url::parse(url)?.host_str()]
      .into_iter().flatten().any(|h| h.trim_end_matches('.') == "dav.jianguoyun.com");
    let text = resp.text().await?;
    let mut listing = parse_propfind(&text, format)?;
    listing.limited |= limited;
    listing.check_count()?;
    Ok(Some(listing))
  }

  /// 并行读取两个独立目录。拉取绝不创建远端目录。
  async fn list_library(&self, create: bool) -> anyhow::Result<(Listing, Listing)> {
    let covers_url = format!("{}/{}", self.base, COVERS_DIR);
    let (mut root, mut covers) = tokio::join!(self.list_dir(&self.base), self.list_dir(&covers_url));
    if create && matches!(root, Ok(None)) {
      self.ensure_dir().await?;
      root = self.list_dir(&self.base).await;
      // 部分服务器在父目录不存在时对子目录返回 409。
      covers = self.list_dir(&covers_url).await;
    }
    let mut root = root?.context("云端书库目录不存在，请先推送书库或检查目录设置")?;
    let mut covers = covers?;
    if root.dirs.contains(COVERS_DIR) && covers.is_none() {
      anyhow::bail!("远端封面目录暂时无法读取，请稍后重新同步");
    }
    root.expand(self, &self.base, false).await?;
    if create {
      root.check_room(false)?;
    }
    if create && covers.is_none() {
      self.ensure_subdir(COVERS_DIR).await?;
      covers = self.list_dir(&covers_url).await?;
      if covers.is_none() {
        anyhow::bail!("云端封面目录创建失败");
      }
    }
    let mut covers = covers.unwrap_or_default();
    covers.expand(self, &covers_url, true).await?;
    Ok((root, covers))
  }

  /// 列目录后若数据库已经被其他设备更新，取消这轮拉取，避免混用两个版本。
  async fn fetch_snapshot(
    &self, file: &RemoteFile, books: &HashSet<String>, covers: &Listing,
  ) -> anyhow::Result<snapshot::Verified> {
    let url = format!("{}/{DB_FILE_NAME}", self.base);
    let resp = self.send(self.req(Method::GET, &url)).await?;
    anyhow::ensure!(resp.status() == StatusCode::OK, "HTTP {}", resp.status());
    if let (Some(expected), Some(actual)) = (&file.etag, response_etag(&resp)) {
      anyhow::ensure!(*expected == actual, "云端快照版本已变更，请重新同步");
    }
    let bytes = resp.bytes().await?;
    anyhow::ensure!(file.size.is_none_or(|size| size == bytes.len() as u64),
      "云端快照大小已变更或下载不完整，请重新同步");
    self.cancel.check()?;
    snapshot::Verified::stage(&bytes, books, covers)
  }

  /// PUT 返回的强 ETag 只与本次实际上传的字节关联。
  async fn upload(&self, url: &str, bytes: Vec<u8>) -> anyhow::Result<Option<String>> {
    let resp = self.send(self.req(Method::PUT, url).body(bytes)).await?;
    if !resp.status().is_success() {
      anyhow::bail!("上传失败: HTTP {}", resp.status());
    }
    Ok(response_etag(&resp))
  }

  /// 推送校验时流式读取远端，避免同时缓存两份 EPUB。
  async fn remote_hash(&self, url: &str, cancel: &SyncCancel) -> anyhow::Result<(Option<String>, FileHash)> {
    let req = self.req(Method::GET, url).header(reqwest::header::CACHE_CONTROL, "no-cache");
    let mut resp = self.send(req).await?;
    if resp.status() != StatusCode::OK {
      anyhow::bail!("校验失败: HTTP {}", resp.status());
    }
    let mut hash = Sha256::new();
    while let Some(chunk) = resp.chunk().await? {
      cancel.check()?;
      hash.update(&chunk);
    }
    Ok((response_etag(&resp), hash.finalize().into()))
  }

  /// 推送时只在本地哈希与已验证的远端摘要相同时跳过。
  async fn push_file(
    &self,
    job: &FileJob,
    cached: Option<FileHash>,
    cancel: &SyncCancel,
  ) -> anyhow::Result<FileResult> {
    let url = format!("{}/{}", self.base, job.key);
    if let Some(hash) = cached
      && local_hash(&job.path, job.remote.as_ref().and_then(|r| r.size)).await? == Some(hash)
    {
      return Ok(FileResult::Cached(hash));
    }
    cancel.check()?;
    let bytes = tokio::fs::read(&job.path).await.context("本地读取失败")?;
    // 文件在读取期间也可能改变。缓存始终绑定实际 PUT 的字节。
    let local: FileHash = Sha256::digest(&bytes).into();
    let size = bytes.len() as u64;
    if cached.is_none() && job.remote.as_ref().is_some_and(|r| r.size.is_none_or(|s| s == size)) {
      cancel.check()?;
      let (etag, hash) = self.remote_hash(&url, cancel).await?;
      if hash == local {
        return Ok(FileResult::Verified { changed: false, etag, hash, size });
      }
    }
    cancel.check()?;
    let mut etag = self.upload(&url, bytes).await?;
    // 坚果云的 PUT 可能不返回可用版本号。只回读缺标识的新文件或支持版本的文件，
    // 不把稍后 HEAD/目录中可能属于其他写入者的 ETag 直接绑定到本次上传的摘要。
    if etag.is_none() && job.remote.as_ref().is_none_or(|r| r.etag.is_some()) {
      cancel.check()?;
      match self.remote_hash(&url, cancel).await {
        Ok((tag, hash)) if hash == local => etag = tag,
        Ok(_) => anyhow::bail!("上传后远端内容已变化，请重新同步"),
        Err(e) => {
          cancel.check()?;
          if self.gate.stopped().is_some() {
            return Err(e);
          }
          warn!("WebDav 上传后回读版本失败，下次重新校验: {e}");
        }
      }
    }
    Ok(FileResult::Verified { changed: true, etag, hash: local, size })
  }

  /// 校验用的 GET 直接复用为下载，最多请求一次。
  async fn pull_file(
    &self,
    job: &FileJob,
    cached: Option<FileHash>,
    cancel: &SyncCancel,
  ) -> anyhow::Result<FileResult> {
    let size = job.remote.as_ref().context("缺少远端文件信息")?.size;
    let local = local_hash(&job.path, size).await?;
    if let Some(hash) = local && cached == Some(hash) {
      return Ok(FileResult::Cached(hash));
    }
    cancel.check()?;
    let url = format!("{}/{}", self.base, job.key);
    let resp = self.send(self.req(Method::GET, &url)).await?;
    if resp.status() != StatusCode::OK {
      anyhow::bail!("下载失败: HTTP {}", resp.status());
    }
    let etag = response_etag(&resp);
    let bytes = resp.bytes().await?;
    if size.is_some_and(|s| s != bytes.len() as u64) {
      anyhow::bail!("远端文件长度已变化或下载不完整，请重新同步");
    }
    let hash = Sha256::digest(&bytes).into();
    let changed = local != Some(hash);
    if changed {
      cancel.check()?;
      write_atomic(&job.path, &bytes).context("本地写入失败")?;
    }
    Ok(FileResult::Verified { changed, etag, hash, size: bytes.len() as u64 })
  }

  /// DELETE 删除远端文件（完整覆盖语义：清除云端多出的文件）
  async fn delete_url(&self, url: &str) -> anyhow::Result<()> {
    let resp = self.send(self.req(Method::DELETE, url)).await?;
    let status = resp.status();
    if !status.is_success() {
      return Err(anyhow!("HTTP {status}"));
    }
    Ok(())
  }
}

/// 本地始终校验内容。即使时间戳和长度不变也能检测等长编辑。
async fn local_hash(path: &Path, size: Option<u64>) -> anyhow::Result<Option<FileHash>> {
  let path = path.to_owned();
  tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
    let mut file = match std::fs::File::open(path) {
      Ok(file) => file,
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
      Err(e) => return Err(e.into()),
    };
    let len = file.metadata()?.len();
    if size.is_some_and(|s| s != len) {
      return Ok(None);
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    Ok(Some(hash.finalize().into()))
  }).await?
}

struct FileJob {
  key: String,
  name: String,
  path: PathBuf,
  remote: Option<RemoteFile>,
  cover: bool,
}

impl FileJob {
  fn new(name: &str, path: PathBuf, remote: Option<&RemoteFile>, cover: bool) -> Self {
    Self {
      key: file_key(name, cover, remote.and_then(|f| f.part.as_deref())),
      name: name.into(),
      path,
      remote: remote.cloned(),
      cover,
    }
  }
}

enum FileResult {
  Cached(FileHash),
  Verified { changed: bool, etag: Option<String>, hash: FileHash, size: u64 },
}

#[derive(Clone, Copy)]
enum Direction {
  Push,
  Pull,
}

/// 本机摘要优先。清单只为本机缺失的版本补充摘要，校验通过后再存入本机。
struct SyncHashes {
  local: HashCache,
  cloud: HashManifest,
  outgoing: Option<HashManifest>,
  published: Option<FileHash>,
}

impl SyncHashes {
  async fn prepare(
    client: &DavClient,
    direction: Direction,
    jobs: &[FileJob],
    manifest_file: Option<&RemoteFile>,
    cancel: &SyncCancel,
    report: &mut SyncReport,
  ) -> anyhow::Result<Self> {
    let local = HashCache::load(client);
    let mut hashes = Self {
      published: manifest_file.and_then(|r| local.lookup(MANIFEST_NAME, r)),
      local,
      cloud: HashManifest::default(),
      outgoing: matches!(direction, Direction::Push).then(HashManifest::default),
    };
    let Some(file) = manifest_file else { return Ok(hashes) };
    // 空设备拉取必须下载正文，已有完整本机缓存的拉取也可省去清单请求。
    // 推送若碰到旧设备写的清单或上次 PUT 缺少 ETag，先比较摘要，避免反复上传同一份清单。
    let check_published = matches!(direction, Direction::Push) && hashes.published.is_none();
    let useful = check_published || jobs.iter().any(|job| {
      job.remote.as_ref().is_some_and(|r| {
        r.etag.is_some() && r.size.is_some() && hashes.local.lookup(&job.key, r).is_none()
          && job.path.metadata().is_ok_and(|m| m.is_file() && Some(m.len()) == r.size)
      })
    });
    if useful {
      cancel.check()?;
      match HashManifest::fetch(client, file, cancel).await {
        Ok((cloud, etag, digest)) => {
          hashes.cloud = cloud;
          hashes.published = Some(digest);
          hashes.local.record(MANIFEST_NAME, etag, digest);
        }
        Err(e) => {
          cancel.check()?;
          warn!("WebDav 云端哈希清单不可用，改为逐文件校验: {e}");
          report.cache_warnings.push("云端哈希清单不可用，未命中本机缓存的文件需逐个校验".into());
          hashes.published = None;
        }
      }
    }
    Ok(hashes)
  }

  /// 第二个返回值表示摘要来自云端清单，仅在实际跳过传输时计入命中。
  fn lookup(&self, job: &FileJob) -> (Option<FileHash>, bool) {
    let Some(remote) = &job.remote else { return (None, false) };
    if let Some(hash) = self.local.lookup(&job.key, remote) {
      return (Some(hash), false);
    }
    let hash = self.cloud.lookup(&job.key, remote);
    (hash, hash.is_some())
  }

  fn record(&mut self, key: &str, size: Option<u64>, etag: Option<String>, hash: FileHash) {
    if let Some(outgoing) = &mut self.outgoing {
      outgoing.insert(key, size, etag.as_deref(), hash);
    }
    self.local.record(key, etag, hash);
  }

  /// 只在推送全部成功后发布本轮实际校验过的文件。删除的文件自然退出清单。
  async fn publish(&mut self, client: &DavClient, existed: bool) -> anyhow::Result<()> {
    let Some(outgoing) = self.outgoing.take() else { return Ok(()) };
    if outgoing.is_empty() && !existed {
      return Ok(());
    }
    let bytes = outgoing.encode()?;
    let digest: FileHash = Sha256::digest(&bytes).into();
    if self.published != Some(digest) {
      let tag = client.upload(&format!("{}/{MANIFEST_NAME}", client.base), bytes).await?;
      self.local.record(MANIFEST_NAME, tag, digest);
    }
    Ok(())
  }
}

/// 限制并发文件数，避免大书库一次性加载全部文件或发出大量请求。
/// 仅调度端更新缓存和 UI，取消时先等已发出的请求结束，再保存已验证的结果。
async fn transfer_files(
  client: &Arc<DavClient>,
  direction: Direction,
  jobs: Vec<FileJob>,
  manifest_file: Option<&RemoteFile>,
  cancel: &SyncCancel,
  report: &mut SyncReport,
  emit: &mut (impl FnMut(&str, String) + Send),
) -> anyhow::Result<SyncHashes> {
  const MAX_IN_FLIGHT: usize = 4;
  let mut hashes = SyncHashes::prepare(client, direction, &jobs, manifest_file, cancel, report).await?;
  let mut tasks = tokio::task::JoinSet::new();
  let mut jobs = jobs.into_iter();
  loop {
    let limit = if client.gate.limited() { 1 } else { MAX_IN_FLIGHT };
    while tasks.len() < limit && !cancel.is_cancelled() && client.gate.stopped().is_none() {
      let Some(job) = jobs.next() else { break };
      let (cached, from_cloud) = hashes.lookup(&job);
      let client = Arc::clone(client);
      let cancel = cancel.clone();
      tasks.spawn(async move {
        let result = match direction {
          Direction::Push => client.push_file(&job, cached, &cancel).await,
          Direction::Pull => client.pull_file(&job, cached, &cancel).await,
        };
        (job, from_cloud, result)
      });
    }
    let Some(completed) = tasks.join_next().await else { break };
    let (job, from_cloud, result) = completed.inspect_err(|_| hashes.local.checkpoint(true, report))?;
    let label = if job.cover { "封面 " } else { "" };
    let changed = match result {
      Ok(FileResult::Cached(hash)) => {
        report.cache_hits += 1;
        report.manifest_hits += usize::from(from_cloud);
        if let Some(remote) = &job.remote {
          hashes.record(&job.key, remote.size, remote.etag.clone(), hash);
        }
        false
      }
      Ok(FileResult::Verified { changed, etag, hash, size }) => {
        hashes.record(&job.key, Some(size), etag, hash);
        changed
      }
      Err(e) => {
        if cancel.is_cancelled() || client.gate.stopped().is_some() {
          continue;
        }
        report.failed += 1;
        let msg = format!("{label}{}: {e:#}", job.name);
        warn!("WebDav 同步失败: {msg}");
        report.errors.push(msg);
        emit("file", format!("同步失败 {label}{}", job.name));
        continue;
      }
    };
    hashes.local.checkpoint(false, report);
    let action = match (changed, direction) {
      (false, _) => {
        if !job.cover {
          report.skipped += 1;
        }
        "跳过（已一致）"
      }
      (true, Direction::Push) => {
        report.uploaded += 1;
        "上传 "
      }
      (true, Direction::Pull) => {
        report.downloaded += 1;
        "下载 "
      }
    };
    emit("file", format!("{action}{label}{}", job.name));
  }
  hashes.local.checkpoint(true, report);
  cancel.check()?;
  note_server_status(client, report);
  Ok(hashes)
}

fn note_server_status(client: &DavClient, report: &mut SyncReport) {
  report.retries = client.gate.retries();
  if let Some(reason) = client.gate.stopped() {
    report.paused = true;
    report.failed = report.failed.max(1);
    if !report.errors.iter().any(|e| e.contains(reason)) {
      report.errors.insert(0, reason.into());
    }
    warn!("WebDav {reason}");
  }
}

/// 目录已存在的常见响应（服务器实现不一）
fn is_dir_exists_status(status: StatusCode) -> bool {
  matches!(
    status,
    StatusCode::METHOD_NOT_ALLOWED
      | StatusCode::MOVED_PERMANENTLY
      | StatusCode::FOUND
      | StatusCode::CONFLICT
      | StatusCode::FORBIDDEN
  )
}

/// 构造 WebDav 扩展方法（MKCOL/PROPFIND）
fn dav_method(name: &str) -> anyhow::Result<Method> {
  Ok(Method::from_bytes(name.as_bytes())?)
}

/// URL 路径段编码（保留 unreserved 字符 - _ . ~，书库文件名为 ASCII）
fn encode_seg(s: &str) -> String {
  const SEG: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
  percent_encoding::utf8_percent_encode(s, SEG).to_string()
}

/// 读取 PROPFIND 的文件名、可选长度和强 ETag。服务器可使用任意命名空间前缀。
/// 目录结果会参与删除决策，遇到不完整的列表不能把已读部分当作完整书库。
fn parse_propfind(xml: &str, format: EtagFormat) -> anyhow::Result<Listing> {
  use quick_xml::events::Event;

  #[derive(Default)]
  struct Entry {
    href: Option<String>,
    directory: bool,
    has_success: bool,
    has_failure: bool,
    file: RemoteFile,
  }

  let mut reader = quick_xml::Reader::from_str(xml);
  let mut listing = Listing::new(format == EtagFormat::Jianguoyun);
  let mut entry = None;
  let mut complete = false;
  loop {
    match reader.read_event()? {
      Event::Start(e) if e.local_name().as_ref() == b"response" => {
        anyhow::ensure!(entry.is_none(), "WebDAV 目录响应存在嵌套条目");
        listing.count += 1;
        listing.check_count()?;
        entry = Some(Entry::default());
      }
      Event::Empty(e) if e.local_name().as_ref() == b"response" => {
        anyhow::bail!("WebDAV 目录包含空条目，已停止同步");
      }
      Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"collection" => {
        if let Some(ref mut item) = entry {
          item.directory = true;
        }
      }
      Event::Start(e) => {
        let Some(ref mut item) = entry else { continue };
        match e.local_name().as_ref() {
          b"href" if item.href.is_none() => {
            let text = reader.read_text(e.name())?;
            item.href = Some(quick_xml::escape::unescape(text.decode()?.trim())?.into_owned());
          }
          b"getcontentlength" => {
            item.file.size = reader.read_text(e.name())?.decode()?.trim().parse().ok();
          }
          b"getetag" => {
            let text = reader.read_text(e.name())?;
            item.file.etag = format.parse(&quick_xml::escape::unescape(&text.decode()?)?);
          }
          b"status" => {
            let text = reader.read_text(e.name())?;
            let code = text.decode()?.split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok())
              .context("WebDAV 目录条目状态无效")?;
            if (200..300).contains(&code) {
              item.has_success = true;
            } else if code == 404 {
              // 可选属性（例如 getetag）可以不存在，但不能整条资源都失败。
              item.has_failure = true;
            } else {
              anyhow::bail!("WebDAV 目录有不可读的条目（HTTP {code}），已停止同步");
            }
          }
          _ => {}
        }
      }
      Event::End(e) if e.local_name().as_ref() == b"response" => {
        let item = entry.take().context("WebDav 目录响应格式错误")?;
        anyhow::ensure!(!item.has_failure || item.has_success, "WebDAV 目录条目已失效，请重新同步");
        let href = item.href.context("WebDav 目录条目缺少 href")?;
        anyhow::ensure!(!href.is_empty(), "WebDAV 目录条目路径为空");
        let raw = href.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        if raw.is_empty() {
          continue;
        }
        let name = percent_encoding::percent_decode_str(raw).decode_utf8()?.into_owned();
        if name.ends_with(['.', ' ']) || name.contains(['/', '\\', ':', '\0']) {
          anyhow::bail!("WebDav 目录包含无效的文件名");
        }
        if item.directory || href.ends_with('/') {
          listing.dirs.insert(name);
        } else {
          anyhow::ensure!(listing.files.insert(name.clone(), item.file).is_none(),
            "WebDAV 目录包含重复文件 {name}，已停止同步");
        }
      }
      Event::End(e) if e.local_name().as_ref() == b"multistatus" => complete = true,
      Event::Empty(e) if e.local_name().as_ref() == b"multistatus" => complete = true,
      Event::Eof => break,
      _ => {}
    }
  }
  if !complete || entry.is_some() {
    anyhow::bail!("WebDav 目录响应不完整");
  }
  Ok(listing)
}

/// 测试连接：创建远程目录（含书库名子目录）并列取内容
pub async fn test_connection(cfg: &WebDavConfig, name: &str) -> anyhow::Result<()> {
  let client = DavClient::new(cfg, name, &SyncCancel::new())?;
  let (files, _) = client.list_library(true).await?;
  info!("WebDav 连接成功，远端 {name}/ 现有 {} 个条目", files.len());
  Ok(())
}

/// 提取 EPUB 书名与作者（下载入库登记用；解析失败回退文件名）
fn epub_title_author(path: &Path) -> (String, String) {
  let fallback = path
    .file_stem()
    .map(|s| s.to_string_lossy().into_owned())
    .unwrap_or_default();
  match rbook::Epub::open(path.to_string_lossy().as_ref()) {
    Ok(epub) => {
      let title = epub
        .metadata()
        .title()
        .map(|t| t.value().trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| fallback.clone());
      let author = epub
        .metadata()
        .creators()
        .next()
        .map(|c| c.value().trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_default();
      (title, author)
    }
    Err(_) => (fallback, String::new()),
  }
}

/// 快照可能不存在，也可能漏掉用户直接放入目录的 EPUB。仅补登记缺少的文件。
fn register_missing(
  conn: &Connection, ctx: &LibrarySyncCtx<'_>, remote_files: &HashSet<String>, cancel: &SyncCancel,
) -> anyhow::Result<usize> {
  let tx = conn.unchecked_transaction()?;
  let known = tx.prepare(
    "SELECT library_file FROM books WHERE library_id = ?1 AND library_file IS NOT NULL",
  )?.query_map([ctx.library_id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
  let mut missing: Vec<_> = remote_files.difference(&known).collect();
  missing.sort_unstable();
  for name in &missing {
    cancel.check()?;
    register_downloaded_epub(&tx, ctx.library_id, name, &ctx.library_dir.join(name), ctx.default_tags)
      .with_context(|| format!("{name} 登记失败"))?;
  }
  tx.commit()?;
  Ok(missing.len())
}

fn register_downloaded_epub(
  conn: &Connection,
  library_id: &str,
  library_file: &str,
  path: &Path,
  default_tags: &[String],
) -> anyhow::Result<()> {
  let (title, author) = epub_title_author(path);
  let title = crate::utils::to_simplified(&title);
  let author = crate::utils::to_simplified(&author);
  let mut tags: Vec<String> = default_tags
    .iter()
    .map(|t| t.trim().to_string())
    .filter(|t| !t.is_empty())
    .collect();
  if !tags.iter().any(|tag| tag == "推理小说") {
    tags.push("推理小说".to_string());
  }
  let book_id = crate::db::insert_book(conn, &title, &author, &crate::utils::join_tags(&tags), "", "[]")?;
  crate::db::set_book_library(conn, book_id, library_id)?;
  crate::db::update_book_enrichment(conn, book_id, None, None, None, None, Some(library_file), Some("[]"))?;
  info!("远端书籍已登记: {title} ({library_file})");
  Ok(())
}

/// 打开本地数据库执行一段纯同步操作（rusqlite Connection 不可跨 await，故分阶段短暂持有）
fn with_local_db<T>(f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
  let db_path = crate::config::AppConfig::load().database_file();
  let conn =
    crate::db::open_db(&db_path.to_string_lossy()).map_err(|e| anyhow!("数据库打开失败: {e}"))?;
  f(&conn)
}

/// 校验目录可写：写入并删除一个 1 字节测试文件
///
/// Android 上书库目录位于公共存储但未授予「所有文件访问」时，
/// 读目录可能成功而写文件失败（EPUB/封面逐个下载失败但数据库正常——
/// 数据库走应用私有 cache 目录）。下载前预检可立即给出可操作的错误。
fn ensure_dir_writable(dir: &Path) -> anyhow::Result<()> {
  tempfile::Builder::new().prefix(".mna-write-").tempfile_in(dir).and_then(|mut file| {
    file.write_all(b"x")?;
    file.close()
  }).map_err(|e| {
    anyhow!(
      "书库目录不可写: {}（{e}）\n请在系统设置中授予「所有文件访问」权限，或将书库目录设为应用私有目录",
      dir.display()
    )
  })?;
  Ok(())
}

/// 列取本地书库目录中的 EPUB 文件（名称升序）
fn collect_local_epubs(dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
  let mut out = Vec::new();
  for entry in std::fs::read_dir(dir)
    .with_context(|| format!("读取书库目录失败: {}", dir.display()))?
  {
    let entry = entry?;
    let p = entry.path();
    let is_epub = p
      .extension()
      .and_then(|e| e.to_str())
      .map(|e| e.eq_ignore_ascii_case("epub"))
      .unwrap_or(false);
    if !is_epub {
      continue;
    }
    anyhow::ensure!(entry.file_type()?.is_file(), "书库存在链接或非常规 EPUB：{}", p.display());
    let name = entry.file_name().into_string().map_err(|_| anyhow!("书库文件名不是有效的 UTF-8"))?;
    out.push((name, p));
  }
  out.sort_by(|a, b| a.0.cmp(&b.0));
  Ok(out)
}

/// 列取本地封面缓存目录中的文件（跳过 .nomedia 等点文件）
fn collect_local_covers(dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
  let mut out = Vec::new();
  let entries = std::fs::read_dir(dir).with_context(|| format!("读取本地封面目录失败: {}", dir.display()))?;
  for entry in entries {
    let entry = entry?;
    let p = entry.path();
    let name = entry.file_name().into_string().map_err(|_| anyhow!("封面文件名不是有效的 UTF-8"))?;
    if !is_cover_name(&name) {
      continue;
    }
    let ty = entry.file_type()?;
    if ty.is_dir() {
      continue;
    }
    anyhow::ensure!(ty.is_file(), "封面目录存在链接或非常规文件：{}", p.display());
    out.push((name, p));
  }
  out.sort_by(|a, b| a.0.cmp(&b.0));
  Ok(out)
}

/// 汇总推送用本地封面：书库 covers 目录 + 旧版独立 covers_path 配置（同名取其一）
///
/// 桌面端若配置了 covers_path，store_cover 写入的是该目录而非书库 covers 目录；
/// 只推送书库 covers 会让这部分封面永远无法到达云端，移动端重定位随之失败。
fn collect_push_covers(library_covers: &Path, alt_covers: Option<&Path>) -> anyhow::Result<Vec<(String, PathBuf)>> {
  let mut merged: HashMap<String, PathBuf> = HashMap::new();
  for (name, path) in collect_local_covers(library_covers)? {
    merged.entry(name).or_insert(path);
  }
  if let Some(dir) = alt_covers.filter(|d| *d != library_covers) {
    for (name, path) in collect_local_covers(dir)? {
      merged.entry(name).or_insert(path);
    }
  }
  let mut out: Vec<(String, PathBuf)> = merged.into_iter().collect();
  out.sort_by(|a, b| a.0.cmp(&b.0));
  Ok(out)
}

/// 同步到云端：本地书库完整覆盖云端
///
/// ① EPUB：同名且 SHA-256 一致才跳过，其余覆盖上传；云端多出的 → 删除
/// ② covers：同上（忽略点文件）
/// ③ 数据库：上传只包含当前书库和文件清单的一致性快照
/// 单文件失败仅计入 report.errors，不中断整体同步；
/// 每个文件处理完检查取消令牌，进度经 progress 回调实时上报。
pub async fn push_library(
  cfg: &WebDavConfig,
  ctx: &LibrarySyncCtx<'_>,
  cancel: &SyncCancel,
  progress: impl Fn(SyncProgress) + Send + Sync,
) -> anyhow::Result<SyncReport> {
  cancel.check()?;
  let client = Arc::new(DavClient::new(cfg, ctx.name, cancel)?);
  let (remote_root, remote_covers) = client.list_library(true).await?;
  let mut report = SyncReport::default();

  // ---------- ① EPUB：本地 → 云端 ----------
  let local_files = collect_local_epubs(ctx.library_dir)?;
  report.total = local_files.len();
  let local_names: HashSet<String> = local_files.iter().map(|(n, _)| n.clone()).collect();

  // 进度：EPUB + covers + 数据库快照
  let covers_dir = &ctx.covers_dir;
  std::fs::create_dir_all(covers_dir).context("无法访问本地封面目录")?;
  crate::config::ensure_nomedia(covers_dir);
  // 旧版 covers_path 独立配置目录中的封面一并推送（与主封面目录求并集）
  let alt_covers = crate::config::AppConfig::load().covers_path;
  let mut local_covers = collect_push_covers(covers_dir, alt_covers.as_deref())?;
  let mut local_cover_names: HashSet<String> =
    local_covers.iter().map(|(n, _)| n.clone()).collect();
  let snapshot = snapshot::prepare(ctx.library_id, &local_names, &mut local_cover_names)?;
  local_covers.retain(|(name, _)| local_cover_names.contains(name));
  let extra_books = remote_root.keys().filter(|n|
    n.to_ascii_lowercase().ends_with(".epub") && !local_names.contains(*n)).count();
  let extra_covers = remote_covers.keys().filter(|n|
    is_cover_name(n) && !local_cover_names.contains(*n)).count();
  let total = (local_files.len() + local_covers.len() + extra_books + extra_covers + 1) as i64;
  let mut current: i64 = 0;
  let mut emit = |_stage: &str, message: String| {
    current += 1;
    progress(SyncProgress {
      phase: "webdav-push".into(),
      current,
      total,
      message,
    });
  };

  let (mut jobs, book_parts) = remote_root.plan_push(&local_files, false)?;
  let (covers, cover_parts) = remote_covers.plan_push(&local_covers, true)?;
  client.create_parts(&book_parts, false).await?;
  client.create_parts(&cover_parts, true).await?;
  jobs.extend(covers);
  let mut hashes = transfer_files(
    &client, Direction::Push, jobs, remote_root.get(MANIFEST_NAME), cancel, &mut report, &mut emit,
  ).await?;
  if report.failed > 0 {
    // 已传输成功的文件保留，校验失败时不再删除其他文件或覆盖数据库。
    if report.paused {
      return Ok(report);
    }
    let msg = "有文件未完成同步，已跳过清理和数据库覆盖，请重试";
    warn!("{msg}");
    report.errors.push(msg.into());
    return Ok(report);
  }

  // 云端多出的 EPUB → 删除（本地已不存在的书不应继续留在云端）
  for (name, file) in &remote_root.files {
    if !name.to_lowercase().ends_with(".epub") || local_names.contains(name) {
      continue;
    }
    cancel.check()?;
    let url = format!("{}/{}", client.base, file_key(name, false, file.part.as_deref()));
    if client.gate.stopped().is_some() {
      break;
    }
    match client.delete_url(&url).await {
      Ok(()) => {
        report.deleted += 1;
        emit("epub", format!("删除云端多余 {name}"));
      }
      Err(e) => {
        report.failed += 1;
        warn!("WebDav 推送删除失败: {name}: {e}");
        report.errors.push(format!("{name}: 远端删除失败 {e}"));
        emit("epub", format!("删除失败 {name}"));
      }
    }
  }

  // ---------- ② covers：本地 → 云端 ----------
  for (name, file) in &remote_covers.files {
    if !is_cover_name(name) || local_cover_names.contains(name) {
      continue;
    }
    cancel.check()?;
    let url = format!("{}/{}", client.base, file_key(name, true, file.part.as_deref()));
    if client.gate.stopped().is_some() {
      break;
    }
    match client.delete_url(&url).await {
      Ok(()) => {
        report.deleted += 1;
        emit("covers", format!("删除云端多余封面 {name}"));
      }
      Err(e) => {
        report.failed += 1;
        warn!("WebDav 推送删除失败: {COVERS_DIR}/{name}: {e}");
        report.errors.push(format!("{COVERS_DIR}/{name}: 远端删除失败 {e}"));
        emit("covers", format!("删除失败封面 {name}"));
      }
    }
  }

  note_server_status(&client, &mut report);
  if report.failed > 0 {
    return Ok(report);
  }

  // ---------- ③ 数据库快照：整份覆盖上传 ----------
  cancel.check()?;
  emit("db", "上传数据库快照…".into());
  match client.upload(&format!("{}/{}", client.base, DB_FILE_NAME), snapshot).await {
    Ok(_) => report.uploaded += 1,
    Err(e) => {
      report.failed += 1;
      warn!("WebDav 推送失败: {DB_FILE_NAME}: 上传失败 {e}");
      report.errors.push(format!("{DB_FILE_NAME}: 上传失败 {e}"));
    }
  }

  if report.failed == 0 {
    cancel.check()?;
    if let Err(e) = hashes.publish(&client, remote_root.contains_key(MANIFEST_NAME)).await {
      warn!("WebDav 云端哈希清单更新失败: {e}");
      report.cache_warnings.push("云端哈希清单更新失败，新设备可能需要逐文件校验".into());
    }
    hashes.local.checkpoint(true, &mut report);
  }

  if report.failed > 0 {
    note_server_status(&client, &mut report);
  }
  report.retries = client.gate.retries();
  info!(
    "WebDav 推送完成 [{}]: 共 {} 本，上传 {} 删除 {} 跳过 {} 失败 {}，缓存命中 {}（云端 {}）",
    ctx.name, report.total, report.uploaded, report.deleted, report.skipped, report.failed,
    report.cache_hits, report.manifest_hits
  );
  Ok(report)
}

/// 从云端同步：云端完整覆盖本地
///
/// 先核对云端快照与目录，再执行文件传输及书库替换。
/// ① covers：云端 → 本地（缺失或内容不同才写入）
/// ② EPUB：云端 → 本地（缺失或内容不同才写入）；本地多出的 → 删除
/// ③ 数据库：云端快照按目标书库整库覆盖（含短评/来源）；云端无快照时
///    降级为按 EPUB 文件登记骨架行（幂等，不覆盖已有数据）
/// ④ 重算封面引用计数并清扫无主封面文件
/// 每个文件处理完检查取消令牌，进度经 progress 回调实时上报。
pub async fn pull_library(
  cfg: &WebDavConfig,
  ctx: &LibrarySyncCtx<'_>,
  cancel: &SyncCancel,
  progress: impl Fn(SyncProgress) + Send + Sync,
) -> anyhow::Result<SyncReport> {
  cancel.check()?;
  let client = Arc::new(DavClient::new(cfg, ctx.name, cancel)?);
  let (remote_root, remote_covers) = client.list_library(false).await?;
  if (remote_root.partitioned() || remote_covers.partitioned()) && !remote_root.contains_key(DB_FILE_NAME) {
    anyhow::bail!("云端分目录书库缺少数据库快照，可能尚未完成推送，请先从完整书库继续推送");
  }
  if !remote_root.keys().any(|n| n == DB_FILE_NAME || n.to_lowercase().ends_with(".epub")) {
    return Err(anyhow!(
      "云端书库目录为空（请先在其他设备执行「同步到云端」，或检查书库名/远程目录是否一致）"
    ));
  }
  let remote_files: HashSet<String> = remote_root
    .keys()
    .filter(|n| n.to_lowercase().ends_with(".epub"))
    .cloned()
    .collect();

  let mut report = SyncReport { total: remote_files.len(), ..SyncReport::default() };
  let covers_dir = &ctx.covers_dir;
  std::fs::create_dir_all(covers_dir).context("无法访问本地封面目录")?;
  crate::config::ensure_nomedia(covers_dir);

  // 下载前预检目标目录可写（EPUB 写书库目录、封面写封面目录；
  // Android 公共存储未授权时逐文件写入必然失败）
  ensure_dir_writable(ctx.library_dir)?;
  ensure_dir_writable(covers_dir)?;

  // 进度：云端 EPUB + covers + 数据库覆盖
  let local_files = collect_local_epubs(ctx.library_dir)?;
  remote_root.check_names(&local_files, false)?;
  remote_covers.check_names(&collect_local_covers(covers_dir)?, true)?;
  let extra_books = local_files.iter().filter(|(n, _)| !remote_files.contains(n)).count();
  let cover_count = remote_covers.keys().filter(|name| is_cover_name(name)).count();
  let total = (remote_files.len() + cover_count + extra_books + 1) as i64;
  let snapshot = if let Some(file) = remote_root.get(DB_FILE_NAME) {
    progress(SyncProgress {
      phase: "webdav-pull".into(), current: 0, total, message: "核对云端数据库与文件清单…".into(),
    });
    cancel.check()?;
    match client.fetch_snapshot(file, &remote_files, &remote_covers).await {
      Ok(verified) => {
        report.downloaded += 1;
        Some(verified)
      }
      Err(e) => {
        cancel.check()?;
        let msg = format!("{DB_FILE_NAME}: 云端快照核对失败，未覆盖本地书籍：{e:#}");
        warn!("{msg}");
        report.failed += 1;
        report.errors.push(msg);
        note_server_status(&client, &mut report);
        return Ok(report);
      }
    }
  } else {
    None
  };
  let mut current: i64 = 0;
  let mut emit = |_stage: &str, message: String| {
    current += 1;
    progress(SyncProgress {
      phase: "webdav-pull".into(),
      current,
      total,
      message,
    });
  };

  // ---------- ① 封面、② EPUB：云端 → 本地 ----------
  let mut jobs = Vec::with_capacity(remote_files.len() + remote_covers.len());
  for (name, remote) in &remote_covers.files {
    if is_cover_name(name) {
      jobs.push(FileJob::new(name, covers_dir.join(name), Some(remote), true));
    }
  }
  for name in &remote_files {
    jobs.push(FileJob::new(name, ctx.library_dir.join(name), remote_root.get(name), false));
  }
  transfer_files(
    &client, Direction::Pull, jobs, remote_root.get(MANIFEST_NAME), cancel, &mut report, &mut emit,
  ).await?;
  if report.failed > 0 {
    // 已传输成功的文件保留，校验失败时不再删除其他文件或覆盖数据库。
    if report.paused {
      return Ok(report);
    }
    let msg = "有文件未完成同步，已跳过清理和数据库覆盖，请重试";
    warn!("{msg}");
    report.errors.push(msg.into());
    return Ok(report);
  }
  // ---------- ③ 数据库：云端快照整库覆盖（作用域限定目标书库） ----------
  cancel.check()?;
  emit("db", "更新本地书架…".into());
  cancel.check()?;
  if let Some(snapshot) = snapshot {
    match snapshot.apply(ctx, &remote_files) {
      Ok(stats) => {
        report.books_imported = stats.inserted;
        report.books_updated = stats.updated;
        report.books_deleted = stats.deleted;
      }
      Err(e) => {
        let msg = format!("{DB_FILE_NAME}: 云端数据覆盖失败: {e}");
        warn!("{msg}");
        report.failed += 1;
        report.errors.push(msg);
      }
    }
  }
  note_server_status(&client, &mut report);
  cancel.check()?;
  // 清单或快照访问受限时不执行本地删除，不用骨架数据覆盖已有书库。
  if report.failed > 0 {
    return Ok(report);
  }
  if report.books_imported + report.books_updated < remote_files.len() {
    match with_local_db(|conn| register_missing(conn, ctx, &remote_files, cancel)) {
      Ok(n) => report.books_imported += n,
      Err(e) => {
        cancel.check()?;
        report.failed += 1;
        report.errors.push(format!("补登记书籍失败，已跳过本地清理：{e:#}"));
        return Ok(report);
      }
    }
  }
  for (name, path) in &local_files {
    if remote_files.contains(name) {
      continue;
    }
    cancel.check()?;
    match std::fs::remove_file(path) {
      Ok(()) => {
        report.deleted += 1;
        emit("epub", format!("删除本地多余 {name}"));
      }
      Err(e) => {
        report.failed += 1;
        warn!("WebDav 拉取删除失败: {name}: {e}");
        report.errors.push(format!(
          "{name}: 本地删除失败 {e}（文件可能正被阅读器占用）"
        ));
        emit("epub", format!("删除失败 {name}"));
      }
    }
  }

  // ---------- ④ 重算封面引用 + 清扫无主封面文件 ----------
  match with_local_db(|conn| {
    crate::db::seed_cover_refs(conn)?;
    Ok(crate::db::cleanup_unreferenced_covers(conn, covers_dir))
  }) {
    Ok(n) if n > 0 => info!("已清扫无主封面文件 {n} 个"),
    Ok(_) => {}
    Err(e) => warn!("封面清扫失败: {e}"),
  }

  info!(
    "WebDav 拉取完成 [{}]: 共 {} 本，下载 {} 删除 {} 跳过 {}，入库 {} 覆盖 {} 移除 {}，失败 {}，缓存命中 {}（云端 {}）",
    ctx.name,
    report.total,
    report.downloaded,
    report.deleted,
    report.skipped,
    report.books_imported,
    report.books_updated,
    report.books_deleted,
    report.failed,
    report.cache_hits,
    report.manifest_hits
  );
  Ok(report)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn checkpoints_first_record_batches_and_retries_failed_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hashes.json");
    let mut cache = HashCache { path: Some(path.clone()), ..Default::default() };
    let mut report = SyncReport::default();
    let saved = || serde_json::from_slice::<HashMap<String, (String, FileHash)>>(
      &std::fs::read(&path).unwrap()
    ).unwrap();
    cache.record("book", Some("tag".into()), [1; 32]);
    cache.checkpoint(false, &mut report);
    assert_eq!(saved().len(), 1);
    cache.record("book", Some("tag".into()), [1; 32]);
    assert_eq!(cache.pending, 0);
    for i in 0..15 {
      cache.record(&format!("cover{i}"), Some("tag".into()), [i; 32]);
    }
    cache.last_save = Some(std::time::Instant::now());
    cache.checkpoint(false, &mut report);
    assert_eq!(saved().len(), 1);
    cache.record("other", Some("tag".into()), [2; 32]);
    cache.checkpoint(false, &mut report);
    assert_eq!(saved().len(), 17);
    cache.path = None;
    cache.record("book", None, [0; 32]);
    cache.checkpoint(true, &mut report);
    assert_eq!(report.cache_warnings.len(), 1);
    cache.path = Some(path.clone());
    cache.checkpoint(true, &mut report);
    assert!(!saved().contains_key("book"));
    assert!(report.cache_warnings.is_empty());
  }

  #[test]
  fn test_parse_propfind() {
    // 典型 Apache/Nginx DAV 响应（D: 前缀 + 无前缀混合）
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/mystery-novel-agent/</D:href>
    <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/mystery-novel-agent/test%20book.epub</D:href>
    <D:propstat><D:prop><D:getcontentlength>12345</D:getcontentlength></D:prop></D:propstat>
  </D:response>
  <response>
    <href>/dav/mystery-novel-agent/a.epub</href>
    <propstat><prop><getcontentlength>99</getcontentlength></prop></propstat>
  </response>
</D:multistatus>"#;
    let map = parse_propfind(xml, EtagFormat::Standard).unwrap();
    assert_eq!(map["test book.epub"].size, Some(12345));
    assert_eq!(map["a.epub"].size, Some(99));
    assert_eq!(map.len(), 2, "目录条目不进入文件表");
  }

  #[test]
  fn propfind_handles_unknown_size_and_rejects_unusable_etags() {
    let xml = r#"<D:multistatus xmlns:D="DAV:">
      <D:response><D:href>/x/a.epub</D:href><D:getetag>W/"abc"</D:getetag></D:response>
      <D:response><D:href>/x/b.epub</D:href><D:getcontentlength>0</D:getcontentlength>
        <D:getetag>&quot;opaque&amp;1&quot;</D:getetag></D:response>
    </D:multistatus>"#;
    let map = parse_propfind(xml, EtagFormat::Standard).unwrap();
    assert_eq!(map["a.epub"].size, None);
    assert_eq!(map["a.epub"].etag, None);
    assert_eq!(map["b.epub"].size, Some(0));
    assert_eq!(map["b.epub"].etag.as_deref(), Some("\"opaque&1\""));
    assert_eq!(EtagFormat::Standard.parse("unquoted"), None);
    assert_eq!(EtagFormat::Standard.parse("\"\""), None);
    assert!(parse_propfind(&xml.replace("</D:multistatus>", ""), EtagFormat::Standard).is_err());
    assert!(parse_propfind(&xml.replace("a.epub", "..%2Fa.epub"), EtagFormat::Standard).is_err());
  }

  #[test]
  fn jianguoyun_bare_etags_match_quoted_http_and_propfind_versions() {
    let format = |url| EtagFormat::for_url(&reqwest::Url::parse(url).unwrap());
    let jianguoyun = format("https://dav.jianguoyun.com/dav/books/");
    let bare = "0123456789_A-cDeFgHijK";
    let quoted = format!("\"{bare}\"");
    assert_eq!(jianguoyun, EtagFormat::Jianguoyun);
    assert_eq!(jianguoyun.parse(bare), Some(quoted.clone()));
    assert_eq!(jianguoyun.parse(&quoted), Some(quoted.clone()));
    for bad in ["", "short", "0123456789_A-cDeFgHij!", "0123456789 A-cDeFgHijK", "W/\"weak\"", "*"] {
      assert_eq!(jianguoyun.parse(bad), None, "{bad}");
    }
    for url in [
      "https://dav.jianguoyun.com.example.org/dav/",
      "https://dav.jianguoyun.com@other.example.org/dav/",
      "http://dav.jianguoyun.com/dav/",
      "https://dav.jianguoyun.com:8443/dav/",
      "https://dav.example.com/",
    ] {
      assert_eq!(format(url).parse(bare), None);
      assert_eq!(format(url).parse(&quoted), Some(quoted.clone()));
    }

    let xml = format!(
      "<multistatus><response><href>/a.epub</href><getetag>{bare}</getetag></response></multistatus>"
    );
    let files = parse_propfind(&xml, jianguoyun).unwrap();
    let file = &files["a.epub"];
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cache.json");
    let mut cache = HashCache { path: Some(path.clone()), ..HashCache::default() };
    let hash = Sha256::digest(b"first").into();
    cache.record("a.epub", jianguoyun.parse(&quoted), hash);
    cache.save().unwrap();
    cache.entries = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(cache.lookup("a.epub", file), Some(hash));
    assert_eq!(cache.lookup("covers/a.epub", file), None);
    let changed = parse_propfind(&xml.replace(bare, "0123456789_A-cDeFgHijL"), jianguoyun).unwrap();
    assert_eq!(cache.lookup("a.epub", &changed["a.epub"]), None);
    assert_eq!(cache.lookup("a.epub", &parse_propfind(&xml, EtagFormat::Standard).unwrap()["a.epub"]), None);
  }

  #[test]
  fn test_encode_seg() {
    assert_eq!(
      encode_seg("[a-b] 作者-c.epub"),
      "%5Ba-b%5D%20%E4%BD%9C%E8%80%85-c.epub"
    );
  }

  #[test]
  fn test_dav_base_with_library_name() {
    let cfg = WebDavConfig {
      enabled: true,
      url: "https://dav.example.com/dav/".into(),
      username: "u".into(),
      password: "p".into(),
      remote_dir: " reading ".into(),
    };
    let client = DavClient::new(&cfg, "my_lib", &SyncCancel::new()).unwrap();
    assert_eq!(client.base, "https://dav.example.com/dav/reading/my_lib");
  }

  #[test]
  fn test_ensure_ctx_validates() {
    let mut lib = crate::config::LibraryConfig {
      id: "default".into(),
      name: "my-lib".into(),
      title: "默认书库".into(),
      path: std::env::temp_dir(),
      theme: Default::default(),
      default_tags: vec![],
      webdav: WebDavConfig {
        enabled: true,
        url: "https://dav.example.com".into(),
        username: String::new(),
        password: String::new(),
        remote_dir: String::new(),
      },
    };
    // 书库名含连字符 → 非法（仅大小写字母/数字/下划线）
    assert!(ensure_ctx(&lib, std::env::temp_dir()).is_err());
    lib.name = "default".into();
    assert!(ensure_ctx(&lib, std::env::temp_dir()).is_ok());
    // 未启用 → 拒绝
    lib.webdav.enabled = false;
    assert!(ensure_ctx(&lib, std::env::temp_dir()).is_err());
  }
}
