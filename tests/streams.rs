//! Answers that a caller gets bit by bit, as it asked to.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use common::yard::Yard;
use common::*;

const ASKS: &str = "roundhouse-answer: stream\r\n";

fn ask(method: &str, path: &str) -> String {
    format!("{method} {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n{ASKS}\r\n")
}

/// What came until the connection ended, and when this was there.
fn until(stream: &mut TcpStream, text: &str) -> String {
    let wait = Some(Duration::from_secs(20));
    stream.set_read_timeout(wait).unwrap();
    let mut all = Vec::new();
    let mut some = [0; 1024];
    loop {
        let read = stream.read(&mut some).unwrap();
        all.extend(&some[..read]);
        let now = String::from_utf8_lossy(&all).to_string();
        if read == 0 || (!text.is_empty() && now.contains(text)) {
            return now;
        }
    }
}

fn wasm(server: &str) -> Roundhouse {
    Roundhouse::with(server, ", timeout: 20s")
}

/// HTTP says that an answer without a length ends with this.
fn is_whole(answer: &str) -> bool {
    answer.ends_with("\r\n0\r\n\r\n")
}

#[test]
fn pieces_come_as_the_function_writes_them() {
    let roundhouse = wasm("");
    let began = Instant::now();
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/pieces"));
    let first = until(&mut stream, "one\n").to_ascii_lowercase();
    assert!(!first.contains("two"), "{first}");
    assert!(first.starts_with("http/1.1 200 ok"), "{first}");
    assert!(first.contains("content-type: text/event-stream"), "{first}");
    // Only roundhouse may say this.
    assert!(!first.contains("roundhouse-refused"), "{first}");
    let rest = until(&mut stream, "");
    assert!(began.elapsed() > Duration::from_millis(900), "all at once");
    assert!(rest.contains("two\n") && rest.contains("three\n"), "{rest}");
    assert!(is_whole(&rest), "{rest}");
    eventually("it is counted", || {
        let metrics = roundhouse.metrics();
        metrics.contains(r#"roundhouse_calls_total{tenant="default",function="f",result="ok"} 1"#)
            && metrics.contains(r#"roundhouse_calls_running{tenant="default",function="f"} 0"#)
    });
}

#[test]
fn without_asking_the_answer_comes_whole() {
    let roundhouse = wasm("");
    let answer = roundhouse.get("/functions/f/pieces");
    assert_eq!((answer.status, &*answer.body), (200, "one\ntwo\nthree\n"));
    let answer = roundhouse.get("/functions/f/pieces-crash");
    assert_eq!((answer.status, answer.refused()), (500, Some("crashed")));
    // Another word asks for nothing.
    let other = get("/functions/f/pieces-crash").replace("host", "roundhouse-answer: bits\r\nhost");
    assert_eq!(roundhouse.send(&other).status, 500);
}

#[test]
fn an_answer_that_breaks_off_does_not_look_whole() {
    let roundhouse = wasm("");
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/pieces-crash"));
    let all = until(&mut stream, "");
    assert!(all.contains("two\n"), "{all}");
    assert!(!is_whole(&all), "{all}");
    eventually("it is said and counted", || {
        roundhouse.says("on purpose")
            && roundhouse
                .metrics()
                .contains(r#"function="f",result="crashed"} 1"#)
    });

    // One that took too long is cut off too.
    let roundhouse = Roundhouse::with("", ", timeout: 700ms");
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/pieces"));
    let all = until(&mut stream, "");
    assert!(all.contains("two\n") && !all.contains("three"), "{all}");
    assert!(!is_whole(&all), "{all}");
}

#[test]
fn what_goes_wrong_before_the_answer_has_its_status() {
    let roundhouse = wasm("");
    for (path, status) in [
        ("/functions/f/crash", "500"),
        ("/functions/f/memory", "500"),
        ("/functions/nobody", "404"),
    ] {
        let mut stream = roundhouse.open(&ask("GET", path));
        let all = until(&mut stream, "").to_ascii_lowercase();
        assert!(all.starts_with(&format!("http/1.1 {status}")), "{all}");
        assert!(all.contains("roundhouse-refused: "), "{all}");
    }
}

#[test]
fn answers_without_a_body_end_with_their_function() {
    let roundhouse = wasm("");
    for (method, path) in [("HEAD", "pieces"), ("GET", "pieces-none")] {
        let mut stream = roundhouse.open(&ask(method, &format!("/functions/f/{path}")));
        let all = until(&mut stream, "");
        assert!(!all.contains("one"), "{all}");
    }
    eventually("both ended well", || {
        roundhouse
            .metrics()
            .contains(r#"function="f",result="ok"} 2"#)
    });
}

#[test]
fn the_function_is_not_told_that_it_streams() {
    let roundhouse = wasm("");
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/echo"));
    let all = until(&mut stream, "");
    assert!(all.contains("\"path\":\"/echo\""), "{all}");
    assert!(!all.contains("roundhouse-answer"), "{all}");
}

#[test]
fn a_stream_keeps_its_place_until_it_ends_or_its_caller_leaves() {
    let roundhouse = wasm(", max_concurrency: 1");
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/pieces"));
    until(&mut stream, "one\n");
    assert_eq!(roundhouse.get("/functions/f").status, 429);
    until(&mut stream, "");
    eventually("it is free", || {
        roundhouse.get("/functions/f").status == 200
    });

    let mut stream = roundhouse.open(&ask("GET", "/functions/f/pieces-forever"));
    until(&mut stream, "two\n");
    assert_eq!(roundhouse.get("/functions/f").status, 429);
    drop(stream);
    within(Duration::from_secs(5), "it is free", || {
        roundhouse.get("/functions/f").status == 200
    });
}

#[test]
fn a_slow_caller_slows_the_function_down() {
    let roundhouse = wasm("");
    let pid = roundhouse.child.id().to_string();
    let memory = || {
        let ps = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output();
        let kib = String::from_utf8(ps.unwrap().stdout).unwrap();
        kib.trim().parse::<usize>().unwrap() / 1024
    };
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/pieces-forever"));
    until(&mut stream, "two\n");
    std::thread::sleep(Duration::from_millis(500));
    let before = memory();
    std::thread::sleep(Duration::from_secs(2));
    // It would be some 80 MiB more if what it writes were kept.
    let after = memory();
    assert!(after < before + 20, "from {before} to {after} MiB");
    // It goes on once the caller reads.
    let (mut came, mut some) = (0, vec![0; 1 << 20]);
    while came < 20 << 20 {
        let read = stream.read(&mut some).unwrap();
        assert!(read > 0, "it ended after {came}");
        came += read;
    }
}

/// A container that writes one piece, and the next once it may.
fn container(may: Arc<AtomicBool>) -> Yard {
    Yard::new(move |head: &str, _: &str, to: &mut UnixStream| {
        let _ = write!(
            to,
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n4\r\none\n\r\n"
        );
        let began = Instant::now();
        while !may.load(Ordering::SeqCst) && began.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !head.contains("/half") {
            let _ = write!(to, "4\r\ntwo\n\r\n0\r\n\r\n");
        }
    })
}

#[test]
fn containers_answer_bit_by_bit_too() {
    let may = Arc::new(AtomicBool::new(false));
    let yard = container(may.clone());
    let registry = Registry::new();
    let digest = image(&registry, "one");
    let storage = TempDir::new().unwrap();
    let yaml = yard.section()
        + &format!(
            "server: {{ listen: '127.0.0.1:0' }}\nstorage: {{ path: '{}' }}\n\
             registries: {{ '{}': {{ plain_http: true }} }}\nfunctions:\n  \
             f: {{ runtime: container, component: '{}', concurrency: 1, timeout: 20s }}\n",
            storage.path().display(),
            registry.address,
            registry.reference(&digest)
        );
    let roundhouse = Roundhouse::run(&yaml);
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/x"));
    let first = until(&mut stream, "one\n");
    assert!(!first.contains("two"), "{first}");
    may.store(true, Ordering::SeqCst);
    let rest = until(&mut stream, "");
    assert!(rest.contains("two\n") && is_whole(&rest), "{rest}");

    let mut stream = roundhouse.open(&ask("GET", "/functions/f/half"));
    let all = until(&mut stream, "");
    assert!(all.contains("one\n") && !is_whole(&all), "{all}");

    // Nothing can stop it, so that its place is not free just because nobody listens.
    may.store(false, Ordering::SeqCst);
    let mut stream = roundhouse.open(&ask("GET", "/functions/f/x"));
    until(&mut stream, "one\n");
    drop(stream);
    std::thread::sleep(Duration::from_millis(500));
    let mut next = roundhouse.open(&ask("GET", "/functions/f/x"));
    next.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    assert!(next.read(&mut [0; 9]).is_err(), "two at once");
    may.store(true, Ordering::SeqCst);
    let all = until(&mut next, "");
    assert!(all.contains("two\n"), "{all}");
}
