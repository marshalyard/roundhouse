//! Runs the real binary with real functions.
#![allow(dead_code)]

pub mod yard;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use roundhouse::kept::sha256;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// Builds a function in this repository and gives the path of its component. That is a copy: on macOS
/// cargo replaces the file even if nothing changed, while another test program may be reading it.
pub fn component(at: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = root.join("target/functions");
    std::fs::create_dir_all(&target).unwrap();
    let lock = std::fs::File::create(target.join("tests.lock")).unwrap();
    lock.lock().unwrap();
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
    let copy = shared_storage().join(format!("{name}.wasm"));
    std::fs::copy(
        target.join(format!("wasm32-wasip2/release/{name}.wasm")),
        &copy,
    )
    .unwrap();
    copy
}

pub fn function() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| component("tests/function"))
}

/// Shared by the tests that do not care, as compiling is slow.
pub fn shared_storage() -> &'static Path {
    static DIR: OnceLock<TempDir> = OnceLock::new();
    DIR.get_or_init(|| TempDir::new().unwrap()).path()
}

pub struct Roundhouse {
    pub child: Child,
    pub address: String,
    pub lines: Arc<Mutex<Vec<String>>>,
    dir: TempDir,
}

impl Drop for Roundhouse {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Reply {
    pub status: u16,
    pub head: String,
    pub body: String,
}

impl Reply {
    /// The reason, if roundhouse says that it answered and not the function.
    pub fn refused(&self) -> Option<&str> {
        let mut lines = self.head.lines();
        lines.find_map(|line| line.strip_prefix("roundhouse-refused: "))
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|_| panic!("{}: {}", self.status, self.body))
    }
}

/// A config with one function, `f`. `server` and `function` are further settings in YAML.
pub fn config(storage: &Path, server: &str, function: &str, component: &Path) -> String {
    format!(
        "server: {{ listen: '127.0.0.1:0'{server} }}\nstorage: {{ path: '{}' }}\nfunctions:\n  \
         f: {{ runtime: wasm, component: '{}'{function} }}\n",
        storage.display(),
        component.display()
    )
}

pub fn command(verb: &str, yaml: &str) -> (Command, TempDir) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, yaml).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_roundhouse"));
    command.arg(verb).arg(path);
    (command, dir)
}

/// For runs that are expected to end by themselves.
pub fn finish(verb: &str, yaml: &str) -> Output {
    let (mut command, _dir) = command(verb, yaml);
    command.output().unwrap()
}

impl Roundhouse {
    pub fn run(yaml: &str) -> Self {
        Self::run_with(yaml, &[])
    }

    /// With these variables set for it.
    pub fn run_with(yaml: &str, env: &[(&str, &str)]) -> Self {
        let (mut command, dir) = command("run", yaml);
        command.envs(env.iter().copied());
        let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        // It may have connected to stationmaster before that.
        let mut before = Vec::new();
        let address = loop {
            let mut line = String::new();
            let read = stderr.read_line(&mut line).unwrap();
            if let Some(address) = line.trim().strip_prefix("listening on ") {
                break address.to_string();
            }
            before.push(line.trim_end().to_string());
            assert!(read > 0, "{}", before.join("\n"));
        };
        let lines = Arc::new(Mutex::new(before));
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
            dir,
        }
    }

    pub fn with(server: &str, function_settings: &str) -> Self {
        Self::run(&config(
            shared_storage(),
            server,
            function_settings,
            function(),
        ))
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join("config.yaml")
    }

    pub fn signal(&self, name: &str) {
        let id = self.child.id().to_string();
        let sent = Command::new("kill").args([name, &id]).status().unwrap();
        assert!(sent.success());
    }

    pub fn says(&self, text: &str) -> bool {
        let lines = self.lines.lock().unwrap();
        lines.iter().any(|line| line.contains(text))
    }

    /// Asks for `yaml` to be loaded, and waits until that has been `outcome`.
    #[track_caller]
    pub fn reload(&self, yaml: &str, outcome: &str) {
        self.lines.lock().unwrap().clear();
        std::fs::write(self.config_path(), yaml).unwrap();
        self.signal("-HUP");
        eventually(outcome, || self.says(outcome));
    }

    /// The first line about `f` that ends with `: {text}`, split into what comes before the text.
    pub fn logged(&self, text: &str) -> Option<Vec<String>> {
        let lines = self.lines.lock().unwrap();
        let end = format!(": {text}");
        let line = lines.iter().find_map(|line| line.strip_suffix(&end))?;
        Some(line.split(' ').map(String::from).collect())
    }

    pub fn metrics(&self) -> String {
        self.get("/metrics").body
    }

    pub fn open(&self, request: &str) -> TcpStream {
        open(&self.address, request)
    }

    pub fn send(&self, request: &str) -> Reply {
        read(self.open(request))
    }

    pub fn get(&self, path: &str) -> Reply {
        self.send(&get(path))
    }
}

fn open(address: &str, request: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream
}

pub fn send_to(address: &str, request: &str) -> Reply {
    read(open(address, request))
}

pub fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
}

pub fn post(path: &str, headers: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nhost: shop.example\r\nconnection: close\r\ncontent-length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
}

pub fn read(mut stream: TcpStream) -> Reply {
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
pub fn eventually(what: &str, check: impl Fn() -> bool) {
    within(Duration::from_secs(10), what, check);
}

#[track_caller]
pub fn within(time: Duration, what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < time, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// An API that shows what it received, and the most connections that it had at once.
pub struct Api {
    pub address: String,
    pub received: Arc<Mutex<Vec<String>>>,
    pub bodies: Arc<Mutex<Vec<String>>>,
    pub most: Arc<AtomicUsize>,
}

pub const DONE: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

/// Lets functions call `api`, which is on this machine, so its owner has to allow it.
pub fn internal(api: &Api) -> String {
    format!(", allow_internal: ['http://{}']", api.address)
}

/// Gives everyone `response`.
pub fn api(response: &'static str) -> Api {
    api_that(move |_| {
        std::thread::sleep(Duration::from_millis(100));
        response
    })
}

/// `answer` is given the number of the request, from 1.
pub fn api_that(answer: impl Fn(usize) -> &'static str + Send + Sync + 'static) -> Api {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = Api {
        address: listener.local_addr().unwrap().to_string(),
        received: Arc::default(),
        bodies: Arc::default(),
        most: Arc::default(),
    };
    let (received, most) = (api.received.clone(), api.most.clone());
    let bodies = api.bodies.clone();
    let (now, answer) = (Arc::new(AtomicUsize::new(0)), Arc::new(answer));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (received, most) = (received.clone(), most.clone());
            let (now, answer) = (now.clone(), answer.clone());
            let bodies = bodies.clone();
            std::thread::spawn(move || {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                let mut head = String::new();
                let mut lines = BufReader::new(stream.try_clone().unwrap());
                while !head.ends_with("\r\n\r\n") && lines.read_line(&mut head).unwrap_or(0) > 0 {}
                let length = head.to_lowercase();
                let length = length.split("content-length: ").nth(1);
                let length = length.and_then(|rest| rest.lines().next()?.parse().ok());
                let mut body = vec![0; length.unwrap_or(0)];
                let _ = lines.read_exact(&mut body);
                bodies
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).into());
                let number = {
                    let mut received = received.lock().unwrap();
                    received.push(head);
                    received.len()
                };
                let response = answer(number);
                now.fetch_sub(1, Ordering::SeqCst);
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    api
}

const WASM: &str = "application/wasm";

#[derive(Clone)]
pub struct Answer {
    pub status: u16,
    pub headers: String,
    pub body: Vec<u8>,
}

pub struct Request {
    pub path: String,
    pub token: Option<String>,
}

/// Answers with what the test puts there, and 404 otherwise.
#[derive(Clone)]
pub struct Registry {
    pub address: String,
    pub answers: Arc<Mutex<BTreeMap<String, Vec<Answer>>>>,
    pub requests: Arc<Mutex<Vec<Request>>>,
}

impl Registry {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let registry = Self {
            address: listener.local_addr().unwrap().to_string(),
            answers: Arc::default(),
            requests: Arc::default(),
        };
        let serving = registry.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let Some(Ok(first)) = lines.next() else {
                    continue;
                };
                let path = first.split(' ').nth(1).unwrap().to_string();
                let headers = lines.map_while(Result::ok).take_while(|l| !l.is_empty());
                let token = headers
                    .filter_map(|line| Some(line.strip_prefix("marshalyard-token: ")?.to_string()))
                    .last();
                let answer = serving.answer(&path);
                let request = Request { path, token };
                serving.requests.lock().unwrap().push(request);
                let _ = send(stream, &answer);
            }
        });
        registry
    }

    /// The last answer for a path is given again and again.
    pub fn answer(&self, path: &str) -> Answer {
        let mut answers = self.answers.lock().unwrap();
        match answers.get_mut(path) {
            Some(all) if all.len() > 1 => all.remove(0),
            Some(all) => all[0].clone(),
            None => error(404, "there is no such image"),
        }
    }

    pub fn set(&self, path: &str, answers: Vec<Answer>) {
        self.answers.lock().unwrap().insert(path.into(), answers);
    }

    /// Puts bytes in the repository `shop/f` and gives their digest.
    pub fn put(&self, kind: &str, body: &[u8]) -> String {
        let digest = format!("sha256:{}", sha256(body));
        self.set(&format!("/v2/shop/f/{kind}/{digest}"), vec![ok(body)]);
        digest
    }

    /// Puts an image with one file there, and gives its reference.
    pub fn image(&self, media_type: &str, code: &[u8], size: usize) -> String {
        let digest = self.put("blobs", code);
        let layer = json!({"mediaType": media_type, "digest": digest, "size": size});
        let image = json!({"schemaVersion": 2, "layers": [layer]});
        self.reference(&self.put("manifests", image.to_string().as_bytes()))
    }

    /// The function of the tests.
    pub fn function(&self) -> String {
        let code = std::fs::read(function()).unwrap();
        self.image(WASM, &code, code.len())
    }

    pub fn reference(&self, digest: &str) -> String {
        format!("{}/shop/f@{digest}", self.address)
    }

    pub fn paths(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().map(|r| r.path.clone()).collect()
    }

    /// A config with one function. `settings` are more of the registry's.
    pub fn config(&self, storage: &Path, component: &str, settings: &str) -> String {
        config(storage, "", "", Path::new(component))
            + &format!(
                "registries: {{ '{}': {{ plain_http: true{settings} }} }}\n",
                self.address
            )
    }
}

pub fn ok(body: &[u8]) -> Answer {
    Answer {
        status: 200,
        headers: String::new(),
        body: body.into(),
    }
}

pub fn error(status: u16, message: &str) -> Answer {
    let body = json!({"errors": [{"code": "X", "message": message}]});
    Answer {
        status,
        ..ok(body.to_string().as_bytes())
    }
}

fn send(mut to: impl Write, answer: &Answer) -> std::io::Result<()> {
    let (status, headers) = (answer.status, &answer.headers);
    let length = answer.body.len();
    write!(
        to,
        "HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-length: {length}\r\n{headers}\r\n"
    )?;
    to.write_all(&answer.body)
}

/// A server at `localhost` with a certificate that it made itself, which says `ok` to everyone.
pub struct Tls {
    pub origin: String,
    dir: TempDir,
}

impl Tls {
    pub fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let settings = "[req]\ndistinguished_name = name\nx509_extensions = more\nprompt = no\n\
                        [name]\nCN = localhost\n[more]\nsubjectAltName = DNS:localhost\n";
        std::fs::write(dir.path().join("settings"), settings).unwrap();
        let made = Command::new("openssl")
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            ])
            .args([
                "-config",
                "settings",
                "-keyout",
                "key.pem",
                "-out",
                "certificate.pem",
            ])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let chain = CertificateDer::from_pem_file(dir.path().join("certificate.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_file(dir.path().join("key.pem")).unwrap();
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = rustls::ServerConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![chain], key)
            .unwrap();
        let tls = Arc::new(tls);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().map_while(Result::ok) {
                let mut tls = rustls::ServerConnection::new(tls.clone()).unwrap();
                let mut stream = rustls::Stream::new(&mut tls, &mut stream);
                // Fails if the client does not trust us.
                if stream.read(&mut [0; 4096]).is_ok() {
                    let _ = stream.write_all(DONE.as_bytes());
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
            }
        });
        let origin = format!("https://localhost:{port}");
        Self { origin, dir }
    }

    pub fn certificate(&self) -> PathBuf {
        self.dir.path().join("certificate.pem")
    }
}

pub const IMAGE: &str = "application/vnd.oci.image.manifest.v1+json";
pub const LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

/// An image for one processor.
pub fn image(registry: &Registry, name: &str) -> String {
    let image = json!({"schemaVersion": 2, "mediaType": IMAGE, "about": name,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json"},
        "layers": [{"mediaType": LAYER, "digest": format!("sha256:{}", "1".repeat(64)), "size": 5}]});
    registry.put("manifests", image.to_string().as_bytes())
}
