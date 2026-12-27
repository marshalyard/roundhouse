//! Tracing: a span for each call, sent to an OpenTelemetry collector.
//!
//! Off unless the config names an endpoint. Nothing here may delay a call: spans wait in a bounded
//! queue, and a full queue or a collector that does not answer drops them.
//!
//! Mostly the same as pointsman's `trace.rs`; a fix to one is likely due in the other.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CONNECTION, CONTENT_TYPE, HOST};
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use wasmtime_wasi_http::{default_send_request, Error};

use crate::config::Tracing;

/// How many spans wait to be sent.
const QUEUE: usize = 2048;
/// The most spans in one request to the collector.
const BATCH: usize = 512;
/// How long spans wait for a fuller batch.
const EVERY: Duration = Duration::from_secs(5);
/// How long the collector has to answer.
const ANSWER: Duration = Duration::from_secs(5);

/// Where a call sits in a trace: what `traceparent` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Context {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub sampled: bool,
}

impl Context {
    /// A `traceparent` value; `None` unless it is valid.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('-');
        let (version, trace, span, flags) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        // A later version may add fields; version 00 may not.
        if version.len() != 2 || version == "ff" || (version == "00" && parts.next().is_some()) {
            return None;
        }
        let version = unhex::<1>(version)?;
        let flags = unhex::<1>(flags)?;
        let (trace_id, span_id) = (unhex::<16>(trace)?, unhex::<8>(span)?);
        if version[0] == 0xff || trace_id == [0; 16] || span_id == [0; 8] {
            return None;
        }
        Some(Self {
            trace_id,
            span_id,
            sampled: flags[0] & 1 == 1,
        })
    }

    pub fn header(&self) -> String {
        let flags = if self.sampled { "01" } else { "00" };
        format!("00-{}-{}-{flags}", hex(&self.trace_id), hex(&self.span_id))
    }
}

/// The trace that a `traceparent` names, for log lines.
pub fn trace_id(traceparent: &str) -> Option<String> {
    Context::parse(traceparent).map(|context| hex(&context.trace_id))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Lower-case hexadecimal of exactly `N` bytes.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(bytes)
}

/// Not meant to be unguessable: from the operating system's randomness through the standard
/// library.
fn random() -> u64 {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    loop {
        let value = RandomState::new().hash_one(COUNT.fetch_add(1, Ordering::Relaxed));
        if value != 0 {
            return value;
        }
    }
}

fn nanos() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
    })
}

#[derive(Debug, Clone)]
enum Attribute {
    Text(String),
    Number(i64),
}

#[derive(Debug, Clone)]
struct Span {
    name: String,
    context: Context,
    parent: Option<[u8; 8]>,
    start: u64,
    end: u64,
    attributes: Vec<(&'static str, Attribute)>,
    error: Option<String>,
}

enum Message {
    Span(Box<Span>),
    /// Send what is waiting, then answer.
    Flush(oneshot::Sender<()>),
}

#[derive(Default)]
struct Counts {
    exported: AtomicU64,
    dropped: AtomicU64,
}

struct On {
    sample: f64,
    queue: mpsc::Sender<Message>,
    counts: Arc<Counts>,
}

/// Starts spans. Cheap to clone; does nothing when tracing is off.
#[derive(Clone, Default)]
pub struct Tracer(Option<Arc<On>>);

impl Tracer {
    pub fn off() -> Self {
        Self(None)
    }

    /// Spawns the task that sends spans, so it must be called within the runtime.
    pub fn start(config: &Tracing) -> Self {
        let (queue, spans) = mpsc::channel(QUEUE);
        let counts = Arc::new(Counts::default());
        tokio::spawn(export(spans, config.clone(), counts.clone()));
        Self(Some(Arc::new(On {
            sample: config.sample,
            queue,
            counts,
        })))
    }

    /// How many spans were sent and how many were dropped, once tracing is on.
    pub fn counts(&self) -> Option<(u64, u64)> {
        let counts = &self.0.as_ref()?.counts;
        let (exported, dropped) = (&counts.exported, &counts.dropped);
        Some((
            exported.load(Ordering::Relaxed),
            dropped.load(Ordering::Relaxed),
        ))
    }

    /// A span in the trace of `parent`, which decides whether it is recorded. With no parent it
    /// starts a trace and records it with the configured probability. `None` when tracing is off.
    pub fn start_span(&self, name: impl Into<String>, parent: Option<Context>) -> Option<Active> {
        let on = self.0.as_ref()?;
        let (trace_id, parent_id, sampled) = match parent {
            Some(parent) => (parent.trace_id, Some(parent.span_id), parent.sampled),
            None => {
                let chance = (random() >> 11) as f64 / (1u64 << 53) as f64;
                let mut id = [0; 16];
                id[..8].copy_from_slice(&random().to_be_bytes());
                id[8..].copy_from_slice(&random().to_be_bytes());
                (id, None, chance < on.sample)
            }
        };
        Some(Active {
            tracer: self.clone(),
            span: Span {
                name: name.into(),
                context: Context {
                    trace_id,
                    span_id: random().to_be_bytes(),
                    sampled,
                },
                parent: parent_id,
                start: nanos(),
                end: 0,
                attributes: Vec::new(),
                error: Some("the caller left".into()),
            },
        })
    }

    /// Sends what is waiting, giving the collector a few seconds. For stopping.
    pub async fn flush(&self) {
        let Some(on) = &self.0 else { return };
        let (done, answered) = oneshot::channel();
        if on.queue.send(Message::Flush(done)).await.is_ok() {
            let _ = tokio::time::timeout(EVERY, answered).await;
        }
    }

    fn record(&self, span: Span) {
        let Some(on) = &self.0 else { return };
        if on.queue.try_send(Message::Span(Box::new(span))).is_err() {
            on.counts.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A span that has started. Recorded when it is dropped, if its trace is sampled, as failed unless
/// `end` was called.
pub struct Active {
    tracer: Tracer,
    span: Span,
}

impl Active {
    pub fn context(&self) -> Context {
        self.span.context
    }

    /// Whether it carries on a trace, rather than starting one.
    pub fn has_parent(&self) -> bool {
        self.span.parent.is_some()
    }

    pub fn text(&mut self, key: &'static str, value: impl Into<String>) {
        self.span
            .attributes
            .push((key, Attribute::Text(value.into())));
    }

    pub fn number(&mut self, key: &'static str, value: i64) {
        self.span.attributes.push((key, Attribute::Number(value)));
    }

    pub fn rename(&mut self, name: String) {
        self.span.name = name;
    }

    /// Ends the span, as failed if there is an `error`.
    pub fn end(mut self, error: Option<String>) {
        self.span.error = error;
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if self.span.context.sampled {
            let mut span = self.span.clone();
            span.end = nanos();
            self.tracer.record(span);
        }
    }
}

async fn export(mut spans: mpsc::Receiver<Message>, config: Tracing, counts: Arc<Counts>) {
    let mut exporter = Exporter {
        config,
        counts,
        failing: false,
    };
    let mut batch = Vec::new();
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            message = spans.recv() => match message {
                None => break,
                Some(Message::Span(span)) => {
                    batch.push(*span);
                    if batch.len() >= BATCH {
                        exporter.send(std::mem::take(&mut batch)).await;
                    }
                }
                Some(Message::Flush(done)) => {
                    exporter.send(std::mem::take(&mut batch)).await;
                    let _ = done.send(());
                }
            },
            _ = tick.tick() => exporter.send(std::mem::take(&mut batch)).await,
        }
    }
    exporter.send(batch).await;
}

struct Exporter {
    config: Tracing,
    counts: Arc<Counts>,
    /// Whether the last batch failed, so that a collector that is down is reported once.
    failing: bool,
}

impl Exporter {
    async fn send(&mut self, batch: Vec<Span>) {
        if batch.is_empty() {
            return;
        }
        let count = batch.len() as u64;
        match self.post(&batch).await {
            Ok(()) => {
                self.counts.exported.fetch_add(count, Ordering::Relaxed);
                if self.failing {
                    eprintln!("the trace collector is accepting spans again");
                    self.failing = false;
                }
            }
            Err(problem) => {
                self.counts.dropped.fetch_add(count, Ordering::Relaxed);
                if !self.failing {
                    eprintln!("warning: cannot send spans to the collector: {problem}");
                    self.failing = true;
                }
            }
        }
    }

    async fn post(&self, batch: &[Span]) -> Result<(), String> {
        let body = serde_json::to_vec(&encode(batch)).map_err(|problem| problem.to_string())?;
        let body = Full::new(Bytes::from(body)).map_err(|never| -> Error { match never {} });
        let mut request = Request::new(body);
        *request.method_mut() = Method::POST;
        *request.uri_mut() = self.config.endpoint.clone();
        let headers = request.headers_mut();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
        let host = self.config.endpoint.authority().map(|a| a.as_str());
        if let Some(Ok(host)) = host.map(HeaderValue::from_str) {
            headers.insert(HOST, host);
        }
        // Checked when the config was loaded.
        for (name, value) in &self.config.headers {
            if let (Ok(name), Ok(value)) =
                (HeaderName::try_from(name), HeaderValue::from_str(value))
            {
                headers.insert(name, value);
            }
        }
        // The status is all that matters, so the connection ends with it.
        let answer = tokio::time::timeout(ANSWER, default_send_request(request, None)).await;
        let (response, _) = answer
            .map_err(|_| "timed out".to_string())?
            .map_err(|problem| problem.to_string())?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("status {}", status.as_u16()))
        }
    }
}

/// OTLP over HTTP, in its JSON form.
fn encode(batch: &[Span]) -> Value {
    let spans: Vec<Value> = batch.iter().map(span).collect();
    json!({"resourceSpans": [{
        "resource": {"attributes": [
            attribute("service.name", &Attribute::Text("roundhouse".into())),
            attribute("service.version", &Attribute::Text(env!("CARGO_PKG_VERSION").into())),
        ]},
        "scopeSpans": [{"scope": {"name": "roundhouse"}, "spans": spans}],
    }]})
}

fn span(span: &Span) -> Value {
    let mut value = json!({
        "traceId": hex(&span.context.trace_id),
        "spanId": hex(&span.context.span_id),
        "name": span.name,
        // A server's.
        "kind": 2,
        "startTimeUnixNano": span.start.to_string(),
        "endTimeUnixNano": span.end.to_string(),
        "attributes": span.attributes.iter().map(|(key, v)| attribute(key, v)).collect::<Vec<_>>(),
    });
    if let Some(parent) = span.parent {
        value["parentSpanId"] = json!(hex(&parent));
    }
    if let Some(message) = &span.error {
        value["status"] = json!({"code": 2, "message": message});
    }
    value
}

fn attribute(key: &str, value: &Attribute) -> Value {
    let value = match value {
        Attribute::Text(text) => json!({"stringValue": text}),
        Attribute::Number(number) => json!({"intValue": number.to_string()}),
    };
    json!({"key": key, "value": value})
}
