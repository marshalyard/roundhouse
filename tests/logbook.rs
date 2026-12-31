//! The lines that logbook receives.

mod common;

use serde_json::Value;

use common::*;

fn yaml(logbook: &str) -> String {
    let mut yaml = config(shared_storage(), "", "", function());
    yaml.push_str(&format!("logbook: {{ url: 'http://{logbook}' }}\n"));
    yaml
}

/// Stops roundhouse, which sends what is waiting.
fn stop(roundhouse: &mut Roundhouse) {
    roundhouse.signal("-TERM");
    assert_eq!(roundhouse.child.wait().unwrap().code(), Some(0));
}

/// Every record that logbook was sent, as its `about` and its text.
fn received(logbook: &Api) -> Vec<(String, String)> {
    let bodies = logbook.bodies.lock().unwrap();
    let mut all = Vec::new();
    for body in bodies.iter() {
        let batch: Value = serde_json::from_str(body).unwrap();
        for record in batch["resourceLogs"][0]["scopeLogs"][0]["logRecords"]
            .as_array()
            .unwrap()
        {
            let attributes = record["attributes"].as_array().unwrap();
            let about = attributes.iter().find(|a| a["key"] == "logbook.about");
            let text = |value: &Value| value.as_str().unwrap().to_string();
            all.push((
                text(&about.unwrap()["value"]["stringValue"]),
                text(&record["body"]["stringValue"]),
            ));
        }
    }
    all
}

#[test]
fn what_a_function_prints_goes_to_logbook() {
    let logbook = api(DONE);
    let mut roundhouse = Roundhouse::run(&yaml(&logbook.address));
    roundhouse.send(&post("/functions/f/print", "", ""));
    eventually("stdout", || roundhouse.logged("to stdout").is_some());
    stop(&mut roundhouse);
    let line = ("roundhouse:default:function/f".into(), "to stdout".into());
    let received = received(&logbook);
    assert!(received.contains(&line), "{received:?}");
    // What roundhouse says itself, too.
    let own = |(about, text): &(String, String)| {
        about == "stationmaster::component/roundhouse" && text.starts_with("listening on ")
    };
    assert!(received.iter().any(own), "{received:?}");
    let request = logbook.received.lock().unwrap()[0].to_lowercase();
    assert!(request.starts_with("post /v1/logs "), "{request}");
}

#[test]
fn a_logbook_that_is_down_costs_only_lines() {
    let mut roundhouse = Roundhouse::run(&yaml("127.0.0.1:1"));
    assert_eq!(roundhouse.get("/functions/f/print").status, 200);
    eventually("standard error", || {
        roundhouse.logged("to stdout").is_some()
    });
    stop(&mut roundhouse);
}

#[test]
fn an_address_that_is_none_is_refused() {
    let out = finish("check", &yaml("not an address"));
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("logbook.url"), "{said}");
}
