//! HTTP replies and the notification checkpoint (docs/guidelines/app.md F4;
//! ARCHITECTURE.md §6; wireframes 10.4).

use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

use hyper::body::{Body, Bytes, Frame, SizeHint};
use hyper::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName, HeaderValue, LOCATION,
    REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use hyper::{Response, StatusCode};
use serde::Serialize;
use serde_json::json;

use crate::mcp::{Advance, Seen};

pub(super) type Reply = Response<Once>;

pub(super) struct Once {
    bytes: Option<Bytes>,
    advance: Option<Advance>,
    /// Saving which engagement events were handed out: the body ends only
    /// once it is done (mcp::Advance::commit).
    seen: Option<Seen>,
}

impl Body for Once {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let frame = self.bytes.take().map(Frame::data);
        if frame.is_some() {
            if let Some(advance) = self.advance.take() {
                // Hyper has asked for the actual data. Dropping a reply before
                // this point drops the guard without consuming notifications.
                self.seen = advance.commit();
            }
            return Poll::Ready(frame.map(Ok));
        }
        if let Some(seen) = self.seen.as_mut() {
            if seen.as_mut().poll(context).is_pending() {
                return Poll::Pending;
            }
            self.seen = None;
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.bytes.is_none() && self.seen.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.bytes.as_ref().map_or(0, |bytes| bytes.len() as u64))
    }
}

impl Drop for Once {
    fn drop(&mut self) {
        // A connection that ends after the data still saves the mark.
        if let Some(seen) = self.seen.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(seen);
        }
    }
}

fn response(status: StatusCode, mime: &'static str, bytes: Option<Bytes>) -> Reply {
    let mut reply = Response::new(Once {
        bytes,
        advance: None,
        seen: None,
    });
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    reply
}

fn serialized(status: StatusCode, mime: &'static str, data: &impl Serialize) -> Reply {
    match serde_json::to_vec(data) {
        Ok(bytes) => response(status, mime, Some(bytes.into())),
        Err(_) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "application/problem+json",
            Some(Bytes::from_static(b"{\"code\":\"serialization_failed\"}")),
        ),
    }
}

pub(super) fn json(status: StatusCode, data: &impl Serialize) -> Reply {
    serialized(status, "application/json", data)
}

pub(super) fn problem(status: StatusCode, code: &str, detail: &str) -> Reply {
    serialized(
        status,
        "application/problem+json",
        &json!({"type":"about:blank","status":status.as_u16(),"code":code,"detail":detail}),
    )
}

pub(super) fn html(status: StatusCode, page: String) -> Reply {
    let mut reply = response(status, "text/html; charset=utf-8", Some(page.into()));
    let headers = reply.headers_mut();
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    reply
}

pub(super) fn redirect(location: &str) -> Reply {
    let Ok(location) = HeaderValue::from_str(location) else {
        return problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_redirect",
            "could not redirect",
        );
    };
    let mut reply = empty(StatusCode::FOUND);
    reply.headers_mut().insert(LOCATION, location);
    reply
        .headers_mut()
        .insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    reply
}

pub(super) fn header(reply: &mut Reply, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        reply.headers_mut().insert(name, value);
    }
}

pub(super) fn empty(status: StatusCode) -> Reply {
    response(status, "application/json", None)
}

pub(super) fn checkpoint(reply: &mut Reply, advance: Option<Advance>) {
    if reply.status().is_success() {
        reply.body_mut().advance = advance;
    }
}
