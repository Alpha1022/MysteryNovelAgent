//! 修复 OPF 的本地资源引用，保持 ZIP 中大小写不同的路径和未改动的 XML 原文。

use std::collections::{HashMap, HashSet};

use quick_xml::events::Event;

use super::resolve_href;

fn normalized_path(href: &str, dir: &str, files: &HashSet<String>) -> Option<String> {
  let raw = href.trim();
  // 联网资源和 data URI 不对应 ZIP 文件。只校验本地的相对路径与根路径。
  if raw.starts_with("//") || raw.split('/').next()?.contains(':') {
    return None;
  }
  let path = raw.split(['?', '#']).next()?;
  if path.is_empty() {
    return None;
  }
  let literal = resolve_href(dir, path);
  let decoded = percent_encoding::percent_decode_str(path).decode_utf8().ok()?;
  let resolved = resolve_href(dir, &decoded);
  // 部分旧制作工具在 ZIP 内也使用了编码后的字面文件名。
  Some(if files.contains(&resolved) { resolved } else { literal })
}

fn repair(xml: &str, files: &HashSet<String>, dir: &str) -> anyhow::Result<Option<String>> {
  let mut reader = quick_xml::Reader::from_str(xml);
  let mut seen: HashMap<String, String> = HashMap::new();
  let mut removed = HashSet::new();
  let mut aliases = HashMap::new();
  let (mut manifest, mut spine) = (false, false);
  let mut output = String::new();
  let mut copied = 0;
  loop {
    let start = reader.buffer_position() as usize;
    let event = reader.read_event()?;
    match &event {
      Event::Start(e) if e.local_name().as_ref() == b"manifest" => manifest = true,
      Event::End(e) if e.local_name().as_ref() == b"manifest" => manifest = false,
      Event::Start(e) if e.local_name().as_ref() == b"spine" => spine = true,
      Event::End(e) if e.local_name().as_ref() == b"spine" => spine = false,
      Event::Start(e) | Event::Empty(e) => {
        let is_item = manifest && e.local_name().as_ref() == b"item";
        let is_ref = spine && e.local_name().as_ref() == b"itemref";
        if !is_item && !is_ref {
          continue;
        }
        let attr = |key: &str| -> anyhow::Result<String> {
          let Some(a) = e.try_get_attribute(key)? else { return Ok(String::new()) };
          Ok(a.decoded_and_normalized_value(quick_xml::XmlVersion::Implicit1_0, reader.decoder())?.into_owned())
        };
        if is_item {
          let Some(path) = normalized_path(&attr("href")?, dir, files) else { continue };
          let id = attr("id")?;
          if !files.contains(&path) {
            if !id.is_empty() {
              removed.insert(id);
            }
          } else if let Some(first) = seen.get(&path) {
            if first.is_empty() {
              continue;
            }
            if !id.is_empty() && first != &id {
              aliases.insert(id, first.clone());
            }
          } else {
            seen.insert(path, id);
            continue;
          }
        } else {
          let id = attr("idref")?;
          // 多条 manifest 记录可能指向同一章。保留阅读顺序，改指向保留的 ID。
          if let Some(target) = aliases.get(&id) {
            let mut tag = e.to_owned();
            tag.clear_attributes();
            for a in e.attributes() {
              let a = a?;
              if a.key.as_ref() == b"idref" {
                tag.push_attribute(("idref", target.as_str()));
              } else {
                tag.push_attribute(a);
              }
            }
            output.push_str(&xml[copied..start]);
            output.push('<');
            output.push_str(std::str::from_utf8(&tag)?);
            output.push_str(if matches!(event, Event::Empty(_)) { "/>" } else { ">" });
            copied = reader.buffer_position() as usize;
            continue;
          }
          if !removed.contains(&id) {
            continue;
          }
        }
        if matches!(event, Event::Start(_)) {
          reader.read_to_end(e.name())?;
        }
        output.push_str(&xml[copied..start]);
        copied = reader.buffer_position() as usize;
      }
      Event::Eof => break,
      _ => {}
    }
  }
  if copied == 0 {
    return Ok(None);
  }
  output.push_str(&xml[copied..]);
  Ok(Some(output))
}

fn try_repair(xml: &str, files: &HashSet<String>, dir: &str) -> Option<String> {
  repair(xml, files, dir).unwrap_or_else(|e| {
    tracing::warn!("解析 OPF 失败，保留原始内容：{e}");
    None
  })
}

pub(super) fn opf_needs_fix(xml: &str, files: &HashSet<String>, dir: &str) -> bool {
  try_repair(xml, files, dir).is_some()
}

pub(super) fn fix_opf(xml: &str, files: &HashSet<String>, dir: &str) -> String {
  try_repair(xml, files, dir).unwrap_or_else(|| xml.to_owned())
}
