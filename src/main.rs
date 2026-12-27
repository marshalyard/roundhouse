//! roundhouse: runs functions, and answers HTTP requests with them.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::oneshot;

use roundhouse::config::Config;
use roundhouse::runtime::wasm::Wasm;
use roundhouse::runtime::{Limits, Runtime, Spec};
use roundhouse::server::{Hosted, Loaded, Server, State};
use roundhouse::trace::Tracer;

const USAGE: &str = "usage: roundhouse run <config.yaml> | roundhouse check <config.yaml> | roundhouse --version | roundhouse --help";

/// How long stopping may take before calls that still run are cut off.
const GRACE: Duration = Duration::from_secs(25);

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
async fn prepare(config: &Config, keep: bool) -> Result<Loaded, String> {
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
        let started = Instant::now();
        let prepared = wasm.prepare(&spec).await;
        let prepared = prepared.map_err(|problem| format!("function `{name}`: {problem}"))?;
        let hosted = Hosted::new(prepared, function.concurrency, started.elapsed());
        functions.insert(name.clone(), hosted);
    }
    Ok(Loaded {
        config: config.server.clone(),
        functions,
    })
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Runtime::new().map_err(|error| error.to_string())
}

fn check(path: &str) -> Result<(), String> {
    let config = load(path)?;
    let loaded = runtime()?.block_on(prepare(&config, false))?;
    let count = loaded.functions.len();
    println!("ok: {count} function{}", if count == 1 { "" } else { "s" });
    Ok(())
}

fn run(path: &str) -> Result<(), String> {
    let config = load(path)?;
    let runtime = runtime()?;
    let result = runtime.block_on(serve(path, config));
    // Does not wait for what cannot be stopped, such as looking up a host.
    runtime.shutdown_background();
    result
}

async fn serve(path: &str, config: Config) -> Result<(), String> {
    let loaded = prepare(&config, true).await?;
    let tracer = config
        .tracing
        .as_ref()
        .map_or_else(Tracer::off, Tracer::start);
    let server = Server::bind(loaded, tracer.clone())
        .await
        .map_err(|error| format!("cannot listen: {error}"))?;
    // Installed before saying we are listening; until then a signal ends the process.
    let install = |kind| signal(kind).map_err(|error| error.to_string());
    let mut hang_up = install(SignalKind::hangup())?;
    let mut end = End {
        terminate: install(SignalKind::terminate())?,
        interrupt: install(SignalKind::interrupt())?,
    };
    let address = server.local_addr().map_err(|error| error.to_string())?;
    eprintln!("listening on {address}");

    let state = server.state();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    loop {
        tokio::select! {
            Some(()) = hang_up.recv() => {
                let outcome = reload(path, &config, &state).await;
                state.metrics.reloaded(outcome.is_ok());
                match outcome {
                    Ok(()) => eprintln!("reloaded the config"),
                    Err(problem) => {
                        eprintln!("reload refused, keeping the old config:\n{problem}");
                    }
                }
            }
            () = end.asked() => break,
        }
    }
    eprintln!("stopping");
    let _ = stop.send(());
    let finish = async {
        let _ = server.await;
        // After the last spans have ended.
        tracer.flush().await;
    };
    tokio::select! {
        () = finish => {}
        () = tokio::time::sleep(GRACE) => eprintln!("warning: some calls still run; cutting them off"),
        () = end.asked() => eprintln!("stopping at once"),
    }
    Ok(())
}

/// Loads everything again and serves it, or changes nothing. `first` is the config at the start.
async fn reload(path: &str, first: &Config, state: &State) -> Result<(), String> {
    let new = load(path)?;
    for (field, same) in [
        ("server.listen", new.server.listen == first.server.listen),
        ("storage.path", new.storage == first.storage),
        ("tracing", new.tracing == first.tracing),
    ] {
        if !same {
            return Err(format!("{field}: a change needs a restart"));
        }
    }
    state.replace(prepare(&new, true).await?);
    Ok(())
}

/// The signals that ask the process to stop.
struct End {
    terminate: Signal,
    interrupt: Signal,
}

impl End {
    async fn asked(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}
