//! Who may call a function when stationmaster is asked, and tenants.

mod common;

use serde_json::{json, Value};
use telegraph::guard::component;
use telegraph::identity::{Identity, SHORT};
use telegraph::testing::{signs, Stationmaster, TIMES};
use tempfile::TempDir;
use tokio::runtime::Runtime;

use common::*;

const CI: &str = "stationmaster:shop:account/ci";

/// A roundhouse with a function `f` in the default tenant, and `f` and `g` in `shop`.
struct Station {
    roundhouse: Roundhouse,
    stationmaster: Stationmaster,
    runtime: Runtime,
    yaml: String,
    _folder: TempDir,
}

impl Station {
    fn new(server: &str) -> Self {
        Self::with(server, "")
    }

    /// `more` is further sections of the config.
    fn with(server: &str, more: &str) -> Self {
        let runtime = Runtime::new().unwrap();
        let folder = TempDir::new().unwrap();
        let storage = folder.path().join("storage");
        // Its times do not matter: roundhouse has its own.
        let stationmaster = Stationmaster::new("roundhouse", &storage, folder.path(), TIMES);
        let stationmaster = runtime.block_on(stationmaster);
        let mut yaml = config(&storage, server, "", function());
        let f = format!("{{ runtime: wasm, component: '{}' }}", function().display());
        yaml.push_str(&format!(
            "tenants: {{ shop: {{ functions: {{ f: {f}, g: {f} }} }} }}\n\
             stationmaster: {{ url: 'http://{}', public_key: '{}' }}\n",
            stationmaster.address,
            stationmaster.identity.key.public(),
        ));
        yaml.push_str(more);
        Self {
            roundhouse: Roundhouse::run(&yaml),
            stationmaster,
            runtime,
            yaml,
            _folder: folder,
        }
    }

    /// `ci` may do this in `shop`.
    fn allow(&mut self, conditions: Value) {
        let policy = json!({"policy": {"applies_to": "holders", "statements": [
            {"effect": "allow", "actions": ["roundhouse:CallFunction"],
             "resources": ["roundhouse:shop:function/f"], "conditions": conditions}]}});
        let policy = serde_json::from_value(policy).unwrap();
        self.stationmaster
            .set("stationmaster:shop:policy/call", &policy);
        let ci = self.stationmaster.identity(CI);
        let mut ci = signs(&ci, &[]);
        ci.holds = vec!["stationmaster:shop:policy/call".parse().unwrap()];
        self.stationmaster.set(CI, &ci);
        self.settled();
    }

    fn settled(&self) {
        self.runtime.block_on(self.stationmaster.settled());
    }

    fn call(&self, path: &str, headers: &str) -> Reply {
        self.roundhouse.send(&post(path, headers, ""))
    }
}

fn token(who: &Identity, subject: &str) -> String {
    let to = component("roundhouse").unwrap();
    let token = who.token(&subject.parse().unwrap(), &[&to], SHORT);
    format!("Marshalyard-Token: {token}\r\n")
}

#[test]
fn lines_for_logbook_are_signed_as_roundhouse() {
    let logbook = api(DONE);
    let more = format!("logbook: {{ url: 'http://{}' }}\n", logbook.address);
    let mut station = Station::with("", &more);
    let ci = station.stationmaster.identity(CI);
    let ci = token(&ci, CI);
    station.allow(json!({}));
    let path = "/tenants/shop/functions/f/print";
    assert_eq!(station.call(path, &ci).status, 200);
    eventually("lines at logbook", || {
        !logbook.received.lock().unwrap().is_empty()
    });
    let request = logbook.received.lock().unwrap()[0].to_lowercase();
    assert!(request.contains("marshalyard-token: "), "{request}");
}

#[test]
fn only_those_whom_a_policy_lets_may_call() {
    let mut station = Station::new("");
    let ci = station.stationmaster.identity(CI);
    let ci = token(&ci, CI);
    station.allow(json!({}));
    let reply = station.call("/tenants/shop/functions/f/orders?a=b", &ci);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let seen = reply.json();
    assert_eq!(
        (&seen["path"], &seen["query"]),
        (&json!("/orders"), &json!("a=b"))
    );
    // The function could act for the caller if it saw the token.
    assert!(
        !reply.body.to_lowercase().contains("marshalyard"),
        "{}",
        reply.body
    );
    let bearer = ci.replace("Marshalyard-Token: ", "Authorization: Bearer ");
    let both = format!("{ci}{bearer}");
    let reply = station.call("/tenants/shop/functions/f", &both);
    assert!(
        reply.status == 200 && !reply.body.contains("Bearer"),
        "{}",
        reply.body
    );

    // Whether there is such a function is not said either.
    for path in [
        "/tenants/shop/functions/g",
        "/tenants/shop/functions/none",
        "/functions/f",
        "/tenants/default/functions/f",
        "/tenants/none/functions/f",
        "/tenants//functions/f",
    ] {
        assert_eq!(station.call(path, &ci).status, 403, "{path}");
    }
    assert_eq!(station.call("/tenants/shop/functions/f", "").status, 401);
    // `Authorization` is the function's.
    assert_eq!(
        station.call("/tenants/shop/functions/f", &bearer).status,
        401
    );
    let old = "Roundhouse-Token: guess\r\n";
    assert_eq!(station.call("/tenants/shop/functions/f", old).status, 401);
    for path in ["/tenants/shop", "/tenants/shop/f", "/tenants", "/functions"] {
        assert_eq!(station.call(path, &ci).status, 404, "{path}");
    }

    let metrics = station.roundhouse.metrics();
    for line in [
        "roundhouse_calls_total{tenant=\"shop\",function=\"f\",result=\"ok\"} 2\n",
        "roundhouse_calls_total{tenant=\"default\",function=\"f\",result=\"ok\"} 0\n",
        "roundhouse_access_checks_total{result=\"allowed\"} 2\n",
        "roundhouse_access_checks_total{result=\"denied\"} 6\n",
        "roundhouse_stationmaster_connected 1\n",
    ] {
        assert!(metrics.contains(line), "{line} is not in {metrics}");
    }
    assert!(station
        .roundhouse
        .says("may not roundhouse:CallFunction on roundhouse:shop:function/g: no policy"));
    assert!(station
        .roundhouse
        .says("stationmaster::component/roundhouse has the public key"));
}

#[test]
fn pointsman_delivers_without_a_policy() {
    let mut station = Station::new("");
    let pointsman = station
        .stationmaster
        .identity("stationmaster::component/pointsman");
    let entry = signs(&pointsman, &[("pointsman", "destination")]);
    station
        .stationmaster
        .set("stationmaster::component/pointsman", &entry);
    station.settled();
    let as_shop = token(&pointsman, "pointsman:shop:destination/d");
    assert_eq!(
        station.call("/tenants/shop/functions/g", &as_shop).status,
        200
    );
    let reply = station.call("/functions/f", &as_shop);
    assert_eq!((reply.status, reply.refused()), (403, Some("forbidden")));
    let as_default = token(&pointsman, "pointsman:default:destination/d");
    assert_eq!(station.call("/functions/f", &as_default).status, 200);
    assert_eq!(
        station
            .call("/tenants/default/functions/f", &as_default)
            .status,
        200
    );
}

#[test]
fn conditions_see_the_event_as_the_function_does() {
    let mut station = Station::new("");
    let ci = station.stationmaster.identity(CI);
    let ci = token(&ci, CI);
    station.allow(
        json!({"event.source": ["/shop/*"], "event.type": ["order made"], "http.method": ["POST"]}),
    );
    let call = |headers: &str| {
        station
            .call("/tenants/shop/functions/f", &format!("{ci}{headers}"))
            .status
    };
    assert_eq!(
        call("ce-source: /shop/web\r\nce-type: order%20made\r\n"),
        200
    );
    for headers in [
        "",
        "ce-source: /shop/web\r\n",
        "ce-source: /bank\r\nce-type: order%20made\r\n",
        // One is allowed and one is not, so it is not certain which the function would use.
        "ce-source: /shop/web\r\nce-source: /bank\r\nce-type: order%20made\r\n",
        "ce-source: /shop/web\r\nce-type: order%2\r\n",
        "ce-source: /shop/web\r\nce-type: order%2520made\r\n",
        "ce-source: /shop/web\r\nce-type: \"order made\"\r\n",
        "ce-source: /shop/web\r\nce-type: order%FFmade\r\n",
        "ce-source: /shop/web\r\nce-type: order%+0made\r\n",
    ] {
        assert_eq!(call(headers), 403, "{headers}");
    }
    let get = format!("GET /tenants/shop/functions/f HTTP/1.1\r\nhost: x\r\nconnection: close\r\n{ci}ce-source: /shop/web\r\nce-type: order%20made\r\n\r\n");
    assert_eq!(station.roundhouse.send(&get).status, 403);
}

#[test]
fn the_old_token_works_until_it_is_removed() {
    let mut station = Station::new(", auth: { token: old }");
    let old = "Roundhouse-Token: old\r\n";
    let reply = station.call("/functions/f", old);
    assert!(
        reply.status == 200 && !reply.body.contains("old"),
        "{}",
        reply.body
    );
    station.allow(json!({}));
    let ci = station.stationmaster.identity(CI);
    // The new one is removed also when the old one is used.
    let both = format!("{old}{}", token(&ci, CI));
    let reply = station.call("/functions/f", &both);
    assert!(reply.status == 200 && !reply.body.to_lowercase().contains("marshalyard"));
    assert_eq!(
        station
            .call("/tenants/shop/functions/f", &token(&ci, CI))
            .status,
        200
    );
    assert_eq!(
        station
            .call("/functions/f", "Roundhouse-Token: ole\r\n")
            .status,
        401
    );
    let metrics = station.roundhouse.metrics();
    assert!(
        metrics.contains("roundhouse_old_token_requests_total 2\n"),
        "{metrics}"
    );
    assert!(station
        .roundhouse
        .says("the single token still lets anyone in"));
}

#[test]
fn it_goes_on_without_stationmaster() {
    let mut station = Station::new("");
    station.allow(json!({}));
    let ci = token(&station.stationmaster.identity(CI), CI);
    let changed = station.yaml.replace("public_key: '", "public_key: 'ff");
    station.roundhouse.reload(&changed, "reload refused");
    let other = station.yaml.replace("http://127", "http://localhost:1/127");
    station
        .roundhouse
        .reload(&other, "stationmaster: a change needs a restart");
    drop(station.stationmaster);
    let start = std::time::Instant::now();
    assert_eq!(
        station
            .roundhouse
            .send(&post("/tenants/shop/functions/f", &ci, ""))
            .status,
        200
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    // From its copy, after a restart.
    drop(station.roundhouse);
    let again = Roundhouse::run(&station.yaml);
    assert_eq!(
        again
            .send(&post("/tenants/shop/functions/f", &ci, ""))
            .status,
        200
    );
    assert_eq!(
        again
            .send(&post("/tenants/shop/functions/g", &ci, ""))
            .status,
        403
    );
}

#[test]
fn a_function_of_a_tenant_is_served_without_stationmaster_too() {
    let mut yaml = config(shared_storage(), "", "", function());
    let f = function().display();
    yaml.push_str(&format!(
        "tenants: {{ shop: {{ functions: {{ g: {{ runtime: wasm, component: '{f}' }} }} }} }}\n"
    ));
    let roundhouse = Roundhouse::run(&yaml);
    assert_eq!(roundhouse.get("/tenants/shop/functions/g").status, 200);
    assert_eq!(roundhouse.get("/functions/g").status, 404);
    assert_eq!(roundhouse.get("/tenants/shop/functions/f").status, 404);
    assert_eq!(roundhouse.get("/tenants/default/functions/f").status, 200);
    // A token is not for the function, whoever checks it.
    let sent = "Marshalyard-Token: secret\r\n";
    let reply = roundhouse.send(&post("/functions/f", sent, ""));
    assert!(
        reply.status == 200 && !reply.body.contains("secret"),
        "{}",
        reply.body
    );
}

#[test]
fn before_it_has_heard_of_anyone_callers_should_try_again() {
    let folder = TempDir::new().unwrap();
    let mut yaml = config(folder.path(), "", "", function());
    let key = "ab".repeat(32);
    yaml.push_str(&format!(
        "stationmaster: {{ url: 'http://127.0.0.1:1', public_key: {key} }}\n"
    ));
    let roundhouse = Roundhouse::run(&yaml);
    // pointsman takes a 401 or a 403 for final, and would not try again.
    let reply = roundhouse.get("/functions/f");
    assert_eq!(
        (reply.status, reply.refused()),
        (503, Some("no-permissions"))
    );
    assert_eq!(roundhouse.get("/readyz").status, 200);
    assert!(roundhouse
        .metrics()
        .contains("roundhouse_stationmaster_connected 0\n"));
}
