//! The HTTP server that functions are called through.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{HOST, RETRY_AFTER};
use http::request::Parts;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{Either, Full};
use hyper::body::Incoming;
use telegraph::access::Ask;
use telegraph::guard::Guard;
use telegraph::identity::{take, Name};
use telegraph::live::Live;
use telegraph::log::{self, Level};
use telegraph::server::{answer, operate, read, remove_hops, same_token, serve, with, Reply};
use telegraph::tenant::{key, split_path};
use telegraph::trace::{self, Active, Context, Kind, Tracer};
use tokio::net::TcpListener;

use crate::config;
use crate::metrics::{Ended, Metrics};
use crate::runtime::answer::{stream, Pieces, Sink};
use crate::runtime::{about, CallError, Function, Ids, Limits, Runtime, Spec, Usage};
use crate::used::Used;

/// Functions are called at this followed by their name. Those of a tenant have it before this.
const PATH: &str = "/functions/";
/// Holds the token. Not `Authorization`, which is the client's and reaches the function.
const TOKEN: HeaderName = HeaderName::from_static("roundhouse-token");
/// On every answer to a call that is not the function's, with the reason.
const REFUSED: HeaderName = HeaderName::from_static("roundhouse-refused");
/// With `stream`, the caller wants the answer as it comes, and knows that one can break off.
const ANSWER: HeaderName = HeaderName::from_static("roundhouse-answer");
const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");
/// Further connections wait to be accepted.
const MAX_CONNECTIONS: usize = 512;
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Says why functions cannot be called, if something is in the way.
pub type Ready = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

pub struct Server {
    listener: TcpListener,
    state: Arc<State>,
}

/// A function that is served, whatever runs it.
#[derive(Clone)]
pub struct Hosted {
    function: Arc<dyn Function>,
    /// What it was made from, and which version of that.
    from: (Spec, String),
    concurrency: u32,
    /// How long it took to prepare.
    took: Duration,
    running: Arc<Running>,
}

impl Hosted {
    /// Loads one function, unless `old` is the same.
    pub async fn load(
        runtime: &dyn Runtime,
        name: &str,
        function: &config::Function,
        response: usize,
        old: Option<&Hosted>,
    ) -> Result<Hosted, String> {
        let spec = Spec {
            name: name.into(),
            source: function.source.clone(),
            env: function.env.clone(),
            secrets: function.secrets.clone(),
            allow_http: function.allow_http.clone(),
            limits: Limits {
                time: function.timeout,
                memory: function.memory,
                response,
            },
        };
        let started = Instant::now();
        // Before it is read to be run. If it is replaced in between, the next reload sees that.
        let from = (spec.clone(), runtime.version(&spec.source)?);
        if let Some(same) = old.and_then(|old| old.again(&from, function.concurrency)) {
            return Ok(same);
        }
        let prepared = runtime.prepare(&spec).await?;
        Ok(Self::new(
            prepared,
            from,
            function.concurrency,
            started.elapsed(),
        ))
    }

    pub fn new(
        function: Box<dyn Function>,
        from: (Spec, String),
        concurrency: u32,
        took: Duration,
    ) -> Self {
        Self {
            function: function.into(),
            from,
            concurrency,
            took,
            running: Arc::default(),
        }
    }

    /// Whether nothing had to be loaded again since `old`.
    pub fn is(&self, old: &Self) -> bool {
        Arc::ptr_eq(&self.function, &old.function)
    }

    /// The same function with another limit, if it would be made from the same.
    pub fn again(&self, from: &(Spec, String), concurrency: u32) -> Option<Self> {
        (self.from == *from).then(|| Self {
            function: self.function.clone(),
            from: self.from.clone(),
            concurrency,
            took: self.took,
            running: self.running.clone(),
        })
    }
}

/// How many calls run. It outlives a reload, so that calls from before it count against the limits
/// that come with it.
#[derive(Default)]
struct Running(AtomicU32);

/// With an answer that the function gave. Without it, an answer is taken for one of ours.
#[derive(Clone)]
struct FromFunction;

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
    /// Absent without stationmaster.
    guard: Option<Guard>,
    ready: Ready,
}

impl State {
    fn new(
        loaded: Loaded,
        tracer: Tracer,
        guard: Option<Guard>,
        ready: Ready,
        used: Arc<Used>,
    ) -> Self {
        let metrics = Metrics::new(used);
        show(&metrics, &loaded);
        Self {
            loaded: Live::new(loaded),
            running: Running::default(),
            metrics,
            tracer,
            guard,
            ready,
        }
    }

    pub fn loaded(&self) -> Arc<Loaded> {
        self.loaded.get()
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

    /// Serves one function from now on, or no longer. Only for one caller at a time.
    pub fn put(&self, name: &str, function: Option<Hosted>) {
        let old = self.loaded.get();
        let mut functions = old.functions.clone();
        match function {
            Some(function) => functions.insert(name.into(), function),
            None => functions.remove(name),
        };
        self.replace(Loaded {
            config: old.config.clone(),
            functions,
        });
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
    /// `ready` is what `/readyz` says. Every function is loaded before this.
    pub async fn bind(
        loaded: Loaded,
        tracer: Tracer,
        guard: Option<Guard>,
        ready: Ready,
        used: Arc<Used>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(loaded.config.listen).await?;
        let state = Arc::new(State::new(loaded, tracer, guard, ready, used));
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
            async move { respond(state, request).await }
        })
        .await;
    }
}

/// Whole, or as it comes.
type Answer = Response<Either<Full<Bytes>, Pieces>>;

async fn respond(state: Arc<State>, mut request: Request<Incoming>) -> Answer {
    let asked = request.headers_mut().remove(ANSWER);
    // Nobody would read a body that says how the call ended.
    if asked.is_none_or(|how| how != "stream") || request.method() == Method::HEAD {
        return whole(&state, request, None).await.map(Either::Left);
    }
    let (sink, mut stream) = stream();
    // On its own, as it goes on when the head has been answered.
    let mut call = tokio::spawn(async move {
        tokio::select! {
            reply = whole(&state, request, Some(sink.clone())) => {
                if reply.extensions().get::<FromFunction>().is_some() {
                    sink.end().await;
                }
                Some(reply)
            }
            // The same as for other calls, which are dropped with their connection.
            () = sink.left() => None,
        }
    });
    let head = tokio::select! {
        biased;
        head = stream.head() => head,
        ended = &mut call => return ended_early(ended),
    };
    let Some(mut head) = head else {
        return ended_early(call.await);
    };
    head.headers_mut().remove(REFUSED);
    let (head, ()) = head.into_parts();
    Response::from_parts(head, Either::Right(stream.pieces()))
}

/// The answer to a call that ended before any of it was passed on.
fn ended_early(ended: Result<Option<Reply>, tokio::task::JoinError>) -> Answer {
    let reply = ended.ok().flatten();
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    let reply =
        reply.unwrap_or_else(|| with(answer(status, "the call failed"), REFUSED, "crashed"));
    reply.map(Either::Left)
}

/// Answers once the call is over. With `to`, the answer went there already, if there was one.
async fn whole(state: &State, request: Request<Incoming>, to: Option<Arc<Sink>>) -> Reply {
    let metrics = || {
        let spans = state.tracer.counts();
        let loaded = state.loaded.get();
        let instances = loaded.functions.iter();
        let instances = instances
            .filter_map(|(name, hosted)| Some((name.as_str(), hosted.function.instances()?)));
        let instances: Vec<_> = instances.collect();
        state
            .metrics
            .render(spans, state.guard.as_ref(), &instances)
    };
    if let Some(answer) = operate(&request, || (state.ready)(), metrics) {
        return answer;
    }
    let parent = request.headers().get(TRACEPARENT);
    let parent = parent.and_then(|v| Context::parse(v.to_str().ok()?));
    let mut span = state.tracer.start_span("call", Kind::Server, parent);
    let (mut response, problem) = handle(state, request, to, &mut span).await;
    // So that a caller can tell a 404 of ours from one that the function means for its own caller.
    if response.extensions().get::<FromFunction>().is_some() {
        response.headers_mut().remove(REFUSED);
    } else {
        let reason = HeaderValue::from_static(reason(response.status()));
        // Some of ours said it already.
        response.headers_mut().entry(REFUSED).or_insert(reason);
    }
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
    to: Option<Arc<Sink>>,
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
    let Some((tenant, function, uri)) = target(&head.uri) else {
        return refuse(StatusCode::NOT_FOUND, "call /functions/<name>");
    };
    let name = key(&tenant, &function);
    let token = loaded.config.token.as_ref();
    let has_token = token.map(|token| carries(&head.headers, token));
    match (&state.guard, has_token) {
        (None, Some(false)) => {
            return refuse(
                StatusCode::UNAUTHORIZED,
                "a valid Roundhouse-Token is needed",
            );
        }
        (None, _) => {}
        (Some(_), Some(true)) => state.metrics.old_token(),
        (Some(guard), _) => {
            // Before anything is said about the function, which may be none of the caller's business.
            if let Err(refusal) = permitted(guard, &mut head, &tenant, &function) {
                let status = refusal.status();
                state.metrics.refused(status.as_u16());
                return (refusal, failed_with(status));
            }
        }
    }
    // Nobody's token may reach the function, which could then act for them.
    take(&mut head.headers, false);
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
    // They end here and mean nothing to the function.
    remove_hops(&mut head.headers);
    // Only HTTP/1.0 clients leave it out, and a function always has a host to read.
    let host = head.headers.entry(HOST);
    host.or_insert(HeaderValue::from_static("localhost"));
    let trace = head.headers.get(TRACEPARENT);
    let trace = trace.and_then(|v| trace::trace_id(v.to_str().ok()?));
    let event = head.headers.get("ce-id").and_then(|v| v.to_str().ok());
    let ids = Arc::new(Ids {
        call: log::call_id(),
        trace: trace.unwrap_or_else(log::trace_id),
        event: event.map(String::from),
    });
    let mut call = state.metrics.start(&name);
    if let Some(span) = &span {
        call.usage = Arc::new(Usage::traced(state.tracer.clone(), span.context()));
    }
    let request = Request::from_parts(head, body);
    let (ended, response, problem) = match {
        hosted
            .function
            .call(request, ids.clone(), call.usage.clone(), to)
    }
    .await
    {
        Ok(response) => {
            let mut response = response.map(Full::new);
            response.extensions_mut().insert(FromFunction);
            if response.status().is_server_error() {
                let problem = failed_with(response.status());
                (Ended::Error, response, problem)
            } else {
                (Ended::Ok, response, None)
            }
        }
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
                CallError::Busy => (
                    Ended::Busy,
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many calls are waiting",
                ),
                CallError::NotStarted(..) => (
                    Ended::NotStarted,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the function did not start",
                ),
            };
            // The reason is for whoever runs the function. The caller may be anyone.
            ids.line(&about(&name), Some(Level::Error))
                .write(&problem.to_string());
            let mut answer = answer(status, text);
            if problem == CallError::Busy {
                state.metrics.throttled(&name);
                answer = with(answer, RETRY_AFTER, "1");
            }
            if let CallError::NotStarted(_, after) = &problem {
                // Rounded up, as a little too early is refused again.
                let after = after.as_secs() + u64::from(after.subsec_nanos() > 0);
                let after = HeaderValue::from(after.max(1));
                answer.headers_mut().insert(RETRY_AFTER, after);
                answer = with(answer, REFUSED, "not-started");
            }
            (ended, answer, Some(problem.to_string()))
        }
    };
    call.ended = ended;
    if let Some(span) = span {
        let memory = i64::try_from(call.usage.peak_memory()).unwrap_or(i64::MAX);
        if memory > 0 {
            span.number("roundhouse.peak_memory_bytes", memory);
        }
    }
    (response, problem)
}

/// Whether stationmaster's policies let the sender call this function, or the answer that refuses it.
fn permitted(guard: &Guard, head: &mut Parts, tenant: &str, function: &str) -> Result<(), Reply> {
    let caller = guard.caller(&mut head.headers, false)?;
    let function = format!("roundhouse:{tenant}:function/{function}");
    let Ok(function) = function.parse::<Name>() else {
        return Err(answer(StatusCode::NOT_FOUND, "no such function"));
    };
    let stated = [("event.type", "ce-type"), ("event.source", "ce-source")];
    let stated = stated.map(|(fact, header)| Some((fact, attribute(&head.headers, header)?)));
    let mut facts: Vec<(&str, &str)> = vec![("http.method", head.method.as_str())];
    let stated = stated.iter().flatten();
    facts.extend(stated.map(|(fact, value)| (*fact, value.as_str())));
    let trace = head.headers.get(TRACEPARENT);
    let trace = trace.and_then(|v| trace::trace_id(v.to_str().ok()?));
    let ask = Ask {
        caller: &caller,
        action: "roundhouse:CallFunction",
        resource: &function,
        facts: &facts,
    };
    guard.allow(&ask, trace.as_deref())
}

/// An attribute of the event, as the function will read it. `None` if that is not certain, such as when
/// it is there twice: then a policy that denies something by it applies, and one that allows does not.
fn attribute(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut all = headers.get_all(name).iter();
    let (Some(value), None) = (all.next(), all.next()) else {
        return None;
    };
    // It may be written with `%20` for a space, and so on.
    let mut parts = value.to_str().ok()?.split('%');
    let mut bytes = parts.next()?.as_bytes().to_vec();
    for part in parts {
        let digits = part.get(..2)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        bytes.extend(part[2..].bytes());
    }
    let text = String::from_utf8(bytes).ok()?;
    // Some would take the quotes away, and some would not.
    (!text.starts_with('"')).then_some(text)
}

/// Why a call was not answered by its function. Each of our statuses has one reason.
fn reason(status: StatusCode) -> &'static str {
    match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not-found",
        StatusCode::REQUEST_TIMEOUT => "request-timeout",
        StatusCode::PAYLOAD_TOO_LARGE => "request-too-large",
        StatusCode::TOO_MANY_REQUESTS => "busy",
        StatusCode::INTERNAL_SERVER_ERROR => "crashed",
        StatusCode::BAD_GATEWAY => "response-too-large",
        StatusCode::SERVICE_UNAVAILABLE => "no-permissions",
        StatusCode::GATEWAY_TIMEOUT => "timed-out",
        _ => "bad-request",
    }
}

#[allow(clippy::unnecessary_wraps)]
fn failed_with(status: StatusCode) -> Option<String> {
    Some(format!("answered {}", status.as_u16()))
}

/// The tenant and the function that is called, and the address as it sees it: what follows its name.
fn target(uri: &Uri) -> Option<(String, String, Uri)> {
    let (tenant, rest) = split_path(uri.path())?;
    let rest = rest.strip_prefix(PATH)?;
    let (name, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, "/"),
    };
    let seen = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    Some((tenant.to_string(), name.to_string(), seen.parse().ok()?))
}

fn carries(headers: &HeaderMap, token: &str) -> bool {
    let given = headers.get(TOKEN);
    given.is_some_and(|given| same_token(given.as_bytes(), token))
}
