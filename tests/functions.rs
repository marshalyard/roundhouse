//! Runs the real binary with real functions, and calls them over HTTP.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

/// Builds a function in this repository and gives the path of its component.
fn component(at: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = root.join("target/functions");
    let status = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "--release", "--locked"])
        .args(["--target", "wasm32-wasip2", "--target-dir"])
        .arg(&target)
        .current_dir(root.join(at))
        .status()
        .unwrap();
    assert!(
        status.success(),
        "cannot build {at}; `rustup target add wasm32-wasip2` may help"
    );
    let name = Path::new(at).file_name().unwrap().to_str().unwrap();
    target.join(format!("wasm32-wasip2/release/{name}.wasm"))
}

fn function() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| component("tests/function"))
}

/// Shared by the tests that do not care, as compiling is slow.
fn shared_storage() -> &'static Path {
    static DIR: OnceLock<TempDir> = OnceLock::new();
    DIR.get_or_init(|| TempDir::new().unwrap()).path()
}

struct Roundhouse {
    child: Child,
    address: String,
    lines: Arc<Mutex<Vec<String>>>,
    _dir: TempDir,
}

impl Drop for Roundhouse {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|_| panic!("{}: {}", self.status, self.body))
    }
}

/// A config with one function, `f`. `server` and `function` are further settings in YAML.
fn config(storage: &Path, server: &str, function: &str, component: &Path) -> String {
    format!(
        "server: {{ listen: '127.0.0.1:0'{server} }}\nstorage: {{ path: '{}' }}\nfunctions:\n  \
         f: {{ runtime: wasm, component: '{}'{function} }}\n",
        storage.display(),
        component.display()
    )
}

fn command(verb: &str, yaml: &str) -> (Command, TempDir) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, yaml).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_roundhouse"));
    command.arg(verb).arg(path);
    (command, dir)
}

/// For runs that are expected to end by themselves.
fn finish(verb: &str, yaml: &str) -> Output {
    let (mut command, _dir) = command(verb, yaml);
    command.output().unwrap()
}

impl Roundhouse {
    fn run(yaml: &str) -> Self {
        let (mut command, dir) = command("run", yaml);
        let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut first = String::new();
        stderr.read_line(&mut first).unwrap();
        let address = first.trim().strip_prefix("listening on ");
        let address = address.unwrap_or_else(|| panic!("{first}")).to_string();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let into = lines.clone();
        std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                into.lock().unwrap().push(line);
            }
        });
        Self {
            child,
            address,
            lines,
            _dir: dir,
        }
    }

    fn with(server: &str, function_settings: &str) -> Self {
        Self::run(&config(
            shared_storage(),
            server,
            function_settings,
            function(),
        ))
    }

    fn open(&self, request: &str) -> TcpStream {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream
    }

    fn send(&self, request: &str) -> Reply {
        read(self.open(request))
    }

    fn get(&self, path: &str) -> Reply {
        self.send(&get(path))
    }
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
}

fn post(path: &str, headers: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nhost: shop.example\r\nconnection: close\r\ncontent-length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
}

fn read(mut stream: TcpStream) -> Reply {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").expect("a response");
    Reply {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        head: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

#[track_caller]
fn eventually(what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(10), "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_example_adds_up_an_order() {
    let example = component("examples/order-total");
    let roundhouse = Roundhouse::run(&config(shared_storage(), "", "", &example));
    let order = r#"{"items":[{"price":5,"quantity":2},{"price":7,"quantity":1}]}"#;
    let reply = roundhouse.send(&post("/functions/f", "ce-type: order.created\r\n", order));
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (200, "{\"total\":17}\n")
    );
    assert_eq!(roundhouse.send(&post("/functions/f", "", "?")).status, 400);
}

#[test]
fn a_function_receives_the_request_as_it_was_sent() {
    let roundhouse = Roundhouse::with("", "");
    let headers = "ce-id: 1\r\nce-type: http.request\r\nauthorization: Bearer theirs\r\n";
    let seen = roundhouse
        .send(&post(
            "/functions/f/orders/42?notify=yes&x=%20",
            headers,
            "{\"a\":1}",
        ))
        .json();
    assert_eq!(seen["method"], "POST");
    assert_eq!(seen["path"], "/orders/42");
    assert_eq!(seen["query"], "notify=yes&x=%20");
    assert_eq!(seen["body"], "{\"a\":1}");
    assert_eq!(seen["headers"]["ce-id"], "1");
    assert_eq!(seen["headers"]["ce-type"], "http.request");
    assert_eq!(seen["headers"]["authorization"], "Bearer theirs");
    // Without anything after the name, the function is asked for its root.
    let seen = roundhouse.get("/functions/f?a=b").json();
    assert_eq!(
        (&seen["method"], &seen["path"]),
        (&"GET".into(), &"/".into())
    );
    assert_eq!(seen["query"], "a=b");
}

#[test]
fn the_caller_receives_the_functions_response() {
    let reply = Roundhouse::with("", "").get("/functions/f/teapot");
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (418, "short and stout")
    );
    assert!(
        reply.head.contains("x-from: the function"),
        "{}",
        reply.head
    );
}

#[test]
fn a_token_is_needed_when_one_is_set_and_is_not_passed_on() {
    let roundhouse = Roundhouse::with(", auth: { token: secret }", "");
    let with = |token: &str| roundhouse.send(&post("/functions/f", token, ""));
    assert_eq!(with("").status, 401);
    assert_eq!(with("roundhouse-token: wrong\r\n").status, 401);
    assert_eq!(with("roundhouse-token: secre\r\n").status, 401);
    // Not told apart from a function that exists.
    assert_eq!(roundhouse.get("/functions/other").status, 401);
    let reply = with("roundhouse-token: secret\r\n");
    assert_eq!(reply.status, 200);
    assert!(!reply.body.contains("secret"), "{}", reply.body);
}

#[test]
fn what_cannot_be_served_is_refused() {
    let roundhouse = Roundhouse::with(", max_request_size: 1KiB", "");
    assert_eq!(roundhouse.get("/functions/other").status, 404);
    assert_eq!(roundhouse.get("/functions/").status, 404);
    assert_eq!(roundhouse.get("/").status, 404);
    let exact = post("/functions/f", "", &"x".repeat(1024));
    assert_eq!(roundhouse.send(&exact).status, 200);
    let large = post("/functions/f", "", &"x".repeat(1025));
    assert_eq!(roundhouse.send(&large).status, 413);
    let chunked = format!(
        "POST /functions/f HTTP/1.1\r\nhost: x\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n800\r\n{}\r\n0\r\n\r\n",
        "x".repeat(0x800)
    );
    assert_eq!(roundhouse.send(&chunked).status, 413);
}

#[test]
fn a_function_that_misbehaves_is_stopped_and_others_are_served() {
    let roundhouse = Roundhouse::with("", ", timeout: 500ms");
    for (path, status) in [
        ("/crash", 500),
        ("/memory", 500),
        ("/handles", 500),
        ("/large", 502),
        ("/loop", 504),
        ("/sleep", 504),
    ] {
        let reply = roundhouse.get(&format!("/functions/f{path}"));
        assert_eq!(reply.status, status, "{path}: {}", reply.body);
        assert_eq!(roundhouse.get("/functions/f").status, 200, "after {path}");
    }
}

#[test]
fn a_function_that_ends_without_answering_has_failed() {
    let silent = component("tests/silent");
    let roundhouse = Roundhouse::run(&config(shared_storage(), "", ", timeout: 5s", &silent));
    let start = Instant::now();
    assert_eq!(roundhouse.get("/functions/f").status, 500);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(3), "waited: {took:?}");
}

#[test]
fn a_function_that_never_starts_is_refused() {
    let silent = component("tests/silent");
    let settings = ", timeout: 500ms, env: { LOOP: x }";
    let output = finish("check", &config(shared_storage(), "", settings, &silent));
    let problem = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{problem}");
    assert!(problem.contains("function `f`"), "{problem}");
}

#[test]
fn a_call_is_stopped_when_its_caller_leaves() {
    let roundhouse = Roundhouse::with(", max_concurrency: 1", ", timeout: 30s");
    for headers in ["", "connection: close\r\n"] {
        let request = format!("GET /functions/f/loop HTTP/1.1\r\nhost: x\r\n{headers}\r\n");
        let waiting = roundhouse.open(&request);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(roundhouse.get("/functions/f").status, 429);
        drop(waiting);
        eventually(&format!("free after `{headers}`"), || {
            roundhouse.get("/functions/f").status == 200
        });
    }
}

#[test]
fn busy_functions_do_not_hold_up_others() {
    let busy = std::thread::available_parallelism().unwrap().get() * 2;
    let limit = Duration::from_secs(6);
    let roundhouse = Roundhouse::with(
        &format!(", max_concurrency: {}", busy + 1),
        &format!(", concurrency: {}, timeout: {}s", busy + 1, limit.as_secs()),
    );
    let start = Instant::now();
    let looping: Vec<_> = (0..busy)
        .map(|_| roundhouse.open(&get("/functions/f/loop")))
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    let took = start.elapsed();
    assert!(took < limit - Duration::from_secs(1), "waited: {took:?}");
    for stream in looping {
        assert_eq!(read(stream).status, 504);
    }
}

#[test]
fn calls_over_the_limit_are_asked_to_come_back() {
    let roundhouse = Roundhouse::with(", max_concurrency: 1", ", timeout: 2s");
    let waiting = roundhouse.open(&get("/functions/f/sleep"));
    std::thread::sleep(Duration::from_millis(500));
    let reply = roundhouse.get("/functions/f");
    assert_eq!(reply.status, 429);
    assert!(reply.head.contains("retry-after: 1"), "{}", reply.head);
    assert_eq!(read(waiting).status, 504);
    assert_eq!(roundhouse.get("/functions/f").status, 200);
}

#[test]
fn one_function_cannot_take_every_place() {
    let mut yaml = config(
        shared_storage(),
        "",
        ", concurrency: 1, timeout: 2s",
        function(),
    );
    let path = function().display();
    yaml.push_str(&format!("  g: {{ runtime: wasm, component: '{path}' }}\n"));
    let roundhouse = Roundhouse::run(&yaml);
    let waiting = roundhouse.open(&get("/functions/f/sleep"));
    std::thread::sleep(Duration::from_millis(500));
    let reply = roundhouse.get("/functions/f");
    assert_eq!(reply.status, 429);
    assert!(reply.head.contains("retry-after: 1"), "{}", reply.head);
    assert_eq!(roundhouse.get("/functions/g").status, 200);
    assert_eq!(read(waiting).status, 504);
    assert_eq!(roundhouse.get("/functions/f").status, 200);
}

/// An API that gives everyone `response`, and shows what it received and the most connections that
/// it had at once.
struct Api {
    address: String,
    received: Arc<Mutex<Vec<String>>>,
    most: Arc<AtomicUsize>,
}

fn api(response: &'static str) -> Api {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let received = Arc::new(Mutex::new(Vec::new()));
    let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let api = Api {
        address,
        received: received.clone(),
        most: most.clone(),
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (received, now, most) = (received.clone(), now.clone(), most.clone());
            std::thread::spawn(move || {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                let mut head = String::new();
                let mut lines = BufReader::new(stream.try_clone().unwrap());
                while !head.ends_with("\r\n\r\n") && lines.read_line(&mut head).unwrap_or(0) > 0 {}
                received.lock().unwrap().push(head);
                std::thread::sleep(Duration::from_millis(100));
                now.fetch_sub(1, Ordering::SeqCst);
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    api
}

const DONE: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

#[test]
fn a_function_calls_only_the_addresses_it_is_allowed() {
    let (allowed, other) = (api(DONE), api(DONE));
    let settings = format!(", allow_http: ['http://{}']", allowed.address);
    let roundhouse = Roundhouse::with("", &settings);
    let fetch = |url: String| roundhouse.get(&format!("/functions/f/fetch?{url}")).body;

    let sent = fetch(format!("http://{}/mail/1", allowed.address));
    assert_eq!(sent, "sent: 200 OK");
    let received = allowed.received.lock().unwrap().join("");
    assert!(received.starts_with("GET /mail/1 HTTP/1.1"), "{received}");
    let host = format!("host: {}", allowed.address);
    assert!(received.to_lowercase().contains(&host), "{received}");

    assert_eq!(fetch(format!("http://{}/", other.address)), "refused");
    assert_eq!(fetch(format!("https://{}/", allowed.address)), "refused");
    assert!(other.received.lock().unwrap().is_empty(), "it connected");
    // Whoever runs the function has to know what to allow.
    let refused = format!("f: refused a request to http://{}", other.address);
    eventually("the reason", || {
        let lines = roundhouse.lines.lock().unwrap();
        lines.iter().any(|line| line.starts_with(&refused))
    });
}

#[test]
fn a_function_is_not_taken_elsewhere_by_a_redirect() {
    let elsewhere = api("HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:1/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let settings = format!(", allow_http: ['http://{}']", elsewhere.address);
    let reply = Roundhouse::with("", &settings)
        .get(&format!("/functions/f/fetch?http://{}/", elsewhere.address));
    assert_eq!(reply.body, "sent: 302 Found");
}

#[test]
fn a_call_has_few_requests_open_at_once() {
    let api = api(DONE);
    let settings = format!(", allow_http: ['http://{}'], timeout: 20s", api.address);
    let reply = Roundhouse::with("", &settings)
        .get(&format!("/functions/f/fetch-many?http://{}/", api.address));
    // The others wait for their turn.
    assert_eq!((reply.status, reply.body.as_str()), (200, "30"));
    let most = api.most.load(Ordering::SeqCst);
    assert!((2..=10).contains(&most), "{most} at once");
}

#[test]
fn nothing_is_left_over_from_one_call_to_the_next() {
    let roundhouse = Roundhouse::with("", "");
    for _ in 0..3 {
        assert_eq!(roundhouse.get("/functions/f/calls").body, "1");
    }
}

#[test]
fn a_function_reaches_only_what_it_was_given() {
    let roundhouse = Roundhouse::with("", ", env: { GREETING: hello }");
    let env = roundhouse.get("/functions/f/env").json();
    assert_eq!(env, serde_json::json!({ "GREETING": "hello" }));
    assert_eq!(roundhouse.get("/functions/f/file").body, "false");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let reply = roundhouse.get(&format!("/functions/f/fetch?http://{address}/"));
    assert_eq!((reply.status, reply.body.as_str()), (200, "refused"));
    assert!(listener.accept().is_err(), "it connected");
}

#[test]
fn what_a_function_prints_is_logged_with_its_name() {
    let roundhouse = Roundhouse::with("", "");
    let logged = |line: &str| roundhouse.lines.lock().unwrap().iter().any(|l| l == line);
    roundhouse.get("/functions/f/print");
    eventually("stdout", || logged("f: to stdout"));
    // Escaped, so that a function cannot act on the terminal or pretend to be another line.
    eventually("stderr", || logged("f: to stderr \\u{1b}[31mred"));
    roundhouse.get("/functions/f/crash");
    let lines = roundhouse.lines.clone();
    eventually("the panic", || {
        lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("f: ") && l.contains("on purpose"))
    });
}

#[test]
fn a_function_cannot_fill_the_log() {
    let roundhouse = Roundhouse::with("", ", timeout: 500ms");
    roundhouse.get("/functions/f/print-forever");
    let said = |lines: &[String]| lines.iter().filter(|l| l.contains("too much")).count();
    eventually("the notice", || said(&roundhouse.lines.lock().unwrap()) > 0);
    eventually("the end", || {
        let lines = roundhouse.lines.lock().unwrap();
        lines.iter().any(|l| l.contains("took too long"))
    });
    let lines = roundhouse.lines.lock().unwrap();
    assert_eq!(said(&lines), 1);
    assert!(lines.len() < 100, "{} lines", lines.len());
}

fn compiled(storage: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir(storage.join("compiled")).unwrap();
    files.map(|file| file.unwrap().path()).collect()
}

#[test]
fn a_compiled_function_is_kept_and_used_again() {
    let storage = TempDir::new().unwrap();
    let yaml = config(storage.path(), "", "", function());
    drop(Roundhouse::run(&yaml));
    let files = compiled(storage.path());
    assert_eq!(files.len(), 1, "{files:?}");
    let written = std::fs::metadata(&files[0]).unwrap().modified().unwrap();
    assert_eq!(Roundhouse::run(&yaml).get("/functions/f").status, 200);
    assert_eq!(compiled(storage.path()), files);
    let again = std::fs::metadata(&files[0]).unwrap().modified().unwrap();
    assert_eq!(again, written, "compiled twice");

    // As after an upgrade that cannot use it.
    std::fs::write(&files[0], "not a compiled function").unwrap();
    assert_eq!(Roundhouse::run(&yaml).get("/functions/f").status, 200);
    assert!(std::fs::metadata(&files[0]).unwrap().len() > 1000);
}

#[test]
fn compiled_functions_that_others_could_change_are_not_trusted() {
    let storage = TempDir::new().unwrap();
    let dir = storage.path().join("compiled");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let output = finish("run", &config(storage.path(), "", "", function()));
    let problem = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(problem.contains("others can write"), "{problem}");
}

#[test]
fn check_says_whether_the_functions_can_run() {
    let storage = TempDir::new().unwrap();
    let good = finish("check", &config(storage.path(), "", "", function()));
    let said = String::from_utf8_lossy(&good.stdout);
    assert_eq!(
        (good.status.code(), said.trim()),
        (Some(0), "ok: 1 function")
    );
    // Checking changes nothing.
    assert_eq!(std::fs::read_dir(storage.path()).unwrap().count(), 0);

    let missing = config(storage.path(), "", "", Path::new("/nowhere.wasm"));
    let text = storage.path().join("text.wasm");
    std::fs::write(&text, "not a component").unwrap();
    let wrong = config(storage.path(), "", "", &text);
    // A component, but not one that answers requests.
    let empty = storage.path().join("empty.wasm");
    std::fs::write(&empty, b"\0asm\x0d\0\x01\0").unwrap();
    let no_handler = config(storage.path(), "", "", &empty);
    for yaml in [missing, wrong, no_handler] {
        for verb in ["check", "run"] {
            let output = finish(verb, &yaml);
            let problem = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{verb}: {problem}");
            assert!(problem.contains("function `f`"), "{verb}: {problem}");
        }
    }
}
