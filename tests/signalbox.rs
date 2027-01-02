//! Functions that signalbox says there are, with a signalbox and a stationmaster that do what the test
//! says.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use telegraph::connection::{Apply, Health, Id, Item, Progress};
use telegraph::guard::component;
use telegraph::identity::{Identity, Key, SHORT};
use telegraph::testing::{signs, Followed, Stationmaster, TIMES};
use telegraph::trace::Tracer;
use tempfile::TempDir;
use tokio::runtime::Runtime;

use roundhouse::config::load;
use roundhouse::registry::Fetcher;
use roundhouse::runtime::wasm::{Room, Wasm};
use roundhouse::server::{Loaded, Server};
use roundhouse::signalbox::Told;

use common::*;

const CI: &str = "stationmaster:shop:account/ci";
const F: &str = "/tenants/shop/functions/f";

/// What signalbox calls the function `name` of `shop`.
fn named(name: &str) -> String {
    format!("roundhouse:shop:function/{name}")
}

fn spec(component: &str) -> Value {
    json!({"runtime": "wasm", "component": component})
}

/// A roundhouse that is told by `signalbox`, and lets `ci` call what is in `shop`.
struct Yard {
    roundhouse: Option<Roundhouse>,
    signalbox: Followed,
    registry: Registry,
    stationmaster: Stationmaster,
    yaml: String,
    storage: PathBuf,
    runtime: Runtime,
    _folder: TempDir,
}

impl Yard {
    /// `more` are further plain registries.
    fn new(more: &[&str]) -> Self {
        Self::with(more, "")
    }

    /// With further sections of the config.
    fn with(more: &[&str], sections: &str) -> Self {
        let runtime = Runtime::new().unwrap();
        let folder = TempDir::new().unwrap();
        let storage = folder.path().join("storage");
        let signalbox = Followed::new("signalbox", "roundhouse", &storage, folder.path(), TIMES);
        let signalbox = runtime.block_on(signalbox);
        let registry = Registry::new();
        let stationmaster = Stationmaster::new("roundhouse", &storage, folder.path(), TIMES);
        let mut stationmaster = runtime.block_on(stationmaster);
        let policy = json!({"policy": {"applies_to": "holders", "statements": [
            {"effect": "allow", "actions": ["roundhouse:CallFunction"],
             "resources": ["roundhouse:shop:*"]}]}});
        stationmaster.set(
            "stationmaster:shop:policy/call",
            &serde_json::from_value(policy).unwrap(),
        );
        let mut ci = signs(&stationmaster.identity(CI), &[]);
        ci.holds = vec!["stationmaster:shop:policy/call".parse().unwrap()];
        stationmaster.set(CI, &ci);
        let registries: String = std::iter::once(registry.address.as_str())
            .chain(more.iter().copied())
            .map(|address| format!("'{address}': {{ plain_http: true }}, "))
            .collect();
        let yaml = format!(
            "server: {{ listen: '127.0.0.1:0' }}\nstorage: {{ path: '{}' }}\n\
             registries: {{ {registries} }}\n\
             stationmaster: {{ url: 'http://{}', public_key: '{}' }}\n\
             signalbox: {{ url: 'http://{}', public_key: '{}' }}\n{sections}",
            storage.display(),
            stationmaster.address,
            stationmaster.identity.key.public(),
            signalbox.address,
            signalbox.identity.key.public(),
        );
        let mut yard = Self {
            roundhouse: None,
            signalbox,
            registry,
            stationmaster,
            yaml,
            storage,
            runtime,
            _folder: folder,
        };
        yard.start();
        yard
    }

    fn start(&mut self) {
        let env = [("TENANT_SHOP__GREETING", "hello")];
        self.roundhouse = Some(Roundhouse::run_with(&self.yaml, &env));
        self.runtime.block_on(self.stationmaster.settled());
    }

    fn set(&mut self, name: &str, spec: Value) {
        self.signalbox.set("function", &named(name), spec);
    }

    fn remove(&mut self, name: &str) {
        self.signalbox.remove("function", &named(name));
    }

    /// Waits until roundhouse has dealt with everything, and gives what it refuses.
    #[track_caller]
    fn settled(&self) -> Vec<String> {
        self.runtime.block_on(self.signalbox.settled());
        within(Duration::from_secs(60), "roundhouse follows", || {
            self.signalbox.feed.seen().working.is_empty()
        });
        let refused = self.signalbox.feed.seen().refused;
        refused.into_iter().map(|refusal| refusal.reason).collect()
    }

    fn roundhouse(&self) -> &Roundhouse {
        self.roundhouse.as_ref().unwrap()
    }

    fn call(&self, path: &str) -> Reply {
        let ci: Identity = self.stationmaster.identity(CI);
        let to = component("roundhouse").unwrap();
        let token = ci.token(&CI.parse().unwrap(), &[&to], SHORT);
        let headers = format!("Marshalyard-Token: {token}\r\n");
        self.roundhouse().send(&post(path, &headers, ""))
    }
}

#[test]
fn what_signalbox_says_is_served_and_kept() {
    let mut yard = Yard::new(&[]);
    assert_eq!(yard.call(F).status, 404);
    let code = yard.registry.function();
    let mut with_env = spec(&code);
    with_env["env"] = json!({"GREETING": "${TENANT_SHOP__GREETING} there"});
    yard.set("f", with_env.clone());
    assert_eq!(yard.settled(), Vec::<String>::new());
    let seen = yard.call(&format!("{F}/env")).json();
    assert_eq!(seen["GREETING"], "hello there");

    with_env["env"] = json!({"GREETING": "again"});
    yard.set("f", with_env);
    yard.settled();
    assert_eq!(yard.call(&format!("{F}/env")).json()["GREETING"], "again");

    // It starts from its copy, with neither signalbox nor the registry.
    yard.roundhouse = None;
    yard.signalbox.feed.close();
    yard.registry.answers.lock().unwrap().clear();
    assert!(yard.storage.join("signalbox.json").exists());
    yard.start();
    assert_eq!(yard.call(&format!("{F}/env")).json()["GREETING"], "again");
}

#[test]
fn signalbox_is_told_how_it_is() {
    let yard = Yard::new(&[]);
    let health = || yard.signalbox.feed.seen().health;
    within(Duration::from_secs(20), "it says", || health().is_some());
    let well = Health {
        ready: true,
        reason: String::new(),
        version: env!("CARGO_PKG_VERSION").into(),
    };
    assert_eq!(health(), Some(well));
}

#[test]
fn signalbox_is_told_what_was_used() {
    let mut yard = Yard::new(&[]);
    let mut one_at_a_time = spec(&yard.registry.function());
    one_at_a_time["concurrency"] = 1.into();
    yard.set("f", one_at_a_time);
    yard.settled();
    assert_eq!(yard.call(F).status, 200);
    assert_eq!(yard.call(F).status, 200);
    assert_eq!(yard.call(&format!("{F}/fail")).status, 502);
    assert_eq!(yard.call(&format!("{F}/crash")).status, 500);
    // What reaches no function is nobody's usage.
    assert_eq!(yard.call("/tenants/shop/functions/g").status, 404);
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| yard.call(&format!("{F}/wait")).status);
        // Another call before that could take the only place from it.
        let running = r#"roundhouse_calls_running{tenant="shop",function="f"} 1"#;
        eventually("it runs", || {
            let roundhouse = yard.roundhouse.as_ref().unwrap();
            roundhouse.metrics().contains(running)
        });
        assert_eq!(yard.call(F).status, 429);
        assert_eq!(slow.join().unwrap(), 200);
    });

    let mut used = BTreeMap::new();
    let mut runs = BTreeSet::new();
    let started = Instant::now();
    loop {
        for one in yard.signalbox.feed.take_used() {
            assert_eq!(one.total.tenant, "shop");
            assert_eq!(one.total.resource, "function/f");
            runs.insert(one.run);
            used.insert(one.total.measure, one.total.number);
        }
        // The slow one took a second.
        if used.get("run_ms").is_some_and(|&ms| ms >= 1000) && used.contains_key("throttled") {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{used:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(runs.len(), 1);
    // Four before the slow one, that one, and any that was let in before it was.
    let calls = used["calls"];
    assert!(calls >= 5, "{used:?}");
    assert_eq!(used["failed"], 2, "{used:?}");
}

/// A container costs something without being called, and that is told too.
#[test]
fn signalbox_is_told_what_containers_used() {
    let turntable = common::yard::Yard::new(|_, _, to| common::yard::reply(to, "hello"));
    let mut yard = Yard::with(&[], &turntable.section());
    let digest = image(&yard.registry, "one");
    let component = yard.registry.reference(&digest);
    yard.set(
        "f",
        json!({"runtime": "container", "component": component, "memory": "64MiB"}),
    );
    assert!(yard.settled().is_empty());
    assert_eq!(yard.call(F).status, 200);
    let began = Instant::now();
    turntable.processor.store(1500, Ordering::SeqCst);

    let mut used = BTreeMap::new();
    let wanted = |used: &BTreeMap<String, u64>| {
        let has = |measure, least| used.get(measure).is_some_and(|&number| number >= least);
        has("processor_ms", 1500) && has("memory_mib_s", 5 * 64)
    };
    while !wanted(&used) {
        for one in yard.signalbox.feed.take_used() {
            assert_eq!(one.total.tenant, "shop");
            assert_eq!(one.total.resource, "function/f");
            used.insert(one.total.measure, one.total.number);
        }
        assert!(began.elapsed() < Duration::from_secs(40), "{used:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    // What was read twice counts once.
    assert_eq!(used["processor_ms"], 1500);
    // It may have run a little before it answered.
    let most = (began.elapsed().as_secs() + 2) * 64;
    assert!(used["memory_mib_s"] <= most, "{used:?}, at most {most}");
}

#[test]
fn what_is_removed_is_no_longer_served() {
    let mut yard = Yard::new(&[]);
    yard.set("f", spec(&yard.registry.function()));
    yard.settled();
    assert_eq!(yard.call(F).status, 200);
    yard.remove("f");
    yard.settled();
    assert_eq!(yard.call(F).status, 404);
}

#[test]
fn a_registry_that_never_answers_holds_up_no_other() {
    // Takes connections and says nothing.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_address = silent.local_addr().unwrap().to_string();
    let mut yard = Yard::new(&[&silent_address]);
    let digest = format!("sha256:{}", "a".repeat(64));
    let stuck = format!("{silent_address}/shop/f@{digest}");
    yard.set("stuck", spec(&stuck));
    yard.set("f", spec(&yard.registry.function()));
    within(Duration::from_secs(20), "the other is served", || {
        yard.call(F).status == 200
    });
    // The report follows.
    within(Duration::from_secs(20), "only one is worked on", || {
        yard.signalbox.feed.seen().working.len() == 1
    });
    let seen = yard.signalbox.feed.seen();
    assert_eq!(seen.working[0].reason, "fetching its code");
    assert_eq!(seen.refused, []);
}

#[test]
fn what_a_tenant_may_not_ask_for_is_refused() {
    let mut yard = Yard::new(&[]);
    let code = yard.registry.function();
    yard.set("f", spec(&code));
    yard.settled();
    let with = |field: &str, value: Value| {
        let mut all = spec(&code);
        all[field] = value;
        all
    };
    let own = "only variables that start with TENANT_SHOP__";
    let file = function().display().to_string();
    for (bad, reason) in [
        (with("env", json!({"A": "${HOME}"})), own),
        (with("env", json!({"A": "${TENANT_BANK__KEY}"})), own),
        (with("env", json!({"A": "${file:/etc/hosts}"})), own),
        (with("env", json!({"A": "${TENANT_SHOP__X} ${HOME}"})), own),
        (
            with("allow_http", json!(["https://${TENANT_SHOP__GREETING}"])),
            "only be used in env",
        ),
        // A path would be read from the machine of roundhouse.
        (spec(&file), "only code of a registry"),
        (with("memory", json!("1GiB")), "server.max_memory"),
        (with("cod", json!("x")), "unknown field"),
    ] {
        yard.set("f", bad.clone());
        let refused = yard.settled();
        assert!(
            refused.len() == 1 && refused[0].contains(reason),
            "{bad}: {refused:?}"
        );
        // The one from before still runs.
        assert_eq!(yard.call(F).status, 200, "{bad}");
    }
}

#[test]
fn the_file_cannot_have_functions_as_well() {
    let key = Key::open(&TempDir::new().unwrap().path().join("key")).unwrap();
    let key = key.public();
    let signalbox = format!("signalbox: {{ url: 'http://localhost:8050', public_key: '{key}' }}\n");
    let rules = format!("stationmaster: {{ url: 'http://localhost:8060', public_key: '{key}' }}\n");
    let refused = |yaml: &str, reason: &str| {
        let output = finish("check", yaml);
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success() && said.contains(reason), "{said}");
    };
    refused(&signalbox, "needs the `stationmaster` section");
    let all = format!("{signalbox}{rules}");
    refused(&format!("{all}functions: {{}}\n"), "come from signalbox");
    assert!(finish("check", &all).status.success());
}

/// The part that takes what signalbox says, without the connection and its waits.
#[test]
fn what_failed_is_tried_again_and_refused_until_it_works() {
    let runtime = Runtime::new().unwrap();
    let folder = TempDir::new().unwrap();
    let registry = Registry::new();
    let code = registry.function();
    let paths: Vec<String> = registry.answers.lock().unwrap().keys().cloned().collect();
    let taken = registry.answers.lock().unwrap().clone();
    registry.answers.lock().unwrap().clear();
    let key = Key::open(&folder.path().join("key")).unwrap();
    let key = key.public();
    let yaml = format!(
        "registries: {{ '{}': {{ plain_http: true }} }}\n\
         stationmaster: {{ url: 'http://localhost:8060', public_key: '{key}' }}\n\
         signalbox: {{ url: 'http://localhost:8050', public_key: '{key}' }}\n\
         server: {{ listen: '127.0.0.1:0' }}\n",
        registry.address
    );
    let config = load(&yaml, &|_| None).unwrap();
    runtime.block_on(async {
        let room = Room {
            calls: 1,
            memory: config.server.max_memory,
        };
        let wasm = Wasm::new(room, None, Arc::new(Fetcher::new(None, None).unwrap()), &[]).unwrap();
        let loaded = Loaded {
            config: config.server.clone(),
            functions: BTreeMap::new(),
        };
        let server = Server::bind(
            loaded,
            Tracer::off(),
            None,
            Arc::new(|| Ok(())),
            Arc::default(),
        )
        .await
        .unwrap();
        let state = server.state();
        let mut told = Told::new(
            config.signalbox.clone().unwrap(),
            &config.server,
            state.clone(),
            Arc::new(wasm),
            Arc::new(AtomicBool::new(false)),
        );
        let item = Item {
            id: Id {
                kind: "function".into(),
                name: named("f"),
            },
            revision: 1,
            spec: spec(&code),
        };
        let working = Ok(Progress::Working("fetching its code".into()));
        assert_eq!(told.set(&item).await, working);
        assert_eq!(told.ended().await, item.id);
        let problem = told.set(&item).await.unwrap_err();
        assert!(problem.contains("there is no such image"), "{problem}");
        // Tried again, and still refused meanwhile.
        assert_eq!(told.set(&item).await, Err(problem.clone()));
        assert_eq!(told.set(&item).await, Err(problem.clone()));
        assert_eq!(told.ended().await, item.id);
        assert_eq!(told.set(&item).await, Err(problem.clone()));
        assert!(state.loaded().functions.is_empty());

        assert!(!paths.is_empty());
        *registry.answers.lock().unwrap() = taken;
        assert_eq!(told.set(&item).await, Err(problem));
        assert_eq!(told.ended().await, item.id);
        assert_eq!(told.set(&item).await, Ok(Progress::Done));
        assert!(state.loaded().functions.contains_key("shop/f"));
        assert_eq!(told.remove(&item.id).await, Ok(Progress::Done));
        assert!(state.loaded().functions.is_empty());
    });
}
