use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dialoguer::{Confirm, Input, MultiSelect, Select};
use thiserror::Error;
use tracing::{info, warn};

use crate::agent;
use crate::db;
use crate::spider::{self, ClaspBookMeta, ClaspBookSuggestion};
use crate::utils;

mod manifest;
use manifest::{fix_opf, opf_needs_fix};
mod edit;
pub use edit::{edit_book, library_copy, sync_book_copy};
mod delete;
pub use delete::delete_library_book;
mod series;
pub use series::repair_library_series;
use series::set_epub_series;

/// 自定义错误枚举
#[derive(Error, Debug)]
pub enum IngestionError {
  #[error("IO 错误: {0}")]
  IoError(#[from] std::io::Error),

  #[error("网络错误: {0}")]
  NetworkError(String),

  #[error("HTML 解析错误: {0}")]
  ParseError(String),

  #[error("EPUB 处理错误: {0}")]
  EpubError(String),

  #[error("数据库错误: {0}")]
  DbError(#[from] rusqlite::Error),

  #[error("用户取消了操作")]
  UserAbort,

  #[error("任务已取消")]
  Cancelled,

  #[error("{0}")]
  Other(String),
}

// ------------------------------------------------------------------ //
//  长任务取消 / 进度（GUI 实时渲染与打断）
// ------------------------------------------------------------------ //

/// 长任务取消令牌：GUI 侧持有并跨线程置位，
/// prepare_import 在各阶段检查并可用 select! 打断进行中的网络调用
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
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

  /// 校验：已取消时返回错误
  pub fn check(&self) -> Result<(), IngestionError> {
    if self.is_cancelled() {
      Err(IngestionError::Cancelled)
    } else {
      Ok(())
    }
  }

  /// 等待取消信号（供 tokio::select! 打断长网络调用）
  pub async fn wait_cancelled(&self) {
    while !self.is_cancelled() {
      tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    }
  }
}

/// 长任务进度（GUI 通过 task-progress 事件实时渲染）
#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskProgress {
  /// 阶段：analyze / detail / fusion / cover / comments / copy
  pub phase: String,
  pub current: i64,
  pub total: i64,
  pub message: String,
}

impl From<reqwest::Error> for IngestionError {
  fn from(e: reqwest::Error) -> Self {
    IngestionError::NetworkError(e.to_string())
  }
}

// ------------------------------------------------------------------ //
//  导入选项与搜索选择结果
// ------------------------------------------------------------------ //

/// 导入选项
#[derive(Debug, Clone, Copy, Default)]
pub struct IngestOptions {
  /// 合并本模式：直达多选
  pub merged: bool,
  /// 批量模式：唯一结果自动静默处理（跳过选择与编辑确认）
  pub batch: bool,
}

/// 搜索选择结果
struct Selected {
  suggestions: Vec<ClaspBookSuggestion>,
  /// 唯一结果自动选中（批量模式下静默处理）
  auto: bool,
}

// ------------------------------------------------------------------ //
//  公共入口
// ------------------------------------------------------------------ //

/// 解析 OPF 内相对 href 到 zip 内路径
fn resolve_href(opf_dir: &str, href: &str) -> String {
  let combined = if href.starts_with('/') {
    href.trim_start_matches('/').to_string()
  } else {
    format!("{opf_dir}{href}")
  };
  let mut parts: Vec<&str> = Vec::new();
  for seg in combined.split('/') {
    match seg {
      ".." => {
        parts.pop();
      }
      "." | "" => {}
      s => parts.push(s),
    }
  }
  parts.join("/")
}

/// 检查 EPUB 是否需要修复（zip 重复条目 / OPF manifest 重复 href），需要则重建
///
/// 优先走 `ZipArchive`（对 data-descriptor 条目支持完善）；
/// 仅当 `ZipArchive` 因重复条目无法打开时，回退到手动解析中央目录重建。
pub fn sanitize_epub_if_needed(path: &Path) -> Result<Option<PathBuf>, IngestionError> {
  use std::io::Read as _;
  let file = std::fs::File::open(path).map_err(|e| {
    IngestionError::IoError(std::io::Error::new(
      e.kind(),
      format!("打开 EPUB 失败: {e}"),
    ))
  })?;
  match zip::ZipArchive::new(std::io::BufReader::new(file)) {
    Ok(mut arch) => {
      // 正常打开：检查 OPF manifest（重复 href + 引用不存在文件的 href）
      let mut valid_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
      let mut opf_contents: Vec<(String, String)> = Vec::new();
      for i in 0..arch.len() {
        let mut fe = arch
          .by_index(i)
          .map_err(|e| IngestionError::EpubError(format!("EPUB 解析失败: {e}")))?;
        if !fe.is_dir() {
          valid_paths.insert(fe.name().to_string());
        }
        if fe.name().to_lowercase().ends_with(".opf") {
          let mut content = String::new();
          fe.read_to_string(&mut content)
            .map_err(|e| IngestionError::EpubError(format!("EPUB 解析失败: {e}")))?;
          opf_contents.push((fe.name().to_string(), content));
        }
      }
      let opf_dir_for = |name: &str| match name.rfind('/') {
        Some(pos) => name[..=pos].to_string(),
        None => String::new(),
      };
      let needs_fix = opf_contents
        .iter()
        .any(|(name, content)| opf_needs_fix(content, &valid_paths, &opf_dir_for(name)));
      if !needs_fix {
        return Ok(None);
      }
      let tmp = temp_sanitize_path()?;
      rebuild_from_archive(&mut arch, &tmp)?;
      info!("EPUB OPF 存在问题，已重建: {}", tmp.display());
      Ok(Some(tmp.keep().map_err(|e| e.error)?))
    }
    Err(e) => {
      let msg = e.to_string();
      if msg.contains("Duplicate filename") {
        // zip 严格模式拒绝重复条目：手动解析中央目录重建（跳过重复项）
        let tmp = rebuild_via_central_directory(path)?;
        info!("EPUB 含重复条目，已通过中央目录重建: {}", tmp.display());
        Ok(Some(tmp))
      } else {
        Err(IngestionError::EpubError(format!(
          "EPUB 解析失败（zip 结构损坏，无法自动修复）: {e}"
        )))
      }
    }
  }
}

fn temp_sanitize_path() -> std::io::Result<tempfile::TempPath> {
  // 批量处理时同一秒内可能修复多本。失败自动回收，只把完整副本交给后续导入。
  Ok(tempfile::Builder::new().prefix("mna-sanitize-").suffix(".epub")
    .tempfile_in(crate::config::temp_dir())?.into_temp_path())
}

/// 从已打开的 ZipArchive 重建 EPUB：跳过目录条目、修复 OPF（去重 + 移除无效引用）、验证结果
fn rebuild_from_archive(
  arch: &mut zip::ZipArchive<std::io::BufReader<std::fs::File>>,
  tmp: &Path,
) -> Result<(), IngestionError> {
  use std::io::{Read as _, Write as _};

  // 收集有效文件路径（供 OPF href 解析校验）
  let mut valid_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
  for i in 0..arch.len() {
    let entry = arch.by_index(i).map_err(|e| IngestionError::EpubError(format!("EPUB 解析失败: {e}")))?;
    if !entry.is_dir() {
      valid_paths.insert(entry.name().to_string());
    }
  }

  let out_file = std::fs::File::create(tmp).map_err(|e| {
    IngestionError::IoError(std::io::Error::new(
      e.kind(),
      format!("创建修复文件失败: {e}"),
    ))
  })?;
  let mut out = zip::ZipWriter::new(out_file);
  out.set_raw_comment(arch.comment().into())
    .map_err(|e| IngestionError::EpubError(format!("复制 ZIP 注释失败: {e}")))?;
  for i in 0..arch.len() {
    let mut entry = arch.by_index(i).map_err(|e| IngestionError::EpubError(format!("EPUB 解析失败: {e}")))?;
    let name = entry.name().to_string();
    if name.is_empty() || entry.is_dir() {
      continue;
    }
    // 只改 OPF。避免整本重新解压、压缩，其他条目的时间戳和压缩数据原样保留。
    if !name.to_ascii_lowercase().ends_with(".opf") {
      out.raw_copy_file(entry)
        .map_err(|e| IngestionError::EpubError(format!("复制条目 {name} 失败: {e}")))?;
      continue;
    }
    let mut content = String::new();
    entry.read_to_string(&mut content)
      .map_err(|e| IngestionError::EpubError(format!("读取条目 {name} 失败: {e}")))?;
    let opf_dir = name.rfind('/').map_or("", |pos| &name[..=pos]);
    let fixed = fix_opf(&content, &valid_paths, opf_dir);
    out
      .start_file(name, entry.options())
      .map_err(|e| IngestionError::EpubError(format!("重建 zip 失败: {e}")))?;
    out.write_all(fixed.as_bytes())?;
  }
  out
    .finish()
    .map_err(|e| IngestionError::EpubError(format!("重建 zip 失败: {e}")))?;
  rbook::Epub::open(tmp.to_string_lossy().as_ref())
    .map_err(|e| IngestionError::EpubError(format!("EPUB 修复后仍无法解析: {e}")))?;
  Ok(())
}

/// 手动解析 zip 中央目录并重建（zip 严格模式因重复条目拒绝打开时的兜底）
///
/// 解压仅支持 Stored / Deflated（EPUB 实际使用的全部方式）；跳过重复与目录条目。
fn rebuild_via_central_directory(path: &Path) -> Result<PathBuf, IngestionError> {
  use std::io::{Read as _, Write as _};

  let mut raw = Vec::new();
  std::fs::File::open(path)
    .and_then(|mut f| f.read_to_end(&mut raw))
    .map_err(|e| IngestionError::IoError(e))?;
  let len = raw.len();

  // 定位 EOCD（从尾部向前扫描）
  let eocd = len.checked_sub(22).and_then(|last| {
    (len.saturating_sub(66_000)..=last).rev().find(|&p| {
      u32_at(&raw, p) == 0x0605_4b50 && u16_at(&raw, p + 20) as usize == len - p - 22
    })
  });
  let Some(eocd) = eocd else {
    return Err(IngestionError::EpubError("EPUB 解析失败: 未找到 zip 中央目录".into()));
  };
  let count = u16_at(&raw, eocd + 10) as usize;
  let cd_ofs = u32_at(&raw, eocd + 16) as usize;

  // 解析中央目录条目（首个同名条目胜出）
  struct CdEntry {
    name: String,
    method: u16,
    csize: u64,
    lho: u64,
  }
  let mut entries: Vec<CdEntry> = Vec::new();
  let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
  let mut p = cd_ofs;
  for _ in 0..count {
    if p.saturating_add(46) > len || u32_at(&raw, p) != 0x0201_4b50 {
      return Err(IngestionError::EpubError("EPUB 解析失败: 中央目录损坏".into()));
    }
    let method = u16_at(&raw, p + 10);
    let csize = u32_at(&raw, p + 20) as u64;
    let nlen = u16_at(&raw, p + 28) as usize;
    let elen = u16_at(&raw, p + 30) as usize;
    let clen = u16_at(&raw, p + 32) as usize;
    let lho = u32_at(&raw, p + 42) as u64;
    if p.saturating_add(46 + nlen + elen + clen) > len {
      return Err(IngestionError::EpubError("EPUB 解析失败: 中央目录越界".into()));
    }
    let name = String::from_utf8_lossy(&raw[p + 46..p + 46 + nlen]).into_owned();
    p += 46 + nlen + elen + clen;
    if name.is_empty() || name.ends_with('/') || !seen.insert(name.clone()) {
      continue; // 目录条目 / 重复条目跳过
    }
    entries.push(CdEntry { name, method, csize, lho });
  }
  if entries.is_empty() {
    return Err(IngestionError::EpubError("EPUB 解析失败: 无有效条目".into()));
  }

  // 有效文件路径集（供 OPF href 解析校验）
  let valid_paths: std::collections::HashSet<String> =
    entries.iter().map(|e| e.name.clone()).collect();

  // 重建
  let tmp = temp_sanitize_path()?;
  let out_file = std::fs::File::create(&tmp).map_err(|e| {
    IngestionError::IoError(std::io::Error::new(
      e.kind(),
      format!("创建修复文件失败: {e}"),
    ))
  })?;
  let mut out = zip::ZipWriter::new(out_file);
  for e in &entries {
    if e.method != 0 && e.method != 8 {
      return Err(IngestionError::EpubError(format!(
        "EPUB 修复失败: 条目 {} 使用了不支持的压缩方式 ({})",
        e.name, e.method
      )));
    }
    let lho = e.lho as usize;
    if lho.saturating_add(30) > len || u32_at(&raw, lho) != 0x0403_4b50 {
      return Err(IngestionError::EpubError("EPUB 解析失败: 本地文件头损坏".into()));
    }
    let nlen = u16_at(&raw, lho + 26) as usize;
    let elen = u16_at(&raw, lho + 28) as usize;
    let data_start = lho.saturating_add(30 + nlen + elen);
    if data_start.saturating_add(e.csize as usize) > len {
      return Err(IngestionError::EpubError("EPUB 解析失败: 条目数据越界".into()));
    }
    let comp = &raw[data_start..data_start + e.csize as usize];
    let mut bytes: Vec<u8> = match e.method {
      0 => comp.to_vec(),
      8 => {
        let mut decoder = flate2::read::DeflateDecoder::new(comp);
        let mut v = Vec::new();
        decoder
          .read_to_end(&mut v)
          .map_err(|err| IngestionError::EpubError(format!("条目 {} 解压失败: {err}", e.name)))?;
        v
      }
      _ => unreachable!(),
    };

    if name_is_opf(&e.name) {
      let content = String::from_utf8_lossy(&bytes).into_owned();
      let opf_dir = match e.name.rfind('/') {
        Some(pos) => &e.name[..=pos],
        None => "",
      };
      bytes = fix_opf(&content, &valid_paths, opf_dir).into_bytes();
    }

    let method = if e.method == 0 {
      zip::CompressionMethod::Stored
    } else {
      zip::CompressionMethod::Deflated
    };
    out
      .start_file(e.name.clone(), zip::write::SimpleFileOptions::default().compression_method(method))
      .map_err(|err| IngestionError::EpubError(format!("重建 zip 失败: {err}")))?;
    out
      .write_all(&bytes)
      .map_err(|err| IngestionError::EpubError(format!("写入条目失败: {err}")))?;
  }
  out
    .finish()
    .map_err(|err| IngestionError::EpubError(format!("重建 zip 失败: {err}")))?;

  rbook::Epub::open(tmp.to_string_lossy().as_ref())
    .map_err(|err| IngestionError::EpubError(format!("EPUB 修复后仍无法解析: {err}")))?;
  Ok(tmp.keep().map_err(|e| e.error)?)
}

fn u32_at(raw: &[u8], pos: usize) -> u32 {
  u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]])
}

fn u16_at(raw: &[u8], pos: usize) -> u16 {
  u16::from_le_bytes([raw[pos], raw[pos + 1]])
}

fn name_is_opf(name: &str) -> bool {
  name.to_lowercase().ends_with(".opf")
}

/// 主入口：接收 EPUB 路径，完成元数据增强 + 简介融合 + 书库入库/// 主入口：接收 EPUB 路径，完成元数据增强 + 简介融合 + 书库入库
///
/// - `opts.merged = true` 时直达合并本多选模式
/// - `opts.batch = true` 时唯一结果自动静默处理（多结果仍走交互）
/// - 原始 EPUB 保持不动：先复制入书库，元数据（标题/作者/标签/简介/系列/封面）只写入书库副本
pub async fn ingest_book(
  epub_path: PathBuf,
  conn: &rusqlite::Connection,
  opts: IngestOptions,
) -> Result<(), IngestionError> {
  // 部分来源 EPUB 的 zip 含重复条目，自动重建为干净副本后处理（原始文件不动）
  let effective = match sanitize_epub_if_needed(&epub_path)? {
    Some(fixed) => fixed,
    None => epub_path.clone(),
  };

  // 阶段一：提取搜索关键词候选（EPUB 标题优先，文件名兜底）
  let mut candidates = Vec::new();
  if let Some(title) = extract_epub_title(&effective) {
    info!("从 EPUB 元数据提取标题: {title}");
    candidates.push(title);
  }
  let filename = utils::filename_stem(&epub_path);
  if !candidates.contains(&filename) {
    candidates.push(filename);
  }
  info!("搜索关键词候选: {:?}", candidates);

  let client = crate::config::AppConfig::load().http_client_builder()
    .timeout(std::time::Duration::from_secs(15))
    .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
    .build()?;

  // 阶段二：搜索 + 交互选择（单本 / 合并本）
  let selected = search_and_select(&client, &candidates, opts).await?;
  let mut meta = ClaspBookMeta::from_suggestions(&selected.suggestions);

  let covers_dir = crate::config::AppConfig::load()
    .covers_dir()
    .unwrap_or_else(|_| crate::config::temp_dir());
  let mut clasp_summaries: Vec<String> = Vec::new();
  let mut cover_urls: Vec<String> = Vec::new();
  let mut clasp_sources: Vec<PendingSource> = Vec::new();

  // 阶段三：逐 clasp 条目预爬（详情 + 主封面 + 版本封面 + 评论 + 系列 + 豆瓣链接）
  for clasp_id in &meta.clasp_ids {
    let ps = crawl_clasp_source(&client, clasp_id).await;
    if let Some(s) = ps.summary.clone() {
      clasp_summaries.push(s);
    }
    if let Some(c) = ps.cover_url.as_deref().filter(|c| !c.trim().is_empty()) {
      if !cover_urls.contains(&c.to_string()) {
        cover_urls.push(c.to_string());
      }
    }
    if let Some(u) = ps.douban_url.clone() {
      if !meta.douban_urls.contains(&u) {
        meta.douban_urls.push(u);
      }
    }
    clasp_sources.push(ps);
  }

  // 系列继承规则：所有条目系列信息一致才沿用（上下册同属一部作品的情况）
  if let Some((name, order)) = source_series(&clasp_sources) {
    meta.series_name = Some(name);
    meta.series_order = order;
  }

  // 书名规范化：繁体转简体；非中文标题由用户确认（批量模式也不例外）
  meta.title = normalize_title(&meta.title)?;

  // 确保包含当前书库的固定标签（默认"推理小说"）
  let default_tags = crate::config::AppConfig::load().default_tags();
  for t in &default_tags {
    if !meta.tags.contains(t) {
      meta.tags.push(t.clone());
    }
  }

  // 阶段四：手动填写豆瓣链接（豆瓣无搜索接口；留空跳过）
  println!("\n可手动补充豆瓣书籍页链接（短评/简介来源，留空跳过）：");
  let douban_input: String = Input::new()
    .with_prompt("豆瓣链接（空格/逗号分隔多条）")
    .allow_empty(true)
    .default(String::new())
    .interact_text()
    .map_err(io_abort)?;
  let mut douban_list: Vec<String> = Vec::new();
  for u in douban_input.split(|c: char| c == ' ' || c == ',' || c == '，' || c == '\t') {
    let u = u.trim();
    if u.is_empty() {
      continue;
    }
    if !u.contains("book.douban.com/subject/") {
      println!("  ⚠ 忽略无效豆瓣链接: {u}");
      continue;
    }
    if !douban_list.contains(&u.to_string()) {
      douban_list.push(u.to_string());
    }
  }
  for u in &meta.douban_urls {
    if !douban_list.contains(u) {
      douban_list.push(u.clone());
    }
  }
  meta.douban_urls = douban_list;

  // 阶段五：逐豆瓣链接预爬（页面元数据 + 简介 + 封面 + 短评）
  let mut douban_summaries: Vec<String> = Vec::new();
  let mut douban_sources: Vec<PendingSource> = Vec::new();
  for (i, url) in meta.douban_urls.iter().enumerate() {
    println!("  爬取豆瓣来源 {}/{}: {url}", i + 1, meta.douban_urls.len());
    let ps = crawl_douban_source(&client, url).await;
    if let Some(s) = ps.summary.clone() {
      douban_summaries.push(s);
    }
    douban_sources.push(ps);
  }

  // 阶段六：简介定稿（clasp 简介 → 豆瓣简介兜底；多条确认合并 / 取第一本）
  let desc_source = if clasp_summaries.is_empty() { &douban_summaries } else { &clasp_summaries };
  let description = if desc_source.is_empty() {
    String::new()
  } else if desc_source.len() == 1 {
    desc_source[0].clone()
  } else {
    let merge = if agent::resolve_config().is_some() {
      Confirm::new()
        .with_prompt("检测到多条简介，是否调用 LLM 合并？（否 = 取第一本）")
        .default(true)
        .interact()
        .map_err(io_abort)?
    } else {
      println!("  ⚠ 未配置 LLM，简介取第一本");
      false
    };
    let (text, llm_outcome, degraded) =
      pick_import_description(desc_source, merge, &CancelToken::new()).await
      .unwrap_or((String::new(), None, None));
    if let Some((model, usage)) = &llm_outcome {
      let _ = db::record_llm_usage(conn, model, usage.prompt_tokens, usage.completion_tokens, usage.total_tokens);
    }
    if let Some(reason) = &degraded {
      println!("  ⚠ {reason}");
    }
    text
  };

  // 阶段七：封面下载（OSS 伪装 → 豆瓣 og:image → EPUB 内嵌封面兜底）
  let cover_path: Option<PathBuf> = if !cover_urls.is_empty() || !meta.douban_urls.is_empty() {
    let key = meta
      .clasp_ids
      .first()
      .cloned()
      .unwrap_or_else(|| format!("cover-{}", unix_secs()));
    match download_cover_robust(&client, &cover_urls, &meta.douban_urls, &covers_dir, &key).await {
      Ok(p) => Some(p),
      Err(e) => {
        warn!("封面下载失败: {e}，尝试 EPUB 内嵌封面");
        save_epub_cover(&effective, &covers_dir, &key)
      }
    }
  } else {
    // 未匹配到书籍：默认采用 EPUB 内嵌封面
    save_epub_cover(&effective, &covers_dir, &format!("epub-{}", unix_secs()))
  };

  // 阶段六：用户编辑确认（书名/作者/标签/简介）
  // 批量模式下唯一结果自动选中 → 静默跳过编辑环节
  let (title, author, tags, description) = if selected.auto && opts.batch {
    println!("  批量模式：使用抓取的元数据直接入库");
    (
      meta.title.clone(),
      meta.author.clone(),
      meta.tags.clone(),
      description.clone(),
    )
  } else {
    interact_edit(&meta, &description)?
  };
  meta.title = title;
  meta.author = author;
  meta.tags = tags;

  // 阶段七：复制原始文件入书库（原文件保持不动，元数据只写入书库副本）
  let series_tuple = meta
    .series_name
    .as_ref()
    .map(|n| (n.as_str(), meta.series_order));
  let cfg = crate::config::AppConfig::load();
  let lib = cfg.require_library_path().map_err(|e| {
    IngestionError::Other(format!(
      "{e}（写入元数据需要书库，请先运行 library config set <PATH>）"
    ))
  })?;
  let library_file = crate::library::copy_with_metadata(
    &lib, &effective, &meta.author, &meta.title, series_tuple,
    |copy| Ok(write_epub(copy, &meta, &description, cover_path.as_deref())?),
  ).map_err(|e| IngestionError::Other(format!("复制入书库失败: {e}")))?;

  // 阶段九：入库（books + 增强元数据）
  let clasp_ids_json = serde_json::to_string(&meta.clasp_ids).unwrap_or_default();
  // 溯源记录原始路径（若经过 sanitize 重建，处理用的是临时副本）
  let file_path = epub_path.to_string_lossy().into_owned();
  let book_id = db::insert_book(
    conn,
    &meta.title,
    &meta.author,
    &utils::join_tags(&meta.tags),
    &file_path,
    &clasp_ids_json,
  )?;

  let cover_path_str = cover_path.as_ref().map(|p| p.to_string_lossy().into_owned());
  // 归属当前书库（多书库）
  if let Some(lib_id) = crate::config::AppConfig::load().current_library_id() {
    db::set_book_library(conn, book_id, lib_id)?;
  }
  db::update_book_enrichment(
    conn,
    book_id,
    Some(description.as_str()).filter(|s| !s.trim().is_empty()),
    cover_path_str.as_deref(),
    meta.series_name.as_deref(),
    meta.series_order,
    Some(library_file.as_str()),
    Some(clasp_ids_json.as_str()),
  )?;
  // 豆瓣链接入库（重抓短评 / 更换封面豆瓣兜底的数据源）
  let douban_json = serde_json::to_string(&meta.douban_urls).unwrap_or_default();
  db::set_book_match_urls(conn, book_id, None, &douban_json)?;
  // 书籍封面登记引用（计数归零才允许删除文件）
  if let Some(c) = &cover_path {
    db::cover_ref_add(conn, c.to_string_lossy().as_ref())?;
  }

  // 阶段十：来源项目与短评入库（短评带来源定位；来源封面在 insert_source 内登记引用）
  persist_sources(conn, book_id, &clasp_sources, &douban_sources)?;

  print_summary(&meta, book_id, &description, Some(library_file.as_str()));
  Ok(())
}

// ------------------------------------------------------------------ //
//  阶段一
// ------------------------------------------------------------------ //

/// 提取 EPUB 内嵌的书名与作者（字段缺失返回 None，解析失败返回 None）
fn extract_epub_meta(path: &Path) -> Option<(Option<String>, Option<String>)> {
  let epub = rbook::Epub::open(path.to_string_lossy().as_ref()).ok()?;
  let title = epub.metadata().title().and_then(|t| {
    let v = t.value().trim().to_string();
    (!v.is_empty()).then_some(v)
  });
  let author = epub
    .metadata()
    .creators()
    .next()
    .map(|c| c.value().trim().to_string())
    .filter(|v| !v.is_empty());
  Some((title, author))
}

/// 从 EPUB 元数据 `<dc:title>` 提取书名，失败则返回 None
fn extract_epub_title(path: &Path) -> Option<String> {
  extract_epub_meta(path).and_then(|(t, _)| t)
}

// ------------------------------------------------------------------ //
//  阶段二：搜索 + 交互选择
// ------------------------------------------------------------------ //

/// 搜索 claspclub API，返回书籍建议列表
async fn search_claspclub_api(
  client: &reqwest::Client,
  keyword: &str,
) -> Result<Vec<ClaspBookSuggestion>, IngestionError> {
  let encoded = percent_encoding::utf8_percent_encode(keyword, percent_encoding::NON_ALPHANUMERIC);
  let url = format!("https://claspclub.com/api/v1/search/suggestions?keyword={encoded}");
  info!("请求 API: {url}");

  let resp = client.get(&url).send().await?;
  if !resp.status().is_success() {
    return Err(IngestionError::NetworkError(format!("HTTP {}", resp.status())));
  }
  let body = resp.json::<spider::ClaspSuggestionResp>().await?;
  Ok(body.books)
}

/// 搜索 + 交互选择循环
///
/// - `opts.merged`：搜索有结果后直达多选模式（`--merged`）
/// - `opts.batch`：唯一结果自动选中，跳过确认（多结果仍走交互）
async fn search_and_select(
  client: &reqwest::Client,
  candidates: &[String],
  opts: IngestOptions,
) -> Result<Selected, IngestionError> {
  let mut merged_mode = opts.merged;

  // 依次尝试候选关键词，直到有结果或用完
  let mut items: Vec<ClaspBookSuggestion> = Vec::new();
  for kw in candidates {
    info!("尝试搜索: {kw}");
    items = search_claspclub_api(client, kw)
      .await
      .unwrap_or_else(|e| {
        warn!("claspclub API 搜索失败: {e}");
        Vec::new()
      });
    if !items.is_empty() {
      break;
    }
    warn!("用「{kw}」搜不到结果");
  }

  loop {
    if items.is_empty() {
      println!("\n未找到搜索结果。");
      let input = prompt_book_name()?;
      if input.trim().is_empty() {
        return Ok(Selected { suggestions: vec![manual_entry()?], auto: false });
      }
      items = search_claspclub_api(client, input.trim())
        .await
        .unwrap_or_default();
      continue;
    }

    // 合并模式：直达多选
    if merged_mode {
      match merged_multiselect(&items)? {
        Some(sel) => return Ok(sel),
        None => {
          merged_mode = false; // 未勾选任何条目，回退普通模式
          continue;
        }
      }
    }

    if items.len() == 1 {
      let i = &items[0];

      // 批量模式：唯一结果自动选中，省略所有确认
      if opts.batch {
        println!("  自动匹配唯一结果: 《{}》- {}", i.title, i.author_name);
        return Ok(Selected { suggestions: vec![i.clone()], auto: true });
      }

      println!("\n找到唯一结果：");
      println!("  书名: {}", i.title);
      println!("  作者: {}", i.author_name);
      println!("  标签: {}", utils::join_tags(&i.tags));
      let ok = Confirm::new()
        .with_prompt("确认选择此书？")
        .default(true)
        .interact()
        .map_err(io_abort)?;
      if ok {
        return Ok(Selected { suggestions: vec![i.clone()], auto: false });
      }
      let input = prompt_book_name()?;
      if input.trim().is_empty() {
        return Ok(Selected { suggestions: vec![manual_entry()?], auto: false });
      }
      items = search_claspclub_api(client, input.trim())
        .await
        .unwrap_or_default();
      continue;
    }

    // 多条结果
    let mut choices: Vec<String> = items
      .iter()
      .map(|i| format!("《{}》- {}", i.title, i.author_name))
      .collect();
    choices.push("手动输入书名".into());
    choices.push("这是合并本，多选匹配条目".into());
    choices.push("取消".into());

    let sel = Select::new()
      .with_prompt("请选择正确的书籍")
      .items(&choices)
      .default(0)
      .interact()
      .map_err(io_abort)?;

    if sel < items.len() {
      return Ok(Selected { suggestions: vec![items[sel].clone()], auto: false });
    }

    match sel - items.len() {
      0 => {
        // 手动输入书名
        let input = prompt_book_name()?;
        if input.trim().is_empty() {
          return Ok(Selected { suggestions: vec![manual_entry()?], auto: false });
        }
        items = search_claspclub_api(client, input.trim())
          .await
          .unwrap_or_default();
      }
      1 => {
        // 合并本多选
        match merged_multiselect(&items)? {
          Some(sel) => return Ok(sel),
          None => continue, // 空选择回到菜单
        }
      }
      _ => return Err(IngestionError::UserAbort), // 取消
    }
  }
}

/// 合并本多选：勾选若干条目
/// 返回 None 表示未勾选任何条目
fn merged_multiselect(
  items: &[ClaspBookSuggestion],
) -> Result<Option<Selected>, IngestionError> {
  let prompts: Vec<String> = items
    .iter()
    .map(|i| format!("《{}》- {}", i.title, i.author_name))
    .collect();
  println!("\n勾选包含在此合并本中的条目（空格勾选，回车确认）：");
  let picks = MultiSelect::new()
    .items(&prompts)
    .interact()
    .map_err(io_abort)?;

  if picks.is_empty() {
    return Ok(None);
  }
  Ok(Some(Selected {
    suggestions: picks.into_iter().map(|i| items[i].clone()).collect(),
    auto: false,
  }))
}

/// 提示用户输入书名以重新搜索（留空则进入手动录入）
fn prompt_book_name() -> Result<String, IngestionError> {
  Input::new()
    .with_prompt("输入书名以重新搜索（留空则手动录入）")
    .allow_empty(true)
    .default(String::new())
    .interact_text()
    .map_err(io_abort)
}

/// 手动录入书名和作者（无 clasp 元数据）
fn manual_entry() -> Result<ClaspBookSuggestion, IngestionError> {
  println!("\n进入手动录入模式：");
  let title: String = Input::new()
    .with_prompt("书名")
    .allow_empty(false)
    .interact_text()
    .map_err(io_abort)?;
  let author: String = Input::new()
    .with_prompt("作者（可留空）")
    .allow_empty(true)
    .default(String::new())
    .interact_text()
    .map_err(io_abort)?;
  Ok(ClaspBookSuggestion {
    title,
    author_name: author,
    id: String::new(),
    tags: vec![],
    cover_url: None,
    summary: None,
    douban_url: None,
  })
}

// ------------------------------------------------------------------ //
//  阶段五：封面下载
// ------------------------------------------------------------------ //

/// 当前 Unix 时间戳（秒；时钟异常时回退 0）
fn unix_secs() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or(0)
}

/// 提取 EPUB 内嵌封面字节与扩展名（无内嵌封面或解析失败返回 None）
///
/// 对应 EPUB manifest 中的 cover-image 条目（rbook 已解析好），MIME 子类型转扩展名。
pub fn extract_epub_cover_bytes(path: &Path) -> Option<(Vec<u8>, String)> {
  let epub = rbook::Epub::open(path.to_string_lossy().as_ref()).ok()?;
  let entry = epub.manifest().cover_image()?;
  let bytes = entry.read_bytes().ok()?;
  if bytes.is_empty() {
    return None;
  }
  let kind = entry.kind();
  let ext = match kind.subtype() {
    "jpeg" => "jpg",
    "" => "jpg",
    other => other,
  };
  Some((bytes, ext.to_string()))
}

/// 提取 EPUB 内嵌封面并保存到封面缓存目录（无匹配书籍 / 下载失败时的默认封面来源）
///
/// 内容去重；保存失败返回 None（降级为无封面，不阻断导入）。
pub fn save_epub_cover(path: &Path, dir: &Path, _key: &str) -> Option<PathBuf> {
  let (bytes, ext) = extract_epub_cover_bytes(path)?;
  match save_cover_dedup(dir, &bytes, &ext) {
    Ok(dest) => {
      info!("采用 EPUB 内嵌封面: {}", dest.display());
      Some(dest)
    }
    Err(e) => {
      warn!("EPUB 内嵌封面保存失败: {e}");
      None
    }
  }
}

/// 生成豆瓣请求用的随机 bid cookie（规避部分反爬）
fn douban_bid() -> String {
  const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
  let seed = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.subsec_nanos() as usize)
    .unwrap_or(12345)
    | 1;
  let mut x = seed;
  (0..11)
    .map(|_| {
      x = x.wrapping_mul(1103515245).wrapping_add(12345);
      CHARS[(x >> 16) % CHARS.len()] as char
    })
    .collect()
}

/// 封面下载：先尝试 claspclub 阿里云 OSS（带 Referer 伪装），失败则回退豆瓣页面解析 og:image
async fn download_cover_robust(
  client: &reqwest::Client,
  oss_urls: &[String],
  douban_urls: &[String],
  dir: &Path,
  _key: &str,
) -> anyhow::Result<PathBuf> {
  // 1. OSS 直链：伪装为 claspclub 站内请求（阿里云 OSS 常按 Referer 防盗链）
  for url in oss_urls {
    let resp = client
      .get(url)
      .header("Referer", "https://claspclub.com/")
      .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
      .send()
      .await;
    match resp {
      Ok(r) if r.status().is_success() => match r.bytes().await {
        Ok(bytes) if bytes.len() > 1024 => {
          let ext = if url.to_lowercase().contains(".png") { "png" } else { "jpg" };
          let path = save_cover_dedup(dir, &bytes, ext)?;
          info!("封面已保存（OSS，内容去重）: {}", path.display());
          return Ok(path);
        }
        _ => warn!("OSS 封面响应异常: {url}"),
      },
      Ok(r) => warn!("OSS 封面 HTTP {}: {url}", r.status()),
      Err(e) => warn!("OSS 封面请求失败: {e}"),
    }
  }

  // 2. 豆瓣兜底：从书籍页解析 og:image 后下载
  for page in douban_urls {
    let img = match fetch_douban_cover(client, page).await {
      Ok(Some(u)) => u,
      _ => continue,
    };
    let resp = client
      .get(&img)
      .header("Referer", "https://book.douban.com/")
      .header("Cookie", format!("bid={}", douban_bid()))
      .send()
      .await;
    if let Ok(r) = resp {
      if r.status().is_success() {
        if let Ok(bytes) = r.bytes().await {
          if bytes.len() > 1024 {
            let ext = if img.contains(".png") { "png" } else { "jpg" };
            let path = save_cover_dedup(dir, &bytes, ext)?;
            info!("封面已保存（豆瓣，内容去重）: {}", path.display());
            return Ok(path);
          }
        }
      }
    }
    warn!("豆瓣封面下载失败: {img}");
  }

  anyhow::bail!("所有封面来源均失败（OSS + 豆瓣）")
}

/// 从豆瓣书籍页 HTML 中解析 og:image 封面地址
async fn fetch_douban_cover(
  client: &reqwest::Client,
  page_url: &str,
) -> anyhow::Result<Option<String>> {
  let resp = client
    .get(page_url)
    .header(
      "User-Agent",
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
    )
    .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
    .header("Cookie", format!("bid={}", douban_bid()))
    .send()
    .await?;
  if !resp.status().is_success() {
    anyhow::bail!("豆瓣页面 HTTP {}", resp.status());
  }
  let html = resp.text().await?;

  // 对应豆瓣书籍页: <meta property="og:image" content="https://img...doubanio.com/...jpg" />
  // 兜底: <div id="mainpic"> 内的 img src
  if let Ok(re) = regex::Regex::new(r#"<meta[^>]+property="og:image"[^>]+content="([^"]+)""#) {
    if let Some(c) = re.captures(&html) {
      return Ok(Some(c[1].to_string()));
    }
  }
  if let Ok(re) = regex::Regex::new(r#"<meta[^>]+content="([^"]+)"[^>]+property="og:image""#) {
    if let Some(c) = re.captures(&html) {
      return Ok(Some(c[1].to_string()));
    }
  }
  if let Ok(re) = regex::Regex::new(r#"<div id="mainpic"[^>]*>.*?<img[^>]*src="([^"]+)""#) {
    if let Some(c) = re.captures(&html) {
      return Ok(Some(c[1].to_string()));
    }
  }
  Ok(None)
}

// ------------------------------------------------------------------ //
//  书名规范化
// ------------------------------------------------------------------ //

/// 书名规范化：繁体自动转简体；非中文标题由用户确认（批量模式也不例外）
fn normalize_title(title: &str) -> Result<String, IngestionError> {
  use character_converter::traditional_to_simplified;

  if utils::count_han(title) > 0 {
    let simplified = traditional_to_simplified(title).into_owned();
    if simplified != title {
      info!("书名已转为简体: {simplified}");
    }
    Ok(simplified)
  } else {
    let t: String = Input::new()
      .with_prompt("书名不是中文，请确认或修改")
      .allow_empty(true)
      .default(title.to_string())
      .interact_text()
      .map_err(io_abort)?;
    Ok(if t.trim().is_empty() { title.to_string() } else { t })
  }
}

// ------------------------------------------------------------------ //
//  阶段六
// ------------------------------------------------------------------ //

/// 打印抓取到的元数据，逐项询问用户修改（书名/作者/标签/简介）
fn interact_edit(
  meta: &ClaspBookMeta,
  description: &str,
) -> Result<(String, String, Vec<String>, String), IngestionError> {
  println!("\n抓取到以下元数据：");
  println!("  书名: {}", meta.title);
  println!("  作者: {}", meta.author);
  println!("  标签: {}", utils::join_tags(&meta.tags));
  if let Some(name) = &meta.series_name {
    match meta.series_order {
      Some(o) => println!("  系列: {name} #{o}"),
      None => println!("  系列: {name}"),
    }
  }
  if !description.is_empty() {
    let preview: String = description.chars().take(80).collect();
    println!("  简介: {preview}...");
  }
  println!("\n请确认或修改（直接回车保留原值）：");

  let title: String = Input::new()
    .with_prompt("书名")
    .allow_empty(true)
    .default(meta.title.clone())
    .interact_text()
    .map_err(io_abort)?;

  let author: String = Input::new()
    .with_prompt("作者")
    .allow_empty(true)
    .default(meta.author.clone())
    .interact_text()
    .map_err(io_abort)?;

  let tags_str: String = Input::new()
    .with_prompt("标签（英文逗号分隔）")
    .allow_empty(true)
    .default(utils::join_tags(&meta.tags))
    .interact_text()
    .map_err(io_abort)?;

  let tags = if tags_str.trim().is_empty() {
    Vec::new()
  } else {
    utils::split_tags(&tags_str)
  };

  let desc_input: String = Input::new()
    .with_prompt("简介（回车保留；输入 - 清空；或输入新内容）")
    .allow_empty(true)
    .default(String::new())
    .interact_text()
    .map_err(io_abort)?;

  let description = if desc_input.trim() == "-" {
    String::new()
  } else if desc_input.trim().is_empty() {
    description.to_string()
  } else {
    desc_input
  };

  Ok((title, author, tags, description))
}

// ------------------------------------------------------------------ //
//  阶段七：EPUB 写入
// ------------------------------------------------------------------ //

/// 写入书库副本的标题、作者、标签、简介、系列及封面。缺少卷号时只写系列名。
pub fn write_epub_metadata(
  path: &Path,
  title: &str,
  author: &str,
  tags: &[String],
  description: Option<&str>,
  series: Option<(&str, Option<i64>)>,
  cover: Option<&Path>,
) -> Result<(), String> {
  let before = path.symlink_metadata().map_err(|e| e.to_string())?;
  if !before.is_file() {
    return Err("仅支持写入书库普通文件".into());
  }
  let modified = before.modified().map_err(|e| e.to_string())?;
  let mut epub =
    rbook::Epub::open(path.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;

  set_epub_series(&mut epub, series);
  let mut editor = epub
    .edit()
    .clear_meta("dc:title")
    .title(title)
    .clear_meta("dc:creator")
    .author(author)
    .clear_meta("dc:subject")
    .clear_meta("dc:description");

  if let Some(d) = description {
    if !d.trim().is_empty() {
      editor = editor.description(d);
    }
  }

  if let Some(c) = cover {
    let ext = c.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
    // 使用独特的 href，避免与 EPUB 内已有封面文件名冲突
    editor = editor.cover_image((format!("mystery-agent-cover.{ext}"), c.to_path_buf()));
  }

  for tag in tags {
    editor = editor.tag(tag);
  }

  let editor = editor.modified_now();

  let bytes = editor
    .write()
    .compression(9)
    .to_vec()
    .map_err(|e| e.to_string())?;

  // 在同一文件系统完整写入并验证后再替换，磁盘写满也不会截断旧副本。
  drop(epub);
  let dir = path.parent().ok_or_else(|| "书库副本路径无效".to_string())?;
  let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
  std::io::Write::write_all(&mut tmp, &bytes).map_err(|e| e.to_string())?;
  tmp.as_file().sync_all().map_err(|e| e.to_string())?;
  rbook::Epub::open(tmp.path()).map_err(|e| format!("EPUB 写入校验失败: {e}"))?;
  let now = path.symlink_metadata().map_err(|e| e.to_string())?;
  if !now.is_file() || now.len() != before.len() || now.modified().ok() != Some(modified) {
    return Err("写入期间书库文件已变化，已停止替换".into());
  }
  tmp.persist(path).map_err(|e| e.to_string())?;
  Ok(())
}

/// 将元数据写入书库副本（目标为副本，原文件不受影响，无需确认与备份）
fn write_epub(
  path: &Path,
  meta: &ClaspBookMeta,
  description: &str,
  cover: Option<&Path>,
) -> Result<(), IngestionError> {
  if !path.exists() {
    return Err(IngestionError::IoError(std::io::Error::new(
      std::io::ErrorKind::NotFound,
      format!("EPUB 文件不存在: {}", path.display()),
    )));
  }

  let series = meta
    .series_name
    .as_ref()
    .map(|n| (n.as_str(), meta.series_order));

  write_epub_metadata(
    path,
    &meta.title,
    &meta.author,
    &meta.tags,
    Some(description).filter(|s| !s.trim().is_empty()),
    series,
    cover,
  )
  .map_err(IngestionError::EpubError)?;
  info!("EPUB 元数据写入成功");
  Ok(())
}

// ------------------------------------------------------------------ //
//  阶段十：豆瓣短评
// ------------------------------------------------------------------ //

async fn fetch_douban(
  client: &reqwest::Client,
  url: &str,
) -> Result<Vec<spider::Comment>, IngestionError> {
  info!("抓取豆瓣短评: {url}");
  let resp = client.get(url).send().await?;
  if !resp.status().is_success() {
    return Err(IngestionError::NetworkError(format!("HTTP {}", resp.status())));
  }
  let html = resp.text().await?;
  let raw = spider::parse_douban_comments(&html);
  if raw.is_empty() && spider::parse_douban_discussions(&html, false).is_err() {
    return Err(IngestionError::ParseError("无法识别豆瓣短评页，可能遇到访问限制".into()));
  }
  Ok(spider::filter_comments(raw))
}

// ------------------------------------------------------------------ //
//  输出
// ------------------------------------------------------------------ //

fn print_summary(meta: &ClaspBookMeta, book_id: i64, description: &str, library_file: Option<&str>) {
  println!("\n========== 入库完成 ==========");
  println!("  书名: {}", meta.title);
  println!("  作者: {}", meta.author);
  println!("  标签: {}", utils::join_tags(&meta.tags));
  if let Some(name) = &meta.series_name {
    match meta.series_order {
      Some(o) => println!("  系列: {name} #{o}"),
      None => println!("  系列: {name}"),
    }
  }
  if !description.is_empty() {
    let preview: String = description.chars().take(60).collect();
    println!("  简介: {preview}...");
  }
  for url in &meta.douban_urls {
    println!("  豆瓣: {url}");
  }
  for id in &meta.clasp_ids {
    println!("  Clasp: {id}");
  }
  if let Some(f) = library_file {
    println!("  书库: {f}");
  }
  println!("  数据库 ID: {book_id}");
  println!("==============================\n");
}

// ------------------------------------------------------------------ //
//  GUI 非交互式导入（Tauri 前端复用，不依赖 dialoguer）
// ------------------------------------------------------------------ //

/// GUI 导入参数：claspclub 搜索匹配条目（搜索页单选/多选回传，多选 = 合并本）
///
/// 分页搜索接口直接携带简介与豆瓣链接 → 导入时省去详情 API 调用；
/// `summary` 为空（旧建议接口路径）时回退详情 API 逐条增强。
#[derive(Debug, Clone, Default)]
pub struct SuggestionMatch {
  pub id: String,
  /// 条目书名（来源展示与合并元数据用）
  pub title: String,
  /// 条目作者（多选合并时取并集去重）
  pub author: String,
  pub tags: Vec<String>,
  pub cover_url: Option<String>,
  /// 无剧透简介（分页搜索接口直接返回）
  pub summary: Option<String>,
  /// 豆瓣书籍页链接（搜索接口从封面推断）
  pub douban_url: Option<String>,
}

/// analyze_epub 的分析结果（供前端确认弹窗展示与编辑）
#[derive(Debug, Clone)]
pub struct EpubAnalysis {
  /// 书名：静默匹配命中时优先采用爬取到的（繁转简），否则 EPUB 内嵌标题 → 文件名兜底
  pub title: String,
  /// 作者：静默匹配命中时优先采用爬取到的，否则 EPUB 内嵌作者（可能为空）
  pub author: String,
  /// 书名是否含中文（非中文标题必须经前端确认后才可导入）
  pub is_chinese_title: bool,
  /// 是否有内嵌封面（无匹配时前端将默认采用 EPUB 封面，供确认弹窗预览）
  pub has_epub_cover: bool,
  /// zip 重建副本路径（原 EPUB 含重复条目时存在；导入应使用该路径处理）
  pub effective_path: Option<PathBuf>,
  /// 静默匹配到的 clasp 条目（歧义/无结果时为 None，降级为本地元数据）
  pub suggestion: Option<ClaspBookSuggestion>,
  /// 搜索结果总数（分页接口 total，供前端提示匹配质量）
  pub search_results: usize,
}

/// GUI 搜索分页大小（分页搜索接口）
pub const GUI_PAGE_SIZE: i64 = 5;

/// 一页分页搜索结果（条目已统一为建议结构）
pub struct ClaspSearchPage {
  pub items: Vec<ClaspBookSuggestion>,
  /// 总页数（前端翻页按钮用；接口异常时为 1）
  pub total_pages: i64,
  /// 结果总数
  pub total: i64,
  /// true = claspclub 无精确匹配，正在返回相近结果（视为未搜到）
  pub fuzzy: bool,
}

/// 分析 EPUB：提取内嵌元数据 + claspclub 搜索静默匹配
///
/// 与交互式流程的区别：不弹出任何菜单；唯一结果或与书名精确一致的
/// 结果自动采用，歧义时降级为 EPUB 内嵌元数据（数据质量优于数量）。
/// 搜索使用分页接口（按豆瓣评分排序，pageSize = 5），条目自带简介。
pub async fn analyze_epub(path: &Path) -> Result<EpubAnalysis, IngestionError> {
  use character_converter::traditional_to_simplified;

  if !path.exists() {
    return Err(IngestionError::IoError(std::io::Error::new(
      std::io::ErrorKind::NotFound,
      format!("文件不存在: {}", path.display()),
    )));
  }
  // 部分来源 EPUB 的 zip 含重复条目，无法直接解析；自动重建为干净副本后继续
  let effective = match sanitize_epub_if_needed(path)? {
    Some(fixed) => fixed,
    None => path.to_path_buf(),
  };
  let (raw_title, raw_author) = extract_epub_meta(&effective).ok_or_else(|| {
    IngestionError::EpubError(format!("EPUB 解析失败（文件可能已损坏）: {}", path.display()))
  })?;

  let fallback = utils::filename_stem(path);
  let mut title = raw_title.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| fallback.clone());
  if title.trim().is_empty() {
    title = fallback.clone();
  }
  let is_chinese = utils::count_han(&title) > 0;
  if is_chinese {
    title = traditional_to_simplified(&title).into_owned();
  }

  // 依次尝试候选关键词搜索（标题优先，文件名兜底）
  let mut candidates: Vec<String> = vec![title.clone()];
  if !fallback.is_empty() && !candidates.contains(&fallback) {
    candidates.push(fallback);
  }

  // 并发执行：本地封面探测（阻塞任务）与网络搜索同时进行，互不等待
  let cover_path = effective.clone();
  let cover_fut = tokio::task::spawn_blocking(move || {
    extract_epub_cover_bytes(&cover_path).is_some()
  });
  let search_fut = async {
    match gui_http_client() {
      Ok(client) => search_candidates(&client, &candidates).await,
      Err(_) => (Vec::new(), 0),
    }
  };
  let (cover_res, search_res) = tokio::join!(cover_fut, search_fut);
  let has_epub_cover = cover_res.unwrap_or(false);
  let (items, total) = search_res;

  let suggestion = pick_silent_match(&items, &title);

  // 书名/作者优先采用爬取到的（claspclub 静默匹配结果），EPUB 原有值仅兜底；
  // 爬取到的标题同样做繁转简，非中文标题仍交由前端确认
  let title = match suggestion.as_ref() {
    Some(s) if !s.title.trim().is_empty() => {
      let t = s.title.trim().to_string();
      if utils::count_han(&t) > 0 {
        traditional_to_simplified(&t).into_owned()
      } else {
        t
      }
    }
    _ => title,
  };
  let author = match suggestion.as_ref() {
    Some(s) if !s.author_name.trim().is_empty() => s.author_name.trim().to_string(),
    _ => raw_author.clone().unwrap_or_default(),
  };
  // 本地标题和候选标题任一缺少汉字，都要展示确认界面。
  let is_chinese = is_chinese && utils::count_han(&title) > 0;

  Ok(EpubAnalysis {
    title,
    author,
    is_chinese_title: is_chinese,
    // zip 重建副本路径（无需修复时为 None；导入应使用该路径处理）
    effective_path: (effective != path).then_some(effective.clone()),
    has_epub_cover,
    suggestion,
    search_results: (total.max(0) as usize).max(items.len()),
  })
}

/// 候选关键词搜索：并发发出全部候选（≤2 个），按候选顺序取首个非空结果
///
/// 相比顺序尝试：最坏情形（首选无结果）耗时 ≈ 单次请求而非两次串行请求
async fn search_candidates(
  client: &reqwest::Client,
  candidates: &[String],
) -> (Vec<ClaspBookSuggestion>, i64) {
  match candidates {
    [] => (Vec::new(), 0),
    [first, second] => {
      let (r1, r2) = tokio::join!(search_one(client, first), search_one(client, second));
      // 首选命中则忽略备用候选的结果
      if !r1.0.is_empty() { r1 } else { r2 }
    }
    many => {
      for kw in many {
        let r = search_one(client, kw).await;
        if !r.0.is_empty() {
          return r;
        }
      }
      (Vec::new(), 0)
    }
  }
}

/// 单个关键词的静默搜索：fuzzy 视为未搜到（宁缺毋滥），失败仅告警
async fn search_one(
  client: &reqwest::Client,
  kw: &str,
) -> (Vec<ClaspBookSuggestion>, i64) {
  match search_clasp_page_with(client, kw, 1).await {
    Ok(page) => {
      if page.fuzzy {
        (Vec::new(), page.total)
      } else {
        (page.items, page.total)
      }
    }
    Err(e) => {
      warn!("claspclub API 搜索失败: {e}");
      (Vec::new(), 0)
    }
  }
}

/// 选取预览候选。多个结果时可预填同名条目，GUI 仍要显示选择界面。
fn pick_silent_match(
  items: &[ClaspBookSuggestion],
  title: &str,
) -> Option<ClaspBookSuggestion> {
  let norm = |s: &str| {
    character_converter::traditional_to_simplified(s.trim())
      .into_owned()
      .to_lowercase()
  };
  if items.len() == 1 {
    return Some(items[0].clone());
  }
  let target = norm(title);
  items
    .iter()
    .find(|i| norm(&i.title) == target)
    .cloned()
}

/// GUI 专用 HTTP 客户端（详情/搜索 15s 超时 + 浏览器 UA）
pub fn gui_http_client() -> Result<reqwest::Client, IngestionError> {
  crate::config::AppConfig::load().http_client_builder()
    .timeout(std::time::Duration::from_secs(15))
    .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
    .build()
    .map_err(|e| {
      warn!("无法初始化网络客户端，将跳过在线操作: {e}");
      IngestionError::from(e)
    })
}

/// prepare_import 的产出：完成全部网络/文件操作，待写入数据库
#[derive(Debug, Clone)]
pub struct PreparedImport {
  /// 开始预处理时绑定目标书库，防止网络等待期间用户切换书库。
  pub library_id: Option<String>,
  /// 处理用 EPUB 路径（zip 含重复条目时为重建的临时副本；finalize_import 的复制源）
  pub file_path: String,
  /// 原始导入路径（溯源记录，写入 books.file_path）
  pub original_path: String,
  pub title: String,
  pub author: String,
  pub tags: Vec<String>,
  pub description: String,
  pub series_name: Option<String>,
  pub series_order: Option<i64>,
  pub clasp_ids: Vec<String>,
  pub douban_urls: Vec<String>,
  /// 书库内规范文件名（相对路径；finalize_import 后填入）
  pub library_file: String,
  pub cover_path: Option<PathBuf>,
  /// 确认弹窗中手动上传的封面（finalize_import 时复制入缓存并采用）
  pub cover_override: Option<PathBuf>,
  /// 预爬完成的 claspclub 来源项目（有序）
  pub sources_clasp: Vec<PendingSource>,
  /// 预爬完成的豆瓣来源项目（有序）
  pub sources_douban: Vec<PendingSource>,
  /// 简介合并的 LLM 用量（模型, 用量），persist_import 时入库统计
  pub llm_usage: Vec<(String, agent::TokenUsage)>,
  /// 简介融合所用模型（未融合/降级时为 None）
  pub fusion_model: Option<String>,
  /// 简介融合降级/失败原因（GUI 提示用；None 表示融合正常）
  pub fusion_error: Option<String>,
}

/// GUI 搜索页：claspclub 分页搜索（按豆瓣评分排序，pageSize = 5）
///
/// 返回条目已统一为建议结构（含无剧透简介、推断的豆瓣链接）
pub async fn search_clasp_page(keyword: &str, page: i64) -> Result<ClaspSearchPage, IngestionError> {
  let client = gui_http_client()?;
  search_clasp_page_with(&client, keyword, page).await
}

/// 同上，但复用调用方的 HTTP 客户端（避免每次请求重复 TLS 握手）
async fn search_clasp_page_with(
  client: &reqwest::Client,
  keyword: &str,
  page: i64,
) -> Result<ClaspSearchPage, IngestionError> {
  let resp = spider::search_books_paged(client, keyword.trim(), page, GUI_PAGE_SIZE)
    .await
    .map_err(|e| IngestionError::Other(e.to_string()))?;
  let pagination = resp.pagination.clone().unwrap_or_default();
  Ok(ClaspSearchPage {
    items: resp.items.iter().map(ClaspBookSuggestion::from).collect(),
    total_pages: pagination.total_pages.max(1),
    total: pagination.total,
    fuzzy: resp.search_mode.as_deref() == Some("fuzzy"),
  })
}

/// 下载远程图片字节（GUI 搜索结果封面展示用）
///
/// OSS 图床按 Referer 防盗链：claspclub 封面伪装站内请求，
/// 豆瓣图床伪装书籍页请求（带随机 bid cookie）。
pub async fn fetch_remote_image(url: &str) -> Result<Vec<u8>, IngestionError> {
  let client = gui_http_client()?;
  let mut req = client
    .get(url)
    .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8");
  if url.contains("doubanio.com") {
    req = req
      .header("Referer", "https://book.douban.com/")
      .header("Cookie", format!("bid={}", douban_bid()));
  } else {
    req = req.header("Referer", "https://claspclub.com/");
  }
  let resp = req.send().await?;
  if !resp.status().is_success() {
    return Err(IngestionError::NetworkError(format!("HTTP {}", resp.status())));
  }
  Ok(resp.bytes().await?.to_vec())
}

// ------------------------------------------------------------------ //
//  来源项目爬取（导入预爬 / 来源管理添加共用）
// ------------------------------------------------------------------ //

/// 来源项目的版本封面元数据（持久化为 sources.editions JSON）
#[derive(Debug, Clone, serde::Serialize)]
pub struct EditionCoverMeta {
  pub label: String,
  pub url: String,
  /// 本地缓存路径（预爬下载成功时存在）
  pub path: Option<String>,
}

/// 待入库的来源项目（爬取产物，导入 / 来源管理共用）
#[derive(Debug, Clone, Default)]
pub struct PendingSource {
  /// clasp 条目 ID 或豆瓣书籍页 URL
  pub ref_key: String,
  pub title: Option<String>,
  pub author: Option<String>,
  pub cover_url: Option<String>,
  /// 本地缓存封面路径
  pub cover_path: Option<PathBuf>,
  pub summary: Option<String>,
  /// 标签（仅 claspclub 来源有）
  pub tags: Option<Vec<String>>,
  /// clasp 版本封面 JSON（豆瓣项目为 None）
  pub editions_json: Option<String>,
  /// 推断的豆瓣书籍页链接（clasp 项目用于自动同步豆瓣来源）
  pub douban_url: Option<String>,
  /// 系列信息（仅 clasp 详情返回；导入时用于继承规则；卷号缺失时为 None）
  pub series: Option<(String, Option<i64>)>,
  /// 过滤后的短评（≥15 汉字，按有用数 top5）
  pub comments: Vec<spider::Comment>,
}

impl PendingSource {
  fn new(ref_key: &str) -> Self {
    PendingSource { ref_key: ref_key.to_string(), ..Default::default() }
  }
}

/// 封面文件内容键（去重）：64 位内容哈希 + 字节数（碰撞概率可忽略）
fn cover_content_key(bytes: &[u8]) -> String {
  use std::hash::{Hash, Hasher};
  let mut h = std::collections::hash_map::DefaultHasher::new();
  bytes.hash(&mut h);
  format!("{:016x}-{}", h.finish(), bytes.len())
}

/// 将封面字节写入缓存目录（内容去重：同内容图片复用已有文件，引用计数各自累加）
pub fn save_cover_dedup(dir: &Path, bytes: &[u8], ext: &str) -> std::io::Result<PathBuf> {
  use std::io::{Error, ErrorKind, Write};
  if bytes.is_empty() || ext.is_empty() || !ext.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'+') {
    return Err(Error::new(ErrorKind::InvalidInput, "封面为空或扩展名无效"));
  }
  let key = cover_content_key(bytes);
  let dest = dir.join(format!("{key}.{ext}"));
  if dest.is_symlink() {
    return Err(Error::new(ErrorKind::InvalidInput, "封面缓存不能是符号链接"));
  }
  // 空文件及中途截断的缓存不能当作恢复成功，避免每次启动都重复恢复。
  if dest.try_exists()? && std::fs::read(&dest)? == bytes {
    return Ok(dest);
  }
  let mut staged = tempfile::NamedTempFile::new_in(dir)?;
  staged.write_all(bytes)?;
  staged.as_file().sync_all()?;
  staged.persist(&dest).map_err(|e| e.error)?;
  Ok(dest)
}

/// 导入时外部访问失败仍保留来源键，后续可在来源管理中重新获取。
pub async fn crawl_clasp_source(client: &reqwest::Client, id: &str) -> PendingSource {
  crawl_for_import(client, "clasp", id).await
}

/// 爬取豆瓣来源，失败保留可重试的原链接。
pub async fn crawl_douban_source(client: &reqwest::Client, url: &str) -> PendingSource {
  crawl_for_import(client, "douban", url).await
}

async fn crawl_for_import(client: &reqwest::Client, kind: &str, key: &str) -> PendingSource {
  match fetch_source_data(client, kind, key, true).await {
    Ok((source, _)) => source,
    Err(e) => {
      warn!("来源详情获取失败 [{key}]: {e}");
      PendingSource::new(key)
    }
  }
}

/// 明确区分详情失败、短评失败和正常无短评。只更新资料时不请求评论页。
pub async fn fetch_source_data(
  client: &reqwest::Client, kind: &str, key: &str, with_comments: bool,
) -> anyhow::Result<(PendingSource, Option<String>)> {
  let mut ps = match kind {
    "clasp" => clasp_details(spider::fetch_book_detail(client, key).await?, key),
    "douban" => {
      let html = fetch_douban_page(client, key).await?;
      let meta = spider::parse_douban_book_meta(&html);
      anyhow::ensure!(meta.author.is_some() || meta.cover_url.is_some() || meta.summary.is_some(),
        "无法识别豆瓣书籍页，可能需要登录或稍后重试");
      PendingSource {
        title: meta.title, author: meta.author, cover_url: meta.cover_url, summary: meta.summary,
        ..PendingSource::new(key)
      }
    }
    _ => anyhow::bail!("无效的来源类别"),
  };
  anyhow::ensure!(ps.title.is_some() || ps.author.is_some() || ps.summary.is_some()
    || ps.cover_url.is_some() || ps.series.is_some(), "未获取到有效书籍信息");
  if !with_comments {
    return Ok((ps, None));
  }
  let result = if kind == "clasp" {
    spider::fetch_clasp_reviews(client, key).await.map(spider::filter_comments)
  } else {
    fetch_douban(client, &spider::douban_comments_url(key)).await.map_err(anyhow::Error::from)
  };
  match result {
    Ok(comments) => {
      ps.comments = comments;
      Ok((ps, None))
    }
    Err(e) => {
      warn!("短评获取失败 [{key}]: {e}");
      Ok((ps, Some(format!("短评获取失败，已保留原短评（{e}）"))))
    }
  }
}

fn clasp_details(detail: spider::ClaspBookDetail, id: &str) -> PendingSource {
  let mut ps = PendingSource::new(id);
  let tags: Vec<_> = detail.tags.iter().map(|t| t.name.trim().to_string())
    .filter(|t| !t.is_empty()).collect();
  ps.tags = (!tags.is_empty()).then_some(tags);
  ps.title = detail.title.clone().filter(|s| !s.trim().is_empty());
  let author = detail.author_name();
  ps.author = (!author.is_empty()).then_some(author);
  ps.summary = detail
    .summary_no_spoiler
    .clone()
    .filter(|s| !s.trim().is_empty());
  ps.cover_url = detail.cover_url.clone();

  // 版本封面：仅记录链接（不落盘，展示/应用时经代理伪装 Referer 访问）
  let mut editions: Vec<EditionCoverMeta> = Vec::new();
  for e in detail.editions.iter() {
    let Some(url) = e.cover_url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
      continue;
    };
    if editions.iter().any(|x| x.url == url) {
      continue;
    }
    editions.push(EditionCoverMeta {
      label: edition_label(e),
      url: url.to_string(),
      path: None,
    });
  }
  if !editions.is_empty() {
    ps.editions_json = serde_json::to_string(&editions).ok();
  }

  // 豆瓣链接：版本表精准链接优先，封面 URL 推断兜底
  ps.douban_url = detail
    .editions
    .iter()
    .find(|e| e.is_primary)
    .and_then(|e| e.douban_url.clone())
    .or_else(|| detail.editions.iter().find_map(|e| e.douban_url.clone()))
    .or_else(|| {
      detail
        .cover_url
        .as_deref()
        .and_then(spider::extract_douban_id_from_cover)
        .map(|id| spider::douban_book_url(&id))
    });

  // 系列信息（导入时用于继承规则；卷号缺失时仅保留系列名，不丢弃）
  if let Some(series) = detail.series {
    if let Some(name) = series
      .name
      .map(|n| n.trim().to_string())
      .filter(|n| !n.is_empty())
    {
      ps.series = Some((name, series.order));
    }
  }

  ps
}

/// 事务内替换单个来源。未获取有效短评时保留已有记录，始终跳过个人书评。
pub fn save_source_refresh(
  conn: &rusqlite::Connection, book_id: i64, kind: &str, ps: &PendingSource,
) -> anyhow::Result<Vec<String>> {
  let tx = conn.unchecked_transaction()?;
  let old = db::list_sources(&tx, book_id)?.into_iter()
    .find(|s| s.kind == kind && s.ref_key == ps.ref_key)
    .ok_or_else(|| anyhow::anyhow!("来源已删除，未写入本次结果"))?;
  let url = ps.cover_url.as_deref().filter(|s| !s.trim().is_empty());
  let cached = ps.cover_path.as_ref().map(|p| p.to_string_lossy());
  let cover = cached.as_deref().or_else(|| {
    if url.is_none() || url == old.cover_url.as_deref() { old.cover_path.as_deref() } else { None }
  });
  let tags = ps.tags.as_ref().map(serde_json::to_string).transpose()?;
  let orphaned = db::update_source_meta(
    &tx, book_id, kind, &ps.ref_key, ps.title.as_deref(), ps.author.as_deref(), url, cover,
    ps.summary.as_deref(), tags.as_deref(), ps.series.as_ref().map(|s| s.0.as_str()),
    ps.series.as_ref().and_then(|s| s.1), ps.editions_json.as_deref().or(old.editions.as_deref()),
  )?;
  if !ps.comments.is_empty() {
    db::delete_comments_for_source(&tx, book_id, &ps.ref_key)?;
    let name = if kind == "clasp" { "claspclub" } else { "豆瓣" };
    for c in &ps.comments {
      db::insert_comment(&tx, book_id, c.rating, &c.content, c.usefulness, name, Some(&ps.ref_key))?;
    }
  }
  tx.commit()?;
  Ok(orphaned)
}

/// 获取豆瓣页面 HTML（伪装浏览器 UA + bid cookie）
async fn fetch_douban_page(client: &reqwest::Client, page_url: &str) -> anyhow::Result<String> {
  let resp = client
    .get(page_url)
    .header(
      "User-Agent",
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
    )
    .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
    .header("Cookie", format!("bid={}", douban_bid()))
    .send()
    .await?;
  if !resp.status().is_success() {
    anyhow::bail!("豆瓣页面 HTTP {}", resp.status());
  }
  Ok(resp.text().await?)
}

/// 抓取一组豆瓣链接的短评（已过滤；单条失败仅告警跳过）
pub async fn fetch_comments_for_urls(urls: &[String]) -> Vec<spider::Comment> {
  let Ok(client) = gui_http_client() else { return Vec::new() };
  let mut out = Vec::new();
  for url in urls {
    let comments_url = spider::douban_comments_url(url);
    match fetch_douban(&client, &comments_url).await {
      Ok(cs) => out.extend(cs),
      Err(e) => warn!("豆瓣短评抓取失败 [{url}]: {e}"),
    }
  }
  out
}

/// 来源项目写入 sources 表并入库其短评（带来源定位），回写 books 来源列
pub fn persist_sources(
  conn: &rusqlite::Connection,
  book_id: i64,
  clasp: &[PendingSource],
  douban: &[PendingSource],
) -> rusqlite::Result<()> {
  let tx = conn.unchecked_transaction()?;
  insert_source_rows(&tx, book_id, clasp, douban)?;
  tx.commit()
}

fn insert_source_rows(
  tx: &rusqlite::Transaction<'_>, book_id: i64, clasp: &[PendingSource], douban: &[PendingSource],
) -> rusqlite::Result<()> {
  for (kind, source, items) in [("clasp", "claspclub", clasp), ("douban", "豆瓣", douban)] {
    if items.is_empty() {
      continue;
    }
    // 删除中间条目会留下空位，新增项必须排在现存最大序号之后。
    let start: i64 = tx.query_row(
      "SELECT COALESCE(MAX(position), -1) + 1 FROM sources WHERE book_id=?1 AND kind=?2",
      rusqlite::params![book_id, kind], |row| row.get(0),
    )?;
    for (i, s) in items.iter().enumerate() {
      db::insert_source(
        tx, book_id, kind, &s.ref_key, start + i as i64,
        s.title.as_deref(), s.author.as_deref(), s.cover_url.as_deref(),
        s.cover_path.as_ref().map(|p| p.to_string_lossy()).as_deref(),
        s.summary.as_deref(),
        s.tags.as_ref().and_then(|t| serde_json::to_string(t).ok()).as_deref(),
        s.series.as_ref().map(|(n, _)| n.as_str()),
        s.series.as_ref().and_then(|(_, o)| *o),
        s.editions_json.as_deref(),
      )?;
      for c in &s.comments {
        db::insert_comment(tx, book_id, c.rating, &c.content, c.usefulness, source, Some(&s.ref_key))?;
      }
    }
  }
  db::sync_book_source_columns(tx, book_id)
}

/// 导入简介定稿（多条规则）：确认合并且 LLM 可用 → LLM 融合（可打断）；
/// 取消 / 未配置 LLM / 融合失败 → 取第一本
/// 返回（简介文本, LLM 用量, 降级原因）
pub async fn pick_import_description(
  summaries: &[String],
  merge: bool,
  cancel: &CancelToken,
) -> Result<(String, Option<(String, agent::TokenUsage)>, Option<String>), IngestionError> {
  let descs: Vec<&str> = summaries
    .iter()
    .map(|s| s.trim())
    .filter(|s| !s.is_empty())
    .collect();
  if descs.is_empty() {
    return Ok((String::new(), None, None));
  }
  if descs.len() == 1 {
    return Ok((descs[0].to_string(), None, None));
  }
  if merge {
    if agent::resolve_config().is_none() {
      return Ok((descs[0].to_string(), None, Some("未配置 LLM，已取第一本简介".into())));
    }
    let owned: Vec<String> = descs.iter().map(|s| s.to_string()).collect();
    let fusion_res = tokio::select! {
      r = agent::combine_descriptions(&owned) => r,
      _ = cancel.wait_cancelled() => return Err(IngestionError::Cancelled),
    };
    match fusion_res {
      Ok(fusion) => return Ok((fusion.text, fusion.llm, fusion.degraded)),
      Err(e) => {
        return Ok((
          descs[0].to_string(),
          None,
          Some(format!("LLM 合并失败，已取第一本简介: {}", brief_error(&e.to_string()))),
        ));
      }
    }
  }
  Ok((descs[0].to_string(), None, None))
}

/// 非交互式导入第一阶段：完成网络增强（来源预爬 / 简介定稿 / 封面）与
/// 书库复制、EPUB 副本元数据写入。不接触数据库，便于 GUI 层在
/// 异步上下文中短暂持锁。每一步失败都按降级链继续（详见 AGENTS.md §5）。
///
/// - `tags`：用户在弹窗中编辑后的标签（空则默认"推理小说"）
/// - `matches`：claspclub 搜索页选中的条目（多条 = 合并本：封面取第一本、
///   作者/标签取并集去重、系列需全部条目同系列同卷号）
/// - `douban_links`：手动填写的豆瓣书籍页链接（可多条，clasp 无简介时兜底）
/// - `merge_summaries`：多条简介时是否调用 LLM 合并（取消/未配置 → 取第一本）
/// - `cancel`：取消令牌，各阶段间检查；`progress`：进度回调（GUI 实时渲染）
pub async fn prepare_import(
  epub_path: PathBuf,
  original_path: Option<&str>,
  title: &str,
  author: &str,
  tags: &[String],
  matches: &[SuggestionMatch],
  douban_links: &[String],
  merge_summaries: bool,
  cancel: &CancelToken,
  progress: &(dyn Fn(TaskProgress) + Send + Sync),
) -> Result<PreparedImport, IngestionError> {
  cancel.check()?;
  if !epub_path.exists() {
    return Err(IngestionError::IoError(std::io::Error::new(
      std::io::ErrorKind::NotFound,
      format!("文件不存在: {}", epub_path.display()),
    )));
  }

  let client = gui_http_client().ok();

  // 标签：以用户编辑值为准；确保当前书库的固定标签（默认"推理小说"）
  let cfg = crate::config::AppConfig::load();
  let default_tags = cfg.default_tags();
  let mut tag_list: Vec<String> = tags.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
  for t in &default_tags {
    if !tag_list.contains(t) {
      tag_list.push(t.clone());
    }
  }
  if tag_list.is_empty() {
    tag_list.push("推理小说".to_string());
  }

  let mut meta = ClaspBookMeta {
    title: title.to_string(),
    author: author.to_string(),
    tags: tag_list,
    ..Default::default()
  };
  let mut clasp_summaries: Vec<String> = Vec::new();
  let mut cover_urls: Vec<String> = Vec::new();
  let mut clasp_sources: Vec<PendingSource> = Vec::new();
  let push_douban = |urls: &mut Vec<String>, u: String| {
    if let Some(id) = spider::douban_subject_id(&u) {
      let canonical = spider::douban_book_url(&id);
      if !urls.contains(&canonical) {
        urls.push(canonical);
      }
    } else {
      warn!("忽略无效豆瓣链接: {u}");
    }
  };

  // 阶段一：逐 clasp 匹配条目预爬（详情 + 主封面 + 全部版本封面 + 短评；可打断）
  let match_list: Vec<&SuggestionMatch> = matches.iter().filter(|m| !m.id.trim().is_empty()).collect();
  let match_total = match_list.len() as i64;
  for (ci, m) in match_list.iter().enumerate() {
    cancel.check()?;
    progress(TaskProgress {
      phase: "source".into(),
      current: ci as i64 + 1,
      total: match_total,
      message: format!("爬取 claspclub 来源 {}/{}：{}", ci + 1, match_total, m.title),
    });

    meta.clasp_ids.push(m.id.clone());
    if let Some(c) = m.cover_url.as_deref().filter(|c| !c.trim().is_empty()) {
      if !cover_urls.contains(&c.to_string()) {
        cover_urls.push(c.to_string());
      }
    }
    // 搜索接口快路径：简介/豆瓣链接（爬取失败时的兜底数据）
    let fast_summary = m.summary.as_deref().filter(|s| !s.trim().is_empty());
    if let Some(s) = fast_summary {
      clasp_summaries.push(s.to_string());
    }

    // 来源预爬（含详情 API；select! 可打断）
    let ps = if let Some(client) = &client {
      tokio::select! {
        r = crawl_clasp_source(client, &m.id) => r,
        _ = cancel.wait_cancelled() => return Err(IngestionError::Cancelled),
      }
    } else {
      PendingSource::new(&m.id)
    };
    // 快路径简介缺失时用爬取结果补齐
    if fast_summary.is_none() {
      if let Some(s) = ps.summary.clone() {
        clasp_summaries.push(s);
      }
    }
    // 豆瓣链接：版本表精准链接优先，搜索接口推断兜底
    let derived = ps.douban_url.clone().or_else(|| {
      m.douban_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .map(str::to_string)
    });
    if let Some(u) = derived {
      push_douban(&mut meta.douban_urls, u);
    }
    if let Some(c) = ps.cover_url.as_deref().filter(|c| !c.trim().is_empty()) {
      if !cover_urls.contains(&c.to_string()) {
        cover_urls.push(c.to_string());
      }
    }
    clasp_sources.push(ps);
  }

  // 系列继承规则：所有 clasp 来源条目系列信息一致时自动沿用（与 CLI 导入一致）
  if let Some((name, order)) = source_series(&clasp_sources) {
    meta.series_name = Some(name);
    meta.series_order = order;
  }

  // 作者/书名的爬取优先回填统一在豆瓣来源爬取完成后进行（见下方"元数据回填"）

  // 阶段二：豆瓣链接集合 = 手动填写（优先）+ clasp 推断，去重
  let mut douban_list: Vec<String> = Vec::new();
  for u in douban_links {
    let u = u.trim();
    if u.is_empty() {
      continue;
    }
    push_douban(&mut douban_list, u.to_string());
  }
  for u in &meta.douban_urls {
    push_douban(&mut douban_list, u.clone());
  }
  meta.douban_urls = douban_list;

  // 阶段三：逐豆瓣链接预爬（页面元数据 + 简介 + 封面 + 短评；可打断）
  let mut douban_summaries: Vec<String> = Vec::new();
  let mut douban_sources: Vec<PendingSource> = Vec::new();
  let douban_count = meta.douban_urls.len() as i64;
  for (di, url) in meta.douban_urls.iter().enumerate() {
    cancel.check()?;
    progress(TaskProgress {
      phase: "source".into(),
      current: di as i64 + 1,
      total: douban_count,
      message: format!("爬取豆瓣来源 {}/{}：{}", di + 1, douban_count, url),
    });
    let ps = if let Some(client) = &client {
      tokio::select! {
        r = crawl_douban_source(client, url) => r,
        _ = cancel.wait_cancelled() => return Err(IngestionError::Cancelled),
      }
    } else {
      PendingSource::new(url)
    };
    if let Some(s) = ps.summary.clone() {
      douban_summaries.push(s);
    }
    douban_sources.push(ps);
  }

  // 元数据回填：书名/作者优先采用爬取到的，EPUB 原有值仅作兜底。
  // 此处入参来自确认弹窗前的预填（GUI 在 prepare 之后才允许编辑），
  // 用户编辑值由 commit_import 在最终落盘时覆盖，不受影响。
  let (title, author) = crawled_title_author(
    &meta.title,
    &meta.author,
    &clasp_sources,
    &match_list,
    &douban_sources,
  );
  meta.title = title;
  meta.author = author;

  // 阶段四：简介定稿（clasp 简介 → 豆瓣简介兜底；多条按"确认合并 / 取第一本"）
  let desc_source = if clasp_summaries.is_empty() { &douban_summaries } else { &clasp_summaries };
  let mut llm_usage: Vec<(String, agent::TokenUsage)> = Vec::new();
  if desc_source.len() > 1 && merge_summaries {
    cancel.check()?;
    progress(TaskProgress {
      phase: "fusion".into(),
      current: 0,
      total: 0,
      message: "LLM 合并简介中…".into(),
    });
  }
  let (description, llm_outcome, degraded) =
    pick_import_description(desc_source, merge_summaries, cancel).await?;
  if let Some((model, usage)) = &llm_outcome {
    llm_usage.push((model.clone(), *usage));
  }
  let fusion_error = degraded;

  // 阶段五：封面下载（OSS 伪装 → 豆瓣 og:image → EPUB 内嵌封面兜底；多选合并本取第一本封面）
  let covers_dir = cfg
    .covers_dir()
    .unwrap_or_else(|_| crate::config::temp_dir());
  let cover_path: Option<PathBuf> = if let Some(client) = &client
    && (!cover_urls.is_empty() || !meta.douban_urls.is_empty())
  {
    cancel.check()?;
    progress(TaskProgress {
      phase: "cover".into(),
      current: 0,
      total: 0,
      message: "下载封面中…".into(),
    });
    let key = meta
      .clasp_ids
      .first()
      .cloned()
      .unwrap_or_else(|| format!("cover-{}", unix_secs()));
    let downloaded = tokio::select! {
      r = download_cover_robust(client, &cover_urls, &meta.douban_urls, &covers_dir, &key) => r,
      _ = cancel.wait_cancelled() => return Err(IngestionError::Cancelled),
    };
    match downloaded {
      Ok(p) => Some(p),
      Err(e) => {
        warn!("封面下载失败: {e}，尝试 EPUB 内嵌封面");
        save_epub_cover(&epub_path, &covers_dir, &key)
      }
    }
  } else {
    // 未匹配到书籍：默认采用 EPUB 内嵌封面
    save_epub_cover(&epub_path, &covers_dir, &format!("epub-{}", unix_secs()))
  };

  // 预处理到此结束（网络 + 封面文件就绪）；书库复制与 EPUB 写入
  // 延后到用户在确认弹窗中编辑完元数据后，由 finalize_import 执行
  let fusion_model = llm_usage.first().map(|(m, _)| m.clone());
  Ok(PreparedImport {
    library_id: cfg.current_library_id().map(str::to_owned),
    file_path: epub_path.to_string_lossy().into_owned(),
    original_path: original_path
      .map(str::to_string)
      .unwrap_or_else(|| epub_path.to_string_lossy().into_owned()),
    title: meta.title,
    author: meta.author,
    tags: meta.tags,
    description,
    series_name: meta.series_name,
    series_order: meta.series_order,
    clasp_ids: meta.clasp_ids,
    douban_urls: meta.douban_urls,
    library_file: String::new(),
    cover_path,
    sources_clasp: clasp_sources,
    sources_douban: douban_sources,
    cover_override: None,
    llm_usage,
    fusion_model,
    fusion_error,
  })
}

/// 导入确认后的落盘阶段：按（可能被用户编辑过的）元数据复制入书库并写入 EPUB 副本
///
/// 就地更新 `library_file` 与 `cover_path`（确认弹窗上传的封面复制入封面缓存后
/// 作为书籍封面），随后可调用 `persist_import` 入库。
pub fn finalize_import(
  p: &mut PreparedImport,
  cover_override: Option<&Path>,
) -> Result<(), IngestionError> {
  let cfg = crate::config::AppConfig::load();
  if cfg.current_library_id() != p.library_id.as_deref() {
    return Err(IngestionError::Other("预处理期间书库已切换，请重新导入".into()));
  }
  let lib = cfg.require_library_path().map_err(|e| {
    IngestionError::Other(format!(
      "{e}（写入元数据需要书库，请先运行 library config set <PATH>）"
    ))
  })?;
  let series_tuple = p
    .series_name
    .as_ref()
    .map(|n| (n.as_str(), p.series_order));
  let epub_path = PathBuf::from(&p.file_path);
  // 封面：确认弹窗上传优先（内容去重落盘），其次预爬封面
  let cover = match cover_override {
    Some(src) => {
      let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_else(|| "jpg".into());
      let ext = if ext == "jpeg" { "jpg" } else { ext.as_str() };
      let dir = cfg.covers_dir().unwrap_or_else(|_| crate::config::temp_dir());
      let bytes = std::fs::read(src)
        .map_err(|e| IngestionError::Other(format!("封面读取失败: {e}")))?;
      let dest = save_cover_dedup(&dir, &bytes, ext)
        .map_err(|e| IngestionError::Other(format!("封面复制失败: {e}")))?;
      p.cover_path = Some(dest);
      p.cover_path.as_deref()
    }
    None => p.cover_path.as_deref(),
  };

  let library_file = crate::library::copy_with_metadata(
    &lib, &epub_path, &p.author, &p.title, series_tuple,
    |copy| write_epub_metadata(
      copy, &p.title, &p.author, &p.tags,
      Some(p.description.as_str()).filter(|s| !s.trim().is_empty()), series_tuple, cover,
    ).map_err(anyhow::Error::msg),
  ).map_err(|e| IngestionError::EpubError(format!("书库副本写入失败: {e}")))?;
  info!("EPUB 元数据写入成功");
  p.library_file = library_file;
  Ok(())
}

/// 导入元数据回填（GUI prepare_import 用）：书名/作者优先采用爬取到的，
/// EPUB 原有值（调用方传入的 current_*）仅作兜底。
///
/// - 书名：clasp 详情 → 搜索条目首条 → 豆瓣首来源；含汉字时繁转简（数据不变量）
/// - 作者：clasp 来源并集（合并本多作者顿号拼接）→ 搜索条目并集 → 豆瓣首来源
/// - 全部来源都爬取失败时保留原值（降级不阻断）
pub fn crawled_title_author(
  current_title: &str,
  current_author: &str,
  clasp_sources: &[PendingSource],
  match_list: &[&SuggestionMatch],
  douban_sources: &[PendingSource],
) -> (String, String) {
  use character_converter::traditional_to_simplified;

  let mut title = current_title.to_string();
  let crawled_title = clasp_sources
    .iter()
    .find_map(|s| s.title.clone().filter(|t| !t.trim().is_empty()))
    .or_else(|| {
      match_list
        .first()
        .map(|m| m.title.trim().to_string())
        .filter(|t| !t.is_empty())
    })
    .or_else(|| {
      douban_sources
        .iter()
        .find_map(|s| s.title.clone().filter(|t| !t.trim().is_empty()))
    });
  if let Some(t) = crawled_title {
    title = if utils::count_han(&t) > 0 {
      traditional_to_simplified(&t).into_owned()
    } else {
      t
    };
  }

  let mut authors: Vec<String> = Vec::new();
  let push_author = |a: &str, out: &mut Vec<String>| {
    for a in a.split(" / ").map(str::trim) {
      if !a.is_empty() && !out.iter().any(|x| x == a) {
        out.push(a.to_string());
      }
    }
  };
  for s in clasp_sources {
    if let Some(a) = s.author.as_deref() {
      push_author(a, &mut authors);
    }
  }
  if authors.is_empty() {
    for m in match_list {
      push_author(&m.author, &mut authors);
    }
  }
  if authors.is_empty() {
    if let Some(a) = douban_sources
      .iter()
      .find_map(|s| s.author.clone().filter(|a| !a.trim().is_empty()))
    {
      push_author(&a, &mut authors);
    }
  }
  let author = if authors.is_empty() {
    current_author.to_string()
  } else {
    authors.join(" / ")
  };
  (title, author)
}

// 保留每一条来源自身的系列信息。缺少系列的条目也必须参与一致性判定。
fn source_series(sources: &[PendingSource]) -> Option<(String, Option<i64>)> {
  let pairs = sources.iter().map(|s| s.series.clone()).collect::<Option<Vec<_>>>()?;
  inherit_series(&pairs)
}

/// 仅在所有来源的系列名和卷号完全一致时继承。全部无卷号时只继承系列名。
pub fn inherit_series(pairs: &[(String, Option<i64>)]) -> Option<(String, Option<i64>)> {
  let first = pairs.first()?;
  (!first.0.trim().is_empty() && pairs.iter().all(|p| p == first)).then(|| first.clone())
}

/// 截断过长的错误信息（LLM API 错误体可能包含整段响应），用于向用户展示
fn brief_error(msg: &str) -> String {
  let s: String = msg.chars().take(300).collect();
  if s.len() < msg.len() {
    format!("{s}…")
  } else {
    s
  }
}

/// 版本标签：出版社 · 丛书 · 年份 · 装帧 · 语种 · 译者（忽略空值与重复）
fn edition_label(e: &spider::ClaspEdition) -> String {
  let mut parts: Vec<String> = Vec::new();
  let mut push = |s: Option<&str>| {
    if let Some(v) = s.map(str::trim).filter(|v| !v.is_empty()) {
      if !parts.iter().any(|p| p == v) {
        parts.push(v.to_string());
      }
    }
  };
  push(e.publisher.as_deref());
  if let Some(i) = &e.imprint {
    // 丛书名与出版社相同时不重复展示
    if i.name.as_deref().map(str::trim) != e.publisher.as_deref().map(str::trim) {
      push(i.name.as_deref());
    }
  }
  if let Some(d) = &e.published_at {
    let year: String = d.chars().take_while(|c| c.is_ascii_digit()).collect();
    if year.len() == 4 {
      push(Some(&year));
    }
  }
  push(e.binding.as_deref());
  push(e.language.as_deref());
  push(e.translator.as_deref());
  parts.join(" · ")
}

/// 非交互式导入第二阶段：同步写入数据库（books + 增强 + 短评 + LLM 用量），返回书籍 ID
pub fn persist_import(conn: &rusqlite::Connection, p: &PreparedImport) -> rusqlite::Result<i64> {
  let tx = conn.unchecked_transaction()?;
  let conn = &tx;
  let clasp_ids_json = serde_json::to_string(&p.clasp_ids).unwrap_or_default();
  let book_id = db::insert_book(
    conn,
    &p.title,
    &p.author,
    &utils::join_tags(&p.tags),
    &p.original_path,
    &clasp_ids_json,
  )?;

  let cover_str = p
    .cover_path
    .as_ref()
    .map(|c| c.to_string_lossy().into_owned());
  db::update_book_enrichment(
    conn,
    book_id,
    Some(p.description.as_str()).filter(|s| !s.trim().is_empty()),
    cover_str.as_deref(),
    p.series_name.as_deref(),
    p.series_order,
    Some(p.library_file.as_str()),
    Some(clasp_ids_json.as_str()),
  )?;
  // 豆瓣链接入库（重抓短评 / 更换封面豆瓣兜底的数据源）
  let douban_json = serde_json::to_string(&p.douban_urls).unwrap_or_default();
  db::set_book_match_urls(conn, book_id, None, &douban_json)?;
  // 书籍封面登记引用（计数归零才允许删除文件）
  if let Some(c) = &p.cover_path {
    db::cover_ref_add(conn, c.to_string_lossy().as_ref())?;
  }

  // 归属当前书库（多书库）
  if let Some(lib_id) = p.library_id.as_deref() {
    db::set_book_library(conn, book_id, lib_id)?;
  }
  // 来源项目与短评入库（短评带来源定位；来源封面在 insert_source 内登记引用）
  insert_source_rows(&tx, book_id, &p.sources_clasp, &p.sources_douban)?;

  for (model, usage) in &p.llm_usage {
    db::record_llm_usage(conn, model, usage.prompt_tokens, usage.completion_tokens, usage.total_tokens)?;
  }
  tx.commit()?;
  Ok(book_id)
}

// ------------------------------------------------------------------ //
//  封面缺失自动恢复
// ------------------------------------------------------------------ //

/// 封面恢复的候选来源（按成本从低到高排列，恢复时依次尝试）
#[derive(Debug, Clone, Default)]
pub struct CoverCandidates {
  /// 同书来源项目已缓存的本地封面文件（内容寻址，直接引用零成本）
  pub source_local: Vec<PathBuf>,
  /// 可提取内嵌封面的 EPUB 路径（书库副本优先、原始文件兜底）
  pub epub_paths: Vec<PathBuf>,
  /// 来源项目的远程封面直链（OSS，带 Referer 伪装下载）
  pub source_urls: Vec<String>,
  /// 豆瓣书籍页链接（解析 og:image 兜底）
  pub douban_urls: Vec<String>,
  /// clasp 条目 ID（详情 API 拉封面直链）
  pub clasp_ids: Vec<String>,
}

/// 一本封面缺失的书（扫描阶段产出，恢复阶段不再依赖数据库）
#[derive(Debug, Clone)]
pub struct MissingCover {
  pub book_id: i64,
  pub title: String,
  /// 原封面路径（缺失/为空；恢复后用于引用计数释放）
  pub old_path: Option<String>,
  pub candidates: CoverCandidates,
}

/// 判断封面是否缺失：未设置 / 文件不存在 / 空文件
fn cover_is_missing(cover_path: Option<&str>) -> bool {
  match cover_path.map(str::trim).filter(|s| !s.is_empty()) {
    None => true,
    Some(p) => match std::fs::metadata(p) {
      Ok(m) => m.len() == 0,
      Err(_) => true,
    },
  }
}

/// 解析书籍 EPUB 路径候选（书库副本优先、原始文件兜底）。
/// 目录优先级与 open_book_file 一致：书籍归属书库 → 当前书库 → 遗留单书库字段。
fn book_epub_candidates(
  cfg: &crate::config::AppConfig,
  library_file: &str,
  file_path: &str,
  book_library_id: Option<&str>,
) -> Vec<PathBuf> {
  let lib_dir = cfg
    .libraries
    .iter()
    .find(|l| Some(l.id.as_str()) == book_library_id)
    .or_else(|| {
      cfg
        .libraries
        .iter()
        .find(|l| Some(l.id.as_str()) == cfg.current_library.as_deref())
    })
    .map(|l| l.path.clone())
    .or_else(|| cfg.library_path.clone());
  let mut out = Vec::new();
  if let Some(dir) = lib_dir {
    let f = library_file.trim();
    if !f.is_empty() {
      out.push(dir.join(f));
    }
  }
  if !file_path.trim().is_empty() {
    out.push(PathBuf::from(file_path));
  }
  out.into_iter().filter(|p| p.is_file()).collect()
}

/// 解析 JSON 字符串数组字段（clasp_ids / douban_urls）
fn parse_json_str_list(raw: Option<&str>) -> Vec<String> {
  raw
    .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
    .unwrap_or_default()
}

/// 扫描数据库，收集封面缺失的书籍及其恢复候选（纯读取，短暂持锁即可）
///
/// 候选按成本排序：同书来源本地缓存 → EPUB 内嵌（副本→原始）→
/// 来源远程直链 → 豆瓣页面 → clasp 详情。
pub fn find_missing_covers(conn: &rusqlite::Connection) -> Vec<MissingCover> {
  let cfg = crate::config::AppConfig::load();
  let mut out = Vec::new();
  let rows = conn.prepare(
    "SELECT b.id, b.title, b.cover_path, b.library_file, b.file_path, b.library_id,
            b.clasp_ids, b.douban_urls
     FROM books b",
  );
  let Ok(mut stmt) = rows else {
    warn!("封面扫描：查询书籍失败");
    return out;
  };
  let mapped = stmt.query_map([], |row| {
    Ok((
      row.get::<_, i64>(0)?,
      row.get::<_, String>(1)?,
      row.get::<_, Option<String>>(2)?,
      row.get::<_, Option<String>>(3)?,
      row.get::<_, Option<String>>(4)?,
      row.get::<_, Option<String>>(5)?,
      row.get::<_, Option<String>>(6)?,
      row.get::<_, Option<String>>(7)?,
    ))
  });
  let Ok(mapped) = mapped else {
    warn!("封面扫描：查询书籍失败");
    return out;
  };
  let mut parsed = Vec::new();
  for r in mapped.flatten() {
    parsed.push(r);
  }

  for (id, title, cover_path, library_file, file_path, library_id, clasp_ids, douban_urls) in
    parsed
  {
    if !cover_is_missing(cover_path.as_deref()) {
      continue;
    }
    // 来源候选（clasp 在前、豆瓣在后，与导入时一致）
    let mut source_local = Vec::new();
    let mut source_urls = Vec::new();
    if let Ok(srcs) = db::list_sources(conn, id) {
      for s in &srcs {
        if let Some(p) = s.cover_path.as_deref().filter(|p| Path::new(p).is_file()) {
          if !source_local.iter().any(|x: &PathBuf| x == p) {
            source_local.push(PathBuf::from(p));
          }
        }
        if let Some(u) = s.cover_url.as_deref().filter(|u| !u.trim().is_empty()) {
          if !source_urls.iter().any(|x| x == u) {
            source_urls.push(u.to_string());
          }
        }
      }
    }
    let epub_paths = book_epub_candidates(
      &cfg,
      library_file.as_deref().unwrap_or(""),
      file_path.as_deref().unwrap_or(""),
      library_id.as_deref(),
    );
    out.push(MissingCover {
      book_id: id,
      title,
      old_path: cover_path.filter(|p| !p.trim().is_empty()),
      candidates: CoverCandidates {
        source_local,
        epub_paths,
        source_urls,
        douban_urls: parse_json_str_list(douban_urls.as_deref()),
        clasp_ids: parse_json_str_list(clasp_ids.as_deref())
          .into_iter()
          .filter(|s| !s.trim().is_empty())
          .collect(),
      },
    });
  }
  out
}

/// 尝试恢复一本书的封面（不碰数据库；返回字节与扩展名）。
/// 依次尝试候选来源，任一成功即止 —— 本地优先，网络兜底。
pub async fn try_recover_cover(
  m: &MissingCover,
  client: Option<&reqwest::Client>,
) -> Option<(Vec<u8>, String)> {
  let c = &m.candidates;
  // 1) 同书来源的本地缓存（直接读文件）
  for p in &c.source_local {
    if let Ok(bytes) = std::fs::read(p) {
      if !bytes.is_empty() {
        let ext = p
          .extension()
          .and_then(|e| e.to_str())
          .map(|e| e.to_lowercase())
          .unwrap_or_else(|| "jpg".into());
        info!("封面恢复[{}]：复用来源本地缓存 {}", m.book_id, p.display());
        return Some((bytes, ext));
      }
    }
  }
  // 2) EPUB 内嵌封面（书库副本 → 原始文件）
  for p in &c.epub_paths {
    if let Some((bytes, ext)) = extract_epub_cover_bytes(p) {
      info!("封面恢复[{}]：提取 EPUB 内嵌封面 {}", m.book_id, p.display());
      return Some((bytes, ext));
    }
  }
  let client = client?;
  // 3) 来源远程直链（OSS，fetch_remote_image 自带 Referer 伪装）
  for u in &c.source_urls {
    if let Ok(bytes) = fetch_remote_image(u).await {
      if bytes.len() > 1024 {
        let ext = if u.to_lowercase().contains(".png") { "png" } else { "jpg" };
        info!("封面恢复[{}]：下载来源封面 {u}", m.book_id);
        return Some((bytes, ext.into()));
      }
    }
  }
  // 4) 豆瓣书籍页 og:image（含随机 bid 与 UA 伪装）
  for u in &c.douban_urls {
    if let Ok(Some(img)) = fetch_douban_cover(client, u).await {
      if let Ok(bytes) = fetch_remote_image(&img).await {
        if bytes.len() > 1024 {
          info!("封面恢复[{}]：豆瓣 og:image {img}", m.book_id);
          return Some((bytes, "jpg".into()));
        }
      }
    }
  }
  // 5) claspclub 详情 → 封面直链
  for id in &c.clasp_ids {
    if let Ok(detail) = spider::fetch_book_detail(client, id).await {
      if let Some(u) = detail.cover_url.as_deref().filter(|u| !u.trim().is_empty()) {
        if let Ok(bytes) = fetch_remote_image(u).await {
          if bytes.len() > 1024 {
            info!("封面恢复[{}]：clasp 详情封面 {u}", m.book_id);
            return Some((bytes, "jpg".into()));
          }
        }
      }
    }
  }
  None
}

// ------------------------------------------------------------------ //
//  辅助
// ------------------------------------------------------------------ //

fn io_abort(e: dialoguer::Error) -> IngestionError {
  IngestionError::Other(e.to_string())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn repaired_epub_can_be_imported_without_touching_original_or_losing_chapters() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.epub");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&original).unwrap());
    let opf = r#"<package version="2.0" unique-identifier="uid" xmlns="http://www.idpf.org/2007/opf">
      <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
        <dc:identifier id="uid">urn:test</dc:identifier><dc:title>旧书名</dc:title><dc:language>zh</dc:language>
      </metadata>
      <manifest>
        <item id="a" href="A.xhtml" media-type="application/xhtml+xml"/>
        <item id="b" href="a.xhtml" media-type="application/xhtml+xml"/>
        <item id="c" href="one%20two.xhtml" media-type="application/xhtml+xml"/>
        <item id="missing" href="absent.xhtml" media-type="application/xhtml+xml"/>
      </manifest>
      <spine><itemref idref="a"/><itemref idref="missing"/><itemref idref="b"/><itemref idref="c"/></spine>
    </package>"#;
    for (name, content) in [
      ("mimetype", "application/epub+zip"),
      ("META-INF/container.xml", r#"<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
        <rootfiles><rootfile full-path="OPS/book.opf" media-type="application/oebps-package+xml"/></rootfiles>
      </container>"#),
      ("OPS/book.opf", opf),
      ("OPS/A.xhtml", "<html><body>第一章</body></html>"),
      ("OPS/a.xhtml", "<html><body>第二章</body></html>"),
      ("OPS/one two.xhtml", "<html><body>第三章</body></html>"),
    ] {
      zip.start_file(name, zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)).unwrap();
      zip.write_all(content.as_bytes()).unwrap();
    }
    drop(zip.finish().unwrap());
    let bytes = std::fs::read(&original).unwrap();
    let fixed = sanitize_epub_if_needed(&original).unwrap().unwrap();
    let second = sanitize_epub_if_needed(&original).unwrap().unwrap();
    assert_ne!(fixed, second);
    assert!(sanitize_epub_if_needed(&fixed).unwrap().is_none());
    let series = Some(("系列", None));
    let file = crate::library::copy_with_metadata(dir.path(), &fixed, "甲", "书名", series, |copy| {
      write_epub_metadata(copy, "书名", "甲", &["推理小说".into()], None, series, None)
        .map_err(anyhow::Error::msg)
    }).unwrap();
    let result = dir.path().join(file);
    let book = rbook::Epub::open(&result).unwrap();
    assert_eq!(book.metadata().title().unwrap().value(), "书名");
    assert!(book.metadata().by_property("calibre:series_index").next().is_none());
    drop(book);
    let mut saved = zip::ZipArchive::new(std::fs::File::open(&result).unwrap()).unwrap();
    for (entry, text) in [("OPS/A.xhtml", "第一章"), ("OPS/a.xhtml", "第二章"), ("OPS/one two.xhtml", "第三章")] {
      let mut body = String::new();
      saved.by_name(entry).unwrap().read_to_string(&mut body).unwrap();
      assert!(body.contains(text));
    }
    assert_eq!(std::fs::read(&original).unwrap(), bytes);
    std::fs::remove_file(fixed).unwrap();
    std::fs::remove_file(second).unwrap();
  }

  #[test]
  fn cover_recovery_replaces_an_incomplete_cache_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = save_cover_dedup(dir.path(), b"cover", "jpg").unwrap();
    for bytes in [b"".as_slice(), b"wrong".as_slice()] {
      std::fs::write(&path, bytes).unwrap();
      let saved = save_cover_dedup(dir.path(), b"cover", "jpg").unwrap();
      assert_eq!(path, saved);
      assert_eq!(std::fs::read(&saved).unwrap(), b"cover");
    }
    assert!(save_cover_dedup(dir.path(), b"", "png").is_err());
  }

  #[test]
  fn truncated_zip_returns_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("truncated.epub");
    for size in [0, 3, 21, 22, 72] {
      std::fs::write(&path, vec![0; size]).unwrap();
      assert!(rebuild_via_central_directory(&path).is_err());
    }
  }

  /// 端到端验证：write_epub_metadata 将封面/标题/作者/简介/系列写入 EPUB
  #[test]
  fn test_write_epub_metadata_with_cover() {
    let dir = std::env::temp_dir().join(format!("mna-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let epub_path = dir.join("test.epub");
    let cover_path = dir.join("downloaded.jpg");
    std::fs::write(&cover_path, b"\xFF\xD8\xFF\xE0 fake jpg bytes").unwrap();

    // 用 rbook builder 构造一本最小 EPUB
    rbook::Epub::builder()
      .identifier("urn:test")
      .title("舊標題")
      .author("舊作者")
      .language("zh")
      .chapter(rbook::epub::EpubChapter::new("ch1").xhtml_body("<p>hi</p>"))
      .write()
      .save(&epub_path)
      .unwrap();

    write_epub_metadata(
      &epub_path,
      "钟表馆事件",
      "绫辻行人",
      &["本格推理".to_string(), "推理小说".to_string()],
      Some("无剧透简介"),
      Some(("馆系列", Some(3))),
      Some(&cover_path),
    )
    .unwrap();

    // 重新打开验证
    let epub = rbook::Epub::open(epub_path.to_string_lossy().as_ref()).unwrap();
    assert_eq!(epub.metadata().title().unwrap().value(), "钟表馆事件");
    assert_eq!(
      epub.metadata().creators().next().unwrap().value(),
      "绫辻行人"
    );
    let desc = epub.metadata().description().unwrap();
    assert_eq!(desc.value(), "无剧透简介");
    let cover = epub.manifest().cover_image();
    assert!(cover.is_some(), "封面应已嵌入 EPUB");

    std::fs::remove_dir_all(&dir).ok();
  }

  #[test]
  fn test_write_epub_series_for_readest_and_calibre() {
    use rbook::epub::metadata::{DetachedEpubMetaEntry as Meta, EpubVersion};

    let dir = tempfile::tempdir().unwrap();
    for version in [EpubVersion::EPUB2, EpubVersion::EPUB3] {
      let path = dir.path().join("series.epub");
      rbook::Epub::builder()
        .version(version)
        .identifier("urn:series")
        .title("旧书名")
        .language("zh")
        .meta(Meta::meta_name("calibre:series").value("旧系列"))
        .meta(Meta::meta_name("calibre:series_index").value("5"))
        .meta(("calibre:series", "旧版错误属性"))
        .meta(("calibre:series_index", "9"))
        .meta(Meta::meta("belongs-to-collection").id("anthology").value("文集")
          .refinement(("collection-type", "set")).refinement(("group-position", "6")))
        .meta(Meta::meta("belongs-to-collection").id("old-series").value("旧系列")
          .refinement(("collection-type", "series")).refinement(("group-position", "7")))
        .chapter(rbook::epub::EpubChapter::new("ch1").xhtml_body("<p>正文</p>"))
        .write().save(&path).unwrap();

      for series in [
        Some(("侦探 & 助手", Some(3))), Some(("侦探 & 助手", Some(3))),
        Some(("无卷号", None)), None,
      ] {
        write_epub_metadata(&path, "书名", "作者", &[], None, series, None).unwrap();
        let book = rbook::Epub::open(&path).unwrap();
        let meta = book.metadata();
        assert_eq!(meta.version(), version);
        let legacy = |key| meta.by_property(key).map(|m| {
          assert!(m.kind().is_epub2_meta(), "必须使用 name 和 content");
          m.value().to_string()
        }).collect::<Vec<_>>();
        assert_eq!(legacy("calibre:series"), series.map(|s| s.0).into_iter().collect::<Vec<_>>());
        let order = series.and_then(|s| s.1).map(|n| n.to_string());
        assert_eq!(legacy("calibre:series_index"), order.clone().into_iter().collect::<Vec<_>>());
        let all = meta.by_property("belongs-to-collection").collect::<Vec<_>>();
        if version.is_epub2() {
          assert!(all.is_empty());
          continue;
        }
        assert_eq!(all.len(), 1 + usize::from(order.is_some()));
        let other = meta.by_id("anthology").unwrap();
        assert_eq!(other.value(), "文集");
        assert_eq!(other.refinements().by_property("group-position").next().unwrap().value(), "6");
        if let Some((name, Some(_))) = series {
          let item = all.iter().find(|m| m.value() == name).unwrap();
          assert_ne!(item.id().unwrap(), "anthology");
          let refs = item.refinements();
          assert_eq!(refs.by_property("collection-type").next().unwrap().value(), "series");
          assert_eq!(refs.by_property("group-position").next().map(|m| m.value()), order.as_deref());
        }
      }
    }
  }

  /// 静默匹配：唯一结果直接采用
  #[test]
  fn test_pick_silent_match_unique() {
    let items = vec![ClaspBookSuggestion {
      title: "另一个标题".into(),
      author_name: "某人".into(),
      id: "id1".into(),
      tags: vec![],
      cover_url: None,
      summary: None,
      douban_url: None,
    }];
    let picked = pick_silent_match(&items, "钟表馆事件");
    assert_eq!(picked.as_ref().map(|s| s.id.as_str()), Some("id1"));
  }

  /// 静默匹配：多条结果时只采用与书名精确一致（繁简/大小写归一）的条目
  #[test]
  fn test_pick_silent_match_exact_title() {
    let items = vec![
      ClaspBookSuggestion {
        title: "殺人推理筆記".into(),
        author_name: "甲".into(),
        id: "id-a".into(),
        tags: vec![],
        cover_url: None,
        summary: None,
        douban_url: None,
      },
      ClaspBookSuggestion {
        title: "杀人推理笔记（新版）".into(),
        author_name: "乙".into(),
        id: "id-b".into(),
        tags: vec![],
        cover_url: None,
        summary: None,
        douban_url: None,
      },
    ];
    // 繁体候选标题与第一条归一后一致
    let picked = pick_silent_match(&items, "杀人推理笔记");
    assert_eq!(picked.as_ref().map(|s| s.id.as_str()), Some("id-a"));

    // 完全歧义 → 降级为 None
    assert!(pick_silent_match(&items, "完全无关的书").is_none());
  }

  /// OPF broken href 修复：移除引用不存在文件的 item 及 spine itemref
  #[test]
  fn test_fix_opf_broken_href() {
    let opf = r#"<package>
<manifest>
<item id="nav" href="../nav." media-type="application/xhtml+xml" properties="nav"/>
<item id="ch1" href="chapter1.html" media-type="application/xhtml+xml"/>
<item id="css" href="css/main.css" media-type="text/css"/>
</manifest>
<spine>
<itemref idref="nav"/>
<itemref idref="ch1"/>
</spine>
</package>"#;
    // 有效路径不含 nav.（它不存在于 zip 中）
    let valid: std::collections::HashSet<String> = [
      "OEBPS/chapter1.html".to_string(),
      "OEBPS/css/main.css".to_string(),
    ]
    .into_iter()
    .collect();
    let out = fix_opf(opf, &valid, "OEBPS/");
    assert!(!out.contains("nav."), "broken item 应被移除");
    assert!(!out.contains(r#"idref="nav""#), "broken itemref 应被移除");
    assert!(out.contains("chapter1.html"), "正常 item 保留");
    assert!(out.contains("css/main.css"), "正常 css item 保留");
  }

  /// 合法的资源无需重建。修复损坏的清单时也要保留未损坏的章节及顺序。
  #[test]
  fn opf_keeps_distinct_case_encoded_paths_remote_resources_and_remaps_spine() {
    let chapter = r#"<package><manifest>
      <item id="a" href="Text/A.xhtml"/>
      <item id="b" href="Text/a.xhtml"/>
      <item id="c" href="Text/one%20two.xhtml"/>
      <item id="d" href="Images/1&amp;2.jpg"/>
      <item id="e" href="https://example.org/remote.mp3"/>
    </manifest><spine><itemref idref="a"/><itemref idref="b"/></spine></package>"#;
    let paths = ["Text/A.xhtml", "Text/a.xhtml", "Text/one two.xhtml", "Images/1&2.jpg"]
      .map(|path| format!("OEBPS/{path}")).into_iter().collect();
    assert!(!opf_needs_fix(chapter, &paths, "OEBPS/"));
    assert_eq!(fix_opf(chapter, &paths, "OEBPS/"), chapter);
    let broken = chapter.replace("</manifest>",
      "<item id='alias' href='./Text/a.xhtml'></item><item id='bad' href='bad.xhtml'/></manifest>")
      .replace("idref=\"b\"", "idref=\"alias\"").replace("</spine>", "<itemref idref='bad'/></spine>");
    let repaired = fix_opf(&broken, &paths, "OEBPS/");
    assert_eq!(repaired, chapter);
    assert!(!opf_needs_fix(&repaired, &paths, "OEBPS/"));
  }

  #[test]
  fn test_dedupe_opf_manifest() {
    let opf = r#"<manifest>
<item id="main-css" href="css/main.css" media-type="text/css"/>
<item id="coverpage" href="coverpage.html" media-type="application/xhtml+xml"/>
<item id="css" href="css/main.css" media-type="text/css"/>
</manifest>"#;
    let out = fix_opf(opf, &["css/main.css".into(), "coverpage.html".into()].into_iter().collect(), "");
    assert!(out.contains(r#"<item id="main-css""#));
    assert!(out.contains("coverpage.html"));
    assert!(!out.contains(r#"id="css""#));
    assert!(!opf_needs_fix(&out, &["css/main.css".into(), "coverpage.html".into()].into_iter().collect(), ""));
  }

  /// 系列继承规则：全部条目系列信息一致才自动沿用
  #[test]
  fn test_inherit_series() {
    use super::inherit_series;

    // 无来源 → 不继承
    assert_eq!(inherit_series(&[]), None);
    // 单条目：名称 + 已知卷号
    assert_eq!(
      inherit_series(&[("馆系列".into(), Some(5))]),
      Some(("馆系列".into(), Some(5)))
    );
    // 多条目完全一致（合并本上下册同一卷号）
    assert_eq!(
      inherit_series(&[("馆系列".into(), Some(5)), ("馆系列".into(), Some(5))]),
      Some(("馆系列".into(), Some(5)))
    );
    // 名称一致、部分条目缺卷号 → 不猜测卷号
    assert_eq!(
      inherit_series(&[("馆系列".into(), None), ("馆系列".into(), Some(5))]),
      None
    );
    // 名称一致、卷号全部缺失 → 仅继承系列名
    assert_eq!(
      inherit_series(&[("馆系列".into(), None), ("馆系列".into(), None)]),
      Some(("馆系列".into(), None))
    );
    // 卷号冲突时顺序不能决定结果
    assert_eq!(
      inherit_series(&[("馆系列".into(), Some(1)), ("馆系列".into(), Some(5))]),
      None
    );
    let item = PendingSource { series: Some(("馆系列".into(), None)), ..Default::default() };
    assert_eq!(source_series(std::slice::from_ref(&item)), item.series);
    assert_eq!(source_series(&[item, PendingSource::default()]), None);
    // 系列名不一致 → 不继承
    assert_eq!(
      inherit_series(&[("馆系列".into(), Some(5)), ("伽利略系列".into(), Some(5))]),
      None
    );
  }

  /// 爬取优先回填：书名/作者优先采用爬取到的，EPUB 原值仅兜底
  #[test]
  fn test_crawled_title_author() {
    let clasp = |title: Option<&str>, author: Option<&str>| PendingSource {
      ref_key: String::new(),
      title: title.map(str::to_string),
      author: author.map(str::to_string),
      ..Default::default()
    };
    let m = |title: &str, author: &str| SuggestionMatch {
      id: String::new(),
      title: title.to_string(),
      author: author.to_string(),
      tags: vec![],
      cover_url: None,
      summary: None,
      douban_url: None,
    };

    // 单条 clasp 来源：覆盖 EPUB 原值；繁体书名自动转简体（作者不转换，与 CLI 一致）
    let (t, a) = crawled_title_author(
      "EPUB旧标题",
      "EPUB旧作者",
      &[clasp(Some("鐘錶館事件"), Some("綾辻行人"))],
      &[],
      &[],
    );
    assert_eq!(t, "钟表馆事件");
    assert_eq!(a, "綾辻行人");

    // 合并本：作者取 clasp 来源并集（斜杠拼接、按作者去重）
    let (t, a) = crawled_title_author(
      "",
      "",
      &[clasp(Some("馆系列合集"), Some("绫辻行人")), clasp(None, Some("绫辻行人"))],
      &[],
      &[],
    );
    assert_eq!(t, "馆系列合集");
    assert_eq!(a, "绫辻行人");

    // clasp 详情全失败 → 搜索条目兜底（标题 + 作者并集）
    let (t, a) = crawled_title_author(
      "EPUB标题",
      "EPUB作者",
      &[clasp(None, None)],
      &[&m("搜索标题", "作者甲 / 作者乙"), &m("搜索标题2", "作者乙")],
      &[],
    );
    assert_eq!(t, "搜索标题");
    assert_eq!(a, "作者甲 / 作者乙");

    // 无 clasp 匹配（跳过搜索走豆瓣）：豆瓣首来源覆盖
    let (t, a) = crawled_title_author(
      "EPUB标题",
      "",
      &[],
      &[],
      &[clasp(Some("豆瓣标题"), Some("豆瓣作者"))],
    );
    assert_eq!(t, "豆瓣标题");
    assert_eq!(a, "豆瓣作者");

    // 全部来源为空 → 保留 EPUB 原值（降级不阻断）
    let (t, a) = crawled_title_author("EPUB标题", "EPUB作者", &[], &[], &[]);
    assert_eq!(t, "EPUB标题");
    assert_eq!(a, "EPUB作者");

    // 非中文爬取书名原样保留（由前端确认）
    let (t, _) = crawled_title_author("EPUB标题", "", &[clasp(Some("Murder on the Links"), None)], &[], &[]);
    assert_eq!(t, "Murder on the Links");
  }

  #[tokio::test]
  #[ignore = "公开样例，需访问 claspclub 与豆瓣"]
  async fn live_source_refresh_returns_authors() {
    let client = gui_http_client().unwrap();
    for (kind, key) in [
      ("clasp", "cmq0a3te5000tbhl5sydiqlaa"),
      ("douban", "https://book.douban.com/subject/26771719/"),
    ] {
      let (source, warning) = fetch_source_data(&client, kind, key, true).await.unwrap();
      assert!(source.author.as_deref().is_some_and(|a| !a.trim().is_empty()), "{kind} 作者为空");
      assert!(source.comments.len() <= 5);
      assert!(warning.is_none(), "{kind} 评论刷新失败 {warning:?}");
    }
  }

  #[test]
  fn appending_sources_keeps_order_and_rolls_back_both_kinds_on_error() {
    let conn = db::open_db(":memory:").unwrap();
    let id = db::insert_book(&conn, "本书", "作者", "推理小说", "orig", "[]").unwrap();
    let items = ["a", "b", "c"].map(PendingSource::new);
    persist_sources(&conn, id, &items, &[]).unwrap();
    db::delete_source(&conn, id, "clasp", "b").unwrap();
    persist_sources(&conn, id, &[PendingSource::new("d")], &[]).unwrap();
    let rows = db::list_sources(&conn, id).unwrap();
    assert_eq!(rows.iter().map(|s| s.position).collect::<Vec<_>>(), [0, 2, 3]);

    conn.execute_batch("CREATE TRIGGER fail_append BEFORE INSERT ON comments
      BEGIN SELECT RAISE(ABORT, 'rollback'); END;").unwrap();
    let mut douban = PendingSource::new("豆瓣");
    douban.comments.push(spider::Comment { rating: None, content: "短评".into(), usefulness: 1 });
    assert!(persist_sources(&conn, id, &[PendingSource::new("e")], &[douban]).is_err());
    assert_eq!(db::list_sources(&conn, id).unwrap().len(), 3);
  }

  #[test]
  fn source_refresh_is_atomic_preserving_empty_comments_and_personal_reviews() {
    let conn = db::open_db(":memory:").unwrap();
    let id = db::insert_book(&conn, "本书", "原作者", "推理小说", "orig", "[]").unwrap();
    let mut old = PendingSource::new("c1");
    old.cover_path = Some("old.jpg".into());
    old.summary = Some("原简介".into());
    old.comments.push(spider::Comment { rating: None, content: "旧短评".into(), usefulness: 3 });
    persist_sources(&conn, id, &[old], &[]).unwrap();
    conn.execute("INSERT INTO comments(book_id,content,is_mine,source_ref) VALUES(?1,'个人书评',1,'c1')",
      [id]).unwrap();
    let mut fresh = clasp_details(serde_json::from_str(r#"{
      "title":"来源名", "authors":[{"name":"甲"},{"name":"乙"}],
      "tags":[{"name":"本格推理"}], "series":{"name":"馆系列"}
    }"#).unwrap(), "c1");
    assert!(save_source_refresh(&conn, id, "clasp", &fresh).unwrap().is_empty());
    let rows = db::list_sources(&conn, id).unwrap();
    assert_eq!(rows[0].author, fresh.author);
    assert!(rows[0].author.as_deref().unwrap().contains('乙'));
    assert!(rows[0].tags.as_deref().unwrap().contains("本格推理"));
    assert_eq!(rows[0].series_order, None);
    assert_eq!(rows[0].cover_path.as_deref(), Some("old.jpg"));
    assert_eq!(rows[0].summary.as_deref(), Some("原简介"));
    assert_eq!(db::get_book_detail(&conn, id).unwrap().unwrap().author, "原作者");
    assert_eq!(db::get_comments_for_book(&conn, id).unwrap().len(), 2);
    fresh.title = Some("新来源名".into());
    fresh.comments.push(spider::Comment { rating: Some(5), content: "新短评".into(), usefulness: 5 });
    conn.execute_batch("CREATE TRIGGER fail_refresh BEFORE INSERT ON comments
      BEGIN SELECT RAISE(ABORT, 'rollback'); END;").unwrap();
    assert!(save_source_refresh(&conn, id, "clasp", &fresh).is_err());
    assert_eq!(db::list_sources(&conn, id).unwrap()[0].title.as_deref(), Some("来源名"));
    assert_eq!(db::get_comments_for_book(&conn, id).unwrap()[0].content, "旧短评");
    conn.execute_batch("DROP TRIGGER fail_refresh").unwrap();
    save_source_refresh(&conn, id, "clasp", &fresh).unwrap();
    let comments = db::get_comments_for_book(&conn, id).unwrap();
    assert_eq!(comments[0].content, "新短评");
    assert_eq!(comments[1].content, "个人书评");
    fresh.ref_key = "missing".into();
    assert!(save_source_refresh(&conn, id, "clasp", &fresh).is_err());
  }

  /// persist_import：books + 增强元数据 + 来源项目 + 短评 + LLM 用量一次性写入内存库
  #[test]
  fn test_persist_import() {
    let conn = crate::db::open_db(":memory:").unwrap();

    let prepared = PreparedImport {
      library_id: Some("target".into()),
      file_path: "E:\\books\\原始.epub".into(),
      original_path: "E:\\books\\原始.epub".into(),
      title: "钟表馆事件".into(),
      author: "绫辻行人".into(),
      tags: vec!["本格推理".into(), "推理小说".into()],
      description: "无剧透简介".into(),
      series_name: Some("馆系列".into()),
      series_order: Some(3),
      clasp_ids: vec!["clasp-1".into()],
      douban_urls: vec![],
      library_file: "[guan-xi-lie-3] ling-shi-xing-ren-zhong-biao-guan-shi-jian.epub".into(),
      cover_path: None,
      cover_override: None,
      sources_clasp: vec![PendingSource {
        ref_key: "clasp-1".into(),
        title: Some("钟表馆事件".into()),
        author: Some("绫辻行人".into()),
        summary: Some("无剧透简介".into()),
        comments: vec![spider::Comment {
          rating: Some(4),
          content: "这是一条足够长的短评，用于通过质量过滤的检验标准。".into(),
          usefulness: 12,
        }],
        ..Default::default()
      }],
      sources_douban: vec![],
      llm_usage: vec![(
        "gpt-test".into(),
        agent::TokenUsage { prompt_tokens: 100, completion_tokens: 50, total_tokens: 150 },
      )],
      fusion_model: Some("gpt-test".into()),
      fusion_error: None,
    };

    conn.execute_batch("CREATE TRIGGER fail_import BEFORE INSERT ON comments
      BEGIN SELECT RAISE(ABORT, 'rollback'); END;").unwrap();
    assert!(persist_import(&conn, &prepared).is_err());
    for table in ["books", "sources", "comments"] {
      let sql = format!("SELECT COUNT(*) FROM {table}");
      assert_eq!(conn.query_row(&sql, [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
    conn.execute_batch("DROP TRIGGER fail_import").unwrap();
    let id = persist_import(&conn, &prepared).unwrap();
    assert_eq!(db::get_book_detail(&conn, id).unwrap().unwrap().library_id.as_deref(), Some("target"));
    let detail = crate::db::get_book_detail(&conn, id).unwrap().unwrap();
    assert_eq!(detail.title, "钟表馆事件");
    assert_eq!(detail.author, "绫辻行人");
    assert_eq!(detail.tags, "本格推理, 推理小说");
    assert_eq!(detail.description.as_deref(), Some("无剧透简介"));
    assert_eq!(detail.series_name.as_deref(), Some("馆系列"));
    assert_eq!(detail.series_order, Some(3));
    assert_eq!(detail.clasp_ids.as_deref(), Some("[\"clasp-1\"]"));

    // 短评来自 clasp 来源并带来源定位
    let comments = crate::db::get_comments_for_book(&conn, id).unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].source, "claspclub");
    assert_eq!(comments[0].source_ref.as_deref(), Some("clasp-1"));

    // 来源项目已入库（clasp 在前，position 有序）
    let sources = crate::db::list_sources(&conn, id).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].kind, "clasp");
    assert_eq!(sources[0].position, 0);
    assert_eq!(sources[0].summary.as_deref(), Some("无剧透简介"));

    // LLM 用量已入库
    let usage = crate::db::get_llm_usage(&conn).unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, "gpt-test");
    assert_eq!(usage[0].calls, 1);
    assert_eq!(usage[0].total_tokens, 150);
  }

  /// EPUB 内嵌封面提取与落盘：带封面 → 字节 + 扩展名；无封面 → None
  #[test]
  fn test_epub_cover_fallback() {
    let dir = std::env::temp_dir().join(format!("mna-cov-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let with_cover = dir.join("with-cover.epub");
    let without = dir.join("no-cover.epub");
    rbook::Epub::builder()
      .identifier("urn:cov1")
      .title("书")
      .author("人")
      .language("zh")
      .cover_image(("cover.png", b"fake png bytes".to_vec()))
      .write()
      .save(&with_cover)
      .unwrap();
    rbook::Epub::builder()
      .identifier("urn:cov2")
      .title("书")
      .author("人")
      .language("zh")
      .chapter(rbook::epub::EpubChapter::new("c1").xhtml_body("<p>x</p>"))
      .write()
      .save(&without)
      .unwrap();

    // 有内嵌封面：字节与扩展名正确
    let (bytes, ext) = extract_epub_cover_bytes(&with_cover).unwrap();
    assert_eq!(bytes, b"fake png bytes");
    assert_eq!(ext, "png");

    // 落盘：内容去重（同内容复用同一文件）
    let saved = save_epub_cover(&with_cover, &dir, "k1").unwrap();
    assert_eq!(saved.extension().unwrap().to_string_lossy(), "png");
    assert_eq!(std::fs::read(&saved).unwrap(), b"fake png bytes");
    let saved2 = save_epub_cover(&with_cover, &dir, "k2").unwrap();
    assert_eq!(saved, saved2, "相同内容应复用同一文件");

    // 无内嵌封面：提取与落盘均为 None（降级不报错）
    assert!(extract_epub_cover_bytes(&without).is_none());
    assert!(save_epub_cover(&without, &dir, "k2").is_none());

    std::fs::remove_dir_all(&dir).ok();
  }

  /// 版本标签组装（来源预爬 editions JSON 用）：出版社·丛书·年份·装帧·译者
  #[test]
  fn test_edition_label() {
    let e: spider::ClaspEdition = serde_json::from_str(
      r#"{
        "isPrimary": false,
        "coverUrl": "https://example.com/douban-222.jpg",
        "publisher": "人民文学出版社",
        "imprint": { "name": "午夜文库", "publisherName": "新星出版社" },
        "publishedAt": "2013-04-01T00:00:00.000Z",
        "binding": "平装",
        "translator": "郑桥"
      }"#,
    )
    .unwrap();
    assert_eq!(edition_label(&e), "人民文学出版社 · 午夜文库 · 2013 · 平装 · 郑桥");

    // 丛书名与出版社相同 → 不重复；空字段全部忽略
    let e2: spider::ClaspEdition = serde_json::from_str(
      r#"{ "publisher": "新星出版社", "imprint": { "name": "新星出版社" } }"#,
    )
    .unwrap();
    assert_eq!(edition_label(&e2), "新星出版社");
  }

  /// 封面缺失扫描：NULL / 文件不存在 / 空文件 → 缺失；候选来源齐备
  #[test]
  fn test_find_missing_covers() {
    let dir = std::env::temp_dir().join(format!("mna-covrec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = crate::db::open_db(":memory:").unwrap();

    // 一本内嵌封面的 EPUB（书库副本）
    let lib = dir.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let epub = lib.join("zhong-biao-guan.epub");
    rbook::Epub::builder()
      .identifier("urn:covrec")
      .title("书")
      .author("人")
      .language("zh")
      .cover_image(("cover.png", b"fake png bytes".to_vec()))
      .write()
      .save(&epub)
      .unwrap();

    // a：无封面；b：指向不存在文件；c：指向空文件；d：正常（EPUB 副本 + 来源缓存）
    let a = db::insert_book(&conn, "无封面", "甲", "推理小说", "", "[]").unwrap();
    let b = db::insert_book(&conn, "路径悬空", "乙", "推理小说", "", "[]").unwrap();
    conn.execute(
      "UPDATE books SET cover_path = ?1 WHERE id = ?2",
      rusqlite::params![dir.join("gone.png").to_string_lossy(), b],
    )
    .unwrap();
    let c = db::insert_book(&conn, "空文件", "丙", "推理小说", "", "[]").unwrap();
    let empty = dir.join("empty.png");
    std::fs::write(&empty, b"").unwrap();
    conn.execute(
      "UPDATE books SET cover_path = ?1 WHERE id = ?2",
      rusqlite::params![empty.to_string_lossy(), c],
    )
    .unwrap();
    let d = db::insert_book(&conn, "正常", "丁", "推理小说", "", "[]").unwrap();
    let ok_cover = dir.join("ok.png");
    std::fs::write(&ok_cover, b"real bytes").unwrap();
    conn.execute(
      "UPDATE books SET cover_path = ?1, library_file = ?2 WHERE id = ?3",
      rusqlite::params![ok_cover.to_string_lossy(), "zhong-biao-guan.epub", d],
    )
    .unwrap();
    let _ = db::insert_source(
      &conn, d, "clasp", "clsp-1", 0, Some("来源书名"), None, None, None, None, None, None, None, None,
    );

    let missing = find_missing_covers(&conn);
    let ids: Vec<i64> = missing.iter().map(|m| m.book_id).collect();
    assert_eq!(ids, vec![a, b, c], "只有 a/b/c 缺失: {ids:?}");
    // d 不在缺失列表（文件存在且非空）
    assert!(!ids.contains(&d));

    // 候选：d 若缺失应有 EPUB 候选（书库副本）；a/b/c 无任何来源与 EPUB → 候选为空
    let m_a = &missing[0];
    assert!(m_a.candidates.source_local.is_empty());
    assert!(m_a.candidates.epub_paths.is_empty());
    assert!(m_a.old_path.is_none());

    std::fs::remove_dir_all(&dir).ok();
  }

  /// 封面恢复（本地路径）：EPUB 内嵌封面提取成功；来源本地缓存优先级最高
  #[tokio::test]
  async fn test_try_recover_cover_local() {
    let dir = std::env::temp_dir().join(format!("mna-covrec2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let epub = dir.join("book.epub");
    rbook::Epub::builder()
      .identifier("urn:covrec2")
      .title("书")
      .author("人")
      .language("zh")
      .cover_image(("cover.jpg", b"fake jpg bytes".to_vec()))
      .write()
      .save(&epub)
      .unwrap();

    let client = gui_http_client().unwrap();
    // 仅 EPUB 候选 → 提取内嵌封面
    let m = MissingCover {
      book_id: 1,
      title: "t".into(),
      old_path: None,
      candidates: CoverCandidates {
        epub_paths: vec![epub.clone()],
        ..Default::default()
      },
    };
    let (bytes, ext) = try_recover_cover(&m, None).await.expect("应从 EPUB 恢复");
    assert_eq!(bytes, b"fake jpg bytes");
    assert_eq!(ext, "jpg");

    // 来源本地缓存优先于 EPUB（内容不同以区分来源）
    let cached = dir.join("cached.png");
    std::fs::write(&cached, b"from source cache").unwrap();
    let m2 = MissingCover {
      book_id: 1,
      title: "t".into(),
      old_path: None,
      candidates: CoverCandidates {
        source_local: vec![cached],
        epub_paths: vec![epub],
        ..Default::default()
      },
    };
    let (bytes2, ext2) = try_recover_cover(&m2, None).await.expect("应恢复");
    assert_eq!(bytes2, b"from source cache", "本地缓存优先");
    assert_eq!(ext2, "png");

    // 无任何候选 → None（不 panic）
    let m3 = MissingCover {
      book_id: 2,
      title: "t".into(),
      old_path: None,
      candidates: CoverCandidates::default(),
    };
    assert!(try_recover_cover(&m3, Some(&client)).await.is_none());

    std::fs::remove_dir_all(&dir).ok();
  }
}
