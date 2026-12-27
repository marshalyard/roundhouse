use std::time::Duration;

use roundhouse::config::{load, Config, Origin, Source};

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
    assert_eq!(config.storage.path.to_str(), Some("/var/lib/roundhouse"));
    assert_eq!(config.storage.compiled_ttl, Duration::from_secs(604_800));
    let function = &config.functions["a"];
    assert_eq!(function.source, Source::Wasm("/a.wasm".into()));
    assert_eq!(function.timeout, Duration::from_secs(3));
    assert_eq!(function.memory, 64 << 20);
    assert_eq!(function.concurrency, 4);
    assert!(function.env.is_empty());
    assert!(function.allow_http.is_empty());
}

#[test]
fn a_function_overrides_the_defaults() {
    let config = ok("
defaults: { timeout: 1s, memory: 32MiB, concurrency: 2 }
functions:
  a: { runtime: wasm, component: /a.wasm }
  b: { runtime: wasm, component: /b.wasm, timeout: 10s, memory: 1MiB, concurrency: 8 }
");
    assert_eq!(config.functions["a"].timeout, Duration::from_secs(1));
    assert_eq!(config.functions["a"].memory, 32 << 20);
    assert_eq!(config.functions["b"].timeout, Duration::from_secs(10));
    assert_eq!(config.functions["b"].memory, 1 << 20);
    assert_eq!(config.functions["a"].concurrency, 2);
    assert_eq!(config.functions["b"].concurrency, 8);
}

#[test]
fn tracing_is_off_until_it_has_an_endpoint() {
    assert_eq!(ok(MINIMAL).tracing, None);
    let config = ok(&format!(
        "{MINIMAL}\ntracing: {{ endpoint: 'http://collector:4318/v1/traces', headers: {{ Authorization: 'Bearer ${{TOKEN}}' }} }}"
    ));
    let tracing = config.tracing.unwrap();
    assert_eq!(tracing.endpoint, "http://collector:4318/v1/traces");
    assert!((tracing.sample - 0.1).abs() < 1e-9);
    assert_eq!(tracing.headers["Authorization"], "Bearer secret");
    for (wrong, field) in [
        ("{ endpoint: 'collector:4318' }", "tracing.endpoint"),
        ("{ endpoint: 'http://a/', sample: 2 }", "tracing.sample"),
        (
            "{ endpoint: 'http://a/', headers: { 'a b': c } }",
            "tracing.headers",
        ),
    ] {
        refused(&format!("{MINIMAL}\ntracing: {wrong}"), &[field]);
    }
}

#[test]
fn allowed_addresses_match_exactly() {
    let allowed = |given: &str, asked: &str| {
        let config = ok(&format!(
            "functions: {{ a: {{ runtime: wasm, component: /a, allow_http: ['{given}'] }} }}"
        ));
        let asked = Origin::of(&asked.parse().unwrap());
        asked.is_some_and(|asked| config.functions["a"].allow_http.contains(&asked))
    };
    let api = "https://api.example";
    assert!(allowed(api, "https://api.example/any/path?and=query"));
    assert!(allowed(api, "https://API.example:443/"));
    assert!(allowed("https://API.example:443/", "https://api.example/"));
    assert!(allowed("http://[::1]:8080", "http://[::1]:8080/"));
    for other in [
        "http://api.example/",
        "https://api.example:8443/",
        "https://api.example.org/",
        "https://sub.api.example/",
        "https://api.example@evil.example/",
        "https://evil.example@api.example/",
        "/no/host",
    ] {
        assert!(!allowed(api, other), "{other}");
    }
}

#[test]
fn only_whole_addresses_can_be_allowed() {
    for wrong in [
        "api.example",
        "ftp://api.example",
        "https://api.example/path",
        "https://api.example/?query",
        "https://user@api.example",
        "https://*.example",
        "*",
        "",
    ] {
        refused(
            &format!(
                "functions: {{ a: {{ runtime: wasm, component: /a, allow_http: ['{wrong}'] }} }}"
            ),
            &["functions.a.allow_http", "https://api.example.com"],
        );
    }
    refused(
        "functions: { a: { runtime: wasm, component: /a, concurrency: 0 } }",
        &["functions.a.concurrency"],
    );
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

#[test]
fn tenants_have_functions_of_their_own() {
    let config = ok("
functions: { a: { runtime: wasm, component: /a.wasm } }
tenants: { shop: { functions: { a: { runtime: wasm, component: /b.wasm, timeout: 9s } } } }
");
    assert_eq!(config.functions["a"].source, Source::Wasm("/a.wasm".into()));
    assert_eq!(
        config.functions["shop/a"].source,
        Source::Wasm("/b.wasm".into())
    );
    assert_eq!(config.functions["shop/a"].timeout, Duration::from_secs(9));
    ok("tenants: { shop: { functions: { a: { runtime: wasm, component: /b.wasm } } } }");
    refused(
        "tenants: { shop: { functions: {} } }",
        &["at least one function"],
    );
    let f = "functions: { a: { runtime: wasm, component: /a.wasm } }";
    refused(
        &format!("tenants: {{ default: {{ {f} }} }}"),
        &["tenants.default: its functions are"],
    );
    refused(
        &format!("tenants: {{ a/b: {{ {f} }} }}"),
        &["tenants.a/b: a name is"],
    );
    refused(
        "tenants: { shop: { functions: { A: { runtime: wasm } } } }",
        &[
            "tenants.shop.functions.A: a name is",
            "tenants.shop.functions.A.component: the path",
        ],
    );
    refused(
        &format!("{f}\nstationmaster: {{ url: x, public_key: y }}"),
        &["stationmaster.url", "stationmaster.public_key"],
    );
}
