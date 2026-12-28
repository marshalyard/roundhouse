//! Changing the config while running.

mod common;

use std::path::Path;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

use common::*;

const DONE: &str = "reloaded the config";
const REFUSED: &str = "reload refused";

fn with(server: &str, function_settings: &str) -> String {
    config(shared_storage(), server, function_settings, function())
}

#[test]
fn a_reload_changes_functions_and_the_token() {
    let roundhouse = Roundhouse::run(&with("", ", env: { A: one }"));
    let path = function().display();
    let mut yaml = with(", auth: { token: secret }", ", env: { A: two }");
    yaml.push_str(&format!("  g: {{ runtime: wasm, component: '{path}' }}\n"));
    roundhouse.reload(&yaml, DONE);
    assert_eq!(roundhouse.get("/functions/f").status, 401);
    let get = |path: &str| roundhouse.send(&post(path, "roundhouse-token: secret\r\n", ""));
    assert_eq!(get("/functions/f/env").json()["A"], "two");
    assert_eq!(get("/functions/g").status, 200);
    assert!(roundhouse.metrics().contains("function=\"g\""));

    roundhouse.reload(&with("", ""), DONE);
    assert_eq!(roundhouse.get("/functions/g").status, 404);
    let metrics = roundhouse.metrics();
    assert!(!metrics.contains("function=\"g\""));
    // Counts go on from where they were.
    assert!(
        metrics.contains("function=\"f\",result=\"ok\"} 1\n"),
        "{metrics}"
    );
    assert!(metrics.contains("roundhouse_config_reloads_total{result=\"applied\"} 2\n"));
}

#[test]
fn it_can_start_with_no_function_and_get_one_later() {
    let folder = TempDir::new().unwrap();
    let start = format!(
        "server: {{ listen: '127.0.0.1:0' }}\nstorage: {{ path: '{}' }}\n",
        folder.path().display()
    );
    let none = start + "functions: {}\n";
    let output = finish("check", &none);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ok: 0 functions\n");
    let roundhouse = Roundhouse::run(&none);
    assert_eq!(roundhouse.get("/readyz").status, 200);
    assert_eq!(roundhouse.get("/functions/f").status, 404);
    assert_eq!(roundhouse.get("/metrics").status, 200);
    roundhouse.reload(&config(folder.path(), "", "", function()), DONE);
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    roundhouse.reload(&none, DONE);
    assert_eq!(roundhouse.get("/functions/f").status, 404);
}

#[test]
fn a_bad_config_changes_nothing() {
    let roundhouse = Roundhouse::run(&with("", ", env: { A: one }"));
    let missing = config(shared_storage(), "", "", Path::new("/nowhere.wasm"));
    let elsewhere = with("", "").replace("127.0.0.1:0", "127.0.0.1:1");
    let storage = config(Path::new("/other"), "", "", function());
    let tracing = with("", "") + "tracing: { endpoint: 'http://a/' }\n";
    for (yaml, reason) in [
        ("", "functions: is missing"),
        (&missing, "function `f`"),
        (&elsewhere, "server.listen"),
        (&storage, "storage.path"),
        (&tracing, "tracing"),
    ] {
        roundhouse.reload(yaml, REFUSED);
        eventually(reason, || roundhouse.says(reason));
        assert_eq!(roundhouse.get("/functions/f/env").json()["A"], "one");
    }
    let refused = "roundhouse_config_reloads_total{result=\"refused\"} 5\n";
    assert!(roundhouse.metrics().contains(refused));
}

#[test]
fn a_new_version_of_a_component_is_loaded() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("f.wasm");
    std::fs::copy(function(), &path).unwrap();
    let yaml = config(shared_storage(), "", "", &path);
    let roundhouse = Roundhouse::run(&yaml);
    let order = post("/functions/f", "", "{\"items\":[]}");
    assert!(roundhouse.send(&order).body.contains("method"));
    std::fs::copy(component("examples/order-total"), &path).unwrap();
    roundhouse.reload(&yaml, DONE);
    assert_eq!(roundhouse.send(&order).body, "{\"total\":0}\n");
}

#[test]
fn running_calls_finish_and_still_count() {
    let settings = ", concurrency: 1, timeout: 10s";
    let roundhouse = Roundhouse::run(&with("", settings));
    let waiting = roundhouse.open(&get("/functions/f/wait-long"));
    std::thread::sleep(Duration::from_millis(300));
    roundhouse.reload(&with("", settings), DONE);
    assert_eq!(roundhouse.get("/functions/f").status, 429);
    // Also when the function is loaded again, here with another `timeout`.
    let settings = ", concurrency: 1, timeout: 9s";
    roundhouse.reload(&with("", settings), DONE);
    assert_eq!(roundhouse.get("/functions/f").status, 429);
    // A higher limit applies to the ones that run already.
    roundhouse.reload(&with("", ", concurrency: 2, timeout: 9s"), DONE);
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    assert_eq!(read(waiting).body, "waited");
    let metrics = roundhouse.metrics();
    assert!(metrics.contains("roundhouse_calls_running{tenant=\"default\",function=\"f\"} 0"));
}

/// `count` functions called `f0` and so on. Each has a file of its own, with the same code.
fn several(dir: &Path, count: usize, server: &str) -> String {
    let mut yaml = format!(
        "server: {{ listen: '127.0.0.1:0'{server} }}\nstorage: {{ path: '{}' }}\nfunctions:\n",
        dir.join("storage").display()
    );
    for n in 0..count {
        let path = dir.join(format!("{n}.wasm"));
        if !path.exists() {
            write_version(&path, n);
        }
        let path = path.display();
        yaml += &format!("  f{n}: {{ runtime: wasm, component: '{path}', timeout: 5s }}\n");
    }
    yaml
}

/// The test's function, with a section at its end that only makes it another file.
fn write_version(path: &Path, version: usize) {
    let mut code = std::fs::read(function()).unwrap();
    let version = version.to_string();
    let length = u8::try_from(version.len() + 2).unwrap();
    code.extend([0, length, 1, b'v']);
    code.extend(version.bytes());
    std::fs::write(path, code).unwrap();
}

/// How long the function took to load. It stays the same while the function is not loaded again.
fn loaded(roundhouse: &Roundhouse, function: &str) -> String {
    let metrics = roundhouse.metrics();
    let start =
        format!("roundhouse_prepare_seconds{{tenant=\"default\",function=\"{function}\"}} ");
    let line = metrics.lines().find_map(|line| line.strip_prefix(&start));
    line.unwrap_or_else(|| panic!("{start} is not in {metrics}"))
        .into()
}

/// Waits until so many calls run. Trying with a call could take the place of one of them.
fn running(roundhouse: &Roundhouse, function: &str, calls: u32) {
    let line =
        format!("roundhouse_calls_running{{tenant=\"default\",function=\"{function}\"}} {calls}\n");
    eventually(&line, || roundhouse.metrics().contains(&line));
}

#[test]
fn only_what_changed_is_loaded_again() {
    let dir = TempDir::new().unwrap();
    let yaml = several(dir.path(), 3, "");
    let roundhouse = Roundhouse::run(&yaml);
    let before: Vec<_> = ["f0", "f1", "f2"].map(|f| loaded(&roundhouse, f)).into();
    let kept = |functions: &[usize]| {
        for n in functions {
            assert_eq!(loaded(&roundhouse, &format!("f{n}")), before[*n], "f{n}");
        }
    };
    roundhouse.reload(&yaml, "reloaded the config; loaded 0 of 3 functions");
    kept(&[0, 1, 2]);
    // The file, not the config.
    write_version(&dir.path().join("1.wasm"), 100);
    roundhouse.reload(&yaml, "loaded 1 of 3 functions");
    kept(&[0, 2]);
    // Each setting that it sees.
    for (from, to) in [
        ("timeout: 5s", "timeout: 6s"),
        ("timeout: 5s", "memory: 65MiB"),
        ("timeout: 5s", "env: { A: b }"),
        ("timeout: 5s", "allow_http: ['http://a']"),
    ] {
        roundhouse.reload(&yaml.replacen(from, to, 1), "loaded 1 of 3 functions");
    }
    roundhouse.reload(&yaml, "loaded 1 of 3 functions");
    // This one it does not see.
    let more = yaml.replace("timeout: 5s", "timeout: 5s, concurrency: 1");
    roundhouse.reload(&more, "loaded 0 of 3 functions");
    let _waiting = roundhouse.open(&get("/functions/f2/wait-long"));
    running(&roundhouse, "f2", 1);
    assert_eq!(roundhouse.get("/functions/f2").status, 429);
    // One more, and one less.
    roundhouse.reload(&several(dir.path(), 4, ""), "loaded 1 of 4 functions");
    roundhouse.reload(&yaml, "loaded 0 of 3 functions");
    assert_eq!(roundhouse.get("/functions/f3").status, 404);
}

#[test]
fn one_that_cannot_run_leaves_the_others_as_they_were() {
    let dir = TempDir::new().unwrap();
    let yaml = several(dir.path(), 2, "");
    let roundhouse = Roundhouse::run(&yaml);
    // `f0` is loaded before it is known that `f1` is bad.
    let new = yaml.replace("timeout: 5s", "timeout: 5s, env: { A: new }");
    std::fs::write(dir.path().join("1.wasm"), "no component").unwrap();
    roundhouse.reload(&new, REFUSED);
    eventually("the reason", || {
        roundhouse.says("function `f1`: not a WebAssembly")
    });
    for f in ["f0", "f1"] {
        let reply = roundhouse.get(&format!("/functions/{f}/env"));
        assert_eq!((reply.status, reply.body.as_str()), (200, "{}"));
    }
    write_version(&dir.path().join("1.wasm"), 1);
    roundhouse.reload(&new, "loaded 2 of 2 functions");
    assert_eq!(roundhouse.get("/functions/f0/env").json()["A"], "new");
}

#[test]
fn a_function_can_be_loaded_while_every_place_is_taken() {
    let dir = TempDir::new().unwrap();
    let full = ", max_concurrency: 2";
    let roundhouse = Roundhouse::run(&several(dir.path(), 1, full));
    let path = "/functions/f0/wait-long";
    let waiting = [roundhouse.open(&get(path)), roundhouse.open(&get(path))];
    running(&roundhouse, "f0", 2);
    assert_eq!(roundhouse.get("/functions/f0").status, 429);
    roundhouse.reload(&several(dir.path(), 2, full), "loaded 1 of 2 functions");
    for call in waiting {
        assert_eq!(read(call).body, "waited");
    }
    assert_eq!(roundhouse.get("/functions/f1").status, 200);
}

#[test]
fn what_the_engine_reserves_can_still_change() {
    let dir = TempDir::new().unwrap();
    let roundhouse = Roundhouse::run(&several(dir.path(), 2, ", max_memory: 64MiB"));
    let waiting = roundhouse.open(&get("/functions/f0/wait-long"));
    std::thread::sleep(Duration::from_millis(300));
    let larger = several(dir.path(), 2, ", max_memory: 128MiB");
    roundhouse.reload(&larger, "loaded 2 of 2 functions");
    let more = several(dir.path(), 2, ", max_memory: 128MiB, max_concurrency: 40");
    roundhouse.reload(&more, "loaded 2 of 2 functions");
    assert_eq!(read(waiting).body, "waited");
    let large = more.replacen("timeout: 5s", "memory: 129MiB", 1);
    roundhouse.reload(&large, REFUSED);
    eventually("why", || roundhouse.says("is more than server.max_memory"));
    assert_eq!(roundhouse.get("/functions/f0").status, 200);
}

#[test]
fn files_go_with_the_function_that_used_them() {
    let dir = TempDir::new().unwrap();
    let both =
        several(dir.path(), 2, "").replace(" }\nfunctions", ", compiled_ttl: 1h }\nfunctions");
    let one = both.lines().take(4).collect::<Vec<_>>().join("\n") + "\n";
    let roundhouse = Roundhouse::run(&both);
    let files = || -> Vec<_> {
        let files = std::fs::read_dir(dir.path().join("storage/compiled")).unwrap();
        files.map(|file| file.unwrap().path()).collect()
    };
    let age = || {
        for path in files() {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            let then = SystemTime::now() - Duration::from_secs(7200);
            file.set_modified(then).unwrap();
        }
    };
    // Loaded again, now from the files.
    let (both, one) = (both.replace("5s", "6s"), one.replace("5s", "6s"));
    roundhouse.reload(&both, "loaded 2 of 2 functions");
    assert_eq!(files().len(), 2);
    age();
    // In use, however old.
    roundhouse.reload(&both, "loaded 0 of 2 functions");
    assert_eq!(files().len(), 2);
    let waiting = roundhouse.open(&get("/functions/f1/wait-long"));
    std::thread::sleep(Duration::from_millis(300));
    roundhouse.reload(&one, "loaded 0 of 1 functions");
    assert_eq!(files().len(), 2, "a call still runs");
    assert_eq!(read(waiting).body, "waited");
    age();
    roundhouse.reload(&one, "loaded 0 of 1 functions");
    eventually("the file of `f1` goes", || files().len() == 1);
    assert_eq!(roundhouse.get("/functions/f0").status, 200);
}
