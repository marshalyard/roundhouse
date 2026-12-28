//! Fetching the code of functions from a registry.

mod common;

use std::net::TcpListener;
use std::path::Path;

use std::time::{Duration, Instant, SystemTime};

use roundhouse::kept::sha256;
use serde_json::json;
use telegraph::guard::component as named;
use telegraph::identity::{Key, Signer, Signers, SHORT};
use tempfile::TempDir;

use common::*;

const WASM: &str = "application/wasm";
const DONE: &str = "reloaded the config";
const REFUSED: &str = "reload refused";

trait Refuses {
    fn refuses(&self, component: &str, reason: &str);
}

impl Refuses for Registry {
    /// What `check` says about a function that cannot be fetched.
    #[track_caller]
    fn refuses(&self, component: &str, reason: &str) {
        let folder = TempDir::new().unwrap();
        let output = finish("check", &self.config(folder.path(), component, ""));
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{reason}");
        assert!(
            text.contains("function `f`") && text.contains(reason),
            "{text}"
        );
    }
}

#[test]
fn code_is_fetched_once_and_kept() {
    let registry = Registry::new();
    let folder = TempDir::new().unwrap();
    let yaml = registry.config(folder.path(), &registry.function(), "");
    let roundhouse = Roundhouse::run(&yaml);
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    let paths = registry.paths();
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths[0].starts_with("/v2/shop/f/manifests/sha256:"));
    assert!(paths[1].starts_with("/v2/shop/f/blobs/sha256:"));
    // Nobody was named who may get a token.
    let requests = registry.requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.token.is_none()));
    drop(requests);

    roundhouse.reload(&yaml, DONE);
    drop(roundhouse);
    registry.answers.lock().unwrap().clear();
    let roundhouse = Roundhouse::run(&yaml);
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    assert_eq!(registry.paths().len(), 2);
}

#[test]
fn check_fetches_and_keeps_nothing() {
    let registry = Registry::new();
    let folder = TempDir::new().unwrap();
    let storage = folder.path().join("storage");
    let yaml = registry.config(&storage, &registry.function(), "");
    let output = finish("check", &yaml);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(registry.paths().len(), 2);
    assert!(!storage.exists());
}

#[test]
fn damaged_code_is_fetched_again() {
    let registry = Registry::new();
    let folder = TempDir::new().unwrap();
    let yaml = registry.config(folder.path(), &registry.function(), "");
    drop(Roundhouse::run(&yaml));
    let mut files = 0;
    for file in std::fs::read_dir(folder.path().join("code")).unwrap() {
        std::fs::write(file.unwrap().path(), "{}").unwrap();
        files += 1;
    }
    assert_eq!(files, 2);
    let roundhouse = Roundhouse::run(&yaml);
    assert!(roundhouse.says("is damaged"));
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    assert_eq!(registry.paths().len(), 4);
}

#[test]
fn code_that_is_not_used_is_removed() {
    let registry = Registry::new();
    let folder = TempDir::new().unwrap();
    let yaml = registry.config(folder.path(), &registry.function(), "");
    drop(Roundhouse::run(&yaml));
    let code = folder.path().join("code");
    std::fs::write(code.join(format!("{}.shop", "4".repeat(64))), "old").unwrap();
    let names = || {
        let files = std::fs::read_dir(&code).unwrap();
        files.map(|file| file.unwrap().path()).collect::<Vec<_>>()
    };
    assert_eq!(names().len(), 3);
    for path in names() {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60))
            .unwrap();
    }
    let _roundhouse = Roundhouse::run(&yaml);
    eventually("the old one is removed", || names().len() == 2);
    assert_eq!(registry.paths().len(), 2, "code in use was removed");
}

#[test]
fn only_what_the_digests_say_is_run() {
    let registry = Registry::new();
    let other = "something else than its digest says";
    let code = std::fs::read(function()).unwrap();

    let digest = format!("sha256:{}", "0".repeat(64));
    let image = json!({"layers": []}).to_string();
    let path = format!("/v2/shop/f/manifests/{digest}");
    registry.set(&path, vec![ok(image.as_bytes())]);
    registry.refuses(&registry.reference(&digest), other);

    let image = registry.image(WASM, &code, code.len());
    let mut changed = code.clone();
    *changed.last_mut().unwrap() ^= 1;
    let path = format!("/v2/shop/f/blobs/sha256:{}", sha256(&code));
    registry.set(&path, vec![ok(&changed)]);
    registry.refuses(&image, other);
}

#[test]
fn an_image_must_have_one_component_of_a_fair_size() {
    let registry = Registry::new();
    let one = "not an image with one WebAssembly component";
    let tar = "application/vnd.oci.image.layer.v1.tar+gzip";
    registry.refuses(&registry.image(tar, b"code", 4), one);
    for image in [
        json!({"manifests": [{"digest": "sha256:1"}]}),
        json!({"layers": [{"mediaType": WASM, "digest": "a", "size": 1},
                          {"mediaType": WASM, "digest": "b", "size": 1}]}),
    ] {
        let digest = registry.put("manifests", image.to_string().as_bytes());
        registry.refuses(&registry.reference(&digest), one);
    }
    let digest = registry.put("manifests", b"hello");
    registry.refuses(&registry.reference(&digest), "not an image: ");

    let before = registry.paths().len();
    let large = registry.image(WASM, b"large", (64 << 20) + 1);
    registry.refuses(&large, "at most 67108864 are allowed");
    assert_eq!(registry.paths().len(), before + 1, "the code was asked for");

    let longer = "more than 3 bytes arrived";
    registry.refuses(&registry.image(WASM, b"code", 3), longer);
    let shorter = "another size than its image says";
    registry.refuses(&registry.image(WASM, b"code", 5), shorter);
    let digest = registry.put("manifests", &vec![b' '; (4 << 20) + 1]);
    registry.refuses(&registry.reference(&digest), "more than 4194304 bytes");
}

#[test]
fn a_refusal_is_explained() {
    let registry = Registry::new();
    let digest = format!("sha256:{}", "1".repeat(64));
    let reference = registry.reference(&digest);
    let missing = "the registry answered 404: there is no such image";
    registry.refuses(&reference, missing);
    let path = format!("/v2/shop/f/manifests/{digest}");
    registry.set(&path, vec![error(401, "who are you?")]);
    registry.refuses(&reference, "401: who are you? (`sign_for` is not set");

    let elsewhere = Registry::new();
    let mut moved = error(307, "");
    moved.headers = format!("location: http://{}/\r\n", elsewhere.address);
    registry.set(&path, vec![moved]);
    registry.refuses(&reference, "redirects are not followed");
    assert!(elsewhere.paths().is_empty());
}

#[test]
fn a_registry_that_is_busy_is_asked_again() {
    let registry = Registry::new();
    let folder = TempDir::new().unwrap();
    let component = registry.function();
    let digest = component.split('@').nth(1).unwrap();
    let path = format!("/v2/shop/f/manifests/{digest}");
    let good = registry.answer(&path);
    registry.set(&path, vec![error(503, "busy"), error(429, "slowly"), good]);
    let roundhouse = Roundhouse::run(&registry.config(folder.path(), &component, ""));
    assert!(roundhouse.says("503: busy; trying again"));
    assert!(roundhouse.says("429: slowly; trying again"));
    assert_eq!(roundhouse.get("/functions/f").status, 200);
}

#[test]
fn a_function_that_cannot_be_fetched_changes_nothing() {
    let registry = Registry::new();
    let folder = TempDir::new().unwrap();
    let component = registry.function();
    let yaml = registry.config(folder.path(), &component, "");
    let roundhouse = Roundhouse::run(&yaml);
    let missing = registry.reference(&format!("sha256:{}", "2".repeat(64)));
    let bad = registry.config(folder.path(), &missing, "");
    roundhouse.reload(&bad, REFUSED);
    eventually("the reason", || roundhouse.says("answered 404"));
    assert_eq!(roundhouse.get("/functions/f").status, 200);
}

#[test]
fn stopping_does_not_wait_for_a_registry() {
    // It accepts connections and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap();
    let folder = TempDir::new().unwrap();
    let component = format!("{address}/shop/f@sha256:{}", "3".repeat(64));
    let yaml = config(folder.path(), "", "", Path::new(&component))
        + &format!("registries: {{ '{address}': {{ plain_http: true }} }}\n");
    let (mut command, _dir) = command("run", &yaml);
    let mut child = command.spawn().unwrap();
    let _connection = silent.accept().unwrap();
    let start = Instant::now();
    let id = child.id().to_string();
    let kill = std::process::Command::new("kill").arg(id).status();
    assert!(kill.unwrap().success());
    // It ended by itself, not by the signal.
    assert!(child.wait().unwrap().success());

    let good = config(folder.path(), "", "", function());
    let mut roundhouse = Roundhouse::run(&good);
    std::fs::write(roundhouse.config_path(), &yaml).unwrap();
    roundhouse.signal("-HUP");
    let _connection = silent.accept().unwrap();
    assert_eq!(roundhouse.get("/functions/f").status, 200);
    roundhouse.signal("-TERM");
    assert!(roundhouse.child.wait().unwrap().success());
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn each_function_asks_in_its_own_name() {
    let registry = Registry::new();
    let folder = TempDir::new().unwrap();
    let component = registry.function();
    let mut yaml = registry.config(folder.path(), &component, ", sign_for: goodshed");
    let function = format!("{{ runtime: wasm, component: '{component}' }}");
    // The same code, which another tenant must not get without asking.
    yaml += &format!(
        "tenants: {{ shop: {{ functions: {{ f: {function}, g: {function} }} }} }}\n\
         stationmaster: {{ url: 'http://127.0.0.1:1', public_key: '{}' }}\n",
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    );
    // Without a key there is nothing to sign with, and `check` makes none.
    let output = finish("check", &yaml);
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("no key to sign with"), "{text}");
    assert!(!folder.path().join("identity.key").exists());

    let roundhouse = Roundhouse::run(&yaml);
    let key = Key::open(&folder.path().join("identity.key")).unwrap();
    let signers = Signers::new([Signer {
        name: named("roundhouse").unwrap(),
        key: key.public().clone(),
        speaks_for: vec![("roundhouse".into(), "function".into())],
        longest: SHORT,
    }]);
    let callers = |from: usize| -> Vec<String> {
        let requests = registry.requests.lock().unwrap();
        let caller = |request: &Request| {
            let token = request.token.as_ref().unwrap();
            let caller = signers.check(token, &named("goodshed").unwrap());
            caller.unwrap().name.to_string()
        };
        requests[from..].iter().map(caller).collect()
    };
    // `g` uses what was fetched for `f` of the same tenant.
    let (own, shop) = (
        "roundhouse:default:function/f",
        "roundhouse:shop:function/f",
    );
    assert_eq!(callers(0), [own, own, shop, shop]);
    drop(roundhouse);

    let folder_of_check = folder.path().join("code");
    std::fs::remove_dir_all(&folder_of_check).unwrap();
    assert!(finish("check", &yaml).status.success());
    assert_eq!(callers(4)[..2], [own, own]);
    assert!(!folder_of_check.exists());
}
