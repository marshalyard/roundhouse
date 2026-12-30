//! The spans that a collector receives, and what a function is told.

mod common;

use std::time::{Duration, Instant};

use serde_json::Value;

use common::*;

const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
const PARENT: &str = "b7ad6b7169203331";

fn traced(collector: &str, function_settings: &str) -> Roundhouse {
    let mut yaml = config(shared_storage(), "", function_settings, function());
    yaml.push_str(&format!(
        "tracing: {{ endpoint: 'http://{collector}/v1/traces', sample: 0, headers: {{ X-Key: k }} }}\n"
    ));
    Roundhouse::run(&yaml)
}

fn call(roundhouse: &Roundhouse, path: &str, flags: &str) -> Reply {
    let headers = format!(
        "ce-id: 7\r\nce-type: t\r\ntraceparent: 00-{TRACE}-{PARENT}-{flags}\r\ntracestate: a=b\r\n"
    );
    roundhouse.send(&post(&format!("/functions/{path}"), &headers, ""))
}

/// Stops roundhouse, which sends what is waiting, and gives every span.
fn spans(mut roundhouse: Roundhouse, collector: &Api) -> Vec<Value> {
    roundhouse.signal("-TERM");
    roundhouse.child.wait().unwrap();
    let bodies = collector.bodies.lock().unwrap();
    let batches = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    batches
        .flat_map(|batch| {
            let of = &batch["resourceSpans"][0];
            assert_eq!(
                of["resource"]["attributes"][0]["value"]["stringValue"],
                "roundhouse"
            );
            of["scopeSpans"][0]["spans"].as_array().unwrap().clone()
        })
        .collect()
}

fn attribute(span: &Value, key: &str) -> Value {
    let all = span["attributes"].as_array().unwrap();
    let found = all.iter().find(|attribute| attribute["key"] == key);
    found.map_or(Value::Null, |attribute| {
        attribute["value"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone()
    })
}

#[test]
fn a_call_is_a_span_in_its_callers_trace() {
    let collector = api(DONE);
    let roundhouse = traced(&collector.address, "");
    let seen = call(&roundhouse, "f", "01").json();
    let spans = spans(roundhouse, &collector);
    assert_eq!(spans.len(), 1, "{spans:?}");
    let span = &spans[0];
    assert_eq!(span["name"], "call f");
    assert_eq!(span["kind"], 2);
    assert_eq!(span["traceId"], TRACE);
    assert_eq!(span["parentSpanId"], PARENT);
    assert_eq!(attribute(span, "roundhouse.function"), "f");
    assert_eq!(attribute(span, "cloudevents.event.id"), "7");
    assert_eq!(attribute(span, "http.response.status_code"), "200");
    assert_eq!(span["status"], Value::Null);
    // What the function passes on is below this span.
    let own = span["spanId"].as_str().unwrap();
    assert_eq!(
        seen["headers"]["traceparent"],
        format!("00-{TRACE}-{own}-01")
    );
    assert_eq!(seen["headers"]["tracestate"], "a=b");
    let received = collector.received.lock().unwrap()[0].to_lowercase();
    assert!(received.starts_with("post /v1/traces "), "{received}");
    assert!(received.contains("x-key: k"), "{received}");
    assert!(received.contains(&format!("host: {}", collector.address)));
}

#[test]
fn failures_are_marked_and_logged_with_the_trace() {
    let collector = api(DONE);
    let roundhouse = traced(&collector.address, ", timeout: 500ms");
    assert_eq!(call(&roundhouse, "f/sleep", "01").status, 504);
    assert_eq!(call(&roundhouse, "nothing", "01").status, 404);
    let line = format!("trace={TRACE} event=7: stopped: it took too long");
    eventually("the log line", || roundhouse.says(&line));
    let spans = spans(roundhouse, &collector);
    let problems: Vec<_> = spans
        .iter()
        .map(|span| {
            (
                span["name"].as_str().unwrap(),
                span["status"]["message"].as_str().unwrap(),
            )
        })
        .collect();
    // The name is not one of ours, so it is not repeated.
    assert_eq!(
        problems,
        [
            ("call f", "stopped: it took too long"),
            ("call", "answered 404")
        ]
    );
}

#[test]
fn a_call_that_its_caller_leaves_is_recorded() {
    let collector = api(DONE);
    let roundhouse = traced(&collector.address, ", timeout: 30s");
    let headers = format!("traceparent: 00-{TRACE}-{PARENT}-01\r\n");
    let waiting = roundhouse.open(&post("/functions/f/sleep", &headers, ""));
    std::thread::sleep(Duration::from_millis(500));
    drop(waiting);
    eventually("the end", || {
        roundhouse.metrics().contains("result=\"cancelled\"} 1")
    });
    let spans = spans(roundhouse, &collector);
    assert_eq!(spans[0]["status"]["message"], "never finished");
}

#[test]
fn an_unsampled_trace_is_passed_on_but_not_recorded() {
    let collector = api(DONE);
    let roundhouse = traced(&collector.address, "");
    let seen = call(&roundhouse, "f", "00").json();
    let passed = seen["headers"]["traceparent"].as_str().unwrap();
    assert!(passed.starts_with(&format!("00-{TRACE}-")) && passed.ends_with("-00"));
    // None came with this one, so it starts a trace, which `sample: 0` never records.
    let seen = roundhouse.get("/functions/f").json();
    assert!(seen["headers"]["traceparent"]
        .as_str()
        .unwrap()
        .ends_with("-00"));
    assert!(spans(roundhouse, &collector).is_empty());
}

#[test]
fn without_tracing_the_headers_pass_unchanged() {
    let roundhouse = Roundhouse::with("", "");
    let seen = call(&roundhouse, "f", "01").json();
    assert_eq!(
        seen["headers"]["traceparent"],
        format!("00-{TRACE}-{PARENT}-01")
    );
}

#[test]
fn a_collector_that_is_down_costs_only_spans() {
    let mut roundhouse = traced("127.0.0.1:1", "");
    let start = Instant::now();
    assert_eq!(call(&roundhouse, "f", "01").status, 200);
    eventually("the loss is counted", || {
        roundhouse
            .metrics()
            .contains("roundhouse_spans_total{result=\"dropped\"} 1\n")
    });
    assert!(roundhouse.says("cannot send spans"));
    assert!(start.elapsed() < Duration::from_secs(9));
    roundhouse.signal("-TERM");
    assert_eq!(roundhouse.child.wait().unwrap().code(), Some(0));
}
