//! roundhouse: runs functions, and answers HTTP requests with them.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use telegraph::connection::Times;
use telegraph::guard::{component, Guard};
use telegraph::identity::{Identity, Key};
use telegraph::process;
use telegraph::trace::Tracer;
use tokio::sync::oneshot;

use roundhouse::config::Config;
use roundhouse::kept::make_dir;
use roundhouse::registry::Fetcher;
use roundhouse::runtime::wasm::Wasm;
use roundhouse::runtime::{Limits, Runtime, Spec};
use roundhouse::server::{Hosted, Loaded, Server, State};

const USAGE: &str = "usage: roundhouse run <config.yaml> | roundhouse check <config.yaml> | roundhouse --version | roundhouse --help";

/// How often compiled functions that are no longer used are looked for.
const TIDY_EVERY: Duration = Duration::from_secs(3600);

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

/// Loads every function, keeping what is fetched and compiled only if `keep` is set. `me` signs for the
/// functions where a registry wants that.
async fn prepare(
    config: &Config,
    keep: bool,
    me: Option<Identity>,
) -> Result<(Loaded, Wasm), String> {
    let memory = config.functions.values().map(|f| f.memory).max();
    let storage = keep.then_some(&config.storage);
    let calls = config.server.max_concurrency;
    let fetcher = Fetcher::new(storage, me)?;
    let wasm = Wasm::new(calls, memory.unwrap_or(0), storage, fetcher)?;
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
    wasm.tidy();
    let loaded = Loaded {
        config: config.server.clone(),
        functions,
    };
    Ok((loaded, wasm))
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Runtime::new().map_err(|error| error.to_string())
}

fn check(path: &str) -> Result<(), String> {
    let config = load(path)?;
    let (loaded, _) = runtime()?.block_on(prepare(&config, false, known(&config)?))?;
    let count = loaded.functions.len();
    println!("ok: {count} function{}", if count == 1 { "" } else { "s" });
    Ok(())
}

/// Who this roundhouse is, if it has run before. Nothing is made here.
fn known(config: &Config) -> Result<Option<Identity>, String> {
    let path = config.storage.path.join("identity.key");
    let Some(settings) = config.stationmaster.as_ref().filter(|_| path.exists()) else {
        return Ok(None);
    };
    let key = Key::open(&path).map_err(|problem| format!("{}: {problem}", path.display()))?;
    Ok(Some(Identity {
        name: component(settings.name.as_deref().unwrap_or("roundhouse"))?,
        key: Arc::new(key),
    }))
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
    let tracer = match &config.tracing {
        Some(tracing) => Tracer::start("roundhouse", env!("CARGO_PKG_VERSION"), tracing)
            .map_err(|error| error.to_string())?,
        None => Tracer::off(),
    };
    let guard = match &config.stationmaster {
        Some(settings) => {
            let storage = &config.storage.path;
            let failed = |problem| format!("{}: {problem}", storage.display());
            make_dir(storage).map_err(failed)?;
            let opened = Guard::open("roundhouse", settings, storage, Times::default()).await;
            let (guard, follow) = opened.map_err(|error| error.to_string())?;
            tokio::spawn(follow);
            Some(guard)
        }
        None => None,
    };
    let me = guard.as_ref().map(|guard| guard.identity().clone());
    if let Some(me) = &me {
        // Before anything is fetched, as that may need the key to be registered.
        eprintln!("{} has the public key {}", me.name, me.key.public());
        if config.server.token.is_some() {
            eprintln!("warning: the single token still lets anyone in who has it");
        }
    }
    // Fetching can take long, so it is given up when asked to stop.
    let (mut hang_up, mut end) = process::signals().map_err(|error| error.to_string())?;
    let (loaded, mut wasm) = tokio::select! {
        prepared = prepare(&config, true, me.clone()) => prepared?,
        () = end.asked() => return Ok(()),
    };
    let server = Server::bind(loaded, tracer.clone(), guard)
        .await
        .map_err(|error| format!("cannot listen: {error}"))?;
    let address = server.local_addr().map_err(|error| error.to_string())?;
    eprintln!("listening on {address}");

    let state = server.state();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    let mut tidy = tokio::time::interval(TIDY_EVERY);
    loop {
        tokio::select! {
            () = hang_up.asked() => {
                let outcome = tokio::select! {
                    outcome = reload(path, &config, &state, me.clone()) => outcome,
                    () = end.asked() => break,
                };
                state.metrics.reloaded(outcome.is_ok());
                match outcome {
                    Ok(new) => {
                        wasm = new;
                        eprintln!("reloaded the config");
                    }
                    Err(problem) => {
                        eprintln!("reload refused, keeping the old config:\n{problem}");
                    }
                }
            }
            _ = tidy.tick() => wasm.tidy(),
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
    end.finish(finish, "cutting off calls that still run").await;
    Ok(())
}

/// Loads everything again and serves it, or changes nothing. `first` is the config at the start.
async fn reload(
    path: &str,
    first: &Config,
    state: &State,
    me: Option<Identity>,
) -> Result<Wasm, String> {
    let new = load(path)?;
    for (field, same) in [
        ("server.listen", new.server.listen == first.server.listen),
        ("storage.path", new.storage.path == first.storage.path),
        ("stationmaster", new.stationmaster == first.stationmaster),
        ("tracing", new.tracing == first.tracing),
    ] {
        if !same {
            return Err(format!("{field}: a change needs a restart"));
        }
    }
    let (loaded, wasm) = prepare(&new, true, me).await?;
    state.replace(loaded);
    Ok(wasm)
}
