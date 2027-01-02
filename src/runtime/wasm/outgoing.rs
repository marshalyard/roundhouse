//! The HTTP requests that a function sends.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response, Uri};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use telegraph::client::{once, tls};
use telegraph::outside::{find, Origin, Problem};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout, Instant, Sleep};
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use wasmtime_wasi_http::{Error, RequestOptions, WasiBody, WasiHttpHooks};

use super::output::Output;

/// The most requests that one call has open at once, as each takes up a file of the process. More
/// wait for their turn.
const AT_ONCE: usize = 10;
/// Unless the function says how long it waits. Its call ends before.
const LONG: Duration = Duration::from_secs(600);

/// What the requests of all functions have in common.
pub(super) struct Outside {
    /// What the owner allows although it is not on the public internet.
    internal: Vec<Origin>,
    tls: TlsConnector,
}

impl Outside {
    pub(super) fn new(internal: &[Origin]) -> io::Result<Self> {
        // Without certificates to trust, requests over `https` fail and the rest goes on.
        let (tls, _) = tls(false)?;
        Ok(Self {
            internal: internal.into(),
            tls: TlsConnector::from(Arc::new(tls)),
        })
    }
}

/// Sends the requests of one call, if they are for an allowed address.
pub(super) struct Outgoing {
    allowed: Arc<[Origin]>,
    outside: Arc<Outside>,
    free: Arc<Semaphore>,
    output: Output,
}

impl Outgoing {
    pub(super) fn new(allowed: Arc<[Origin]>, outside: Arc<Outside>, output: Output) -> Self {
        let free = Arc::new(Semaphore::new(AT_ONCE));
        Self {
            allowed,
            outside,
            free,
            output,
        }
    }
}

type Ended = Box<dyn Future<Output = Result<(), Error>> + Send>;

impl WasiHttpHooks for Outgoing {
    // Without this method Wasmtime sends every request, or none.
    fn send_request(
        &mut self,
        request: Request<WasiBody>,
        options: Option<RequestOptions>,
        _read: Ended,
    ) -> Box<dyn Future<Output = Result<(Response<WasiBody>, Ended), Error>> + Send> {
        let origin = Origin::of(request.uri());
        let Some(origin) = origin.filter(|origin| self.allowed.contains(origin)) else {
            let uri = request.uri();
            // Not the path, which may hold a secret.
            let scheme = uri.scheme_str().unwrap_or_default();
            let host = uri.authority().map_or("", |authority| authority.as_str());
            self.output.note(&format!(
                "refused a request to {scheme}://{host}, which is not in its allow_http"
            ));
            return Box::new(async { Err(Error::HttpRequestDenied) });
        };
        let (free, outside) = (self.free.clone(), self.outside.clone());
        let output = self.output.clone();
        Box::new(async move {
            let turn = free.acquire_owned().await;
            let turn = turn.map_err(|_| Error::ConnectionLimitReached)?;
            let sent = send(&outside, &origin, request, options, turn).await;
            if matches!(sent, Err(Error::DestinationIpProhibited)) {
                output.note(&format!(
                    "refused a request to {origin}, as it is not on the public internet"
                ));
            }
            // The connection ends with the answer's body, or when that is dropped.
            let ended: Ended = Box::new(async { Ok(()) });
            Ok((sent?, ended))
        })
    }
}

async fn send(
    outside: &Outside,
    origin: &Origin,
    request: Request<WasiBody>,
    options: Option<RequestOptions>,
    turn: OwnedSemaphorePermit,
) -> Result<Response<WasiBody>, Error> {
    let time = |of: fn(&RequestOptions) -> Option<Duration>| options.as_ref().and_then(of);
    let connecting = time(|all| all.connect_timeout).unwrap_or(LONG);
    let first = time(|all| all.first_byte_timeout).unwrap_or(LONG);
    let between = time(|all| all.between_bytes_timeout).unwrap_or(LONG);

    let (mut head, body) = request.into_parts();
    // Its host is a header already, and the whole address is only for a proxy.
    let path = head.uri.path_and_query().cloned();
    head.uri = path.map_or(Uri::from_static("/"), Uri::from);
    let request = Request::from_parts(head, body);

    let connect = async {
        let addresses = find(origin, &outside.internal).await;
        let addresses = addresses.map_err(|problem| match problem {
            Problem::Internal => Error::DestinationIpProhibited,
            Problem::Unknown(problem) => Error::Connect(problem),
        })?;
        // To what was checked, not to the name.
        let stream = TcpStream::connect(&addresses[..]).await;
        let stream = stream.map_err(Error::Connect)?;
        if !origin.is_https() {
            return Ok::<_, Error>(Stream::Plain(stream));
        }
        let host = origin.host().trim_matches(['[', ']']).to_string();
        let host = ServerName::try_from(host).map_err(|_| Error::HttpRequestUriInvalid)?;
        let stream = outside.tls.connect(host, stream).await;
        Ok(Stream::Tls(Box::new(stream.map_err(Error::Tls)?)))
    };
    let connected = timeout(connecting, connect).await;
    let connected = connected.map_err(|_| Error::ConnectionTimeout)??;
    let answer = async {
        match connected {
            Stream::Plain(stream) => once(stream, request).await,
            Stream::Tls(stream) => once(stream, request).await,
        }
    };
    let answer = timeout(first, answer).await;
    let answer = answer.map_err(|_| Error::ConnectionReadTimeout)??;
    let answer = answer.map(|body| Answer {
        body,
        between,
        silent: Box::pin(sleep(between)),
        _turn: turn,
    });
    Ok(answer.map(BodyExt::boxed_unsync))
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

/// The body of an answer, which fails when nothing comes for too long.
struct Answer {
    body: Incoming,
    between: Duration,
    silent: Pin<Box<Sleep>>,
    /// Another request can be sent once this one is done.
    _turn: OwnedSemaphorePermit,
}

impl Body for Answer {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        if let Poll::Ready(frame) = Pin::new(&mut self.body).poll_frame(context) {
            let until = Instant::now() + self.between;
            self.silent.as_mut().reset(until);
            return Poll::Ready(frame.map(|frame| frame.map_err(Error::from)));
        }
        let silent = self.silent.as_mut().poll(context);
        silent.map(|()| Some(Err(Error::ConnectionReadTimeout)))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
