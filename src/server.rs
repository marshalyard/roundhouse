//! The HTTP server that functions are called through.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, HOST, RETRY_AFTER, TE, TRAILER, TRANSFER_ENCODING, UPGRADE};
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::config;
use crate::runtime::{CallError, Function};

/// Functions are called at this followed by their name.
const PATH: &str = "/functions/";
/// Holds the token. Not `Authorization`, which is the client's and reaches the function.
const TOKEN: HeaderName = HeaderName::from_static("roundhouse-token");
/// Further connections wait to be accepted.
const MAX_CONNECTIONS: usize = 512;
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
    /// One for each call that may still start, of all functions together.
    free: Semaphore,
}

impl Server {
    pub async fn bind(
        config: config::Server,
        functions: BTreeMap<String, Hosted>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen).await?;
        let free = Semaphore::new(config.max_concurrency as usize);
        let state = Arc::new(State {
            config,
            functions,
            free,
        });
        Ok(Self { listener, state })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts connections until the task is dropped.
    pub async fn run(self) {
        let free = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let permit = free.clone().acquire_owned().await;
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    let connection = serve(stream, self.state.clone());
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
    }
}

async fn serve(stream: TcpStream, state: Arc<State>) {
    let service = service_fn(move |request| {
        let state = state.clone();
        async move { Ok::<_, Infallible>(handle(&state, request).await.map(Full::new)) }
    });
    // An error here is the client going away or not speaking HTTP.
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(MAX_HEAD)
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

async fn handle(state: &State, request: Request<Incoming>) -> Response<Bytes> {
    let (mut head, body) = request.into_parts();
    let Some((name, uri)) = target(&head.uri) else {
        return answer(StatusCode::NOT_FOUND, "call /functions/<name>");
    };
    if let Some(token) = &state.config.token {
        if !carries(&head.headers, token) {
            return answer(
                StatusCode::UNAUTHORIZED,
                "a valid Roundhouse-Token is needed",
            );
        }
    }
    let Some(hosted) = state.functions.get(&name) else {
        return answer(StatusCode::NOT_FOUND, "no such function");
    };

    let body = Limited::new(body, state.config.max_request_size).collect();
    let body = match tokio::time::timeout(BODY_TIMEOUT, body).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(problem)) if problem.is::<LengthLimitError>() => {
            let answer = answer(StatusCode::PAYLOAD_TOO_LARGE, "the request is too large");
            return with(answer, CONNECTION, "close");
        }
        Ok(Err(_)) => return answer(StatusCode::BAD_REQUEST, "the body could not be read"),
        Err(_) => {
            let answer = answer(StatusCode::REQUEST_TIMEOUT, "the body took too long");
            return with(answer, CONNECTION, "close");
        }
    };

    let (Ok(_one), Ok(_all)) = (hosted.free.try_acquire(), state.free.try_acquire()) else {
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
    match hosted.function.call(Request::from_parts(head, body)).await {
        Ok(response) => response,
        Err(CallError::Crashed(reason)) => {
            // For whoever runs the function. The caller may be anyone.
            eprintln!("{name}: failed: {reason}");
            answer(StatusCode::INTERNAL_SERVER_ERROR, "the function failed")
        }
        Err(CallError::TimedOut) => {
            eprintln!("{name}: stopped: it took too long");
            answer(StatusCode::GATEWAY_TIMEOUT, "the function took too long")
        }
        Err(CallError::ResponseTooLarge) => {
            eprintln!("{name}: stopped: its response is too large");
            answer(StatusCode::BAD_GATEWAY, "the response is too large")
        }
    }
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
