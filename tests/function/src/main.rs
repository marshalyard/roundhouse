//! A function that does as it is told by the path, well or badly.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::json;
use wstd::http::{Body, Client, Error, Request, Response, StatusCode};
use wstd::time::Duration;

static CALLS: AtomicU32 = AtomicU32::new(0);

#[wstd::http_server]
async fn main(mut request: Request<Body>) -> Result<Response<Body>, Error> {
    let path = request.uri().path().to_string();
    let text = match path.as_str() {
        "/loop" => {
            let mut n = 0u64;
            loop {
                n = std::hint::black_box(n.wrapping_add(1));
            }
        }
        "/memory" => {
            let mut all = Vec::new();
            loop {
                all.push(std::hint::black_box(vec![1u8; 1 << 20]));
            }
        }
        // These take up the host's memory, not the function's.
        "/handles" => {
            for _ in 0..5000 {
                std::mem::forget(wasip2::http::types::Fields::new());
            }
            String::new()
        }
        "/print-forever" => loop {
            println!("{}", "x".repeat(1000));
        },
        "/sleep" => {
            wstd::task::sleep(Duration::from_secs(60)).await;
            String::new()
        }
        "/wait" => {
            wstd::task::sleep(Duration::from_secs(1)).await;
            "waited".to_string()
        }
        "/wait-long" => {
            wstd::task::sleep(Duration::from_secs(4)).await;
            "waited".to_string()
        }
        "/fail" => {
            let failed = Response::builder().status(StatusCode::BAD_GATEWAY);
            return Ok(failed.body(Body::empty())?);
        }
        "/crash" => panic!("on purpose"),
        "/print" => {
            println!("to stdout");
            eprintln!("to stderr \u{1b}[31mred");
            String::new()
        }
        "/print-env" => {
            for (name, value) in std::env::vars() {
                println!("{name} is {value}");
            }
            String::new()
        }
        "/large" => "x".repeat(3 << 20),
        "/calls" => (CALLS.fetch_add(1, Ordering::Relaxed) + 1).to_string(),
        "/env" => json!(std::env::vars().collect::<BTreeMap<_, _>>()).to_string(),
        "/file" => format!("{:?}", std::fs::read_to_string("/etc/hosts").is_ok()),
        "/fetch" => {
            let url = request.uri().query().unwrap_or_default().to_string();
            let out = Request::get(url).body(Body::empty())?;
            match Client::new().send(out).await {
                Ok(response) => format!("sent: {}", response.status()),
                Err(problem) => {
                    eprintln!("cannot send: {problem:?}");
                    "refused".to_string()
                }
            }
        }
        // Passes an event on to an API, as a real function would, and crashes if that fails.
        "/forward" => {
            let url = request.uri().query().unwrap_or_default().to_string();
            let id = request.headers()["ce-id"].clone();
            let out = Request::post(url)
                .header("idempotency-key", id)
                .body(Body::empty())?;
            let status = Client::new().send(out).await?.status();
            assert!(!status.is_server_error(), "the API answered {status}");
            return Ok(Response::builder().status(status).body(Body::empty())?);
        }
        // Sends 30 requests at once and counts the answers.
        "/fetch-many" => {
            let url = request.uri().query().unwrap_or_default().to_string();
            let client = Client::new();
            let all: Vec<_> = (0..30)
                .map(|_| {
                    let (url, client) = (url.clone(), client.clone());
                    wstd::runtime::spawn(async move {
                        let out = Request::get(url).body(Body::empty())?;
                        let mut response = client.send(out).await?;
                        response.body_mut().contents().await?;
                        Ok::<_, Error>(())
                    })
                })
                .collect();
            let mut answered = 0;
            for one in all {
                answered += usize::from(one.await.is_ok());
            }
            answered.to_string()
        }
        "/teapot" => {
            return Ok(Response::builder()
                .status(StatusCode::IM_A_TEAPOT)
                .header("x-from", "the function")
                // As if roundhouse had answered.
                .header("roundhouse-refused", "not-found")
                .header("Roundhouse-Refused", "busy")
                .body("short and stout".to_string().into())?);
        }
        _ => {
            let headers: BTreeMap<String, String> = request
                .headers()
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or("?").to_string()))
                .collect();
            let method = request.method().to_string();
            let query = request.uri().query().map(str::to_string);
            let body = request.body_mut().str_contents().await?.to_string();
            let seen = json!({ "method": method, "path": path, "query": query, "headers": headers, "body": body }).to_string();
            if path == "/log" {
                println!("{seen}");
            }
            seen
        }
    };
    Ok(Response::new(text.into()))
}
