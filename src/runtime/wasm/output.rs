//! Logs what a function prints, each line with the function's name and the call.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use telegraph::log::{Level, Line};
use tokio::io::AsyncWrite;
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};

use crate::runtime::Ids;

/// Shorter values are not looked for, as they would spoil other text.
const SHORTEST_SECRET: usize = 8;

/// The most that is logged for one call. The rest is dropped.
const MOST: usize = 64 << 10;

/// Where one call prints to.
#[derive(Clone)]
pub(super) struct Output(Arc<Mutex<Lines>>);

struct Lines {
    about: Arc<str>,
    /// `None` while it is started to see that it can be.
    ids: Option<Arc<Ids>>,
    /// The longest first, so that one inside another does not leave a part of it.
    secrets: Arc<[String]>,
    unfinished: Vec<u8>,
    left: usize,
    /// Whether the rest is being dropped.
    full: bool,
}

impl Output {
    pub(super) fn new(about: Arc<str>, secrets: Arc<[String]>, ids: Option<Arc<Ids>>) -> Self {
        Self(Arc::new(Mutex::new(Lines {
            about,
            ids,
            secrets,
            unfinished: Vec::new(),
            left: MOST,
            full: false,
        })))
    }

    /// The values to look for among `given`. One of several lines, such as a key from a file, is
    /// looked for line by line.
    pub(super) fn secrets(given: &[String]) -> Arc<[String]> {
        let mut secrets: Vec<String> = given
            .iter()
            .flat_map(|value| value.lines())
            .filter(|line| line.chars().count() >= SHORTEST_SECRET)
            .map(String::from)
            .collect();
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        secrets.into()
    }

    /// Logs a line of our own among the function's, counted like them, as it may cause many.
    pub(super) fn note(&self, line: &str) {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.finish();
        let kept = line.len().min(lines.left);
        lines.left -= kept;
        if kept == line.len() {
            lines.log(line.as_bytes(), Some(Level::Error));
        }
    }
}

impl Lines {
    fn add(&mut self, bytes: &[u8]) {
        let kept = &bytes[..bytes.len().min(self.left)];
        self.left -= kept.len();
        self.unfinished.extend(kept);
        while let Some(end) = self.unfinished.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.unfinished.drain(..=end).collect();
            self.log(&line[..end], None);
        }
        if kept.len() < bytes.len() && !self.full {
            self.full = true;
            self.finish();
            self.log(
                b"(it printed too much; the rest is not shown)",
                Some(Level::Warn),
            );
        }
    }

    fn finish(&mut self) {
        let line = std::mem::take(&mut self.unfinished);
        if !line.is_empty() {
            self.log(&line, None);
        }
    }

    fn log(&self, line: &[u8], level: Option<Level>) {
        let mut text = String::from_utf8_lossy(line).into_owned();
        for secret in &*self.secrets {
            if text.contains(secret.as_str()) {
                text = text.replace(secret.as_str(), "***");
            }
        }
        let line = match &self.ids {
            Some(ids) => ids.line(&self.about, level),
            None => Line {
                level,
                ..Line::about(&self.about)
            },
        };
        line.write(&text);
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        self.finish();
    }
}

impl IsTerminal for Output {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for Output {
    fn async_stream(&self) -> Box<dyn AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
}

impl AsyncWrite for Output {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.add(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
