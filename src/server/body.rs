//! Request body wrappers: one cuts off a client that stops sending, the other checks that
//! the body is as long as the request said.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll, ready};
use std::time::Duration;

/// A request body that fails if the client stops sending for `timeout` (zero disables).
/// The clock runs only while the handler is waiting for the client: it starts when the
/// handler asks for the next chunk, so a slow but steady upload is fine, and so is time
/// the server spends writing the previous chunk to a slow disk.
pub(super) struct IdleTimeout<B> {
    inner: B,
    timeout: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
    /// The handler asked for a chunk and has not had one since.
    waiting: bool,
}

impl<B> IdleTimeout<B> {
    pub(super) fn new(inner: B, timeout: Duration) -> Self {
        IdleTimeout {
            inner,
            timeout,
            sleep: Box::pin(tokio::time::sleep(timeout)),
            waiting: false,
        }
    }

    fn restart_clock(&mut self) {
        if !self.timeout.is_zero() {
            self.sleep
                .as_mut()
                .reset(tokio::time::Instant::now() + self.timeout);
        }
    }
}

pub(super) type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug)]
pub(super) enum BodyError {
    Read(BoxError),
    Stalled,
    WrongLength,
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::Read(e) => write!(f, "{e}"),
            BodyError::Stalled => f.write_str("the client stopped sending the request body"),
            BodyError::WrongLength => {
                f.write_str("the request body is not as long as the request said")
            }
        }
    }
}

impl std::error::Error for BodyError {}

impl<B> http_body::Body for IdleTimeout<B>
where
    B: http_body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = bytes::Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        if !this.waiting {
            // Time spent before the handler asks for this chunk (before the first read, or
            // while it wrote the last chunk) is not the client's fault.
            this.waiting = true;
            this.restart_clock();
        }
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                this.waiting = false;
                Poll::Ready(frame.map(|f| f.map_err(|e| BodyError::Read(e.into()))))
            }
            Poll::Pending => {
                if !this.timeout.is_zero() && this.sleep.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Some(Err(BodyError::Stalled)))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// An upload body that must be exactly `expected` bytes long (no check when `None`).
///
/// dav-server compares an upload's length with the one the request declared only after the
/// filesystem's `flush` has put the file in place, so a body that is too long or too short
/// would be committed while the client is told 400. Failing the body instead makes
/// dav-server stop before `flush`, and the temp file is thrown away. `wrong` records that
/// this happened, so the answer can say why.
pub(super) struct ExactLength<B> {
    inner: B,
    expected: Option<u64>,
    seen: u64,
    wrong: Arc<AtomicBool>,
}

impl<B> ExactLength<B> {
    pub(super) fn new(inner: B, expected: Option<u64>, wrong: Arc<AtomicBool>) -> Self {
        ExactLength {
            inner,
            expected,
            seen: 0,
            wrong,
        }
    }
}

impl<B> http_body::Body for ExactLength<B>
where
    B: http_body::Body<Data = bytes::Bytes, Error = BodyError> + Unpin,
{
    type Data = bytes::Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        let frame = ready!(Pin::new(&mut this.inner).poll_frame(cx));
        let Some(expected) = this.expected else {
            return Poll::Ready(frame);
        };
        let wrong = match &frame {
            Some(Ok(frame)) => {
                this.seen += frame.data_ref().map_or(0, |d| d.len() as u64);
                this.seen > expected
            }
            Some(Err(_)) => false,
            None => this.seen < expected,
        };
        if wrong {
            this.wrong.store(true, Ordering::Relaxed);
            return Poll::Ready(Some(Err(BodyError::WrongLength)));
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream() && self.expected.is_none_or(|n| self.seen == n)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::BodyExt;

    /// A request body fed by the test, one chunk per message.
    struct Fed(tokio::sync::mpsc::Receiver<Bytes>);

    impl http_body::Body for Fed {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
            self.0
                .poll_recv(cx)
                .map(|chunk| chunk.map(|b| Ok(http_body::Frame::data(b))))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn time_the_server_spends_on_a_chunk_does_not_count_against_the_client() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut body = IdleTimeout::new(Fed(rx), Duration::from_millis(100));
        tx.send(Bytes::from_static(b"a")).await.unwrap();
        assert!(body.frame().await.unwrap().is_ok());
        // the handler spends a while writing that chunk to a slow disk
        tokio::time::advance(Duration::from_millis(500)).await;
        // and the client sends the next one promptly once asked
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tx.send(Bytes::from_static(b"b")).await.unwrap();
            tx
        });
        let second = body.frame().await.unwrap();
        assert!(second.is_ok(), "{:?}", second.err());
        drop(sender.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_sending_is_still_cut_off() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut body = IdleTimeout::new(Fed(rx), Duration::from_millis(100));
        tx.send(Bytes::from_static(b"a")).await.unwrap();
        assert!(body.frame().await.unwrap().is_ok());
        let stalled = body.frame().await.unwrap();
        assert!(matches!(stalled, Err(BodyError::Stalled)));
        drop(tx);
    }
}
