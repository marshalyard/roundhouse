//! Changing the config while running.

mod common;

use std::path::Path;
use std::time::Duration;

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
    // A higher limit applies to the ones that run already.
    roundhouse.reload(&with("", ", concurrency: 2, timeout: 10s"), DONE);
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    assert_eq!(read(waiting).body, "waited");
    let metrics = roundhouse.metrics();
    assert!(metrics.contains("roundhouse_calls_running{tenant=\"default\",function=\"f\"} 0"));
}
