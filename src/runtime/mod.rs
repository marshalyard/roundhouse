//! What every runtime has to do, whatever it runs.

pub mod wasm;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response};
use telegraph::log::{Level, Line};
use telegraph::tenant;

use crate::config::{Origin, Source};

/// An `async fn` of a trait whose implementations are chosen while running.
pub type Task<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One way of running functions.
pub trait Runtime: Send + Sync {
    /// Loads and checks a function, once, before it is called.
    fn prepare<'a>(&'a self, spec: &'a Spec) -> Task<'a, Result<Box<dyn Function>, String>>;

    /// Differs once there is something else under the same name, as when a file was replaced.
    fn version(&self, source: &Source) -> Result<String, String>;

    /// Removes what no function needs any more. Called after changes, and now and then.
    fn tidy(&self) {}
}

/// A function that is ready to be called.
pub trait Function: Send + Sync {
    /// Makes one call, recording in `usage` what it takes. Dropping the task stops the work.
    fn call(
        &self,
        request: Request<Bytes>,
        ids: Arc<Ids>,
        usage: Arc<Usage>,
    ) -> Task<'_, Result<Response<Bytes>, CallError>>;
}

/// What the lines of one call have in common.
#[derive(Debug)]
pub struct Ids {
    pub call: String,
    /// The one that the request came with, or a new one.
    pub trace: String,
    /// The `ce-id` of the event.
    pub event: Option<String>,
}

impl Ids {
    /// A line about `about` and this call.
    pub fn line<'a>(&'a self, about: &'a str, level: Option<Level>) -> Line<'a> {
        Line {
            about,
            level,
            call: Some(&self.call),
            trace: Some(&self.trace),
            event: self.event.as_deref(),
        }
    }
}

/// The name of a function, by its key, as log lines and policies have it.
pub fn about(key: &str) -> String {
    let (tenant, function) = tenant::parts(key);
    format!("roundhouse:{tenant}:function/{function}")
}

/// What a call has used. Kept up to date while it runs, so that it is known however it ends.
#[derive(Debug, Default)]
pub struct Usage(AtomicUsize);

impl Usage {
    /// The most memory it had at once, in bytes.
    pub fn peak_memory(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    pub fn memory(&self, now: usize) {
        self.0.fetch_max(now, Ordering::Relaxed);
    }
}

/// A function to prepare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub name: String,
    pub source: Source,
    pub env: BTreeMap<String, String>,
    /// Values in `env` that must not show in its log.
    pub secrets: Vec<String>,
    /// Where it may send HTTP requests. Every other request is refused.
    pub allow_http: Vec<Origin>,
    pub limits: Limits,
}

/// What one call may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub time: Duration,
    pub memory: usize,
    pub response: usize,
}

/// Why a call gave no response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// It failed, ran out of memory or did not answer.
    Crashed(String),
    TimedOut,
    ResponseTooLarge,
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Crashed(reason) => write!(f, "failed: {reason}"),
            Self::TimedOut => f.write_str("stopped: it took too long"),
            Self::ResponseTooLarge => f.write_str("stopped: its response is too large"),
        }
    }
}
