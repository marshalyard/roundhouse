//! The HTTP server that functions are called through.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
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

/// Functions are called at this followed by their name.
const PATH: &str = "/functions/";
/// Holds the token. Not `Authorization`, which is the client's and reaches the function.
const TOKEN: HeaderName = HeaderName::from_static("roundhouse-token");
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
    /// One for each of its calls that may still start.
    free: Semaphore,
}

impl Hosted {
    pub fn new(function: Box<dyn Function>, concurrency: u32) -> Self {
        let free = Semaphore::new(concurrency as usize);
        Self { function, free }
    }
}

struct State {
    config: config::Server,
    functions: BTreeMap<String, Hosted>,
    metrics: Metrics,
    /// One for each call that may still start, of all functions together.
    free: Semaphore,
}

impl Server {
    pub async fn bind(
        config: config::Server,
        functions: BTreeMap<String, Hosted>,
        metrics: Metrics,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen).await?;
        let free = Semaphore::new(config.max_concurrency as usize);
        let state = Arc::new(State {
            config,
            functions,
            metrics,
            free,
        });
        Ok(Self { listener, state })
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
        return handle(state, request).await;
    }
    if request.method() != Method::GET {
        let answer = answer(StatusCode::METHOD_NOT_ALLOWED, "only GET is served");
        return with(answer, ALLOW, "GET");
    }
    if path == "/metrics" {
        let answer = Response::new(state.metrics.render().into());
        return with(answer, CONTENT_TYPE, "text/plain; version=0.0.4");
    }
    // Ready as soon as it listens: every function is loaded before that.
    answer(StatusCode::OK, "ok")
}

async fn handle(state: &State, request: Request<Incoming>) -> Response<Bytes> {
    // For requests that reach no function. The name is not counted, as anyone can make them up.
    let refuse = |status: StatusCode, text| {
        state.metrics.refused(status.as_u16());
        answer(status, text)
    };
    let (mut head, body) = request.into_parts();
    let Some((name, uri)) = target(&head.uri) else {
        return refuse(StatusCode::NOT_FOUND, "call /functions/<name>");
    };
    if let Some(token) = &state.config.token {
        if !carries(&head.headers, token) {
            return refuse(
                StatusCode::UNAUTHORIZED,
                "a valid Roundhouse-Token is needed",
            );
        }
    }
    let Some(hosted) = state.functions.get(&name) else {
        return refuse(StatusCode::NOT_FOUND, "no such function");
    };

    let body = Limited::new(body, state.config.max_request_size).collect();
    let body = match tokio::time::timeout(BODY_TIMEOUT, body).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(problem)) if problem.is::<LengthLimitError>() => {
            let answer = refuse(StatusCode::PAYLOAD_TOO_LARGE, "the request is too large");
            return with(answer, CONNECTION, "close");
        }
        Ok(Err(_)) => return refuse(StatusCode::BAD_REQUEST, "the body could not be read"),
        Err(_) => {
            let answer = refuse(StatusCode::REQUEST_TIMEOUT, "the body took too long");
            return with(answer, CONNECTION, "close");
        }
    };

    let (Ok(_one), Ok(_all)) = (hosted.free.try_acquire(), state.free.try_acquire()) else {
        state.metrics.throttled(&name);
        let answer = answer(StatusCode::TOO_MANY_REQUESTS, "too many calls are running");
        return with(answer, RETRY_AFTER, "1");
    };
    head.uri = uri;
    head.headers.remove(TOKEN);
    for name in HOP_BY_HOP {
        head.headers.remove(name);
    }
    // Only HTTP/1.0 clients leave it out, and a function always has a host to read.
    let host = head.headers.entry(HOST);
    host.or_insert(HeaderValue::from_static("localhost"));
    let mut call = state.metrics.start(&name);
    let request = Request::from_parts(head, body);
    let (ended, response) = match hosted.function.call(request, call.usage.clone()).await {
        Ok(response) if response.status().is_server_error() => (Ended::Error, response),
        Ok(response) => (Ended::Ok, response),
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
            eprintln!("{name}: {problem}");
            (ended, answer(status, text))
        }
    };
    call.ended = ended;
    response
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
