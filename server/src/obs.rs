//! Observability (docs/guidelines/observability.md O1-O6): the request id
//! every answer and every line of a request carries, the formatter that
//! writes a line as one JSON object of the fields the lists allow and no
//! other, and the monitor's health check, a closed list of codes.

use std::io::Write;
use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Instrument, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

use crate::address;
use crate::blobs;
use crate::cells::handoff::OUTBOX_LATE_SECS;
use crate::refusal::{self, Refusal};
use crate::state::AppState;

/// Every field name a line may hold (O1 to O3, O6): what the code logs, and
/// nothing a later task will log until it does.
pub const ALLOWED: &[&str] = &[
    "message",
    "request_id",
    "method",
    "route",
    "status",
    "elapsed_ms",
    "code",
    "count",
    "job",
    "cell",
    "cause",
    "error",
    "missing",
    "dropped",
    "cleanup_failed",
    "forwarded_id",
    "attempt",
];

/// Fields whose value is the id of a mailbox, device, account, group or
/// agent (O2, O6). A task that logs one adds it here and to `ALLOWED`.
pub const IDS: &[&str] = &[];

/// Fields whose value is an IP address or a network, in any form, a hash
/// included (O2, O6). An id in `local@host` form is an id, in `IDS`. A task
/// that logs one adds it here and to `ALLOWED`.
pub const NETS: &[&str] = &[];

/// The header that carries a request's id back (O4).
pub const REQUEST_ID: &str = "x-request-id";

/// This request's id, in the request's extensions for the layers and
/// handlers inside `request_id`: a forward states it to the peer.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

/// Whose events are written with their fields: this crate's. Another
/// crate's is written with its target alone.
const OWN_TARGET: &str = "flare_server";

/// The names of `fields` that may be written on one line.
fn kept<'a>(fields: &[&'a str], allowed: &[&str], ids: &[&str], nets: &[&str]) -> Vec<&'a str> {
    let has_id = fields.iter().any(|name| ids.contains(name));
    let keep = |name: &&str| allowed.contains(name) && !(has_id && nets.contains(name));
    fields.iter().copied().filter(keep).collect()
}

/// The fields of an event or a span as JSON values, in the order recorded.
/// A name recorded again keeps its place and takes the new value.
#[derive(Default, Clone)]
struct Fields(Vec<(&'static str, Value)>);

impl Fields {
    fn set(&mut self, field: &Field, value: Value) {
        let name = field.name();
        match self.0.iter_mut().find(|(held, _)| *held == name) {
            Some((_, held)) => *held = value,
            None => self.0.push((name, value)),
        }
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.set(field, Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.set(field, Value::from(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.set(field, Value::from(value));
    }

    /// A number that does not fit in 64 bits is written as its text.
    fn record_u128(&mut self, field: &Field, value: u128) {
        let value =
            u64::try_from(value).map_or_else(|_| Value::from(value.to_string()), Value::from);
        self.set(field, value);
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        let value =
            i64::try_from(value).map_or_else(|_| Value::from(value.to_string()), Value::from);
        self.set(field, value);
    }

    /// Not a finite number is `null`.
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.set(field, Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.set(field, Value::from(value));
    }

    /// The message and every `%` or `?` field: their text, as a string.
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.set(field, Value::from(format!("{value:?}")));
    }
}

/// Appends `"name":value` to an object being written.
fn field(text: &mut Vec<u8>, name: &str, value: &Value) {
    if text.len() > 1 {
        text.push(b',');
    }
    // Writing a string or a value into a `Vec` cannot fail.
    let _ = serde_json::to_writer(&mut *text, name);
    text.push(b':');
    let _ = serde_json::to_writer(&mut *text, value);
}

/// `{"ts":…,"level":…` with the time now.
fn opened(level: &Level) -> Vec<u8> {
    let ts = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    let mut text = Vec::with_capacity(256);
    text.push(b'{');
    field(&mut text, "ts", &Value::from(ts));
    field(&mut text, "level", &Value::from(level.as_str()));
    text
}

/// One JSON object on one line: `ts`, `level`, then the fields `kept`
/// allows, the event's before its spans', each name once.
fn line(level: &Level, fields: &[(&'static str, Value)]) -> Vec<u8> {
    let mut text = opened(level);
    let names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    let keep = kept(&names, ALLOWED, IDS, NETS);
    let mut written: Vec<&str> = Vec::with_capacity(keep.len());
    for (name, value) in fields {
        if keep.contains(name) && !written.contains(name) {
            written.push(name);
            field(&mut text, name, value);
        }
    }
    text.extend_from_slice(b"}\n");
    text
}

/// The line of another crate's event: its module, never its message or
/// fields, whose text this crate does not choose (O1, O2).
fn foreign(level: &Level, target: &'static str) -> Vec<u8> {
    let mut text = opened(level);
    field(&mut text, "target", &Value::from(target));
    text.extend_from_slice(b"}\n");
    text
}

/// The layer that writes each event as a line to `writer`.
struct JsonLines<W> {
    writer: W,
}

impl<S, W> Layer<S> for JsonLines<W>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + 'static,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<Fields>()
        {
            values.record(fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let text = if metadata.target().starts_with(OWN_TARGET) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            if let Some(scope) = ctx.event_scope(event) {
                for span in scope {
                    if let Some(theirs) = span.extensions().get::<Fields>() {
                        fields.0.extend(theirs.0.iter().cloned());
                    }
                }
            }
            line(metadata.level(), &fields.0)
        } else {
            foreign(metadata.level(), metadata.target())
        };
        // A line that cannot be written is lost; logging never fails a
        // request.
        let _ = self.writer.make_writer().write_all(&text);
    }
}

/// The subscriber the binary installs, writing to `writer`: lines at INFO
/// and above, each one JSON object of allowed fields.
pub fn subscriber<W>(writer: W) -> impl Subscriber + Send + Sync
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(JsonLines { writer })
}

/// What a line says of the method: a client may send any token there.
fn method_name(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        _ => "other",
    }
}

/// Gives the request an id, runs it in a `request` span with its method
/// and route template, logs its status and time, and sends the id back as
/// `X-Request-Id` (O4). The outermost layer, so every answer has both.
pub async fn request_id(mut request: Request, next: Next) -> Response {
    let id = address::random_local();
    let method = method_name(request.method());
    // The template, never the URI: a URI holds ids and handles (O1).
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str)
        .to_owned();
    // `forwarded_id` is the id the forwarding cell gave the same request,
    // recorded when a verified peer states it (C8).
    let span = tracing::info_span!(
        "request",
        request_id = id.as_str(),
        method,
        route = route.as_str(),
        forwarded_id = tracing::field::Empty
    );
    request.extensions_mut().insert(RequestId(id.clone()));
    let started = Instant::now();
    let mut response = next.run(request).instrument(span.clone()).await;
    let status = response.status().as_u16();
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    span.in_scope(|| tracing::info!(status, elapsed_ms, "request"));
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(REQUEST_ID, value);
    }
    response
}

/// What the monitor answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// No request can be answered; the code of the part that fails.
    Down(Refusal),
    /// Requests are answered; the parts that fail on their own, if any.
    Up { degraded: Vec<&'static str> },
}

/// `Down` with the code of a part without which no request is answered, or
/// `Up` with the parts that fail on their own, in O5's order. The storage
/// check is local and made on every call; the blob check may leave the
/// cell, so it is bounded, made by one caller at a time and kept (O6). The
/// outbox check reads this cell's own database, on every call: a peer that
/// has not taken its rows for ten minutes is named, and never turns the
/// answer to 503. The push and turn checks each read one flag the last
/// provider answer set and leave the cell for nothing, so O6's bound and
/// kept result do not apply to them. Why a check failed is logged.
pub async fn health(app: &AppState) -> Health {
    if let Err(error) = app.store.ping().await {
        tracing::error!(%error, "storage check");
        return Health::Down(refusal::STORAGE);
    }
    let mut degraded = Vec::new();
    if !blobs::probe::healthy(app).await {
        degraded.push("blobs");
    }
    match app.store.outbox_oldest().await {
        Ok(Some(oldest)) if app.clock.unix() - oldest > OUTBOX_LATE_SECS => {
            degraded.push("outbox");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::error!(%error, "storage check");
            return Health::Down(refusal::STORAGE);
        }
    }
    if app.push.failing() {
        degraded.push("push");
    }
    if app.turn.failing() {
        degraded.push("turn");
    }
    Health::Up { degraded }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_network_field_is_dropped_beside_an_id() {
        let allowed = ["code", "device", "peer_net"];
        let (ids, nets) = (["device"], ["peer_net"]);
        let beside_id = kept(
            &["code", "device", "peer_net", "token"],
            &allowed,
            &ids,
            &nets,
        );
        assert_eq!(beside_id, ["code", "device"]);
        let alone = kept(&["code", "peer_net", "token"], &allowed, &ids, &nets);
        assert_eq!(alone, ["code", "peer_net"]);
    }

    #[test]
    fn the_lists_agree() {
        for name in IDS.iter().chain(NETS) {
            assert!(ALLOWED.contains(name), "{name}");
        }
        assert!(IDS.iter().all(|name| !NETS.contains(name)));
    }
}
