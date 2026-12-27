//! Logs what a function prints, each line under the function's name.

use std::io::{self, Write as _};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use tokio::io::AsyncWrite;
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};

/// The most that is logged for one call. The rest is dropped.
const MOST: usize = 64 << 10;

/// Where one call prints to.
#[derive(Clone)]
pub(super) struct Output(Arc<Mutex<Lines>>);

struct Lines {
    name: Arc<str>,
    unfinished: Vec<u8>,
    left: usize,
    /// Whether the rest is being dropped.
    full: bool,
}

impl Output {
    pub(super) fn new(name: Arc<str>) -> Self {
        Self(Arc::new(Mutex::new(Lines {
            name,
            unfinished: Vec::new(),
            left: MOST,
            full: false,
        })))
    }

    /// Logs a line of our own among the function's, counted like them, as it may cause many.
    pub(super) fn note(&self, line: &str) {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.finish();
        lines.add(line.as_bytes());
        lines.add(b"\n");
    }
}

impl Lines {
    fn add(&mut self, bytes: &[u8]) {
        let kept = &bytes[..bytes.len().min(self.left)];
        self.left -= kept.len();
        self.unfinished.extend(kept);
        while let Some(end) = self.unfinished.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.unfinished.drain(..=end).collect();
            self.log(&line[..end]);
        }
        if kept.len() < bytes.len() && !self.full {
            self.full = true;
            self.finish();
            self.log(b"(it printed too much; the rest is not shown)");
        }
    }

    fn finish(&mut self) {
        let line = std::mem::take(&mut self.unfinished);
        if !line.is_empty() {
            self.log(&line);
        }
    }

    fn log(&self, line: &[u8]) {
        let mut text = String::new();
        for c in String::from_utf8_lossy(line).trim_end_matches('\r').chars() {
            // Other control characters could change the terminal or fake another line.
            if c.is_control() && c != '\t' {
                text.extend(c.escape_unicode());
            } else {
                text.push(c);
            }
        }
        // Not `eprintln!`, which panics when nobody reads the log any more.
        let _ = writeln!(io::stderr(), "{}: {text}", self.name);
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
