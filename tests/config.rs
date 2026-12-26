use std::time::Duration;

use roundhouse::config::{load, Config, Source};

fn env(name: &str) -> Option<String> {
    (name == "TOKEN").then(|| "secret".to_string())
}

#[track_caller]
fn ok(text: &str) -> Config {
    load(text, &env).unwrap_or_else(|errors| panic!("{errors}"))
}

#[track_caller]
fn refused(text: &str, expected: &[&str]) {
    let problems = load(text, &env).expect_err("accepted").to_string();
    for part in expected {
        assert!(problems.contains(part), "no `{part}` in: {problems}");
    }
}

const MINIMAL: &str = "functions: { a: { runtime: wasm, component: /a.wasm } }";

#[test]
fn everything_but_the_function_has_a_default() {
    let config = ok(MINIMAL);
    assert_eq!(config.server.listen, "0.0.0.0:8090".parse().unwrap());
    assert_eq!(config.server.max_request_size, 64 << 10);
    assert_eq!(config.server.max_response_size, 1 << 20);
    assert_eq!(config.server.max_concurrency, 16);
    assert_eq!(config.server.token, None);
    assert_eq!(config.storage.to_str(), Some("/var/lib/roundhouse"));
    let function = &config.functions["a"];
    assert_eq!(function.source, Source::Wasm("/a.wasm".into()));
    assert_eq!(function.timeout, Duration::from_secs(3));
    assert_eq!(function.memory, 64 << 20);
    assert!(function.env.is_empty());
}

#[test]
fn a_function_overrides_the_defaults() {
    let config = ok("
defaults: { timeout: 1s, memory: 32MiB }
functions:
  a: { runtime: wasm, component: /a.wasm }
  b: { runtime: wasm, component: /b.wasm, timeout: 10s, memory: 1MiB }
");
    assert_eq!(config.functions["a"].timeout, Duration::from_secs(1));
    assert_eq!(config.functions["a"].memory, 32 << 20);
    assert_eq!(config.functions["b"].timeout, Duration::from_secs(10));
    assert_eq!(config.functions["b"].memory, 1 << 20);
}

#[test]
fn values_are_read_from_the_environment_and_files() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), "from a file\n").unwrap();
    let config = ok(&format!(
        "server: {{ auth: {{ token: '${{TOKEN}}' }} }}\nfunctions:\n  \
         a: {{ runtime: wasm, component: /a.wasm, env: {{ KEY: '${{file:{}}}' }} }}",
        file.path().display()
    ));
    assert_eq!(config.server.token.as_deref(), Some("secret"));
    assert_eq!(config.functions["a"].env["KEY"], "from a file");
}

#[test]
fn mistakes_are_refused_and_say_where_they_are() {
    refused("functions: {}", &["functions", "at least one"]);
    refused("functons: {}", &["functons"]);
    refused(&format!("{MINIMAL}\nserver: {{ port: 1 }}"), &["port"]);
    refused(
        "functions: { a: { runtime: magic, component: /a } }",
        &["magic"],
    );
    refused(
        "functions: { a: { runtime: wasm } }",
        &["functions.a.component"],
    );
    refused(
        "functions: { a/b: { runtime: wasm, component: /a } }",
        &["functions.a/b", "name"],
    );
    refused(
        "functions: { Mail: { runtime: wasm, component: /a } }",
        &["functions.Mail", "lowercase"],
    );
    refused(
        &format!("{MINIMAL}\nserver: {{ auth: {{ token: '' }} }}"),
        &["server.auth.token", "empty"],
    );
    refused(
        &format!("{MINIMAL}\nserver: {{ auth: {{ token: '${{NONE}}' }} }}"),
        &["server.auth.token", "`NONE` is not set"],
    );
    refused(
        &format!("{MINIMAL}\nserver: {{ max_concurrency: 0 }}"),
        &["server.max_concurrency"],
    );
    refused(
        "functions: { a: { runtime: wasm, component: /a, timeout: 0s, memory: 9GiB } }",
        &["functions.a.timeout", "functions.a.memory"],
    );
    refused(
        "functions: { a: { runtime: wasm, component: /a, env: { 'A=B': x } } }",
        &["functions.a.env.A=B"],
    );
}

#[test]
fn a_mistake_does_not_show_a_secret() {
    let text = "server: { listen: '${TOKEN}' }\nfunctions: { a: { runtime: wasm, component: /a } }";
    let problems = load(text, &env).err().unwrap().to_string();
    assert!(!problems.contains("secret"), "{problems}");
}
