//! Health, metrics and stopping.

mod common;

use std::io::Read;
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};

use common::*;

#[track_caller]
fn has(metrics: &str, line: &str) {
    assert!(
        metrics.lines().any(|l| l == line),
        "no `{line}` in\n{metrics}"
    );
}

/// The value of the series that starts with `series`.
#[track_caller]
fn value(metrics: &str, series: &str) -> f64 {
    let line = metrics.lines().find_map(|line| line.strip_prefix(series));
    let line = line.unwrap_or_else(|| panic!("no `{series}` in\n{metrics}"));
    line.trim().parse().unwrap()
}

#[test]
fn health_and_metrics_need_no_token() {
    let roundhouse = Roundhouse::with(", auth: { token: secret }", "");
    for path in ["/healthz", "/readyz"] {
        let reply = roundhouse.get(path);
        assert_eq!((reply.status, reply.body.as_str()), (200, "ok"), "{path}");
    }
    let reply = roundhouse.get("/metrics");
    assert_eq!(reply.status, 200);
    assert!(reply
        .head
        .contains("content-type: text/plain; version=0.0.4"));
    assert_eq!(roundhouse.send(&post("/metrics", "", "")).status, 405);
}

#[test]
fn calls_are_counted_by_how_they_ended() {
    let roundhouse = Roundhouse::with("", ", timeout: 500ms");
    let calls = |result: &str, count: u32| {
        format!(
            "roundhouse_calls_total{{tenant=\"default\",function=\"f\",result=\"{result}\"}} {count}"
        )
    };
    // Shown before anything has happened, so that a rate can be worked out from the first.
    let results = [
        "ok",
        "error",
        "crashed",
        "timed_out",
        "too_large",
        "cancelled",
    ];
    for result in results {
        has(&roundhouse.metrics(), &calls(result, 0));
    }
    // What the function answers is its own business, unless it says that it failed.
    for path in ["", "/teapot", "/fail", "/crash", "/sleep", "/large"] {
        roundhouse.get(&format!("/functions/f{path}"));
    }
    let metrics = roundhouse.metrics();
    for (result, count) in results.into_iter().zip([2, 1, 1, 1, 1, 0]) {
        has(&metrics, &calls(result, count));
    }
}

#[test]
fn time_and_memory_are_measured_for_failed_calls_too() {
    let labels = "{tenant=\"default\",function=\"f\"";
    let read = |roundhouse: &Roundhouse| {
        let metrics = roundhouse.metrics();
        let of = |name: &str| value(&metrics, &format!("roundhouse_{name}{labels}}}"));
        (
            of("call_seconds_count"),
            of("call_seconds_sum"),
            of("call_peak_memory_bytes_count"),
            of("call_peak_memory_bytes_sum"),
        )
    };
    let roundhouse = Roundhouse::with("", ", timeout: 500ms, memory: 32MiB");
    roundhouse.get("/functions/f/sleep");
    let (calls, seconds, _, small) = read(&roundhouse);
    assert_eq!(calls, 1.0);
    assert!((0.5..2.0).contains(&seconds), "{seconds}");
    assert!((65536.0..8e6).contains(&small), "{small}");
    roundhouse.get("/functions/f/memory");
    let (calls, _, measured, both) = read(&roundhouse);
    assert_eq!((calls, measured), (2.0, 2.0));
    let large = both - small;
    let limit = f64::from(32 << 20);
    assert!((limit / 2.0..=limit).contains(&large), "{large}");

    let metrics = roundhouse.metrics();
    let bucket = |le: &str| {
        let series = format!("roundhouse_call_seconds_bucket{labels},le=\"{le}\"}}");
        value(&metrics, &series)
    };
    assert_eq!(bucket("0.001"), 0.0);
    assert_eq!((bucket("10"), bucket("+Inf")), (2.0, 2.0));
    assert!(value(&metrics, &format!("roundhouse_prepare_seconds{labels}}}")) > 0.0);
}

#[test]
fn running_and_refused_calls_are_shown() {
    let roundhouse = Roundhouse::with(
        ", max_request_size: 1KiB, auth: { token: secret }",
        ", concurrency: 1, timeout: 30s",
    );
    let token = "roundhouse-token: secret\r\n";
    let of_f = |name: &str, count: u32| {
        format!("roundhouse_{name}{{tenant=\"default\",function=\"f\"}} {count}")
    };
    let waiting = roundhouse.open(&post("/functions/f/sleep", token, ""));
    eventually("running", || {
        roundhouse.metrics().contains(&of_f("calls_running", 1))
    });
    assert_eq!(
        roundhouse.send(&post("/functions/f", token, "")).status,
        429
    );
    has(&roundhouse.metrics(), &of_f("throttled_total", 1));
    // Its caller leaves.
    drop(waiting);
    eventually("cancelled", || {
        roundhouse.metrics().contains("result=\"cancelled\"} 1")
    });
    has(&roundhouse.metrics(), &of_f("calls_running", 0));

    roundhouse.get("/functions/f");
    roundhouse.send(&post("/functions/unknown", token, ""));
    roundhouse.send(&post("/functions/f", token, &"x".repeat(2000)));
    let metrics = roundhouse.metrics();
    for status in [401, 404, 413] {
        has(
            &metrics,
            &format!("roundhouse_refused_requests_total{{status=\"{status}\"}} 1"),
        );
    }
    // Anyone can make up names, and each would be kept.
    assert!(!metrics.contains("unknown"));
}

fn signal(roundhouse: &Roundhouse) {
    let id = roundhouse.child.id().to_string();
    let sent = Command::new("kill").args(["-TERM", &id]).status().unwrap();
    assert!(sent.success());
}

/// Waits for the process to end, and gives its exit code.
fn ended(roundhouse: &mut Roundhouse, within: Duration) -> Option<i32> {
    let start = Instant::now();
    loop {
        if let Some(status) = roundhouse.child.try_wait().unwrap() {
            return status.code();
        }
        assert!(start.elapsed() < within, "still running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn stopping_lets_calls_finish() {
    let mut roundhouse = Roundhouse::with("", "");
    // One that is open but has no request must not hold it up.
    let mut idle = TcpStream::connect(&roundhouse.address).unwrap();
    let waiting = roundhouse.open(&get("/functions/f/wait"));
    std::thread::sleep(Duration::from_millis(300));
    signal(&roundhouse);
    eventually("new callers are refused", || {
        TcpStream::connect(&roundhouse.address).is_err()
    });
    let reply = read(waiting);
    assert_eq!((reply.status, reply.body.as_str()), (200, "waited"));
    assert_eq!(ended(&mut roundhouse, Duration::from_secs(3)), Some(0));
    assert_eq!(idle.read(&mut [0; 1]).unwrap_or(0), 0);
}

#[test]
fn a_second_signal_stops_at_once() {
    let mut roundhouse = Roundhouse::with("", ", timeout: 60s");
    let _waiting = roundhouse.open(&get("/functions/f/loop"));
    std::thread::sleep(Duration::from_millis(300));
    signal(&roundhouse);
    std::thread::sleep(Duration::from_millis(500));
    assert!(roundhouse.child.try_wait().unwrap().is_none(), "it ended");
    signal(&roundhouse);
    assert_eq!(ended(&mut roundhouse, Duration::from_secs(3)), Some(0));
}
