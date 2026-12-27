//! The HTTP server that functions are called through.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use bytes::Bytes;
use http::header::{
    ALLOW, CONNECTION, CONTENT_TYPE, HOST, RETRY_AFTER, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};

use crate::config;
use crate::metrics::{Ended, Metrics};
use crate::runtime::{CallError, Function};
use crate::trace::{self, Active, Context, Tracer};

/// Functions are called at this followed by their name.
const PATH: &str = "/functions/";
/// Holds the token. Not `Authorization`, which is the client's and reaches the function.
const TOKEN: HeaderName = HeaderName::from_static("roundhouse-token");
const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");
/// Further connections wait to be accepted.
const MAX_CONNECTIONS: u32 = 512;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounds the request line and headers.
const MAX_HEAD: usize = 64 * 1024;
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
    loaded: RwLock<Arc<Loaded>>,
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
            loaded: RwLock::new(Arc::new(loaded)),
            running: Running::default(),
            metrics,
            tracer,
        }
    }

    /// What is served now. It stays as it is for as long as the caller holds it.
    fn loaded(&self) -> Arc<Loaded> {
        let loaded = self.loaded.read();
        loaded.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Serves `new` from now on. Calls that run already finish on what they started with.
    pub fn replace(&self, mut new: Loaded) {
        let old = self.loaded();
        for (name, hosted) in &mut new.functions {
            if let Some(old) = old.functions.get(name) {
                hosted.running = old.running.clone();
            }
        }
        show(&self.metrics, &new);
        *self.loaded.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(new);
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
        let free = Arc::new(Semaphore::new(MAX_CONNECTIONS as usize));
        let (stopping, stopped) = watch::channel(false);
        let mut stop = std::pin::pin!(stop);
        loop {
            let accepted = async {
                let permit = free.clone().acquire_owned().await;
                (permit, self.listener.accept().await)
            };
            let (permit, accepted) = tokio::select! {
                accepted = accepted => accepted,
                () = &mut stop => break,
            };
            match accepted {
                Ok((stream, _)) => {
                    let connection = serve(stream, self.state.clone(), stopped.clone());
                    tokio::spawn(async move {
                        connection.await;
                        drop(permit);
                    });
                }
                // Such as running out of file descriptors, which may pass.
                Err(problem) => {
                    eprintln!("warning: cannot accept a connection: {problem}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        // Closed first, so that new callers are refused rather than left waiting.
        drop(self.listener);
        let _ = stopping.send(true);
        let _ = free.acquire_many(MAX_CONNECTIONS).await;
    }
}

async fn serve(stream: TcpStream, state: Arc<State>, mut stopping: watch::Receiver<bool>) {
    let service = service_fn(move |request| {
        let state = state.clone();
        async move { Ok::<_, Infallible>(respond(&state, request).await.map(Full::new)) }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(MAX_HEAD);
    let mut connection = std::pin::pin!(builder.serve_connection(TokioIo::new(stream), service));
    // An error here is the client going away or not speaking HTTP.
    tokio::select! {
        _ = connection.as_mut() => {}
        _ = stopping.changed() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

async fn respond(state: &State, request: Request<Incoming>) -> Response<Bytes> {
    let path = request.uri().path();
    if !matches!(path, "/healthz" | "/readyz" | "/metrics") {
        let parent = request.headers().get(TRACEPARENT);
        let parent = parent.and_then(|v| Context::parse(v.to_str().ok()?));
        let mut span = state.tracer.start_span("call", parent);
        let (response, problem) = handle(state, request, &mut span).await;
        if let Some(mut span) = span {
            let code = response.status().as_u16();
            span.number("http.response.status_code", code.into());
            // As a call that answers 404 may well be right, only refusals and 5xx have failed.
            span.end(problem);
        }
        return response;
    }
    if request.method() != Method::GET {
        let answer = answer(StatusCode::METHOD_NOT_ALLOWED, "only GET is served");
        return with(answer, ALLOW, "GET");
    }
    if path == "/metrics" {
        let answer = Response::new(state.metrics.render(state.tracer.counts()).into());
        return with(answer, CONTENT_TYPE, "text/plain; version=0.0.4");
    }
    // Ready as soon as it listens: every function is loaded before that.
    answer(StatusCode::OK, "ok")
}

/// Answers a call, and says what went wrong if something did.
async fn handle(
    state: &State,
    request: Request<Incoming>,
    span: &mut Option<Active>,
) -> (Response<Bytes>, Option<String>) {
    // Held until the end, so that a reload changes nothing half way.
    let loaded = state.loaded();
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

    let body = Limited::new(body, loaded.config.max_request_size).collect();
    let body = match tokio::time::timeout(BODY_TIMEOUT, body).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(problem)) if problem.is::<LengthLimitError>() => {
            let (answer, problem) =
                refuse(StatusCode::PAYLOAD_TOO_LARGE, "the request is too large");
            return (with(answer, CONNECTION, "close"), problem);
        }
        Ok(Err(_)) => return refuse(StatusCode::BAD_REQUEST, "the body could not be read"),
        Err(_) => {
            let (answer, problem) = refuse(StatusCode::REQUEST_TIMEOUT, "the body took too long");
            return (with(answer, CONNECTION, "close"), problem);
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
            (Ended::Error, response, problem)
        }
        Ok(response) => (Ended::Ok, response, None),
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
    let Some(given) = headers.get(TOKEN) else {
        return false;
    };
    // Every byte is compared, so timing does not show how much of a guess was right.
    let differences = given
        .as_bytes()
        .iter()
        .zip(token.as_bytes())
        .fold(0, |all, (a, b)| all | (a ^ b));
    given.len() == token.len() && differences == 0
}

fn answer(status: StatusCode, text: &'static str) -> Response<Bytes> {
    let mut response = Response::new(Bytes::from_static(text.as_bytes()));
    *response.status_mut() = status;
    response
}

fn with(mut response: Response<Bytes>, name: HeaderName, value: &'static str) -> Response<Bytes> {
    let value = HeaderValue::from_static(value);
    response.headers_mut().insert(name, value);
    response
}
