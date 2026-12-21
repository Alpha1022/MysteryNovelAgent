//! 一次同步共享同一个退避状态。服务器已拒绝服务时，不让剩余文件继续挤占配额。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use reqwest::{RequestBuilder, Response, StatusCode};
use tokio::sync::Mutex;

use super::SyncCancel;

#[derive(Default)]
pub(super) struct RetryGate {
  limited: AtomicBool,
  serial: Mutex<()>,
  stopped: OnceLock<String>,
  retries: AtomicUsize,
}

impl RetryGate {
  pub(super) fn limited(&self) -> bool {
    self.limited.load(Ordering::Acquire)
  }

  pub(super) fn stopped(&self) -> Option<&str> {
    self.stopped.get().map(String::as_str)
  }

  pub(super) fn retries(&self) -> usize {
    self.retries.load(Ordering::Relaxed)
  }

  pub(super) async fn send(&self, request: RequestBuilder, cancel: &SyncCancel) -> anyhow::Result<Response> {
    let mut guard = if self.limited() { Some(self.serial.lock().await) } else { None };
    let mut attempts = 0;
    loop {
      cancel.check()?;
      if let Some(reason) = self.stopped() {
        bail!("{reason}");
      }
      // 本客户端只发送可重放的 GET、PROPFIND、MKCOL、PUT 与 DELETE。
      let response = request.try_clone().context("请求无法重试")?.send().await.map_err(reqwest::Error::without_url)?;
      let status = response.status();
      if !matches!(status, StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE) {
        return Ok(response);
      }
      self.limited.store(true, Ordering::Release);
      let after = response.headers().get(reqwest::header::RETRY_AFTER)
        .map(|h| h.to_str().ok().and_then(|s| s.trim().parse::<u64>().ok()));
      drop(response);
      // 长等待或 HTTP 日期交给用户稍后续传，不提前重试。
      if attempts >= 2 || matches!(after, Some(None)) || after.flatten().is_some_and(|s| s > 15) {
        let hint = match after.flatten().filter(|&n| n > 0) {
          Some(n) => format!("请至少等待 {n} 秒后重试"),
          None => "请稍后重试，坚果云用户可等 30 分钟后再试".into(),
        };
        let reason = self.stopped.get_or_init(|| {
          format!("HTTP {status}，服务暂不可用或请求过多，已暂停同步并保留进度。{hint}")
        });
        bail!("{reason}");
      }
      // 同一时间只有一个任务试探恢复情况，其余任务等候，不各自并发重试。
      if guard.is_none() {
        guard = Some(self.serial.lock().await);
      }
      if let Some(reason) = self.stopped() {
        bail!("{reason}");
      }
      let seconds = after.flatten().unwrap_or(0).max(if attempts == 0 { 1 } else { 3 });
      tracing::warn!("WebDav HTTP {status}，降低并发，{seconds} 秒后重试");
      let until = tokio::time::Instant::now() + Duration::from_secs(seconds);
      while tokio::time::Instant::now() < until {
        cancel.check()?;
        tokio::time::sleep(Duration::from_millis(100)).await;
      }
      attempts += 1;
      self.retries.fetch_add(1, Ordering::Relaxed);
    }
  }
}
