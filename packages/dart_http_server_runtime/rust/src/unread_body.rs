use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::http::{HeaderMap, header};
use futures_util::StreamExt;
use http_body::{Frame, SizeHint};
use tokio::runtime::Handle;

/// How much of an unread request body is discarded before the connection is
/// closed instead.
const MAX_DRAINED_BYTES: usize = 8 * 1024 * 1024;

/// How long discarding may take. Stays below the server's shutdown grace.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// A request body that reads its remainder when it is dropped early.
///
/// Hyper closes a connection whose request body was dropped before its end. If
/// body bytes are still unread or arrive later, the kernel then resets the
/// connection, and the client can lose a response that was already sent, such
/// as a 404. Discarding the rest in the background lets the response go out at
/// once and keeps the connection usable.
pub(crate) struct DrainUnreadBody {
    body: Option<Body>,
    /// The client waits for `100 Continue`, which only reading the body sends.
    awaits_continue: bool,
    /// Bodies can be dropped on threads outside the runtime.
    runtime: Handle,
}

impl DrainUnreadBody {
    /// Must be called on a Tokio runtime.
    pub(crate) fn new(headers: &HeaderMap, body: Body) -> Self {
        Self {
            body: Some(body),
            awaits_continue: headers
                .get(header::EXPECT)
                .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue")),
            runtime: Handle::current(),
        }
    }
}

impl HttpBody for DrainUnreadBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        self.awaits_continue = false;
        let Some(body) = self.body.as_mut() else {
            return Poll::Ready(None);
        };
        let frame = Pin::new(body).poll_frame(context);
        if matches!(frame, Poll::Ready(None | Some(Err(_)))) {
            self.body = None;
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.as_ref().is_none_or(HttpBody::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.body
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), HttpBody::size_hint)
    }
}

impl Drop for DrainUnreadBody {
    fn drop(&mut self) {
        if self.awaits_continue {
            return;
        }
        if let Some(body) = self.body.take().filter(|body| !body.is_end_stream()) {
            self.runtime.spawn(async move {
                let _ = tokio::time::timeout(DRAIN_TIMEOUT, drain(body)).await;
            });
        }
    }
}

async fn drain(body: Body) {
    let mut stream = body.into_data_stream();
    let mut drained = 0;
    while let Some(Ok(bytes)) = stream.next().await {
        drained += bytes.len();
        if drained > MAX_DRAINED_BYTES {
            return;
        }
    }
}
