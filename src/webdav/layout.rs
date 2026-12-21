//! 坚果云的 PROPFIND 返回上限包含目录。沿用已有路径，只把新增的溢出项放进保留子目录。
//! 本地目录保持平铺，绝不把远端 href 或清单中的任意路径拼到本机。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

use super::{COVERS_DIR, DB_FILE_NAME, DavClient, FileJob, MANIFEST_NAME, RemoteFiles, dav_method, encode_seg};

const LIMIT: usize = 750;
// 留出目录本身、数据库、缓存清单、封面目录及后续分目录的空间。
const TARGET: usize = 700;
const PREFIX: &str = "mna-part-";

fn is_part(name: &str) -> bool {
  name.strip_prefix(PREFIX).is_some_and(|n| n.len() == 4 && n.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Default, Debug)]
pub(super) struct Listing {
  pub(super) files: RemoteFiles,
  pub(super) dirs: HashSet<String>,
  /// 原始 response 数，包括目录自身、隐藏项和非 EPUB 文件。
  pub(super) count: usize,
  pub(super) limited: bool,
  parts: BTreeMap<String, usize>,
}

impl std::ops::Deref for Listing {
  type Target = RemoteFiles;

  fn deref(&self) -> &Self::Target {
    &self.files
  }
}

impl Listing {
  pub(super) fn new(limited: bool) -> Self {
    Self { limited, ..Default::default() }
  }

  pub(super) fn partitioned(&self) -> bool {
    !self.parts.is_empty()
  }

  /// Windows 和部分手机存储会将仅大小写不同的两个路径指向同一文件。
  /// 若继续覆盖同步，删除「旧名」时可能同时删除刚下载的新文件。
  pub(super) fn check_names(&self, local: &[(String, PathBuf)], cover: bool) -> Result<()> {
    let mut names = HashMap::new();
    for name in self.keys().filter(|s| if cover { crate::db::is_cover_name(s) } else {
      s.to_ascii_lowercase().ends_with(".epub")
    }).chain(local.iter().map(|(name, _)| name)) {
      if let Some(previous) = names.insert(name.to_lowercase(), name) {
        ensure!(previous == name, "文件名仅大小写不同，已停止同步，请先统一 {previous} 与 {name}");
      }
    }
    Ok(())
  }

  pub(super) fn check_count(&self) -> Result<()> {
    ensure!(!self.limited || self.count < LIMIT,
      "坚果云目录返回了至少 750 项，无法确定列表是否完整，已停止同步。请从完整书库推送到新的远程目录，或先在坚果云客户端拆分旧目录。");
    Ok(())
  }

  fn reserve(&self, cover: bool) -> usize {
    if cover {
      return 0;
    }
    usize::from(!self.dirs.contains(COVERS_DIR)) + usize::from(!self.contains_key(DB_FILE_NAME))
      + usize::from(!self.contains_key(MANIFEST_NAME))
  }

  pub(super) fn check_room(&self, cover: bool) -> Result<()> {
    // 有些服务端不列出目录本身，为其预留一项。
    ensure!(!self.limited || self.count + self.reserve(cover) + 1 < LIMIT,
      "坚果云目录已接近 750 项上限，无法安全添加同步文件，请改用新的远程目录");
    Ok(())
  }

  /// 只读取本应用的一级分目录。任何分目录丢失、重复或不完整都禁止进入传输及清理。
  pub(super) async fn expand(&mut self, client: &DavClient, url: &str, cover: bool) -> Result<()> {
    self.limited |= self.dirs.iter().any(|d| is_part(d));
    self.check_count()?;
    for part in self.dirs.iter().filter(|d| is_part(d)) {
      client.cancel.check()?;
      let mut sub = client.list_dir(&format!("{url}/{part}")).await?
        .with_context(|| format!("云端分目录 {part} 已丢失，请重新同步"))?;
      sub.limited = true;
      sub.check_count()?;
      ensure!(sub.dirs.iter().all(|name| name == part), "云端分目录 {part} 含意外的嵌套目录，已停止同步");
      self.parts.insert(part.clone(), sub.count);
      for (name, mut file) in sub.files {
        ensure!(cover || name.to_ascii_lowercase().ends_with(".epub"),
          "云端书籍分目录 {part} 中存在意外文件 {name}，已停止同步");
        file.part = Some(part.clone());
        ensure!(self.files.insert(name.clone(), file).is_none(),
          "云端存在多个同名文件 {name}，请先核对目录");
      }
    }
    Ok(())
  }

  /// 规划时不提前扣除稍后才删除的旧文件，保证在任意一步断网都能重新列出全部目录。
  pub(super) fn plan_push(
    &self, local: &[(String, PathBuf)], cover: bool,
  ) -> Result<(Vec<FileJob>, Vec<String>)> {
    self.check_names(local, cover)?;
    self.check_room(cover)?;
    let mut count = self.count + self.reserve(cover);
    let mut parts = self.parts.clone();
    let mut create = Vec::new();
    let mut jobs = Vec::with_capacity(local.len());
    for (name, path) in local {
      ensure!(!self.dirs.contains(name), "云端目录与本地文件重名：{name}");
      let remote = self.get(name);
      let mut job = FileJob::new(name, path.clone(), remote, cover);
      if self.limited && remote.is_none() {
        if count < TARGET {
          count += 1;
        } else {
          let part = if let Some((key, size)) = parts.iter_mut().find(|(_, n)| **n < TARGET) {
            *size += 1;
            key.clone()
          } else {
            ensure!(count + 2 < LIMIT, "坚果云目录空间不足，无法安全创建下一个分目录");
            let key = (1..=9999).map(|i| format!("{PREFIX}{i:04}"))
              .find(|p| !parts.contains_key(p) && !self.files.contains_key(p))
              .context("坚果云分目录已满")?;
            count += 1;
            parts.insert(key.clone(), 1);
            create.push(key.clone());
            key
          };
          job.key = file_key(name, cover, Some(&part));
        }
      }
      jobs.push(job);
    }
    Ok((jobs, create))
  }
}

/// 缓存键、下载、上传及删除使用同一相对路径。
pub(super) fn file_key(name: &str, cover: bool, part: Option<&str>) -> String {
  let prefix = if cover { "covers/" } else { "" };
  let file = encode_seg(name);
  match part {
    Some(part) => format!("{prefix}{part}/{file}"),
    None => format!("{prefix}{file}"),
  }
}

impl DavClient {
  pub(super) async fn create_parts(&self, parts: &[String], cover: bool) -> Result<()> {
    let prefix = if cover { "covers/" } else { "" };
    for part in parts {
      self.cancel.check()?;
      let url = format!("{}/{prefix}{part}", self.base);
      let result = self.send(self.req(dav_method("MKCOL")?, &url)).await?;
      ensure!(result.status().is_success(),
        "创建云端分目录 {prefix}{part} 失败（HTTP {}），请重新同步", result.status());
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::webdav::{EtagFormat, parse_propfind, RemoteFile};

  fn directory(count: usize) -> String {
    let mut xml = String::from("<multistatus>");
    for i in 0..count {
      let suffix = if i % 2 == 0 { ".epub" } else { "/" };
      xml += &format!("<response><href>/dav/{i}{suffix}</href></response>");
    }
    xml + "</multistatus>"
  }

  #[test]
  fn counts_all_responses_even_for_well_formed_pages() {
    let below = parse_propfind(&directory(749), EtagFormat::Jianguoyun).unwrap();
    assert_eq!((below.count, below.len()), (749, 375));
    for count in [750, 751] {
      let xml = directory(count);
      assert!(parse_propfind(&xml, EtagFormat::Jianguoyun).unwrap_err().to_string().contains("750"));
      assert_eq!(parse_propfind(&xml, EtagFormat::Standard).unwrap().count, count);
    }
    for status in [403, 404, 507] {
      let xml = format!("<multistatus><response><href>/x</href><status>HTTP/1.1 {status} Error</status></response></multistatus>");
      assert!(parse_propfind(&xml, EtagFormat::Standard).is_err());
    }
  }

  #[test]
  fn case_only_renames_cannot_delete_a_download() {
    let listing = parse_propfind(
      "<multistatus><response><href>/dav/Book.epub</href></response></multistatus>",
      EtagFormat::Standard,
    ).unwrap();
    assert!(listing.check_names(&[("book.epub".into(), PathBuf::new())], false).is_err());
    assert!(listing.check_names(&[("Book.epub".into(), PathBuf::new())], false).is_ok());
  }

  #[test]
  fn large_push_reserves_space_for_directories_and_preserves_existing_keys() {
    let local: Vec<_> = (0..2200).map(|i| (format!("{i}.epub"), PathBuf::new())).collect();
    let mut listing = Listing { limited: true, ..Default::default() };
    let (jobs, dirs) = listing.plan_push(&local, false).unwrap();
    assert_eq!(dirs.len(), 3);
    assert_eq!(jobs[0].key, "0.epub");
    assert_eq!(jobs[697].key, "mna-part-0001/697.epub");
    for dir in &dirs {
      assert!(jobs.iter().filter(|j| j.key.starts_with(dir)).count() <= TARGET);
    }
    let (covers, _) = listing.plan_push(&local, true).unwrap();
    assert_eq!(covers[700].key, "covers/mna-part-0001/700.epub");
    listing.files.insert("0.epub".into(), RemoteFile {
      part: Some(dirs[2].clone()), ..Default::default()
    });
    let (again, _) = listing.plan_push(&local[..1], false).unwrap();
    assert_eq!(again[0].key, "mna-part-0003/0.epub");
    listing.count = 749;
    assert!(listing.plan_push(&local, false).is_err());
    let (flat, dirs) = Listing::default().plan_push(&local, false).unwrap();
    assert!(dirs.is_empty());
    assert_eq!(flat[2199].key, "2199.epub");
  }
}
