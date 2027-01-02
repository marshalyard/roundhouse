//! roundhouse: runs functions, and answers HTTP requests with them.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use telegraph::connection::{Follower, Health, Times};
use telegraph::guard::{component, Guard};
use telegraph::identity::{Identity, Key};
use telegraph::log::{self, Shipper};
use telegraph::trace::Tracer;
use telegraph::{info, process, warn};
use tokio::sync::oneshot;

use roundhouse::config::Config;
use roundhouse::kept::make_dir;
use roundhouse::registry::Fetcher;
use roundhouse::runtime::container::Containers;
use roundhouse::runtime::wasm::{Room, Wasm};
use roundhouse::runtime::{Runtime, Runtimes};
use roundhouse::server::{Hosted, Loaded, Ready, Server, State};
use roundhouse::signalbox::Told;
use roundhouse::turntable::Turntable;
use roundhouse::used::Used;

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

/// What runs functions, and what about it cannot change.
struct Engine {
    runtimes: Arc<Runtimes>,
    room: Room,
    ttl: Duration,
}

/// Loads the functions of `config`, keeping what is fetched and compiled only if `keep` is set. `me` signs
/// for them where a registry wants that, and `turntable` runs containers. With `before`, only those that
/// differ from it are loaded.
async fn prepare(
    config: &Config,
    keep: bool,
    me: Option<Identity>,
    turntable: Option<&Arc<Turntable>>,
    before: Option<(&Loaded, &Arc<Engine>)>,
) -> Result<(Loaded, Arc<Engine>), String> {
    let room = Room {
        calls: config.server.max_concurrency,
        memory: config.server.max_memory,
    };
    let ttl = config.storage.compiled_ttl;
    let before = before.filter(|(_, engine)| engine.room == room && engine.ttl == ttl);
    let engine = if let Some((_, engine)) = before {
        engine.clone()
    } else {
        let storage = keep.then_some(&config.storage);
        let fetcher = Arc::new(Fetcher::new(storage, me)?);
        let containers =
            turntable.map(|turntable| Containers::new(turntable.clone(), fetcher.clone(), !keep));
        let runtimes = Arc::new(Runtimes {
            wasm: Wasm::new(
                room,
                storage,
                fetcher.clone(),
                &config.server.allow_internal,
            )?,
            containers,
            fetcher,
        });
        Arc::new(Engine {
            runtimes,
            room,
            ttl,
        })
    };
    let mut functions = BTreeMap::new();
    for (name, function) in &config.functions {
        let old = before.and_then(|(loaded, _)| loaded.functions.get(name));
        let response = config.server.max_response_size;
        let hosted = Hosted::load(&*engine.runtimes, name, function, response, old).await;
        let hosted = hosted.map_err(|problem| format!("function `{name}`: {problem}"))?;
        functions.insert(name.clone(), hosted);
    }
    let loaded = Loaded {
        config: config.server.clone(),
        functions,
    };
    Ok((loaded, engine))
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Runtime::new().map_err(|error| error.to_string())
}

fn check(path: &str) -> Result<(), String> {
    let config = load(path)?;
    let turntable = config.turntable.clone();
    let turntable = turntable.map(|settings| Turntable::new(settings, Arc::default()));
    let prepared = prepare(&config, false, known(&config)?, turntable.as_ref(), None);
    let (loaded, _) = runtime()?.block_on(prepared)?;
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

/// How it is, as signalbox is told.
fn health(ready: &Ready) -> Health {
    let reason = ready().err();
    Health {
        ready: reason.is_none(),
        reason: reason.unwrap_or_default(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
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
    let shipper = match &config.logbook {
        Some(logbook) => {
            let shipper = Shipper::start(&logbook.url, "roundhouse", me.clone())
                .map_err(|error| format!("logbook: {error}"))?;
            log::send_to(shipper.clone());
            Some(shipper)
        }
        None => None,
    };
    if let Some(me) = &me {
        // Before anything is fetched, as that may need the key to be registered.
        info!("{} has the public key {}", me.name, me.key.public());
        if config.server.token.is_some() {
            warn!("the single token still lets anyone in who has it");
        }
    }
    // Fetching can take long, so it is given up when asked to stop.
    let (mut hang_up, mut end) = process::signals().map_err(|error| error.to_string())?;
    let used = Arc::<Used>::default();
    let turntable = config.turntable.clone();
    let turntable = turntable.map(|settings| Turntable::new(settings, used.clone()));
    let prepared = async {
        if let Some(turntable) = &turntable {
            turntable.look().await;
            // Also while images are fetched, which can take longer than turntable waits for us.
            tokio::spawn(turntable.clone().follow());
            tokio::spawn(turntable.clone().hear());
        }
        prepare(&config, true, me.clone(), turntable.as_ref(), None).await
    };
    let (loaded, mut engine) = tokio::select! {
        prepared = prepared => prepared?,
        () = end.asked() => return Ok(()),
    };
    engine.runtimes.tidy();
    let ready: Ready = {
        let turntable = turntable.clone();
        Arc::new(
            move || match turntable.as_ref().and_then(|one| one.trouble()) {
                Some(problem) => Err(format!("no function can run in a container: {problem}")),
                None => Ok(()),
            },
        )
    };
    let server = Server::bind(loaded, tracer.clone(), guard, ready.clone(), used.clone())
        .await
        .map_err(|error| format!("cannot listen: {error}"))?;
    let address = server.local_addr().map_err(|error| error.to_string())?;
    info!("listening on {address}");

    let state = server.state();
    let follower = match (&config.signalbox, &me) {
        (Some(signalbox), Some(me)) => {
            let starting = Arc::new(AtomicBool::new(true));
            let told = Told::new(
                signalbox.clone(),
                &config.server,
                state.clone(),
                engine.runtimes.clone(),
                starting.clone(),
            );
            let told_by = signalbox
                .server
                .to_follow(me.clone())
                .map_err(|problem| problem.to_string())?;
            let copy = config.storage.path.join("signalbox.json");
            // What was there before runs before anything is answered.
            let opened = tokio::select! {
                opened = Follower::open(told_by, copy.clone(), told) => opened,
                () = end.asked() => return Ok(()),
            };
            let follower = opened.map_err(|error| format!("{}: {error}", copy.display()))?;
            starting.store(false, Ordering::Relaxed);
            // signalbox is told how this is and what was used, with each report.
            Some(follower.telling(move || health(&ready), used.totals()))
        }
        _ => None,
    };
    let follower = follower.map(|follower| tokio::spawn(follower.run()));
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    let mut tidy = tokio::time::interval(TIDY_EVERY);
    loop {
        tokio::select! {
            () = hang_up.asked() => {
                let outcome = tokio::select! {
                    outcome = reload(path, &config, &state, me.clone(), turntable.as_ref(), &engine) => outcome,
                    () = end.asked() => break,
                };
                state.metrics.reloaded(outcome.is_ok());
                match outcome {
                    Ok((new, count)) => {
                        engine = new;
                        engine.runtimes.tidy();
                        info!("reloaded the config; {count}");
                    }
                    Err(problem) => {
                        warn!("reload refused, keeping the old config:\n{problem}");
                    }
                }
            }
            _ = tidy.tick() => engine.runtimes.tidy(),
            () = end.asked() => break,
        }
    }
    info!("stopping");
    if let Some(follower) = follower {
        follower.abort();
    }
    let _ = stop.send(());
    let finish = async {
        let _ = server.await;
        if let Some(turntable) = &turntable {
            turntable.close().await;
        }
        // After the last spans have ended and the last lines were written.
        let lines = async {
            if let Some(shipper) = &shipper {
                shipper.flush().await;
            }
        };
        tokio::join!(tracer.flush(), lines);
    };
    end.finish(finish, "cutting off calls that still run").await;
    Ok(())
}

/// Loads what is different and serves it, or changes nothing. `first` is the config at the start.
async fn reload(
    path: &str,
    first: &Config,
    state: &State,
    me: Option<Identity>,
    turntable: Option<&Arc<Turntable>>,
    engine: &Arc<Engine>,
) -> Result<(Arc<Engine>, String), String> {
    let new = load(path)?;
    for (field, same) in [
        ("server.listen", new.server.listen == first.server.listen),
        (
            "server.allow_internal",
            new.server.allow_internal == first.server.allow_internal,
        ),
        ("storage.path", new.storage.path == first.storage.path),
        ("stationmaster", new.stationmaster == first.stationmaster),
        ("tracing", new.tracing == first.tracing),
        ("signalbox", new.signalbox == first.signalbox),
        ("logbook", new.logbook == first.logbook),
        ("turntable", new.turntable == first.turntable),
    ] {
        if !same {
            return Err(format!("{field}: a change needs a restart"));
        }
    }
    // What is served is from signalbox, and what was read here would replace it.
    if first.signalbox.is_some() {
        return Err("with signalbox, a change of the config needs a restart".into());
    }
    let old = state.loaded();
    let (loaded, engine) = prepare(&new, true, me, turntable, Some((&*old, engine))).await?;
    let kept =
        |(name, new): &(&String, &Hosted)| old.functions.get(*name).is_some_and(|f| new.is(f));
    let kept = loaded.functions.iter().filter(kept).count();
    let all = loaded.functions.len();
    let count = format!("loaded {} of {all} functions", all - kept);
    state.replace(loaded);
    Ok((engine, count))
}
