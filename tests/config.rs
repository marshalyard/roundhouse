use std::time::Duration;

use roundhouse::config::{load, Code, Config, Source};
use telegraph::outside::Origin;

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
    assert_eq!(function.source, Source::Wasm(Code::File("/a.wasm".into())));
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
fn the_owner_can_allow_internal_addresses() {
    assert!(ok(MINIMAL).server.allow_internal.is_empty());
    let with = |list: &str| format!("server: {{ allow_internal: [{list}] }}\nfunctions: {{}}");
    let allowed = ok(&with("'http://printer.lan:8080'")).server.allow_internal;
    assert_eq!(allowed, ["http://printer.lan:8080".parse().unwrap()]);
    for wrong in ["10.0.0.0/8", "http://*.lan", "printer.lan"] {
        refused(&with(&format!("'{wrong}'")), &["server.allow_internal"]);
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
    for text in ["{}", "", "functions:", "functions: # a\n"] {
        refused(text, &["functions: is missing; `functions: {}` means"]);
    }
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
    assert_eq!(
        config.functions["a"].source,
        Source::Wasm(Code::File("/a.wasm".into()))
    );
    assert_eq!(
        config.functions["shop/a"].source,
        Source::Wasm(Code::File("/b.wasm".into()))
    );
    assert_eq!(config.functions["shop/a"].timeout, Duration::from_secs(9));
    ok("tenants: { shop: { functions: { a: { runtime: wasm, component: /b.wasm } } } }");
    for none in ["functions: {}", "tenants: { shop: { functions: {} } }"] {
        assert!(ok(none).functions.is_empty());
    }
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

#[test]
fn code_can_be_in_a_registry() {
    let digest = format!("sha256:{}", "a1".repeat(32));
    let with = |component: &str, more: &str| {
        format!("functions: {{ a: {{ runtime: wasm, component: '{component}' }} }}\n{more}")
    };
    let get = |text: &str| match &ok(text).functions["a"].source {
        Source::Wasm(Code::Registry(reference)) => reference.clone(),
        other => panic!("{other:?}"),
    };
    let text = format!("goodshed.example/shop/a-b/c@{digest}");
    let reference = get(&with(&text, ""));
    assert_eq!(reference.to_string(), text);
    assert!(!reference.plain_http && reference.sign_for.is_none());

    let stationmaster = format!(
        "stationmaster: {{ url: 'http://a', public_key: {} }}\n",
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    );
    let both = "registries: { 'localhost:8070': { sign_for: goodshed, plain_http: true } }\n";
    let more = format!("{stationmaster}{both}");
    let reference = get(&with(&format!("localhost:8070/shop/f@{digest}"), &more));
    assert_eq!(reference.registry, "localhost:8070");
    assert_eq!(reference.repository, "shop/f");
    assert!(reference.plain_http);
    let signed = reference.sign_for.unwrap();
    assert_eq!(signed.as_str(), "stationmaster::component/goodshed");
    // Another registry gets no token, and TLS.
    let reference = get(&with(&format!("localhost:8071/shop/f@{digest}"), &more));
    assert!(!reference.plain_http && reference.sign_for.is_none());

    for path in ["./a@b/c.wasm", "localhost/a.wasm", "/a@1.wasm"] {
        let source = &ok(&with(path, "")).functions["a"].source;
        assert_eq!(*source, Source::Wasm(Code::File(path.into())));
    }
    let known = "registries: { 'localhost:8070': {} }";
    refused(
        &with("localhost:8070/shop/f:v1", known),
        &["needs a digest"],
    );
    refused(&with("localhost:8070/shop/f", known), &["needs a digest"]);
    for bad in [
        format!("goodshed.example@{digest}"),
        format!("/shop/f@{digest}"),
        format!("goodshed.example/../f@{digest}"),
        format!("goodshed.example/f?a=b@{digest}"),
        format!("goodshed.example/shop//f@{digest}"),
        format!("user@goodshed.example/f@{digest}"),
        format!("https://goodshed.example/f@{digest}"),
        format!("goodshed.example/f:v1@{digest}"),
        "goodshed.example/f@sha256:a1".into(),
        format!("goodshed.example/f@sha512:{}", "a1".repeat(32)),
        format!("goodshed.example/f@sha256:{}", "A1".repeat(32)),
    ] {
        refused(&with(&bad, ""), &["functions.a.component", "is not like"]);
    }
    let f = with("/a.wasm", "");
    let registries = |text: &str| format!("{f}registries: {{ {text} }}\n");
    refused(&registries("'http://a': {}"), &["is not a host"]);
    refused(&registries("a/b: {}"), &["registries.a/b", "is not a host"]);
    refused(
        &registries("a: { sign_for: goodshed }"),
        &["registries.a.sign_for", "needs the `stationmaster` section"],
    );
    refused(
        &(registries("a: { sign_for: roundhouse }") + &stationmaster),
        &["can only be `goodshed`"],
    );
}

#[test]
fn a_function_can_have_at_most_the_memory_that_there_is_room_for() {
    let with = |server: &str, memory: &str| {
        format!(
            "{server}\nfunctions: {{ a: {{ runtime: wasm, component: /a, memory: {memory} }} }}"
        )
    };
    let most = "server: { max_memory: 32MiB }";
    assert_eq!(ok(&with(most, "32MiB")).server.max_memory, 32 << 20);
    let message = "functions.a.memory: is more than server.max_memory";
    refused(&with(most, "33MiB"), &[message]);
    // The default of 64 MiB for a function is no exception.
    refused(
        &format!("{most}\nfunctions: {{ a: {{ runtime: wasm, component: /a }} }}"),
        &[message],
    );
    refused(
        "server: { max_memory: 5GiB }\nfunctions: {}",
        &["at most 4GiB"],
    );
    // Unless it is set, there is room for larger ones, as before.
    assert_eq!(ok(&with("", "1MiB")).server.max_memory, 256 << 20);
    assert_eq!(ok(&with("", "1GiB")).server.max_memory, 1 << 30);
}

const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A function `a` in a container, with further settings.
fn container(more: &str) -> String {
    format!(
        "turntable: {{}}\nfunctions:\n  a: {{ runtime: container, component: 'goodshed:8070/shop/a@{DIGEST}'{more} }}"
    )
}

#[test]
fn a_container_needs_only_its_image() {
    let config = ok(&container(""));
    let turntable = config.turntable.unwrap();
    let socket = "/run/turntable/turntable.sock";
    assert_eq!(turntable.socket.to_str(), Some(socket));
    assert_eq!(turntable.gate.to_str(), Some("/run/turntable/gate.sock"));
    let Source::Container(image, settings) = &config.functions["a"].source else {
        panic!("not a container");
    };
    assert_eq!(image.to_string(), format!("goodshed:8070/shop/a@{DIGEST}"));
    assert_eq!(settings.port, 8080);
    assert_eq!(settings.per_instance, 1);
    assert_eq!(settings.start_timeout, Duration::from_secs(10));
    assert_eq!(settings.max_waiting, 32);
    assert_eq!(settings.min_instances, 0);
    assert_eq!(settings.idle_after, Duration::from_secs(300));
    assert_eq!(settings.instances, 4);
    assert!(settings.command.is_empty());

    let config = ok(&container(
        ", memory: 8GiB, concurrency: 50, container: { port: 3000, idle_after: 1h, per_instance: 20, start_timeout: 1m, max_waiting: 5, command: [serve, -v] }",
    )
    .replace("{}", "{ socket: /a.sock, gate: /b.sock }"));
    let turntable = config.turntable.unwrap();
    assert_eq!(turntable.socket.to_str(), Some("/a.sock"));
    assert_eq!(turntable.gate.to_str(), Some("/b.sock"));
    // WebAssembly needs no more room for it, and has its own limit.
    assert_eq!(config.server.max_memory, 256 << 20);
    assert_eq!(config.functions["a"].memory, 8 << 30);
    let Source::Container(_, settings) = &config.functions["a"].source else {
        panic!("not a container");
    };
    assert_eq!(settings.port, 3000);
    assert_eq!(settings.per_instance, 20);
    assert_eq!(settings.start_timeout, Duration::from_secs(60));
    assert_eq!(settings.max_waiting, 5);
    assert_eq!(settings.idle_after, Duration::from_secs(3600));
    // Two are too few for 50 calls.
    assert_eq!(settings.instances, 3);
    assert_eq!(settings.command, ["serve", "-v"]);
}

#[test]
fn a_container_that_cannot_be_is_refused() {
    for (more, problem) in [
        (", container: { port: 0 }", "container.port"),
        (", container: { per_instance: 0 }", "container.per_instance"),
        (
            ", container: { start_timeout: 0s }",
            "container.start_timeout",
        ),
        (", container: { max_waiting: 0 }", "container.max_waiting"),
        (
            ", concurrency: 4, container: { per_instance: 2, min_instances: 3 }",
            "container.min_instances",
        ),
        (", container: { idle_after: 0s }", "container.idle_after"),
        (", container: { user: root }", "user"),
        (", container: { volumes: [/data] }", "volumes"),
        (", memory: 8MiB", "functions.a.memory"),
        (", env: { PORT: '1' }", "functions.a.env.PORT"),
        (", env: { a-b: '1' }", "functions.a.env.a-b"),
        (
            ", allow_http: ['https://*.example.com']",
            "functions.a.allow_http",
        ),
    ] {
        refused(&container(more), &[problem]);
    }
    refused(
        &container("").replace("turntable: {}", ""),
        &["functions.a.runtime", "`turntable`"],
    );
    for code in ["/a.tar", "goodshed:8070/shop/a:v1"] {
        let text = format!(
            "turntable: {{}}\nfunctions: {{ a: {{ runtime: container, component: '{code}' }} }}"
        );
        refused(&text, &["functions.a.component", "digest"]);
    }
    refused(
        "functions: { a: { runtime: wasm, component: /a.wasm, memory: 8GiB } }",
        &["functions.a.memory"],
    );
    // What only one runtime knows says nothing for another.
    refused(
        "functions: { a: { runtime: wasm, component: /a.wasm, container: {} } }",
        &["functions.a.container"],
    );
}
