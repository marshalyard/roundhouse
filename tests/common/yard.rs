//! A turntable and its gate that do what the test says. Its instances are functions of the test.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

/// What an instance does with a request: its head, its body, and where the answer goes.
type Application = dyn Fn(&str, &str, &mut UnixStream) + Send + Sync;

#[derive(Default)]
struct Instance {
    ask: Value,
    lines: Vec<String>,
    /// The last line of its output, once it has ended.
    ended: Option<Value>,
    removed: bool,
}

#[derive(Default)]
struct Seen {
    session: usize,
    /// The method and path of each request.
    requests: Vec<String>,
    fetched: Vec<Value>,
    /// By when they were started.
    instances: Vec<Instance>,
    /// Who wants to hear what the gate refuses.
    listeners: Vec<UnixStream>,
}

#[derive(Clone)]
pub struct Yard {
    dir: Arc<TempDir>,
    seen: Arc<Mutex<Seen>>,
    /// Whether instances take connections.
    pub listens: Arc<AtomicBool>,
    /// What every start is refused with, if it is.
    pub refuses: Arc<Mutex<Option<(u16, String)>>>,
    /// What fetching an image fails with, if it does.
    pub fails: Arc<Mutex<Option<String>>>,
    pub calls: Arc<AtomicUsize>,
    /// How many instances there may be.
    pub room: Arc<AtomicUsize>,
    /// What each instance is refused while it is started, if anything.
    pub early: Arc<Mutex<Option<String>>>,
    /// The processor time of each instance, in ms.
    pub processor: Arc<AtomicUsize>,
    application: Arc<Application>,
}

fn poll<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn reply(to: &mut UnixStream, body: &str) {
    let length = body.len();
    let _ = write!(
        to,
        "HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n{body}"
    );
}

/// A request's head and body.
fn read(stream: &UnixStream) -> Option<(String, String)> {
    let mut lines = BufReader::new(stream.try_clone().ok()?);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if lines.read_line(&mut head).ok()? == 0 {
            return None;
        }
    }
    let lower = head.to_lowercase();
    let length = lower.split("content-length: ").nth(1);
    let length = length.and_then(|rest| rest.lines().next()?.parse().ok());
    let mut body = vec![0; length.unwrap_or(0)];
    lines.read_exact(&mut body).ok()?;
    Some((head, String::from_utf8(body).ok()?))
}

impl Yard {
    /// Its instances answer with `application`.
    pub fn new(application: impl Fn(&str, &str, &mut UnixStream) + Send + Sync + 'static) -> Self {
        let yard = Self::away(application);
        yard.open();
        yard
    }

    /// One that is not there before [`Yard::open`].
    pub fn away(application: impl Fn(&str, &str, &mut UnixStream) + Send + Sync + 'static) -> Self {
        // Not in the usual folder, whose paths can be too long for a socket.
        let dir = TempDir::new_in("/tmp").unwrap();
        Self {
            dir: Arc::new(dir),
            seen: Arc::default(),
            listens: Arc::new(AtomicBool::new(true)),
            refuses: Arc::default(),
            fails: Arc::default(),
            calls: Arc::default(),
            room: Arc::new(AtomicUsize::new(99)),
            early: Arc::default(),
            processor: Arc::default(),
            application: Arc::new(application),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The section of the config.
    pub fn section(&self) -> String {
        let (socket, gate) = (self.path("t.sock"), self.path("g.sock"));
        format!(
            "turntable: {{ socket: '{}', gate: '{}' }}\n",
            socket.display(),
            gate.display()
        )
    }

    pub fn open(&self) {
        let listener = UnixListener::bind(self.path("t.sock")).unwrap();
        let yard = self.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let yard = yard.clone();
                std::thread::spawn(move || yard.respond(stream));
            }
        });
        let listener = UnixListener::bind(self.path("g.sock")).unwrap();
        let yard = self.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let yard = yard.clone();
                std::thread::spawn(move || yard.pass(stream));
            }
        });
    }

    /// As if another roundhouse had begun one: all instances are gone.
    pub fn end_session(&self) {
        let mut seen = self.seen.lock().unwrap();
        seen.session += 1;
        for instance in &mut seen.instances {
            instance.removed = true;
            instance.ended.get_or_insert(json!({"stopped": true}));
        }
    }

    pub fn started(&self) -> usize {
        self.seen.lock().unwrap().instances.len()
    }

    /// How many were started and not removed.
    pub fn there(&self) -> usize {
        let seen = self.seen.lock().unwrap();
        let there = seen.instances.iter().filter(|one| !one.removed);
        there.count()
    }

    pub fn ask(&self, number: usize) -> Value {
        self.seen.lock().unwrap().instances[number].ask.clone()
    }

    pub fn fetched(&self) -> Vec<Value> {
        self.seen.lock().unwrap().fetched.clone()
    }

    pub fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().requests.clone()
    }

    pub fn say(&self, number: usize, line: &str) {
        let line = json!({"from": "stdout", "text": line}).to_string();
        self.seen.lock().unwrap().instances[number].lines.push(line);
    }

    /// Says that the gate refused instance `number` something, once somebody listens.
    pub fn refuse(&self, number: usize, text: &str) {
        poll("a listener", || {
            let seen = self.seen.lock().unwrap();
            let mut sent = false;
            for mut listener in &seen.listeners {
                sent |= writeln!(listener, "10.213.0.{number} {text}").is_ok();
            }
            sent.then_some(())
        });
    }

    /// As when the gate starts again.
    pub fn hang_up(&self) {
        for listener in self.seen.lock().unwrap().listeners.drain(..) {
            listener.shutdown(std::net::Shutdown::Both).unwrap();
        }
    }

    pub fn end(&self, number: usize, how: Value) {
        self.seen.lock().unwrap().instances[number].ended = Some(how);
    }

    fn pass(&self, mut stream: UnixStream) {
        let mut line = Vec::new();
        let mut byte = [0];
        while stream.read(&mut byte).unwrap_or(0) == 1 && byte[0] != b'\n' {
            line.push(byte[0]);
        }
        let line = String::from_utf8(line).unwrap();
        // Someone who only looks whether the gate is there.
        if line.is_empty() {
            return;
        }
        if line == "refusals" {
            stream.write_all(b"ok\n").unwrap();
            self.seen.lock().unwrap().listeners.push(stream);
            return;
        }
        let parts: Vec<&str> = line.split(' ').collect();
        let number: usize = parts[0].rsplit('.').next().unwrap().parse().unwrap();
        let patience = Duration::from_millis(parts[2].parse().unwrap());
        let began = Instant::now();
        let there = || {
            let seen = self.seen.lock().unwrap();
            let instance = &seen.instances[number];
            let port = instance.ask["port"].to_string();
            assert_eq!(parts[1], port, "another port");
            instance.ended.is_none() && self.listens.load(Ordering::SeqCst)
        };
        while !there() {
            if began.elapsed() > patience {
                let _ = stream.write_all(b"no Connection refused\n");
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = stream.write_all(b"ok\n");
        let Some((head, body)) = read(&stream) else {
            return;
        };
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.application)(&head, &body, &mut stream);
    }

    fn respond(&self, mut stream: UnixStream) {
        let Some((head, body)) = read(&stream) else {
            return;
        };
        let mut words = head.split(' ');
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        let session = head.lines().find_map(|line| line.strip_prefix("session: "));
        let asked = format!("{method} {path}");
        self.seen.lock().unwrap().requests.push(asked.clone());
        let (status, answer) = self.answer(&asked, session, &body, &mut stream);
        let length = answer.len();
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\n\r\n{answer}"
        );
    }

    fn answer(
        &self,
        asked: &str,
        session: Option<&str>,
        body: &str,
        stream: &mut UnixStream,
    ) -> (u16, String) {
        if asked == "GET /readyz" {
            return (200, "ok".into());
        }
        let mut seen = self.seen.lock().unwrap();
        if asked == "POST /v1/session" {
            seen.session += 1;
            for instance in &mut seen.instances {
                instance.removed = true;
            }
            let about = json!({
                "session": seen.session.to_string(), "architecture": "aarch64",
                "engine": "29.0", "runtime": "runc",
                "limits": {"memory": 2_u64 << 30, "instances": 32,
                    "memory_per_instance": 1 << 30, "image": 1 << 30, "functions": 99},
            });
            return (200, about.to_string());
        }
        if session != Some(&seen.session.to_string()) {
            return (409, "this session is over; begin one".into());
        }
        let said: Value = serde_json::from_str(body).unwrap_or_default();
        if asked == "PUT /v1/images" {
            let before = seen
                .fetched
                .iter()
                .any(|one| one["digest"] == said["digest"]);
            seen.fetched.push(said);
            let failed = self.fails.lock().unwrap().clone();
            return match (before, failed) {
                (false, _) => (200, json!({"state": "fetching"}).to_string()),
                (_, Some(problem)) => {
                    let failed = json!({"state": "failed", "problem": problem});
                    (200, failed.to_string())
                }
                (true, None) => (200, json!({"state": "ready", "size": 1}).to_string()),
            };
        }
        if asked == "POST /v1/instances" {
            if !seen
                .fetched
                .iter()
                .any(|one| one["digest"] == said["image"])
            {
                return (409, "the image was not fetched".into());
            }
            if let Some((status, problem)) = self.refuses.lock().unwrap().clone() {
                return (status, problem);
            }
            let there = seen.instances.iter().filter(|one| !one.removed).count();
            if there >= self.room.load(Ordering::SeqCst) {
                return (429, format!("there are {there} instances already"));
            }
            let number = seen.instances.len();
            seen.instances.push(Instance {
                ask: said,
                ..Instance::default()
            });
            drop(seen);
            let early = self.early.lock().unwrap().clone();
            if let Some(text) = early {
                self.refuse(number, &text);
                std::thread::sleep(Duration::from_millis(100));
            }
            let started =
                json!({"id": format!("{number:016x}"), "address": format!("10.213.0.{number}")});
            return (201, started.to_string());
        }
        if asked == "GET /v1/instances" {
            let all = seen.instances.iter().enumerate();
            let all = all.filter(|(_, one)| !one.removed);
            let processor = self.processor.load(Ordering::SeqCst);
            let all = all.map(|(number, one)| {
                json!({"id": format!("{number:016x}"), "state": "running",
                    "tenant": one.ask["tenant"], "function": one.ask["function"],
                    "processor_ms": processor})
            });
            return (200, Value::from_iter(all).to_string());
        }
        let id = asked.split('/').nth(3).unwrap_or_default();
        let number = usize::from_str_radix(id, 16).ok();
        let Some(number) = number.filter(|number| *number < seen.instances.len()) else {
            return (404, "nothing is here".into());
        };
        if asked.starts_with("DELETE ") {
            seen.instances[number].removed = true;
            let stopped = json!({"stopped": true});
            seen.instances[number].ended.get_or_insert(stopped);
            return (204, String::new());
        }
        drop(seen);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
        let mut sent = 0;
        let last = poll("the instance ends", || {
            let seen = self.seen.lock().unwrap();
            let instance = &seen.instances[number];
            for line in &instance.lines[sent..] {
                let _ = writeln!(stream, "{line}");
            }
            sent = instance.lines.len();
            instance.ended.clone()
        });
        let _ = writeln!(stream, "{}", json!({ "ended": last }));
        let _ = stream.shutdown(std::net::Shutdown::Both);
        (200, String::new())
    }
}

/// Counts what each instance was asked for.
pub fn by<'a>(requests: &'a [String], start: &str) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for request in requests.iter().filter(|one| one.starts_with(start)) {
        *counts.entry(request.as_str()).or_default() += 1;
    }
    counts
}
