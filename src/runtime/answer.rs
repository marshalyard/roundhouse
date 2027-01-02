//! Where a function's answer goes: to whoever called once it is whole, or bit by bit if they asked.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::{Body, Frame};
use tokio::sync::{mpsc, oneshot};

type Problem = Box<dyn std::error::Error + Send + Sync>;

enum Piece {
    Data(Bytes),
    /// All is there and the call went well. Without it, an answer broke off.
    End,
}

/// Takes an answer as it comes, for a caller who asked for that.
pub struct Sink {
    head: Mutex<Option<oneshot::Sender<Response<()>>>>,
    pieces: mpsc::Sender<Piece>,
}

/// The other end of a [`Sink`].
pub struct Stream {
    head: oneshot::Receiver<Response<()>>,
    pieces: Pieces,
}

pub fn stream() -> (Arc<Sink>, Stream) {
    let (to_head, head) = oneshot::channel();
    // One piece waits, and the function with the next: a slow caller does not fill our memory.
    let (to_pieces, pieces) = mpsc::channel(1);
    let sink = Sink {
        head: Mutex::new(Some(to_head)),
        pieces: to_pieces,
    };
    (
        Arc::new(sink),
        Stream {
            head,
            pieces: Pieces(Some(pieces)),
        },
    )
}

impl Sink {
    /// Only once the call is over and nothing went wrong.
    pub async fn end(&self) {
        let _ = self.pieces.send(Piece::End).await;
    }

    /// Ends when the caller does not listen any more.
    pub async fn left(&self) {
        self.pieces.closed().await;
    }

    fn begin(&self, head: Response<()>) {
        let mut to = self.head.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(to) = to.take() {
            let _ = to.send(head);
        }
    }
}

impl Stream {
    /// Status and headers, once the function has set them. `None` if it never will.
    pub async fn head(&mut self) -> Option<Response<()>> {
        (&mut self.head).await.ok()
    }

    pub fn pieces(self) -> Pieces {
        self.pieces
    }
}

/// The body of an answer as it comes. It fails if the answer breaks off, so that the connection ends
/// without what HTTP has at the end.
pub struct Pieces(Option<mpsc::Receiver<Piece>>);

impl Body for Pieces {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        let Some(pieces) = &mut self.0 else {
            return Poll::Ready(None);
        };
        let Poll::Ready(piece) = pieces.poll_recv(context) else {
            return Poll::Pending;
        };
        Poll::Ready(match piece {
            Some(Piece::Data(bytes)) => Some(Ok(Frame::data(bytes))),
            Some(Piece::End) => {
                self.0 = None;
                None
            }
            None => {
                self.0 = None;
                Some(Err(io::Error::other("the function's answer broke off")))
            }
        })
    }
}

/// Reads an answer to its end. Without `to` it is given back whole, if it has at most `most` bytes.
/// Otherwise it goes there as it comes, and only its head is given back.
pub async fn read<B>(
    answer: Response<B>,
    most: usize,
    to: Option<&Sink>,
) -> Result<Response<Bytes>, Problem>
where
    B: Body<Data = Bytes, Error: Into<Problem>>,
{
    let (head, body) = answer.into_parts();
    // These have no body, whose end would say how the call went.
    let is_empty = matches!(
        head.status,
        StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
    );
    let Some(to) = to.filter(|_| !is_empty) else {
        let body = Limited::new(body, most).collect().await?;
        return Ok(Response::from_parts(head, body.to_bytes()));
    };
    to.begin(Response::from_parts(head.clone(), ()));
    let mut body = std::pin::pin!(body);
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.map_err(Into::into)?.into_data() {
            // If nobody listens any more, the rest is still read where the function cannot be stopped.
            let _ = to.pieces.send(Piece::Data(data)).await;
        }
    }
    Ok(Response::from_parts(head, Bytes::new()))
}
