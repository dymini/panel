//! Zero-allocation HTTP body type avoiding `Box<dyn Body>` dynamic dispatch.

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use hyper::body::Incoming;

pub enum EdgeBody {
    Incoming(Incoming),
    Empty,
    Bytes(Option<Bytes>),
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
            Self::Empty => Poll::Ready(None),
            Self::Bytes(slot) => Poll::Ready(slot.take().map(|bytes| Ok(Frame::data(bytes)))),
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        match self {
            Self::Incoming(incoming) => incoming.is_end_stream(),
            Self::Empty => true,
            Self::Bytes(slot) => slot.is_none(),
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Incoming(incoming) => incoming.size_hint(),
            Self::Empty => SizeHint::with_exact(0),
            Self::Bytes(Some(bytes)) => SizeHint::with_exact(bytes.len() as u64),
            Self::Bytes(None) => SizeHint::with_exact(0),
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
