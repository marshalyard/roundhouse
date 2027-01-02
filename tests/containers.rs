//! Functions that are containers, with a turntable that does what the test says. `turntable.sh` has a
//! real one.

mod common;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

use common::yard::{by, reply, Yard};
use common::*;

const CALL: &str = "/functions/f";

struct Test {
    yard: Yard,
    registry: Registry,
    digest: String,
    storage: TempDir,
}

impl Test {
    fn new(application: impl Fn(&str, &str, &mut UnixStream) + Send + Sync + 'static) -> Self {
        Self::with(Yard::new(application))
    }

    fn with(yard: Yard) -> Self {
        let registry = Registry::new();
        let digest = image(&registry, "one");
        let storage = TempDir::new().unwrap();
        Self {
            yard,
            registry,
            digest,
            storage,
        }
    }

    /// With `f` in a container, and `w`, which is WebAssembly.
    fn config(&self, more: &str) -> String {
        self.config_of(&self.registry.reference(&self.digest), more)
    }

    fn config_of(&self, component: &str, more: &str) -> String {
        let wasm = function().display();
        self.yard.section()
            + &format!(
                "server: {{ listen: '127.0.0.1:0', max_concurrency: 50 }}\nstorage: {{ path: '{}' }}\n\
                 registries: {{ '{}': {{ plain_http: true }} }}\nfunctions:\n  \
                 w: {{ runtime: wasm, component: '{wasm}' }}\n  \
                 f: {{ runtime: container, component: '{component}'{more} }}\n",
                self.storage.path().display(),
                self.registry.address
            )
    }

    fn run(&self, more: &str) -> Roundhouse {
        Roundhouse::run(&self.config(more))
    }
}

fn hello(_: &str, _: &str, to: &mut UnixStream) {
    reply(to, "hello");
}

/// An application that takes the request and says nothing, and does not close the connection either.
fn silent(_: &str, _: &str, _: &mut UnixStream) {
    std::thread::sleep(Duration::from_secs(20));
}

#[track_caller]
fn not_started(reply: &Reply) -> u64 {
    assert_eq!((reply.status, reply.refused()), (503, Some("not-started")));
    let after = reply.head.split("retry-after: ").nth(1);
    after.unwrap().lines().next().unwrap().parse().unwrap()
}

#[test]
fn an_image_answers_calls() {
    let test = Test::new(|head, body, to| {
        let seen = json!({"head": head, "body": body}).to_string();
        let length = seen.len();
        // What is about this connection means nothing to the caller, and could confuse it.
        let _ = write!(
            to,
            "HTTP/1.1 201 Made\r\nx-app: 1\r\nconnection: x-hop\r\nx-hop: 1\r\nkeep-alive: timeout=5\r\n\
             roundhouse-refused: lie\r\ntransfer-encoding: chunked\r\n\r\n{length:x}\r\n{seen}\r\n0\r\n\r\n"
        );
    });
    let more = ", memory: 128MiB, env: { MODE: live }, container: { port: 3000, command: [serve] }";
    let roundhouse = test.run(more);
    // Nothing runs before it is needed, but its image is there.
    assert_eq!(test.yard.started(), 0);
    let fetched = test.yard.fetched();
    assert_eq!(fetched[0]["registry"], test.registry.address);
    assert_eq!(fetched[0]["repository"], "shop/f");
    assert_eq!(fetched[0]["digest"], test.digest);

    let headers = "ce-id: 1\r\nconnection: close\r\nexpect: 100-continue\r\n";
    let answer = roundhouse.send(&post("/functions/f/orders?a=b", headers, "{\"n\":1}"));
    // One line of the server's own comes first, as the request asked for it.
    let text = format!("{}\r\n\r\n{}", answer.head, answer.body);
    let text = text.replace("HTTP/1.1 201", "http/1.1 201");
    assert!(text.contains("http/1.1 201"), "{text}");
    assert!(text.contains("x-app: 1"), "{text}");
    for gone in ["x-hop", "keep-alive", "roundhouse-refused", "chunked"] {
        assert!(!text.contains(gone), "{gone} in {text}");
    }
    let seen: Value = serde_json::from_str(&text[text.find("{\"head").unwrap()..]).unwrap();
    assert_eq!(seen["body"], "{\"n\":1}");
    let head = seen["head"].as_str().unwrap();
    assert!(head.starts_with("POST /orders?a=b HTTP/1.1\r\n"), "{head}");
    assert!(head.contains("host: shop.example\r\n"), "{head}");
    assert!(head.contains("ce-id: 1\r\n"), "{head}");
    assert!(!head.contains("expect"), "{head}");

    assert_eq!(
        test.yard.ask(0),
        json!({"tenant": "default", "function": "f", "image": test.digest, "command": ["serve"],
            "env": {"MODE": "live"}, "port": 3000, "memory": 128 << 20})
    );
    // The next calls find it running.
    assert_eq!(roundhouse.get(CALL).status, 201);
    assert_eq!(test.yard.started(), 1);
    assert_eq!(roundhouse.get("/functions/w").status, 200);
}

#[test]
fn a_call_is_answered_whole_or_not_at_all() {
    let test = Test::new(|head, _, to| {
        let _ = match head.split(' ').nth(1).unwrap() {
            "/large" => write!(to, "HTTP/1.1 200 OK\r\n\r\n{}", "x".repeat(2000)),
            "/half" => write!(to, "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nhalf"),
            "/odd" => write!(to, "SSH-2.0-OpenSSH\r\n\r\n"),
            "/switch" => write!(to, "HTTP/1.1 101 Switching\r\nupgrade: x\r\n\r\n"),
            "/none" => Ok(()),
            _ => write!(to, "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello"),
        };
    });
    let yaml = test.config("").replace(
        "max_concurrency",
        "max_response_size: 1KiB, max_concurrency",
    );
    let roundhouse = Roundhouse::run(&yaml);
    for (path, status, reason) in [
        ("/large", 502, "response-too-large"),
        ("/half", 500, "crashed"),
        ("/odd", 500, "crashed"),
        ("/switch", 500, "crashed"),
        ("/none", 500, "crashed"),
    ] {
        let answer = roundhouse.get(&format!("{CALL}{path}"));
        assert_eq!(
            (answer.status, answer.refused()),
            (status, Some(reason)),
            "{path}"
        );
    }
    // None of this is a reason to start it again.
    assert_eq!(roundhouse.get(CALL).body, "hello");
    assert_eq!(test.yard.started(), 1);
}

#[test]
fn the_image_for_this_processor_is_taken_from_a_list() {
    let test = Test::new(hello);
    let arm = image(&test.registry, "arm");
    let list = |platforms: &[(&str, &str, &str)]| {
        let images = platforms.iter().map(|(os, processor, digest)| {
            json!({"mediaType": IMAGE, "digest": digest, "size": 9,
                "platform": {"os": os, "architecture": processor}})
        });
        let list = json!({"schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": Value::from_iter(images)});
        test.registry.put("manifests", list.to_string().as_bytes())
    };
    let other = format!("sha256:{}", "2".repeat(64));
    let good = list(&[
        ("linux", "amd64", &other),
        ("windows", "arm64", &other),
        ("linux", "arm64", &arm),
        ("unknown", "unknown", &other),
    ]);
    let roundhouse = Roundhouse::run(&test.config_of(&test.registry.reference(&good), ""));
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(test.yard.fetched()[0]["digest"], arm);
    assert_eq!(test.yard.ask(0)["image"], arm);

    let without = list(&[("linux", "amd64", &other), ("linux", "s390x", &other)]);
    let yaml = test.config_of(&test.registry.reference(&without), "");
    roundhouse.reload(&yaml, "reload refused");
    eventually("it says which there are", || {
        roundhouse.says("no image for linux/arm64, only for linux/amd64, linux/s390x")
    });
    let wasm = test.registry.function();
    roundhouse.reload(&test.config_of(&wasm, ""), "reload refused");
    eventually("it says what it is", || roundhouse.says("is WebAssembly"));
}

#[test]
fn the_registry_is_asked_for_each_tenant() {
    let test = Test::new(hello);
    let reference = test.registry.reference(&test.digest);
    let yaml = test.config("")
        + &format!(
            "tenants:\n  other: {{ functions: {{ f: {{ runtime: container, component: '{reference}' }} }} }}\n"
        );
    let roundhouse = Roundhouse::run(&yaml);
    // That the image is on the disk already does not show that this tenant may read it.
    assert_eq!(test.registry.paths().len(), 2);
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(roundhouse.get("/tenants/other/functions/f").status, 200);
    assert_eq!(test.yard.started(), 2);
    assert_eq!(test.yard.ask(1)["tenant"], "other");
    drop(roundhouse);

    // It starts while the registry is down.
    test.registry.answers.lock().unwrap().clear();
    let roundhouse = Roundhouse::run(&yaml);
    assert_eq!(roundhouse.get(CALL).status, 200);
}

#[test]
fn an_image_that_cannot_be_fetched_is_refused() {
    let test = Test::new(hello);
    let roundhouse = test.run("");
    let next = image(&test.registry, "two");
    *test.yard.fails.lock().unwrap() = Some("it wants a volume".into());
    let yaml = test.config_of(&test.registry.reference(&next), "");
    roundhouse.reload(&yaml, "reload refused");
    eventually("the reason", || roundhouse.says("it wants a volume"));
    // What was there goes on.
    assert_eq!(roundhouse.get(CALL).status, 200);
    // More than turntable gives any instance.
    roundhouse.reload(&test.config(", memory: 2GiB"), "reload refused");
    eventually("the limit", || roundhouse.says("memory_per_instance"));
}

#[test]
fn one_that_does_not_listen_is_given_up() {
    let test = Test::new(hello);
    test.yard.listens.store(false, Ordering::SeqCst);
    let roundhouse = test.run(", container: { start_timeout: 300ms }");
    let after = not_started(&roundhouse.get(CALL));
    assert_eq!(after, 1);
    eventually("it is logged", || {
        roundhouse.says("listens only on 127.0.0.1")
    });
    eventually("it is removed", || test.yard.there() == 0);

    // It is not tried again at once, and nobody waits for that.
    let began = Instant::now();
    not_started(&roundhouse.get(CALL));
    assert!(began.elapsed() < Duration::from_millis(250));
    assert_eq!(test.yard.started(), 1);

    test.yard.listens.store(true, Ordering::SeqCst);
    eventually("it is tried again", || roundhouse.get(CALL).status == 200);
    assert_eq!(test.yard.started(), 2);
    let metrics = roundhouse.metrics();
    let counted = r#"function="f",result="not_started"} "#;
    assert!(metrics.contains(counted), "{metrics}");
}

#[test]
fn one_that_ends_at_once_is_not_waited_for() {
    let test = Test::new(hello);
    test.yard.listens.store(false, Ordering::SeqCst);
    let roundhouse = test.run("");
    let call = roundhouse.open(&get(CALL));
    eventually("it starts", || test.yard.started() == 1);
    test.yard.say(0, "no config found");
    test.yard.end(0, json!({"code": 3, "out_of_memory": false}));
    let began = Instant::now();
    not_started(&read(call));
    assert!(began.elapsed() < Duration::from_secs(5));
    eventually("it is logged", || {
        roundhouse.says("roundhouse:default:function/f instance=0000000000000000: no config found")
    });
    eventually("it is logged", || roundhouse.says("it ended with code 3"));
}

#[test]
fn one_that_was_killed_without_a_reason_may_have_had_too_little_memory() {
    let test = Test::new(hello);
    test.yard.listens.store(false, Ordering::SeqCst);
    let roundhouse = test.run("");
    let call = roundhouse.open(&get(CALL));
    eventually("it starts", || test.yard.started() == 1);
    test.yard
        .end(0, json!({"code": 137, "out_of_memory": null}));
    not_started(&read(call));
    eventually("it is logged", || {
        roundhouse.says("it ended with code 137: killed, perhaps because it was out of memory")
    });
}

#[test]
fn what_turntable_refuses_is_said() {
    let test = Test::new(hello);
    let roundhouse = test.run("");
    *test.yard.refuses.lock().unwrap() = Some((429, "there are 32 instances already".into()));
    not_started(&roundhouse.get(CALL));
    eventually("it is logged", || {
        roundhouse.says("there are 32 instances already")
    });
    *test.yard.refuses.lock().unwrap() = None;
    eventually("there is room", || roundhouse.get(CALL).status == 200);
}

#[test]
fn one_that_ends_during_a_call_is_replaced() {
    let test = Test::new(|head, _, to| match head.starts_with("POST") {
        true => silent(head, "", to),
        false => hello(head, "", to),
    });
    let roundhouse = test.run(", timeout: 15s");
    let call = roundhouse.open(&post(CALL, "", ""));
    eventually("it is called", || {
        test.yard.calls.load(Ordering::SeqCst) == 1
    });
    // Nobody closes the connection, as with gVisor.
    test.yard
        .end(0, json!({"code": 137, "out_of_memory": true}));
    let began = Instant::now();
    let answer = read(call);
    assert_eq!((answer.status, answer.refused()), (500, Some("crashed")));
    assert!(began.elapsed() < Duration::from_secs(5));
    eventually("it is logged", || roundhouse.says("out of memory"));
    eventually("its rest is removed", || test.yard.there() == 0);
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(test.yard.started(), 2);
}

#[test]
fn one_that_ended_between_calls_is_started_again() {
    let test = Test::new(hello);
    let roundhouse = test.run("");
    assert_eq!(roundhouse.get(CALL).status, 200);
    test.yard.end(0, json!({"code": 0, "out_of_memory": false}));
    eventually("its rest is removed", || test.yard.there() == 0);
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(test.yard.started(), 2);
}

#[test]
fn one_that_took_too_long_is_not_trusted() {
    let test = Test::new(|head, _, to| match head.starts_with("POST") {
        true => silent(head, "", to),
        false => {
            std::thread::sleep(Duration::from_millis(700));
            hello(head, "", to);
        }
    });
    let roundhouse = test.run(", timeout: 1s, container: { per_instance: 2 }");
    let late = roundhouse.open(&post(CALL, "", ""));
    eventually("it is called", || {
        test.yard.calls.load(Ordering::SeqCst) == 1
    });
    std::thread::sleep(Duration::from_millis(600));
    let other = roundhouse.open(&get(CALL));
    let late = read(late);
    assert_eq!((late.status, late.refused()), (504, Some("timed-out")));
    // The other call on it is finished, and only then is it stopped.
    assert_eq!(test.yard.there(), 1);
    assert_eq!(read(other).status, 200);
    eventually("it is stopped", || test.yard.there() == 0);
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(test.yard.started(), 2);
}

#[test]
fn starting_does_not_count_as_running() {
    let test = Test::new(hello);
    test.yard.listens.store(false, Ordering::SeqCst);
    let roundhouse = test.run(", timeout: 500ms");
    let call = roundhouse.open(&get(CALL));
    std::thread::sleep(Duration::from_millis(1200));
    test.yard.listens.store(true, Ordering::SeqCst);
    assert_eq!(read(call).status, 200);
    let metrics = roundhouse.metrics();
    let ran = r#"roundhouse_call_seconds_sum{tenant="default",function="f"} "#;
    let ran = metrics.split(ran).nth(1).unwrap().lines().next().unwrap();
    assert!(ran.parse::<f64>().unwrap() < 0.5, "{ran}");
}

#[test]
fn there_are_as_many_instances_as_the_calls_need() {
    let test = Test::new(|_, _, to| {
        std::thread::sleep(Duration::from_millis(600));
        reply(to, "hello");
    });
    let roundhouse = test.run(", concurrency: 6, container: { per_instance: 2 }");
    let began = Instant::now();
    let open: Vec<_> = (0..5).map(|_| roundhouse.open(&get(CALL))).collect();
    for call in open {
        assert_eq!(read(call).status, 200);
    }
    assert!(
        began.elapsed() < Duration::from_millis(1150),
        "one waited for another"
    );
    assert_eq!(test.yard.started(), 3);
    // They are used again.
    let open: Vec<_> = (0..6).map(|_| roundhouse.open(&get(CALL))).collect();
    for call in open {
        assert_eq!(read(call).status, 200);
    }
    assert_eq!(test.yard.started(), 3);
}

#[test]
fn only_so_many_calls_wait() {
    let test = Test::new(hello);
    test.yard.listens.store(false, Ordering::SeqCst);
    let roundhouse = test.run(", concurrency: 20, container: { per_instance: 20, max_waiting: 2 }");
    let first = roundhouse.open(&get(CALL));
    let second = roundhouse.open(&get(CALL));
    let waiting = r#"roundhouse_calls_waiting{tenant="default",function="f"} 2"#;
    eventually("both wait", || roundhouse.metrics().contains(waiting));
    let third = roundhouse.get(CALL);
    assert_eq!((third.status, third.refused()), (429, Some("busy")));
    assert!(third.head.contains("retry-after: 1"));
    // One who leaves makes room in the queue.
    drop(second);
    let waiting = waiting.replace("} 2", "} 1");
    eventually("one is gone", || roundhouse.metrics().contains(&waiting));
    let fourth = roundhouse.open(&get(CALL));
    test.yard.listens.store(true, Ordering::SeqCst);
    assert_eq!(read(first).status, 200);
    assert_eq!(read(fourth).status, 200);
    assert_eq!(test.yard.started(), 1);
}

#[test]
fn nothing_runs_when_nobody_calls() {
    let test = Test::new(hello);
    let roundhouse = test.run(", container: { idle_after: 500ms }");
    for number in 1..=2 {
        assert_eq!(roundhouse.get(CALL).status, 200);
        assert_eq!(test.yard.there(), 1);
        eventually("it is stopped", || test.yard.there() == 0);
        assert_eq!(test.yard.started(), number);
    }
    // That it ended was no surprise.
    assert!(!roundhouse.says("level=warn"));
    let metrics = roundhouse.metrics();
    for line in [
        r#"roundhouse_instances{tenant="default",function="f",state="idle"} 0"#,
        r#"roundhouse_starts_total{tenant="default",function="f",result="ok"} 2"#,
        r#"roundhouse_wait_seconds_count{tenant="default",function="f"} 2"#,
    ] {
        assert!(metrics.contains(line), "no {line} in {metrics}");
    }
    assert!(!metrics.contains(r#"roundhouse_instances{tenant="default",function="w""#));
}

#[test]
fn an_idle_one_makes_room_for_another_function() {
    let test = Test::new(|head, _, to| {
        if head.contains("/slow") {
            std::thread::sleep(Duration::from_millis(1500));
        }
        hello(head, "", to);
    });
    test.yard.room.store(1, Ordering::SeqCst);
    let reference = test.registry.reference(&test.digest);
    let yaml =
        test.config("") + &format!("  g: {{ runtime: container, component: '{reference}' }}\n");
    let roundhouse = Roundhouse::run(&yaml);
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(roundhouse.get("/functions/g").status, 200);
    assert_eq!((test.yard.started(), test.yard.there()), (2, 1));
    // One with a call is not stopped for anybody.
    let slow = roundhouse.open(&get("/functions/g/slow"));
    eventually("it is called", || {
        test.yard.calls.load(Ordering::SeqCst) == 3
    });
    not_started(&roundhouse.get(CALL));
    assert_eq!(read(slow).status, 200);
}

#[test]
fn one_that_is_always_warm_is_there_before_the_first_call() {
    let test = Test::new(hello);
    let roundhouse = test.run(", container: { min_instances: 1, idle_after: 300ms }");
    eventually("it is there", || test.yard.there() == 1);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!((test.yard.started(), test.yard.there()), (1, 1));
    // More come and go as ever.
    let open: Vec<_> = (0..3).map(|_| roundhouse.open(&get(CALL))).collect();
    for call in open {
        assert_eq!(read(call).status, 200);
    }
    eventually("one is left", || test.yard.there() == 1);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(test.yard.there(), 1);
    // One that ends is replaced, without a call.
    let before = test.yard.started();
    for number in 0..before {
        test.yard
            .end(number, json!({"code": 1, "out_of_memory": false}));
    }
    eventually("another", || test.yard.started() == before + 1);
}

/// Otherwise one tenant could keep the room of all.
#[test]
fn one_that_is_always_warm_gives_way_to_a_call() {
    let test = Test::new(hello);
    test.yard.room.store(1, Ordering::SeqCst);
    let reference = test.registry.reference(&test.digest);
    let yaml = test.config(", container: { min_instances: 1, idle_after: 1s }")
        + &format!("  g: {{ runtime: container, component: '{reference}' }}\n");
    let roundhouse = Roundhouse::run(&yaml);
    eventually("it is there", || test.yard.there() == 1);
    assert_eq!(roundhouse.get("/functions/g").status, 200);
    assert_eq!(test.yard.started(), 2);
    // It does not push the other out in turn, unless it is called.
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(test.yard.started(), 2);
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!((test.yard.started(), test.yard.there()), (3, 1));
}

#[test]
fn without_room_nobody_is_stopped_to_keep_one_warm() {
    let test = Test::new(hello);
    test.yard.room.store(0, Ordering::SeqCst);
    let roundhouse = test.run(", container: { min_instances: 1, idle_after: 500ms }");
    let asked = || by(&test.yard.requests(), "POST /v1/instances").len();
    eventually("it is tried", || asked() == 1);
    std::thread::sleep(Duration::from_millis(600));
    let requests = test.yard.requests();
    let tries = by(&requests, "POST /v1/instances");
    assert_eq!(tries["POST /v1/instances"], 1, "again and again");
    // That it could not be is no reason to refuse a call.
    test.yard.room.store(1, Ordering::SeqCst);
    assert_eq!(roundhouse.get(CALL).status, 200);
}

#[test]
fn a_caller_who_leaves_does_not_free_the_instance() {
    let test = Test::new(|_, _, to| {
        std::thread::sleep(Duration::from_millis(800));
        reply(to, "hello");
    });
    let roundhouse = test.run(", concurrency: 1");
    assert_eq!(roundhouse.get(CALL).status, 200);
    let call = roundhouse.open(&get(CALL));
    eventually("it is called", || {
        test.yard.calls.load(Ordering::SeqCst) == 2
    });
    drop(call);
    let began = Instant::now();
    // Until roundhouse has noticed that the caller left, there is no room for another.
    eventually("the next one is called", || {
        let status = roundhouse.get(CALL).status;
        assert!([200, 429].contains(&status), "{status}");
        status == 200
    });
    assert!(
        began.elapsed() > Duration::from_millis(1100),
        "both at once"
    );
    assert_eq!(test.yard.started(), 1);
}

#[test]
fn without_turntable_the_rest_goes_on() {
    let test = Test::with(Yard::away(hello));
    let roundhouse = test.run("");
    assert_eq!(roundhouse.get("/functions/w").status, 200);
    not_started(&roundhouse.get(CALL));
    let ready = roundhouse.get("/readyz");
    assert_eq!(ready.status, 503);
    assert!(ready.body.contains("turntable"), "{}", ready.body);
    assert_eq!(roundhouse.get("/healthz").status, 200);

    test.yard.open();
    // Its image is fetched now.
    eventually("turntable is found", || roundhouse.get(CALL).status == 200);
    within(Duration::from_secs(15), "it is ready", || {
        roundhouse.get("/readyz").status == 200
    });
}

#[test]
fn a_session_that_is_over_is_begun_again() {
    let test = Test::new(hello);
    let roundhouse = test.run("");
    assert_eq!(roundhouse.get(CALL).status, 200);
    test.yard.end_session();
    eventually("the next call starts one", || {
        roundhouse.get(CALL).status == 200 && test.yard.started() == 2
    });
}

#[test]
fn instances_end_with_roundhouse() {
    let test = Test::new(hello);
    let mut roundhouse = test.run("");
    assert_eq!(roundhouse.get(CALL).status, 200);
    roundhouse.signal("-TERM");
    assert!(roundhouse.child.wait().unwrap().success());
    assert_eq!(test.yard.there(), 0);
    let requests = test.yard.requests();
    assert_eq!(by(&requests, "DELETE").len(), 1, "{requests:?}");
}

#[test]
fn a_reload_replaces_only_what_differs() {
    let test = Test::new(hello);
    let roundhouse = test.run("");
    assert_eq!(roundhouse.get(CALL).status, 200);
    roundhouse.reload(&test.config(""), "reloaded the config");
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(test.yard.started(), 1);

    roundhouse.reload(&test.config(", env: { A: b }"), "reloaded the config");
    eventually("the old one is stopped", || test.yard.there() == 0);
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(test.yard.ask(1)["env"], json!({"A": "b"}));

    let moved = test.config("").replace("t.sock", "other.sock");
    roundhouse.reload(&moved, "turntable: a change needs a restart");
}

#[test]
fn check_disturbs_nothing() {
    let test = Test::new(hello);
    let yaml = test.config("");
    let output = finish("check", &yaml);
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{text}");
    // A session would end the one of a roundhouse that runs.
    assert_eq!(test.yard.requests(), ["GET /readyz"]);
    assert_eq!(test.registry.paths().len(), 1);

    let away = yaml.replace("t.sock", "none.sock");
    let output = finish("check", &away);
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success());
    assert!(
        text.contains("function `f`") && text.contains("turntable"),
        "{text}"
    );
}

#[test]
fn its_output_is_logged_without_secrets_and_with_a_limit() {
    let test = Test::new(hello);
    let yaml = test.config(", env: { KEY: '${KEY}' }");
    let roundhouse = Roundhouse::run_with(&yaml, &[("KEY", "correct-horse")]);
    assert_eq!(roundhouse.get(CALL).status, 200);
    test.yard.say(0, "the key is correct-horse");
    eventually("its line", || {
        roundhouse.says("roundhouse:default:function/f instance=0000000000000000: the key is ***")
    });
    let long = "y".repeat(1000);
    for _ in 0..400 {
        test.yard.say(0, &long);
    }
    eventually("the limit", || roundhouse.says("it printed too much"));
    let lines = roundhouse.lines.lock().unwrap();
    let shown = lines.iter().filter(|line| line.ends_with(&long)).count();
    assert!((100..300).contains(&shown), "{shown}");
}

/// A slow start looks like a slow function otherwise.
#[test]
fn a_wait_is_a_span_of_its_own() {
    let collector = api(DONE);
    let test = Test::new(hello);
    let tracing = format!(
        "tracing: {{ endpoint: 'http://{}/v1/traces', sample: 1 }}\n",
        collector.address
    );
    let mut roundhouse = Roundhouse::run(&(tracing + &test.config("")));
    // Only the first has to wait.
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(roundhouse.get(CALL).status, 200);
    *test.yard.refuses.lock().unwrap() = Some((422, "no such user".into()));
    test.yard.end_session();
    eventually("it is gone", || {
        roundhouse
            .metrics()
            .contains(r#"roundhouse_instances{tenant="default",function="f",state="idle"} 0"#)
    });
    assert_eq!(roundhouse.get(CALL).status, 503);
    roundhouse.signal("-TERM");
    roundhouse.child.wait().unwrap();
    let bodies = collector.bodies.lock().unwrap();
    let spans: Vec<Value> = bodies
        .iter()
        .flat_map(|body| {
            let batch: Value = serde_json::from_str(body).unwrap();
            let spans = &batch["resourceSpans"][0]["scopeSpans"][0]["spans"];
            spans.as_array().unwrap().clone()
        })
        .collect();
    let named =
        |name: &str| -> Vec<&Value> { spans.iter().filter(|span| span["name"] == name).collect() };
    let (calls, waits) = (named("call f"), named("wait"));
    assert_eq!((calls.len(), waits.len()), (3, 2), "{spans:?}");
    for wait in &waits {
        let of = calls.iter().find(|c| c["spanId"] == wait["parentSpanId"]);
        assert_eq!(of.unwrap()["traceId"], wait["traceId"]);
        assert_eq!(wait["kind"], 1);
    }
    assert_eq!(waits[0]["status"], Value::Null);
    let problem = waits[1]["status"]["message"].as_str().unwrap();
    assert!(problem.contains("no such user"), "{problem}");
}

#[test]
fn what_is_kept_says_nothing_else() {
    let test = Test::new(hello);
    drop(test.run(""));
    let code = Path::new(test.storage.path()).join("code");
    let files = std::fs::read_dir(code).unwrap().count();
    assert_eq!(files, 1, "only what the registry said about the image");
}

#[test]
fn turntable_is_told_what_a_function_may_call() {
    let test = Test::new(hello);
    let more = ", allow_http: ['https://API.example.com:443', 'http://b.example:8080']";
    let roundhouse = test.run(more);
    assert_eq!(roundhouse.get(CALL).status, 200);
    let list = json!(["https://api.example.com", "http://b.example:8080"]);
    assert_eq!(test.yard.ask(0)["allow_http"], list);

    // Without any, nothing is said of it.
    let test = Test::new(hello);
    assert_eq!(test.run("").get(CALL).status, 200);
    assert_eq!(test.yard.ask(0).get("allow_http"), None);
}

/// The gate knows addresses only. Whose they are is known here.
#[test]
fn what_the_gate_refuses_is_in_the_log_of_the_function() {
    let test = Test::new(hello);
    // A program may call out before we know that it was started.
    *test.yard.early.lock().unwrap() = Some("refused a request to http://early.example".into());
    let component = test.registry.reference(&test.digest);
    let other = format!("  g: {{ runtime: container, component: '{component}' }}\n");
    let roundhouse = Roundhouse::run(&(test.config("") + &other));
    assert_eq!(roundhouse.get(CALL).status, 200);
    assert_eq!(roundhouse.get("/functions/g").status, 200);
    let said = |text: &str| eventually(text, || roundhouse.says(text));
    said("function/f level=error instance=0000000000000000: refused a request to http://early.example");
    said("function/g level=error instance=0000000000000001: refused a request to http://early.example");
    test.yard
        .refuse(1, "refused a request to http://one.example");
    said(
        "function/g level=error instance=0000000000000001: refused a request to http://one.example",
    );
    test.yard
        .refuse(0, "refused a request to http://two.example");
    said(
        "function/f level=error instance=0000000000000000: refused a request to http://two.example",
    );
    // Of someone who is not there.
    test.yard
        .refuse(7, "refused a request to http://nobody.example");

    // The gate was started again.
    test.yard.hang_up();
    test.yard
        .refuse(0, "refused a request to http://three.example");
    said("function/f level=error instance=0000000000000000: refused a request to http://three.example");
    assert!(!roundhouse.says(
        "function/f level=error instance=0000000000000000: refused a request to http://one.example"
    ));
    assert!(!roundhouse.says("nobody.example"));
}

/// A function that tries again and again must not fill the log.
#[test]
fn only_so_many_refusals_are_logged() {
    let test = Test::new(hello);
    let roundhouse = test.run("");
    assert_eq!(roundhouse.get(CALL).status, 200);
    let long = "x".repeat(10_000);
    for _ in 0..40 {
        test.yard.refuse(0, &long);
    }
    let end = "it printed too much";
    eventually(end, || roundhouse.says(end));
}
