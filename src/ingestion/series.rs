//! 新导入和编辑走 rbook。旧书批量补齐时只替换 OPF 的系列节点，保留其他资源的原始压缩数据。

use std::collections::HashSet;
use std::io::{BufReader, Read, Write};
use std::path::Path;

use anyhow::{Context, ensure};
use quick_xml::events::Event;

/// 同步书库副本中的系列。Readest 优先使用 EPUB 3 系列，其次读取 Calibre 的 name/content。
/// 删除旧系列时保留同属 belongs-to-collection 的普通文集、套装等其他集合。
pub(super) fn set_epub_series(epub: &mut rbook::Epub, series: Option<(&str, Option<i64>)>) {
  use rbook::epub::metadata::DetachedEpubMetaEntry as Meta;

  epub.metadata_mut().retain(|entry| match entry.property().as_str() {
    "calibre:series" | "calibre:series_index" => false,
    "belongs-to-collection" => !is_series(&entry),
    _ => true,
  });
  let Some((name, order)) = series.filter(|(name, _)| !name.trim().is_empty()) else {
    return;
  };
  let name = name.trim();
  // rbook 的 (property, value) 元组会写成 <meta property="…">，不能用于 Calibre。
  let is_epub3 = epub.metadata().version().is_epub3();
  let mut metadata = epub.metadata_mut();
  metadata.push(Meta::meta_name("calibre:series").value(name));
  if let Some(index) = order {
    metadata.push(Meta::meta_name("calibre:series_index").value(index.to_string()));
  }
  // foliate-js 的 tidy 会把只有 name 的 EPUB 3 系列折叠为字符串，Readest 再取
  // series.name 时会丢失系列。缺卷号时只用它的 Calibre 回退，不能伪造第 1 卷。
  if is_epub3 && let Some(index) = order {
    metadata.push(Meta::meta("belongs-to-collection")
      .value(name)
      .refinement(("collection-type", "series"))
      .refinement(("group-position", index.to_string())));
  }
}

/// 仅在当前书库副本缺少兼容字段时修复。返回 false 表示已经兼容，文件保持逐字节不变。
pub fn repair_library_series(
  library: &Path, file: &str, name: &str, order: Option<i64>,
) -> anyhow::Result<bool> {
  ensure!(
    !file.contains(['/', '\\', ':', '\0']) && file.to_ascii_lowercase().ends_with(".epub"),
    "非法书库文件名"
  );
  let path = library.join(file);
  let name = name.trim();
  ensure!(!name.is_empty(), "缺少系列名");
  let before = path.symlink_metadata()?;
  ensure!(before.is_file(), "跳过非普通文件");
  let modified = before.modified()?;
  let book = rbook::Epub::open(&path)?;
  if matches_series(&book, name, order) {
    return Ok(false);
  }
  let opf = book.package().location().decode().trim_start_matches('/').to_owned();
  let mut zip = zip::ZipArchive::new(BufReader::new(std::fs::File::open(&path)?))?;
  ensure!(zip.index_for_name("META-INF/signatures.xml").is_none(), "跳过带数字签名的 EPUB");
  let mut xml = String::new();
  zip.by_name(&opf)?.take(16 * 1024 * 1024 + 1).read_to_string(&mut xml)?;
  ensure!(xml.len() <= 16 * 1024 * 1024, "OPF 文件过大");
  let patched = patch_series_xml(&xml, &book, name, order)?;
  drop(book);

  let mut tmp = tempfile::NamedTempFile::new_in(library)?;
  let mut writer = zip::ZipWriter::new(tmp.as_file_mut());
  writer.set_raw_comment(zip.comment().into())?;
  for i in 0..zip.len() {
    let entry = zip.by_index(i)?;
    if entry.name() == opf {
      writer.start_file(&opf, entry.options())?;
      writer.write_all(patched.as_bytes())?;
    } else {
      writer.raw_copy_file(entry)?;
    }
  }
  writer.finish()?.sync_all()?;
  drop(zip);
  let check = rbook::Epub::open(tmp.path()).context("无法重新打开修复副本")?;
  ensure!(matches_series(&check, name, order), "校验系列和卷号失败");
  drop(check);
  let now = path.symlink_metadata()?;
  ensure!(now.is_file() && now.len() == before.len() && now.modified()? == modified,
    "书库文件已变化，请稍后重试");
  tmp.persist(&path)?;
  Ok(true)
}

fn matches_series(book: &rbook::Epub, name: &str, order: Option<i64>) -> bool {
  let meta = book.metadata();
  let legacy = |key, value: Option<&str>| {
    let mut entries = meta.by_property(key);
    match (entries.next(), value) {
      (None, None) => true,
      (Some(item), Some(value)) => item.kind().is_epub2_meta()
        && item.value() == value && entries.next().is_none(),
      _ => false,
    }
  };
  let index = order.map(|i| i.to_string());
  if !legacy("calibre:series", Some(name)) || !legacy("calibre:series_index", index.as_deref()) {
    return false;
  }
  if !meta.version().is_epub3() {
    return true;
  }
  let mut series = meta.by_property("belongs-to-collection").filter(is_series);
  if order.is_none() {
    return series.next().is_none();
  }
  let Some(item) = series.next() else { return false };
  let mut positions = item.refinements().by_property("group-position");
  item.value() == name && series.next().is_none()
    && positions.next().map(|m| m.value()) == index.as_deref() && positions.next().is_none()
}

fn is_series(entry: &rbook::epub::metadata::EpubMetaEntry<'_>) -> bool {
  entry.refinements().by_property("collection-type").any(|t| t.value().trim() == "series")
}

/// 通过 XML 事件定位字节区间。跳过非系列集合、作者角色等其他 refines，避免重排或重写正文。
fn patch_series_xml(
  xml: &str, book: &rbook::Epub, name: &str, order: Option<i64>,
) -> anyhow::Result<String> {
  use quick_xml::escape::escape;
  let meta = book.metadata();
  let ids: HashSet<_> = meta.by_property("belongs-to-collection").filter(is_series)
    .filter_map(|m| m.id()).collect();
  let mut reader = quick_xml::Reader::from_str(xml);
  let mut output = String::with_capacity(xml.len() + 300);
  let mut copied = 0;
  let mut in_metadata = false;
  loop {
    let start = reader.buffer_position() as usize;
    let event = reader.read_event()?;
    match &event {
      Event::Start(e) if e.local_name().as_ref() == b"metadata" => in_metadata = true,
      Event::Start(e) | Event::Empty(e) if in_metadata && e.local_name().as_ref() == b"meta" => {
        let mut remove = false;
        for attr in e.attributes() {
          let attr = attr?;
          let value = attr.decoded_and_normalized_value(quick_xml::XmlVersion::Implicit1_0, reader.decoder())?;
          remove |= match attr.key.as_ref() {
            b"name" | b"property" => matches!(value.as_ref(), "calibre:series" | "calibre:series_index"),
            b"id" => ids.contains(value.as_ref()),
            b"refines" => value.strip_prefix('#').is_some_and(|id| ids.contains(id)),
            _ => false,
          };
        }
        if remove {
          if matches!(event, Event::Start(_)) {
            reader.read_to_end(e.name())?;
          }
          output.push_str(&xml[copied..start]);
          copied = reader.buffer_position() as usize;
        }
      }
      Event::End(e) if in_metadata && e.local_name().as_ref() == b"metadata" => {
        let prefix = e.name().prefix().map(|p| std::str::from_utf8(p.as_ref()).map(|p| format!("{p}:")))
          .transpose()?.unwrap_or_default();
        let tag = format!("{prefix}meta");
        output.push_str(&xml[copied..start]);
        let name = escape(name);
        output.push_str(&format!(r#"<{tag} name="calibre:series" content="{name}"/>"#));
        if let Some(index) = order {
          output.push_str(&format!(r#"<{tag} name="calibre:series_index" content="{index}"/>"#));
        }
        if meta.version().is_epub3() && let Some(index) = order {
          let mut id = "mna-series".to_string();
          while xml.contains(&id) { id.push('x'); }
          output.push_str(&format!(r##"<{tag} property="belongs-to-collection" id="{id}">{name}</{tag}><{tag} refines="#{id}" property="collection-type">series</{tag}>"##));
          output.push_str(&format!(r##"<{tag} refines="#{id}" property="group-position">{index}</{tag}>"##));
        }
        output.push_str(&xml[start..]);
        return Ok(output);
      }
      Event::Eof => anyhow::bail!("未找到 EPUB metadata"),
      _ => {}
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use rbook::epub::metadata::{DetachedEpubMetaEntry as Meta, EpubVersion};

  fn non_opf(path: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut entries = std::collections::BTreeMap::new();
    for i in 0..zip.len() {
      let mut entry = zip.by_index(i).unwrap();
      if !entry.name().ends_with(".opf") {
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        entries.insert(entry.name().to_owned(), bytes);
      }
    }
    entries
  }

  #[test]
  fn repairs_only_series_nodes_and_skips_the_second_run() {
    for version in [EpubVersion::EPUB2, EpubVersion::EPUB3] {
      let dir = tempfile::tempdir().unwrap();
      let file = "old.epub";
      let path = dir.path().join(file);
      rbook::Epub::builder().version(version)
        .identifier("urn:series-repair").title("原书名").language("zh")
        .meta(("calibre:series", "旧写法"))
        .meta(("calibre:series_index", "77"))
        .meta(Meta::meta("belongs-to-collection").id("mna-series").value("其他文集")
          .refinement(("collection-type", "set")).refinement(("group-position", "8")))
        .meta(Meta::meta("belongs-to-collection").id("old").value("错误系列")
          .refinement(("collection-type", "series")).refinement(("group-position", "2")))
        .chapter(rbook::epub::EpubChapter::new("ch1").xhtml_body("<p>不变的正文</p>"))
        .write().save(&path).unwrap();
      let files = non_opf(&path);
      let name = "侦探 & <助手> \"档案\"";
      for order in [Some(6), None, Some(7)] {
        assert!(repair_library_series(dir.path(), file, name, order).unwrap());
        let bytes = std::fs::read(&path).unwrap();
        assert!(!repair_library_series(dir.path(), file, name, order).unwrap());
        assert_eq!(bytes, std::fs::read(&path).unwrap());
        assert_eq!(files, non_opf(&path));
        let book = rbook::Epub::open(&path).unwrap();
        let meta = book.metadata();
        assert_eq!(meta.version(), version);
        assert_eq!(meta.title().unwrap().value(), "原书名");
        if version.is_epub3() {
          let other = meta.by_id("mna-series").unwrap();
          assert_eq!(other.value(), "其他文集");
          assert_eq!(other.refinements().by_property("group-position").next().unwrap().value(), "8");
          assert!(meta.by_id("old").is_none());
          assert_eq!(meta.by_property("belongs-to-collection").filter(is_series).count(),
            usize::from(order.is_some()));
        }
      }
    }
  }

  #[test]
  fn repair_rejects_non_library_paths_and_preserves_invalid_files() {
    let dir = tempfile::tempdir().unwrap();
    let broken = dir.path().join("broken.epub");
    std::fs::write(&broken, b"incomplete").unwrap();
    for name in ["../outside.epub", r"..\outside.epub", "/file.epub", "data.db", "file:alt.epub", "broken.epub"] {
      assert!(repair_library_series(dir.path(), name, "系列", Some(2)).is_err());
    }
    assert_eq!(std::fs::read(&broken).unwrap(), b"incomplete");
  }
}
