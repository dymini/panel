//! Zero-allocation HTTP body type avoiding `Box<dyn Body>` dynamic dispatch,
//! with automatic HTTP/1.1 connection pool return on EOF.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use hyper::body::Incoming;

use crate::pool::ReturnConn;

pub struct PooledIncoming {
    inner: Incoming,
    return_conn: Option<ReturnConn>,
}

impl PooledIncoming {
    #[inline]
    pub fn new(inner: Incoming, mut return_conn: ReturnConn) -> Self {
        if inner.is_end_stream() {
            return_conn.release();
            Self {
                inner,
                return_conn: None,
            }
        } else {
            Self {
                inner,
                return_conn: Some(return_conn),
            }
        }
    }
}

impl Drop for PooledIncoming {
    #[inline]
    fn drop(&mut self) {
        if let Some(mut slot) = self.return_conn.take() {
            if self.inner.is_end_stream() {
                slot.release();
            }
        }
    }
}

pub struct PrefixedBody {
    prefix: VecDeque<Bytes>,
    rest: Box<EdgeBody>,
}

pub enum EdgeBody {
    Incoming(Incoming),
    Pooled(PooledIncoming),
    Empty,
    Bytes(Option<Bytes>),
    Prefixed(Box<PrefixedBody>),
}

impl EdgeBody {
    #[inline]
    pub fn empty() -> Self {
        Self::Empty
    }

    #[inline]
    pub fn from_bytes(bytes: Bytes) -> Self {
        if bytes.is_empty() {
            Self::Empty
        } else {
            Self::Bytes(Some(bytes))
        }
    }

    #[inline]
    pub fn incoming(body: Incoming) -> Self {
        Self::Incoming(body)
    }

    #[inline]
    pub fn pooled(body: PooledIncoming) -> Self {
        Self::Pooled(body)
    }

    pub fn prefixed(prefix: Vec<Bytes>, rest: EdgeBody) -> Self {
        Self::Prefixed(Box::new(PrefixedBody {
            prefix: VecDeque::from(prefix),
            rest: Box::new(rest),
        }))
    }
}

impl Body for EdgeBody {
    type Data = Bytes;
    type Error = hyper::Error;

    #[inline]
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Incoming(incoming) => Pin::new(incoming).poll_frame(cx),
            Self::Pooled(pooled) => {
                let poll = Pin::new(&mut pooled.inner).poll_frame(cx);
                match &poll {
                    Poll::Ready(None) => {
                        if let Some(mut slot) = pooled.return_conn.take() {
                            slot.release();
                        }
                    }
                    Poll::Ready(Some(Ok(_))) if pooled.inner.is_end_stream() => {
                        if let Some(mut slot) = pooled.return_conn.take() {
                            slot.release();
                        }
                    }
                    Poll::Ready(Some(Err(_))) => {
                        pooled.return_conn = None;
                    }
                    _ => {}
                }
                poll
            }
            Self::Empty => Poll::Ready(None),
            Self::Bytes(slot) => Poll::Ready(slot.take().map(|bytes| Ok(Frame::data(bytes)))),
            Self::Prefixed(prefixed) => {
                if let Some(chunk) = prefixed.prefix.pop_front() {
                    Poll::Ready(Some(Ok(Frame::data(chunk))))
                } else {
                    Pin::new(prefixed.rest.as_mut()).poll_frame(cx)
                }
            }
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        match self {
            Self::Incoming(incoming) => incoming.is_end_stream(),
            Self::Pooled(pooled) => pooled.inner.is_end_stream(),
            Self::Empty => true,
            Self::Bytes(slot) => slot.is_none(),
            Self::Prefixed(prefixed) => prefixed.prefix.is_empty() && prefixed.rest.is_end_stream(),
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Incoming(incoming) => incoming.size_hint(),
            Self::Pooled(pooled) => pooled.inner.size_hint(),
            Self::Empty => SizeHint::with_exact(0),
            Self::Bytes(Some(bytes)) => SizeHint::with_exact(bytes.len() as u64),
            Self::Bytes(None) => SizeHint::with_exact(0),
            Self::Prefixed(prefixed) => {
                let buffered: u64 = prefixed.prefix.iter().map(|b| b.len() as u64).sum();
                let rest = prefixed.rest.size_hint();
                let mut hint = SizeHint::new();
                hint.set_lower(buffered.saturating_add(rest.lower()));
                if let Some(upper) = rest.upper() {
                    hint.set_upper(buffered.saturating_add(upper));
                }
                hint
            }
        }
    }
}

#[inline]
pub fn empty_response(status: StatusCode) -> Response<EdgeBody> {
    let mut response = Response::new(EdgeBody::Empty);
    *response.status_mut() = status;
    response
}

#[inline]
pub fn bytes_response(status: StatusCode, body: Bytes) -> Response<EdgeBody> {
    let mut response = Response::new(EdgeBody::from_bytes(body));
    *response.status_mut() = status;
    response
}

#[inline]
pub fn redirect_response(location: HeaderValue) -> Response<EdgeBody> {
    let mut response = empty_response(StatusCode::PERMANENT_REDIRECT);
    response.headers_mut().insert(header::LOCATION, location);
    response
}
