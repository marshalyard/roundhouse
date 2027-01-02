//! The HTTP requests that a function sends.

use std::future::Future;
use std::sync::Arc;

use http::{Request, Response};
use http_body_util::BodyExt;
use telegraph::outside::Origin;
use tokio::sync::Semaphore;
use wasmtime_wasi_http::{default_send_request, Error, RequestOptions, WasiBody, WasiHttpHooks};

use super::output::Output;

/// The most requests that one call has open at once, as each takes up a file of the process. More
/// wait for their turn.
const AT_ONCE: usize = 10;

/// Sends the requests of one call, if they are for an allowed address.
pub(super) struct Outgoing {
    allowed: Arc<[Origin]>,
    free: Arc<Semaphore>,
    output: Output,
}

impl Outgoing {
    pub(super) fn new(allowed: Arc<[Origin]>, output: Output) -> Self {
        let free = Arc::new(Semaphore::new(AT_ONCE));
        Self {
            allowed,
            free,
            output,
        }
    }
}

type Ended = Box<dyn Future<Output = Result<(), Error>> + Send>;

impl WasiHttpHooks for Outgoing {
    // Without this method Wasmtime sends every request.
    fn send_request(
        &mut self,
        request: Request<WasiBody>,
        options: Option<RequestOptions>,
        _read: Ended,
    ) -> Box<dyn Future<Output = Result<(Response<WasiBody>, Ended), Error>> + Send> {
        let origin = Origin::of(request.uri());
        if !origin.is_some_and(|origin| self.allowed.contains(&origin)) {
            let uri = request.uri();
            // Not the path, which may hold a secret.
            let scheme = uri.scheme_str().unwrap_or_default();
            let host = uri.authority().map_or("", |authority| authority.as_str());
            self.output.note(&format!(
                "refused a request to {scheme}://{host}, which is not in its allow_http"
            ));
            return Box::new(async { Err(Error::HttpRequestDenied) });
        }
        let free = self.free.clone();
        Box::new(async move {
            let turn = free.acquire_owned().await;
            let (response, connection) = default_send_request(request, options).await?;
            let ended: Ended = Box::new(async move {
                let _until_closed = turn;
                connection.await
            });
            Ok((response.map(BodyExt::boxed_unsync), ended))
        })
    }
}
