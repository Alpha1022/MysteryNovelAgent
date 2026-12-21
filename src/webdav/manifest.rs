//! 书库的可丢弃哈希清单。只按本次目录和文件任务中的键查询，不从清单生成路径。

use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{DavClient, FileHash, RemoteFile, SyncCancel, response_etag};

pub(super) const MANIFEST_NAME: &str = "mystery_novel.hashes.v1.json";
const MAX_BYTES: usize = 8 * 1024 * 1024;
const VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
struct Entry {
  size: u64,
  etag: String,
  sha256: String,
}

#[derive(Default)]
pub(super) struct HashManifest(BTreeMap<String, Entry>);

#[derive(Serialize, Deserialize)]
struct Document {
  version: u8,
  // 校验规范序列化的文件表，避免损坏的缓存被当作有效内容摘要。
  checksum: String,
  files: BTreeMap<String, Entry>,
}

impl HashManifest {
  pub(super) fn is_empty(&self) -> bool {
    self.0.is_empty()
  }

  pub(super) fn insert(&mut self, key: &str, size: Option<u64>, etag: Option<&str>, hash: FileHash) {
    let (Some(size), Some(etag)) = (size, etag) else { return };
    self.0.insert(key.into(), Entry {
      size,
      etag: etag.into(),
      sha256: format!("{:x}", sha2::digest::Output::<Sha256>::from(hash)),
    });
  }

  /// 目录列表已经排除了弱标识；缺少长度、版本不一致或摘要无效时逐文件回退。
  pub(super) fn lookup(&self, key: &str, remote: &RemoteFile) -> Option<FileHash> {
    let entry = self.0.get(key)?;
    if remote.size? != entry.size || remote.etag.as_ref()? != &entry.etag {
      return None;
    }
    if entry.sha256.len() != 64 || !entry.sha256.is_ascii() {
      return None;
    }
    let mut hash = [0; 32];
    for (i, byte) in hash.iter_mut().enumerate() {
      *byte = u8::from_str_radix(&entry.sha256[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(hash)
  }

  fn checksum(files: &BTreeMap<String, Entry>) -> anyhow::Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(files)?)))
  }

  pub(super) fn encode(self) -> anyhow::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&Document {
      version: VERSION,
      checksum: Self::checksum(&self.0)?,
      files: self.0,
    })?;
    ensure!(bytes.len() <= MAX_BYTES, "哈希清单超出大小上限");
    Ok(bytes)
  }

  fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
    let doc: Document = serde_json::from_slice(bytes).context("哈希清单格式错误")?;
    ensure!(doc.version == VERSION, "不支持的哈希清单版本");
    ensure!(Self::checksum(&doc.files)? == doc.checksum, "哈希清单校验失败");
    Ok(Self(doc.files))
  }

  /// 清单只是加速提示。限制等待时间与实际响应体大小，包括分块传输。
  pub(super) async fn fetch(
    client: &DavClient,
    remote: &RemoteFile,
    cancel: &SyncCancel,
  ) -> anyhow::Result<(Self, Option<String>, FileHash)> {
    ensure!(remote.size.is_none_or(|n| n <= MAX_BYTES as u64), "哈希清单超出大小上限");
    let url = format!("{}/{MANIFEST_NAME}", client.base);
    let req = client.req(reqwest::Method::GET, &url).timeout(std::time::Duration::from_secs(15));
    let mut response = client.send(req).await?;
    ensure!(response.status() == StatusCode::OK, "HTTP {}", response.status());
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
      cancel.check()?;
      ensure!(chunk.len() <= MAX_BYTES - bytes.len(), "哈希清单超出大小上限");
      bytes.extend_from_slice(&chunk);
    }
    let tag = response_etag(&response);
    Ok((Self::decode(&bytes)?, tag, Sha256::digest(&bytes).into()))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn requires_intact_document_and_matching_path_version_and_size() {
    let mut manifest = HashManifest::default();
    let hash = [0xa9; 32];
    manifest.insert("x.epub", Some(50), Some("v1"), hash);
    manifest.insert("no-version", Some(50), None, hash);
    manifest.insert("no-size", None, Some("v1"), hash);
    let bytes = manifest.encode().unwrap();
    let parsed = HashManifest::decode(&bytes).unwrap();
    assert_eq!(parsed.0.len(), 1);
    let mut info = RemoteFile { size: Some(50), etag: Some("v1".into()), ..Default::default() };
    assert_eq!(parsed.lookup("x.epub", &info), Some(hash));
    assert_eq!(parsed.lookup("covers/x.epub", &info), None);
    info.size = Some(51);
    assert_eq!(parsed.lookup("x.epub", &info), None);
    info.size = Some(50);
    info.etag = Some("v2".into());
    assert_eq!(parsed.lookup("x.epub", &info), None);
    let mut doc: Document = serde_json::from_slice(&bytes).unwrap();
    doc.version += 1;
    assert!(HashManifest::decode(&serde_json::to_vec(&doc).unwrap()).is_err());
    doc.version = VERSION;
    doc.files.get_mut("x.epub").unwrap().sha256 = "00".repeat(32);
    assert!(HashManifest::decode(&serde_json::to_vec(&doc).unwrap()).is_err());
  }
}
