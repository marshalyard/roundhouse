//! What every runtime has to do, whatever it runs.

pub mod answer;
pub mod container;
pub mod output;
pub mod pool;
pub mod wasm;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response};
use telegraph::log::{Level, Line};
use telegraph::outside::Origin;
use telegraph::tenant;
use telegraph::trace::{Active, Context, Kind, Tracer};

use crate::config::Source;
use crate::registry::Fetcher;
use answer::Sink;
use container::Containers;
use wasm::Wasm;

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
    /// Makes one call, recording in `usage` what it takes. Dropping the task stops the work if the
    /// runtime can, and otherwise only the wait for the answer. With `to`, the answer goes there as it
    /// comes, if it has a body, and what is returned at the end is only its head.
    fn call(
        &self,
        request: Request<Bytes>,
        ids: Arc<Ids>,
        usage: Arc<Usage>,
        to: Option<Arc<Sink>>,
    ) -> Task<'_, Result<Response<Bytes>, CallError>>;

    /// What it has running, if that stays from one call to the next.
    fn instances(&self) -> Option<Instances> {
        None
    }
}

/// How many instances of a function there are, and how starting them went.
#[derive(Debug, Clone, Copy)]
pub struct Instances {
    pub starting: u32,
    /// With calls.
    pub busy: u32,
    pub idle: u32,
    /// Calls that wait for a place.
    pub waiting: u32,
    pub started: u64,
    pub failed: u64,
    /// What those that started took together.
    pub start_time: Duration,
}

/// Every runtime that is there. What a function is says which one runs it.
pub struct Runtimes {
    pub wasm: Wasm,
    /// Absent without turntable.
    pub containers: Option<Containers>,
    pub fetcher: Arc<Fetcher>,
}

impl Runtimes {
    fn of(&self, source: &Source) -> Result<&dyn Runtime, String> {
        match source {
            Source::Wasm(_) => Ok(&self.wasm),
            Source::Container(..) => match &self.containers {
                Some(containers) => Ok(containers),
                None => Err("this roundhouse runs no containers".into()),
            },
        }
    }
}

impl Runtime for Runtimes {
    fn prepare<'a>(&'a self, spec: &'a Spec) -> Task<'a, Result<Box<dyn Function>, String>> {
        match self.of(&spec.source) {
            Ok(runtime) => runtime.prepare(spec),
            Err(problem) => Box::pin(async { Err(problem) }),
        }
    }

    fn version(&self, source: &Source) -> Result<String, String> {
        self.of(source)?.version(source)
    }

    fn tidy(&self) {
        self.wasm.tidy();
        self.fetcher.tidy();
    }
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
            level,
            call: Some(&self.call),
            trace: Some(&self.trace),
            event: self.event.as_deref(),
            ..Line::about(about)
        }
    }
}

/// The name of a function, by its key, as log lines and policies have it.
pub fn about(key: &str) -> String {
    let (tenant, function) = tenant::parts(key);
    format!("roundhouse:{tenant}:function/{function}")
}

/// What a call has used. Kept up to date while it runs, so that it is known however it ends.
#[derive(Default)]
pub struct Usage {
    memory: AtomicUsize,
    /// The span of the call, if there is one.
    span: Option<(Tracer, Context)>,
    /// Absent if it ran from the start.
    clock: Mutex<Option<Clock>>,
}

#[derive(Debug)]
enum Clock {
    /// For something to run on.
    Waits,
    RunsSince(Instant),
}

impl Usage {
    /// That of a call whose span is `span`.
    pub fn traced(tracer: Tracer, span: Context) -> Self {
        Self {
            span: Some((tracer, span)),
            ..Self::default()
        }
    }

    /// Begins a span for a part of the call.
    pub fn part(&self, name: &str) -> Option<Active> {
        let (tracer, span) = self.span.as_ref()?;
        tracer.start_span(name, Kind::Internal, Some(*span))
    }

    /// The call waits from now on, which does not count as running.
    pub fn waits(&self) {
        *self.clock.lock().unwrap_or_else(PoisonError::into_inner) = Some(Clock::Waits);
    }

    /// The wait is over.
    pub fn runs(&self) {
        let now = Clock::RunsSince(Instant::now());
        *self.clock.lock().unwrap_or_else(PoisonError::into_inner) = Some(now);
    }

    /// How long a call ran that came at `began`.
    pub fn ran(&self, began: Instant) -> Duration {
        match *self.clock.lock().unwrap_or_else(PoisonError::into_inner) {
            None => began.elapsed(),
            Some(Clock::Waits) => Duration::ZERO,
            Some(Clock::RunsSince(then)) => then.elapsed(),
        }
    }

    /// How long a call waited that came at `began`, if it is one that waits.
    pub fn waited(&self, began: Instant) -> Option<Duration> {
        match *self.clock.lock().unwrap_or_else(PoisonError::into_inner) {
            None => None,
            Some(Clock::Waits) => Some(began.elapsed()),
            Some(Clock::RunsSince(then)) => Some(then.saturating_duration_since(began)),
        }
    }

    /// The most memory it had at once, in bytes. Zero if that is not known.
    pub fn peak_memory(&self) -> usize {
        self.memory.load(Ordering::Relaxed)
    }

    pub fn memory(&self, now: usize) {
        self.memory.fetch_max(now, Ordering::Relaxed);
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
    /// As many calls wait as may.
    Busy,
    /// There was nothing to run it, for this reason. It is worth trying again after this time.
    NotStarted(String, Duration),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Crashed(reason) => write!(f, "failed: {reason}"),
            Self::TimedOut => f.write_str("stopped: it took too long"),
            Self::ResponseTooLarge => f.write_str("stopped: its response is too large"),
            Self::Busy => f.write_str("refused: too many calls wait for it"),
            Self::NotStarted(reason, _) => write!(f, "not started: {reason}"),
        }
    }
}
