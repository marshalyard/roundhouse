//! Logs what a function prints, each line with the function's name and the call.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use telegraph::log::Level;
use tokio::io::AsyncWrite;
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};

use crate::runtime::output::Log;
use crate::runtime::Ids;

/// The most that is logged for one call. The rest is dropped.
const MOST: usize = 64 << 10;

/// Where one call prints to.
#[derive(Clone)]
pub(super) struct Output(Arc<Mutex<Lines>>);

struct Lines {
    log: Log,
    /// `None` while it is started to see that it can be.
    ids: Option<Arc<Ids>>,
    unfinished: Vec<u8>,
    left: usize,
    /// Whether the rest is being dropped.
    full: bool,
}

impl Output {
    pub(super) fn new(log: Log, ids: Option<Arc<Ids>>) -> Self {
        Self(Arc::new(Mutex::new(Lines {
            log,
            ids,
            unfinished: Vec::new(),
            left: MOST,
            full: false,
        })))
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
        self.log.write(line, level, self.ids.as_deref());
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
