//! The HTTP server that functions are called through.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use http::header::{CONNECTION, HOST, RETRY_AFTER, TE, TRAILER, TRANSFER_ENCODING, UPGRADE};
use http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri};
use http_body_util::Full;
use hyper::body::Incoming;
use telegraph::live::Live;
use telegraph::server::{answer, operate, read, same_token, serve, with, Reply};
use telegraph::trace::{self, Active, Context, Kind, Tracer};
use tokio::net::TcpListener;

use crate::config;
use crate::metrics::{Ended, Metrics};
use crate::runtime::{CallError, Function};

/// Functions are called at this followed by their name.
const PATH: &str = "/functions/";
/// Holds the token. Not `Authorization`, which is the client's and reaches the function.
const TOKEN: HeaderName = HeaderName::from_static("roundhouse-token");
const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");
/// Further connections wait to be accepted.
const MAX_CONNECTIONS: usize = 512;
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// About one connection, so they end here and mean nothing to the function.
const HOP_BY_HOP: [HeaderName; 7] = [
    CONNECTION,
    TE,
    TRAILER,
    TRANSFER_ENCODING,
    UPGRADE,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
];

pub struct Server {
    listener: TcpListener,
    state: Arc<State>,
}

/// A function that is served, whatever runs it.
pub struct Hosted {
    function: Box<dyn Function>,
    concurrency: u32,
    /// How long it took to prepare.
    took: Duration,
    running: Arc<Running>,
}

impl Hosted {
    pub fn new(function: Box<dyn Function>, concurrency: u32, took: Duration) -> Self {
        Self {
            function,
            concurrency,
            took,
            running: Arc::default(),
        }
    }
}

/// How many calls run. It outlives a reload, so that calls from before it count against the limits
/// that come with it.
#[derive(Default)]
struct Running(AtomicU32);

/// Held by a call while it runs.
struct Place<'a>(&'a Running);

impl Running {
    /// `None` if `limit` calls run already.
    fn enter(&self, limit: u32) -> Option<Place<'_>> {
        let next = |running| (running < limit).then_some(running + 1);
        let entered = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, next);
        // Not `then_some`, whose unused place would be dropped and counted as left.
        entered.is_ok().then(|| Place(self))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What a reload replaces, all at once.
pub struct Loaded {
    pub config: config::Server,
    pub functions: BTreeMap<String, Hosted>,
}

pub struct State {
    loaded: Live<Loaded>,
    /// Calls of all functions together.
    running: Running,
    pub metrics: Metrics,
    pub tracer: Tracer,
}

impl State {
    fn new(loaded: Loaded, tracer: Tracer) -> Self {
        let metrics = Metrics::default();
        show(&metrics, &loaded);
        Self {
            loaded: Live::new(loaded),
            running: Running::default(),
            metrics,
            tracer,
        }
    }

    /// Serves `new` from now on. Calls that run already finish on what they started with.
    pub fn replace(&self, mut new: Loaded) {
        let old = self.loaded.get();
        for (name, hosted) in &mut new.functions {
            if let Some(old) = old.functions.get(name) {
                hosted.running = old.running.clone();
            }
        }
        show(&self.metrics, &new);
        self.loaded.replace(new);
    }
}

fn show(metrics: &Metrics, loaded: &Loaded) {
    let names: Vec<_> = loaded.functions.keys().map(String::as_str).collect();
    metrics.keep(&names);
    for (name, hosted) in &loaded.functions {
        metrics.prepared(name, hosted.took);
    }
}

impl Server {
    pub async fn bind(loaded: Loaded, tracer: Tracer) -> io::Result<Self> {
        let listener = TcpListener::bind(loaded.config.listen).await?;
        let state = Arc::new(State::new(loaded, tracer));
        Ok(Self { listener, state })
    }

    /// For changing what is served while it runs.
    pub fn state(&self) -> Arc<State> {
        self.state.clone()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts connections until `stop` completes, then returns once the requests already in
    /// progress have been answered.
    pub async fn run_until(self, stop: impl Future<Output = ()>) {
        let state = self.state;
        serve(self.listener, MAX_CONNECTIONS, stop, move |request| {
            let state = state.clone();
            async move { respond(&state, request).await }
        })
        .await;
    }
}

async fn respond(state: &State, request: Request<Incoming>) -> Reply {
    // Ready as soon as it listens: every function is loaded before that.
    let ready = || Ok(());
    let metrics = || state.metrics.render(state.tracer.counts());
    if let Some(answer) = operate(&request, ready, metrics) {
        return answer;
    }
    let parent = request.headers().get(TRACEPARENT);
    let parent = parent.and_then(|v| Context::parse(v.to_str().ok()?));
    let mut span = state.tracer.start_span("call", Kind::Server, parent);
    let (response, problem) = handle(state, request, &mut span).await;
    if let Some(mut span) = span {
        let code = response.status().as_u16();
        span.number("http.response.status_code", code.into());
        // As a call that answers 404 may well be right, only refusals and 5xx have failed.
        span.end(problem);
    }
    response
}

/// Answers a call, and says what went wrong if something did.
async fn handle(
    state: &State,
    request: Request<Incoming>,
    span: &mut Option<Active>,
) -> (Reply, Option<String>) {
    // Held until the end, so that a reload changes nothing half way.
    let loaded = state.loaded.get();
    // For requests that reach no function. The name is not counted, as anyone can make them up.
    let refuse = |status: StatusCode, text| {
        state.metrics.refused(status.as_u16());
        (answer(status, text), failed_with(status))
    };
    let (mut head, body) = request.into_parts();
    let Some((name, uri)) = target(&head.uri) else {
        return refuse(StatusCode::NOT_FOUND, "call /functions/<name>");
    };
    if let Some(token) = &loaded.config.token {
        if !carries(&head.headers, token) {
            return refuse(
                StatusCode::UNAUTHORIZED,
                "a valid Roundhouse-Token is needed",
            );
        }
    }
    let Some(hosted) = loaded.functions.get(&name) else {
        return refuse(StatusCode::NOT_FOUND, "no such function");
    };

    if let Some(span) = span {
        span.rename(format!("call {name}"));
        span.text("roundhouse.function", name.as_str());
        for (key, header) in [
            ("cloudevents.event.id", "ce-id"),
            ("cloudevents.event.type", "ce-type"),
        ] {
            if let Some(value) = head.headers.get(header).and_then(|v| v.to_str().ok()) {
                span.text(key, value);
            }
        }
        // A `tracestate` means nothing without the parent that it came with.
        if !span.has_parent() {
            head.headers.remove("tracestate");
        }
        if let Ok(value) = HeaderValue::from_str(&span.context().header()) {
            head.headers.insert(TRACEPARENT, value);
        }
    }

    let body = match read(body, loaded.config.max_request_size, BODY_TIMEOUT).await {
        Ok(body) => body,
        Err(answer) => {
            let status = answer.status();
            state.metrics.refused(status.as_u16());
            return (answer, failed_with(status));
        }
    };

    let one = hosted.running.enter(hosted.concurrency);
    let all = state.running.enter(loaded.config.max_concurrency);
    let (Some(_one), Some(_all)) = (one, all) else {
        state.metrics.throttled(&name);
        let status = StatusCode::TOO_MANY_REQUESTS;
        let answer = answer(status, "too many calls are running");
        return (with(answer, RETRY_AFTER, "1"), failed_with(status));
    };
    head.uri = uri;
    head.headers.remove(TOKEN);
    for name in HOP_BY_HOP {
        head.headers.remove(name);
    }
    // Only HTTP/1.0 clients leave it out, and a function always has a host to read.
    let host = head.headers.entry(HOST);
    host.or_insert(HeaderValue::from_static("localhost"));
    let trace = head.headers.get(TRACEPARENT);
    let trace = trace.and_then(|v| trace::trace_id(v.to_str().ok()?));
    let mut call = state.metrics.start(&name);
    let request = Request::from_parts(head, body);
    let (ended, response, problem) = match hosted.function.call(request, call.usage.clone()).await {
        Ok(response) if response.status().is_server_error() => {
            let problem = failed_with(response.status());
            (Ended::Error, response.map(Full::new), problem)
        }
        Ok(response) => (Ended::Ok, response.map(Full::new), None),
        Err(problem) => {
            let (ended, status, text) = match &problem {
                CallError::Crashed(_) => (
                    Ended::Crashed,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the function failed",
                ),
                CallError::TimedOut => (
                    Ended::TimedOut,
                    StatusCode::GATEWAY_TIMEOUT,
                    "the function took too long",
                ),
                CallError::ResponseTooLarge => (
                    Ended::TooLarge,
                    StatusCode::BAD_GATEWAY,
                    "the response is too large",
                ),
            };
            // The reason is for whoever runs the function. The caller may be anyone.
            let trace = trace.map_or_else(String::new, |id| format!(" trace_id={id}"));
            eprintln!("{name}: {problem}{trace}");
            (ended, answer(status, text), Some(problem.to_string()))
        }
    };
    call.ended = ended;
    if let Some(span) = span {
        let memory = i64::try_from(call.usage.peak_memory()).unwrap_or(i64::MAX);
        span.number("roundhouse.peak_memory_bytes", memory);
    }
    (response, problem)
}

#[allow(clippy::unnecessary_wraps)]
fn failed_with(status: StatusCode) -> Option<String> {
    Some(format!("answered {}", status.as_u16()))
}

/// The function that is called, and the address as it sees it: what follows its name.
fn target(uri: &Uri) -> Option<(String, Uri)> {
    let rest = uri.path().strip_prefix(PATH)?;
    let (name, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, "/"),
    };
    let seen = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    Some((name.to_string(), seen.parse().ok()?))
}

fn carries(headers: &HeaderMap, token: &str) -> bool {
    let given = headers.get(TOKEN);
    given.is_some_and(|given| same_token(given.as_bytes(), token))
}
