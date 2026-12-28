//! Fetches code from the real goodshed, with the real stationmaster. Run with the paths of their
//! binaries:
//!
//! ```sh
//! GOODSHED=../goodshed/target/debug/goodshed \
//!   STATIONMASTER=../stationmaster/target/debug/stationmaster \
//!   cargo test --test goodshed -- --ignored
//! ```

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use roundhouse::kept::sha256;
use serde_json::json;
use tempfile::TempDir;

use common::*;

/// Until its key is registered, goodshed waits longer and longer before it connects again.
const CONNECT: Duration = Duration::from_secs(60);

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs another component and gives its address, and the key that it prints.
fn start(name: &str, folder: &Path, yaml: &str) -> (Running, String, String) {
    let config = folder.join(format!("{}.yaml", name.to_lowercase()));
    std::fs::write(&config, yaml).unwrap();
    let mut command = Command::new(binary(name));
    command.arg("run").arg(config).stderr(Stdio::piped());
    let mut child = Running(command.spawn().unwrap());
    let mut lines = BufReader::new(child.0.stderr.take().unwrap()).lines();
    let (mut address, mut key) = (None, None);
    while address.is_none() || key.is_none() {
        let line = lines.next().expect("more lines").unwrap();
        if let Some((_, rest)) = line.split_once("listening on ") {
            address = rest.split_whitespace().next().map(str::to_string);
        } else if line.contains("public key") {
            key = line.split_whitespace().last().map(str::to_string);
        }
    }
    std::thread::spawn(move || lines.for_each(drop));
    (child, address.unwrap(), key.unwrap())
}

fn binary(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is the path of its binary"))
}

#[track_caller]
fn output(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[test]
#[ignore = "needs the binaries of goodshed and stationmaster"]
fn a_function_is_fetched_only_by_its_own_tenant() {
    // Building it can take a while, so before anything waits.
    let code = std::fs::read(function()).unwrap();
    let dir = TempDir::new().unwrap();
    let folder = dir.path();
    let stationmaster = || {
        let mut command = Command::new(binary("STATIONMASTER"));
        command.current_dir(folder);
        command
    };
    let common = |storage: &str| {
        let storage = folder.join(storage);
        let storage = storage.display();
        format!("server: {{ listen: '127.0.0.1:0' }}\nstorage: {{ path: '{storage}' }}\n")
    };
    let ops = output(stationmaster().args(["key", "ops.key"]));
    let dev = output(stationmaster().args(["key", "dev.key"]));
    let config = folder.join("stationmaster.yaml");
    std::fs::write(&config, common("rules")).unwrap();
    output(stationmaster().args(["operator", "add", "stationmaster.yaml", "ops", &ops]));
    let (_rules, rules, key) = start("STATIONMASTER", folder, &common("rules"));
    let connect = format!("stationmaster: {{ url: 'http://{rules}', public_key: '{key}' }}\n");
    let (_shed, shed, shed_key) = start("GOODSHED", folder, &(common("shed") + &connect));

    let layer = json!({"mediaType": "application/wasm", "size": code.len(),
                       "digest": format!("sha256:{}", sha256(&code))});
    let empty = json!({"mediaType": "application/vnd.oci.empty.v1+json", "size": 2,
                       "digest": format!("sha256:{}", sha256(b"{}"))});
    let image_type = "application/vnd.oci.image.manifest.v1+json";
    let image = json!({"schemaVersion": 2, "mediaType": image_type,
                       "artifactType": "application/wasm", "config": empty, "layers": [layer]});
    let image = image.to_string();
    let digest = format!("sha256:{}", sha256(image.as_bytes()));
    let yaml = |tenant: &str| {
        let component = format!("{shed}/shop/f@{digest}");
        common("functions")
            + &connect
            + &format!("registries: {{ '{shed}': {{ plain_http: true, sign_for: goodshed }} }}\n")
            + &format!("tenants: {{ {tenant}: {{ functions: {{ f: {{ runtime: wasm, component: '{component}' }} }} }} }}\n")
    };

    let things = format!(
        "{{ kind: Component, name: goodshed, component: goodshed, key: '{shed_key}' }}\n---\n\
         {{ kind: Tenant, name: shop }}\n---\n{{ kind: Tenant, name: billing }}\n---\n\
         {{ kind: Account, name: dev, tenant: shop, key: '{dev}', policies: [developer] }}\n"
    );
    std::fs::write(folder.join("things.yaml"), things).unwrap();
    let url = format!("http://{rules}");
    let as_account = |account: &str, key: &str, args: &[&str]| {
        let mut command = stationmaster();
        command.env("STATIONMASTER_URL", &url);
        command.env("STATIONMASTER_ACCOUNT", account);
        command.env("STATIONMASTER_KEY", key).args(args);
        output(&mut command)
    };
    let apply = ["apply", "-f", "things.yaml"];
    as_account("stationmaster::account/ops", "ops.key", &apply);
    let dev = "stationmaster:shop:account/dev";
    let token = as_account(dev, "dev.key", &["token", "--for", "goodshed"]);

    let curl = |args: &[&str], path: &str| {
        let mut command = Command::new("curl");
        command.args(["-s", "-o", "/dev/null", "-w", "%{http_code}", "-u"]);
        command.arg(format!("token:{token}")).args(args);
        output(command.arg(format!("http://{shed}/v2/{path}")))
    };
    within(CONNECT, "goodshed knows the developer", || {
        curl(&[], "") == "200"
    });
    let wasm = format!("@{}", function().display());
    for body in [wasm.as_str(), "{}"] {
        let bytes = if body == "{}" { b"{}" } else { &code[..] };
        let upload = format!("shop/f/blobs/uploads/?digest=sha256:{}", sha256(bytes));
        assert_eq!(curl(&["--data-binary", body], &upload), "201");
    }
    let content_type = format!("content-type: {image_type}");
    let put = ["-X", "PUT", "-H", &content_type, "--data-binary", &image];
    assert_eq!(curl(&put, &format!("shop/f/manifests/{digest}")), "201");

    // The first start says which key to register.
    let first = finish("run", &yaml("shop"));
    let said = String::from_utf8(first.stderr).unwrap();
    assert!(said.contains("the registry answered 401"), "{said}");
    assert!(
        said.contains("is the key of this roundhouse registered"),
        "{said}"
    );
    let line = said
        .lines()
        .find(|line| line.contains("has the public key"));
    let own_key = line.unwrap().split_whitespace().last().unwrap();

    let own =
        format!("{{ kind: Component, name: roundhouse, component: roundhouse, key: '{own_key}' }}");
    std::fs::write(folder.join("things.yaml"), own).unwrap();
    as_account("stationmaster::account/ops", "ops.key", &apply);
    within(CONNECT, "goodshed knows roundhouse", || {
        finish("check", &yaml("shop")).status.success()
    });
    let roundhouse = Roundhouse::run(&yaml("shop"));
    // It was found, and nobody may call it without a policy.
    let path = "/tenants/shop/functions/f";
    assert_eq!(roundhouse.get(path).status, 401);
    assert!(roundhouse
        .metrics()
        .contains("tenant=\"shop\",function=\"f\""));

    // What this roundhouse has for `shop` is no help to another tenant.
    roundhouse.reload(&yaml("billing"), "reload refused");
    eventually("the reason", || roundhouse.says("answered 403"));
}
