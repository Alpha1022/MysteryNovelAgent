use std::path::Path;

/// 复制 EPUB 到书库并按规则重命名
///
/// 返回书库内的文件名（相对路径），原始文件保持不动
pub fn copy_into_library(
  library_path: &Path,
  epub_path: &Path,
  author: &str,
  title: &str,
  series: Option<(&str, Option<i64>)>,
) -> anyhow::Result<String> {
  copy_with_metadata(library_path, epub_path, author, title, series, |_| Ok(()))
}

/// 在书库中准备独立临时副本，写入元数据成功后才发布为正式 EPUB。
pub(crate) fn copy_with_metadata(
  library_path: &Path, epub_path: &Path, author: &str, title: &str,
  series: Option<(&str, Option<i64>)>, edit: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
  let mut staged = tempfile::NamedTempFile::new_in(library_path)?;
  std::io::copy(&mut std::fs::File::open(epub_path)?, &mut staged)?;
  let staged = staged.into_temp_path();
  edit(&staged)?;
  let name = to_ascii_filename(author, title, series);
  let dest = resolve_collision(library_path, &name);
  publish_new(staged, &dest)?;
  tracing::info!("已复制入书库: {}", dest.display());
  Ok(dest.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or(name))
}

fn publish_new(staged: tempfile::TempPath, dest: &Path) -> std::io::Result<()> {
  match staged.persist_noclobber(dest) {
    Ok(()) => Ok(()),
    // 部分 Android 公共存储不支持 RENAME_NOREPLACE 及硬链接。
    #[cfg(target_os = "android")]
    Err(e) if matches!(e.error.kind(), std::io::ErrorKind::PermissionDenied
      | std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported) => {
      publish_reserved(e.path, dest)
    }
    Err(e) => Err(e.error),
  }
}

#[cfg(any(target_os = "android", test))]
fn publish_reserved(staged: tempfile::TempPath, dest: &Path) -> std::io::Result<()> {
  // 原子地占用一个尚不存在的文件名，随后将临时副本替换到这个空文件。
  drop(std::fs::File::create_new(dest)?);
  if let Err(e) = staged.persist(dest) {
    if dest.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() == 0)
      && let Err(cleanup) = std::fs::remove_file(dest)
    {
      tracing::warn!("清理书库占位文件失败: {cleanup}");
    }
    return Err(e.error);
  }
  Ok(())
}

/// 生成 ASCII 化的 EPUB 文件名
/// 系列书在 `{作者拼音}-{书名拼音}.epub` 前加 `[系列拼音-N]`，无卷号时只加 `[系列拼音]`。
pub fn to_ascii_filename(
  author: &str,
  title: &str,
  series: Option<(&str, Option<i64>)>,
) -> String {
  let author_slug = slugify(author);
  let title_slug = slugify(title);

  let mut name = match series.filter(|(s, _)| !s.trim().is_empty()) {
    Some((s, Some(n))) => format!("[{}-{}] {}-{}", slugify(s), n, author_slug, title_slug),
    Some((s, None)) => format!("[{}] {}-{}", slugify(s), author_slug, title_slug),
    None => format!("{author_slug}-{title_slug}"),
  };

  if name.is_empty() {
    name = "untitled".to_string();
  }
  format!("{name}.epub")
}

/// 将字符串转为拼音 slug：汉字转拼音（音节间连字符），仅保留字母数字，其余转连字符
///
/// 韵母 ü（含带调 ǖǘǚǜ）转为 v（如「吕」→ lv）
pub fn slugify(s: &str) -> String {
  use pinyin::ToPinyin;

  let plain = |p: &str| -> String {
    p.chars()
      .map(|c| match c {
        'ü' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' => 'v',
        other => other,
      })
      .collect()
  };

  let mut out = String::new();
  let mut last_sep = true; // 起始为 true，避免开头出现连字符

  // to_pinyin() 与 chars() 一一对应：汉字产出 Some(拼音)，其他产出 None
  for (ch, py) in s.chars().zip(s.to_pinyin()) {
    match py {
      Some(p) => {
        if !last_sep && !out.is_empty() {
          out.push('-');
        }
        out.push_str(&plain(p.plain()));
        out.push('-');
        last_sep = true;
      }
      None => {
        if ch.is_ascii_alphanumeric() {
          out.push(ch.to_ascii_lowercase());
          last_sep = false;
        } else if !last_sep && !out.is_empty() {
          out.push('-');
          last_sep = true;
        }
      }
    }
  }

  out.trim_matches('-').to_string()
}

/// 处理文件名冲突：若已存在则追加 `-2`、`-3` ...
pub fn resolve_collision(dir: &Path, name: &str) -> std::path::PathBuf {
  let candidate = dir.join(name);
  if !candidate.exists() && !candidate.is_symlink() {
    return candidate;
  }

  let stem = name.strip_suffix(".epub").unwrap_or(name);
  for i in 2..1000 {
    let candidate = dir.join(format!("{stem}-{i}.epub"));
    if !candidate.exists() && !candidate.is_symlink() {
      return candidate;
    }
  }
  dir.join(format!("{stem}-{}.epub", std::process::id()))
}

/// 迁移书库时保留旧目录，并拒绝递归复制、符号链接以及同名不同内容文件。
pub fn migrate_library(src: &Path, dst: &Path) -> anyhow::Result<()> {
  let source = dunce::canonicalize(src)?;
  // 先检查可解析的上级目录，防止在源目录下新建迁移目标。
  let parent = dst.ancestors().find(|p| p.exists()).unwrap_or(Path::new("."));
  anyhow::ensure!(!dunce::canonicalize(parent)?.starts_with(&source),
    "目标目录不能是当前书库或其子目录");
  std::fs::create_dir_all(dst)?;
  let target = dunce::canonicalize(dst)?;
  anyhow::ensure!(!target.starts_with(&source) && !source.starts_with(&target),
    "原目录与目标目录不能相互包含");
  copy_library_tree(&source, &target)
}

fn copy_library_tree(src: &Path, dst: &Path) -> anyhow::Result<()> {
  use std::fs::File;
  use sha2::{Digest, Sha256};
  for entry in std::fs::read_dir(src)? {
    let entry = entry?;
    let ty = entry.file_type()?;
    let dest = dst.join(entry.file_name());
    anyhow::ensure!(!dest.is_symlink() && (ty.is_dir() || ty.is_file()),
      "不能迁移符号链接或特殊文件 {}", dest.display());
    if ty.is_dir() {
      std::fs::create_dir_all(&dest)?;
      copy_library_tree(&entry.path(), &dest)?;
      continue;
    }
    let hash = |p: &Path| -> std::io::Result<_> {
      let mut digest = Sha256::new();
      std::io::copy(&mut File::open(p)?, &mut digest)?;
      Ok(digest.finalize())
    };
    if dest.try_exists()? {
      anyhow::ensure!(dest.is_file() && hash(&entry.path())? == hash(&dest)?,
        "目标已有同名不同内容的文件 {}，已保留原文件", dest.display());
      continue;
    }
    let mut file = tempfile::NamedTempFile::new_in(dst)?;
    std::io::copy(&mut File::open(entry.path())?, &mut file)?;
    file.as_file().sync_all()?;
    publish_new(file.into_temp_path(), &dest)?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reserved_copy_cannot_overwrite_an_existing_book() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("book.epub");
    for bytes in [b"first", b"other"] {
      let staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
      std::fs::write(&staged, bytes).unwrap();
      let result = publish_reserved(staged, &path);
      assert_eq!(result.is_ok(), bytes == b"first");
      assert_eq!(std::fs::read(&path).unwrap(), b"first");
    }
  }

  #[test]
  fn failed_metadata_never_publishes_an_incomplete_book() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("a-b.epub");
    std::fs::write(&original, b"original").unwrap();
    let failed = copy_with_metadata(dir.path(), &original, "a", "b", None, |copy| {
      std::fs::write(copy, b"incomplete")?;
      anyhow::bail!("写入失败")
    });
    assert!(failed.is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let name = copy_into_library(dir.path(), &original, "a", "b", None).unwrap();
    assert_eq!(name, "a-b-2.epub");
    assert_eq!(std::fs::read(&original).unwrap(), b"original");
  }

  #[test]
  fn migration_rejects_nested_paths_and_never_overwrites_different_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("old");
    let new = temp.path().join("new");
    std::fs::create_dir_all(old.join("covers")).unwrap();
    std::fs::write(old.join("book.epub"), b"old").unwrap();
    std::fs::write(old.join("covers/a.jpg"), b"cover").unwrap();
    assert!(migrate_library(&old, &old.join("sub")).is_err());
    assert!(!old.join("sub").exists());
    migrate_library(&old, &new).unwrap();
    migrate_library(&old, &new).unwrap();
    assert_eq!(std::fs::read(new.join("covers/a.jpg")).unwrap(), b"cover");
    std::fs::write(new.join("book.epub"), b"new").unwrap();
    assert!(migrate_library(&old, &new).is_err());
    assert_eq!(std::fs::read(old.join("book.epub")).unwrap(), b"old");
    assert_eq!(std::fs::read(new.join("book.epub")).unwrap(), b"new");
  }

  #[test]
  fn test_slugify() {
    // 注意：「辻」是日文汉字，拼音库映射为 shi
    assert_eq!(slugify("绫辻行人"), "ling-shi-xing-ren");
    assert!(slugify("Agatha Christie").contains("agatha"));
    assert!(!slugify("钟表馆事件：修").contains('：'));
    assert!(slugify("钟表馆事件").is_ascii());
    // 韵母 ü 转 v
    assert_eq!(slugify("吕布"), "lv-bu");
    assert_eq!(slugify("绿色"), "lv-se");
  }

  #[test]
  fn test_filename() {
    let name = to_ascii_filename("绫辻行人", "钟表馆事件", Some(("馆系列", Some(3))));
    assert!(name.starts_with("[guan-xi-lie-3]"));
    assert!(name.ends_with(".epub"));
    assert!(name.is_ascii());
    assert_eq!(to_ascii_filename("A", "B", Some(("S", None))), "[s] a-b.epub");
    assert_eq!(to_ascii_filename("A", "B", Some(("S", Some(1)))), "[s-1] a-b.epub");
    assert_eq!(to_ascii_filename("A", "B", Some(("  ", None))), "a-b.epub");
  }
}
