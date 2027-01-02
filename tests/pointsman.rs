//! Delivers events with the real pointsman. Run with the path of its binary:
//!
//! ```sh
//! POINTSMAN=../pointsman/target/debug/pointsman cargo test --test pointsman -- --ignored
//! ```

mod common;

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

use common::*;

const TOKEN: &str = ", auth: { token: secret }";

struct Pointsman {
    child: Child,
    address: String,
    dir: TempDir,
}

impl Drop for Pointsman {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Pointsman {
    /// Sends every event to `path` of the function `f`.
    fn to(roundhouse: &str, path: &str, token: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config.yaml");
        let yaml = format!(
            "server: {{ listen: '127.0.0.1:0' }}\nstorage: {{ path: '{}/data' }}\n\
             defaults: {{ retry: {{ backoff: 100ms, max_backoff: 500ms }} }}\n\
             destinations:\n  f:\n    url: 'http://{roundhouse}/functions/f{path}'\n    \
             headers: {{ Roundhouse-Token: {token} }}\n\
             routes: [{{ match: {{}}, to: [f] }}]\n",
            dir.path().display()
        );
        std::fs::write(&config, yaml).unwrap();
        let binary = std::env::var("POINTSMAN").expect("POINTSMAN is the path of its binary");
        let mut child = Command::new(binary)
            .arg("run")
            .arg(config)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut said = Vec::new();
        let address = loop {
            let line = stderr.next().and_then(Result::ok);
            let line = line.unwrap_or_else(|| panic!("pointsman stopped: {said:?}"));
            if let Some((_, address)) = line.split_once("listening on ") {
                break address.split_whitespace().next().unwrap().to_string();
            }
            said.push(line);
        };
        std::thread::spawn(move || stderr.for_each(drop));
        Self {
            child,
            address,
            dir,
        }
    }

    fn accept(&self, id: &str) {
        let headers = format!(
            "ce-specversion: 1.0\r\nce-id: {id}\r\nce-source: /shop\r\nce-type: order.created\r\n\
             content-type: application/json\r\n\
             traceparent: 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01\r\n"
        );
        let reply = send_to(&self.address, &post("/events", &headers, "{\"total\":17}"));
        assert_eq!(reply.status, 202, "{}", reply.body);
    }

    fn dead_letters(&self) -> Vec<Value> {
        let path = self.dir.path().join("data/dead/f.jsonl");
        let letters = std::fs::read_to_string(path).unwrap_or_default();
        letters
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

/// The settings of a function that may call `api`, and where to deliver events that it passes on.
fn forwarding(api: &Api) -> (String, String) {
    let address = &api.address;
    (
        format!(", allow_http: ['http://{address}']"),
        format!("/forward?http://{address}/mail"),
    )
}

/// How often `api` was asked for each event, by the event's `id`.
fn asked(api: &Api, id: &str) -> usize {
    let line = format!("idempotency-key: {id}\r\n");
    let received = api.received.lock().unwrap();
    received.iter().filter(|head| head.contains(&line)).count()
}

#[test]
#[ignore = "needs pointsman"]
fn a_function_receives_the_event() {
    let roundhouse = Roundhouse::with(TOKEN, "");
    let pointsman = Pointsman::to(&roundhouse.address, "/log", "secret");
    pointsman.accept("1");
    let logged = || {
        let lines = roundhouse.lines.lock().unwrap();
        // Everything after the first `: ` is what the function printed.
        let mut texts = lines.iter().filter_map(|line| line.split_once(": "));
        texts.find_map(|(_, text)| serde_json::from_str::<Value>(text).ok())
    };
    eventually("the event", || logged().is_some());
    let seen = logged().unwrap();
    assert_eq!(seen["method"], "POST");
    assert_eq!(seen["body"], "{\"total\":17}");
    let headers = &seen["headers"];
    assert_eq!(headers["ce-id"], "1");
    assert_eq!(headers["ce-source"], "/shop");
    assert_eq!(headers["ce-type"], "order.created");
    assert_eq!(headers["content-type"], "application/json");
    let trace = headers["traceparent"].as_str().unwrap_or_default();
    assert!(trace.contains("0af7651916cd43dd8448eb211c80319c"), "{seen}");
    assert_eq!(headers["roundhouse-token"], Value::Null);
    assert!(pointsman.dead_letters().is_empty());
}

#[test]
#[ignore = "needs pointsman"]
fn an_event_is_tried_again_after_a_crash() {
    let api = api_that(|number| match number {
        1 | 2 => "HTTP/1.1 503 X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        _ => DONE,
    });
    let (settings, path) = forwarding(&api);
    let roundhouse = Roundhouse::with(&(TOKEN.to_string() + &internal(&api)), &settings);
    let pointsman = Pointsman::to(&roundhouse.address, &path, "secret");
    pointsman.accept("1");
    eventually("the third attempt", || asked(&api, "1") == 3);
    // It is done, and is not sent again.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(asked(&api, "1"), 3);
    assert!(pointsman.dead_letters().is_empty());
}

#[test]
#[ignore = "needs pointsman"]
fn an_event_that_a_function_refuses_is_a_dead_letter_at_once() {
    let api = api("HTTP/1.1 404 X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let (settings, path) = forwarding(&api);
    let roundhouse = Roundhouse::with(&(TOKEN.to_string() + &internal(&api)), &settings);
    let pointsman = Pointsman::to(&roundhouse.address, &path, "secret");
    pointsman.accept("1");
    eventually("a dead letter", || pointsman.dead_letters().len() == 1);
    let letter = pointsman.dead_letters()[0].to_string();
    assert!(letter.contains("404"), "{letter}");
    assert_eq!(asked(&api, "1"), 1);
}

#[test]
#[ignore = "needs pointsman"]
fn events_sent_with_a_wrong_token_are_dead_letters() {
    let roundhouse = Roundhouse::with(TOKEN, "");
    let pointsman = Pointsman::to(&roundhouse.address, "/log", "wrong");
    pointsman.accept("1");
    eventually("a dead letter", || pointsman.dead_letters().len() == 1);
    let letter = pointsman.dead_letters()[0].to_string();
    assert!(letter.contains("401"), "{letter}");
}

#[test]
#[ignore = "needs pointsman"]
fn more_events_than_a_function_takes_at_once_all_arrive() {
    let api = api(DONE);
    let (settings, path) = forwarding(&api);
    let roundhouse = Roundhouse::with(
        &(TOKEN.to_string() + &internal(&api)),
        &format!("{settings}, concurrency: 2"),
    );
    let pointsman = Pointsman::to(&roundhouse.address, &path, "secret");
    let ids: Vec<_> = (0..12).map(|n| format!("burst-{n}")).collect();
    for id in &ids {
        pointsman.accept(id);
    }
    eventually("every event", || ids.iter().all(|id| asked(&api, id) >= 1));
    assert!(api.most.load(std::sync::atomic::Ordering::SeqCst) <= 2);
    assert!(pointsman.dead_letters().is_empty());
}

#[test]
#[ignore = "needs pointsman"]
fn an_event_survives_roundhouse_being_killed_during_the_call() {
    let api = api_that(|number| {
        if number == 1 {
            std::thread::sleep(Duration::from_secs(60));
        }
        DONE
    });
    let (settings, path) = forwarding(&api);
    // The second one has to be found where the first one was.
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap().to_string();
    drop(free);
    let yaml = config(
        shared_storage(),
        &(TOKEN.to_string() + &internal(&api)),
        &settings,
        function(),
    )
    .replace("127.0.0.1:0", &address);
    let roundhouse = Roundhouse::run(&yaml);
    let pointsman = Pointsman::to(&address, &path, "secret");
    pointsman.accept("1");
    eventually("the call", || asked(&api, "1") == 1);
    drop(roundhouse);
    let _again = Roundhouse::run(&yaml);
    eventually("another call", || asked(&api, "1") == 2);
    assert!(pointsman.dead_letters().is_empty());
}
