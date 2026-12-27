//! roundhouse: runs functions, and answers HTTP requests with them.

use std::collections::BTreeMap;
use std::process::ExitCode;

use roundhouse::config::Config;
use roundhouse::runtime::wasm::Wasm;
use roundhouse::runtime::{Limits, Runtime, Spec};
use roundhouse::server::{Hosted, Server};

const USAGE: &str = "usage: roundhouse run <config.yaml> | roundhouse check <config.yaml> | roundhouse --version | roundhouse --help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["--version" | "-V"] => {
            println!("roundhouse {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["check", path] => check(path),
        ["run", path] => run(path),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

fn load(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    roundhouse::config::load(&text, &|name| std::env::var(name).ok())
        .map_err(|problems| format!("{path}:\n{problems}"))
}

/// Loads every function, keeping what is compiled only if `keep` is set.
async fn prepare(config: &Config, keep: bool) -> Result<BTreeMap<String, Hosted>, String> {
    let memory = config.functions.values().map(|f| f.memory).max();
    let storage = keep.then(|| config.storage.clone());
    let wasm = Wasm::new(config.server.max_concurrency, memory.unwrap_or(0), storage)?;
    let mut functions = BTreeMap::new();
    for (name, function) in &config.functions {
        let spec = Spec {
            name: name.clone(),
            source: function.source.clone(),
            env: function.env.clone(),
            allow_http: function.allow_http.clone(),
            limits: Limits {
                time: function.timeout,
                memory: function.memory,
                response: config.server.max_response_size,
            },
        };
        let prepared = wasm.prepare(&spec).await;
        let prepared = prepared.map_err(|problem| format!("function `{name}`: {problem}"))?;
        let hosted = Hosted::new(prepared, function.concurrency);
        functions.insert(name.clone(), hosted);
    }
    Ok(functions)
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Runtime::new().map_err(|error| error.to_string())
}

fn check(path: &str) -> Result<(), String> {
    let config = load(path)?;
    let count = runtime()?.block_on(prepare(&config, false))?.len();
    println!("ok: {count} function{}", if count == 1 { "" } else { "s" });
    Ok(())
}

fn run(path: &str) -> Result<(), String> {
    let config = load(path)?;
    runtime()?.block_on(async {
        let functions = prepare(&config, true).await?;
        let server = Server::bind(config.server, functions)
            .await
            .map_err(|error| format!("cannot listen: {error}"))?;
        let address = server.local_addr().map_err(|error| error.to_string())?;
        eprintln!("listening on {address}");
        server.run().await;
        Ok(())
    })
}
