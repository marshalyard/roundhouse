//! Runs container images that answer HTTP. turntable starts them, and its gate passes the calls on.
//!
//! An instance is started for the first call and then used again. So unlike with WebAssembly, a call may
//! find what an earlier one left in memory. There is one instance of each function.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, EXPECT};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode, Version};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use serde_json::{json, Value};
use telegraph::client::{describe, once};
use telegraph::log::Level;
use telegraph::tenant::parts;
use telegraph::warn;
use tokio::net::UnixStream;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout, timeout_at, Instant};

use super::output::Log;
use super::{about, CallError, Function, Ids, Limits, Runtime, Spec, Task, Usage};
use crate::config::{Container, Source};
use crate::kept::Use;
use crate::registry::{Fetcher, Reference};
use crate::server::HOP_BY_HOP;
use crate::turntable::{ending, Problem, Started, Turntable};

/// The most that is logged of one instance in a minute. The rest is dropped.
const MOST: usize = 256 << 10;
const MINUTE: Duration = Duration::from_secs(60);
/// How long it may take to learn why an instance closed a connection.
const REASON: Duration = Duration::from_secs(1);
/// Before the output of an instance is asked for again.
const AGAIN: Duration = Duration::from_secs(1);
/// The longest time before one that does not start is tried again.
const LONGEST_REST: u64 = 60;
/// When to come back if turntable is not there.
const AWAY: Duration = Duration::from_secs(5);
const SECOND: Duration = Duration::from_secs(1);

pub struct Containers {
    turntable: Arc<Turntable>,
    fetcher: Arc<Fetcher>,
    /// Only to see whether functions could run. Nothing is fetched or started.
    only_checks: bool,
}

impl Containers {
    pub fn new(turntable: Arc<Turntable>, fetcher: Arc<Fetcher>, only_checks: bool) -> Self {
        Self {
            turntable,
            fetcher,
            only_checks,
        }
    }

    /// The architecture that images have to be for. turntable may be away, and is on this machine.
    async fn architecture(&self, memory: usize) -> Result<String, String> {
        let own = || std::env::consts::ARCH.to_string();
        if self.only_checks {
            let ready = self.turntable.ready().await;
            return ready.map(|()| own()).map_err(|problem| problem.to_string());
        }
        let Ok(session) = self.turntable.session().await else {
            return Ok(own());
        };
        let most = session.limits.memory_per_instance;
        if memory as u64 > most {
            return Err(format!(
                "memory: turntable gives an instance at most {most} bytes, its `memory_per_instance`"
            ));
        }
        Ok(session.architecture.clone())
    }
}

impl Runtime for Containers {
    fn version(&self, _: &Source) -> Result<String, String> {
        // Its digest is in its name.
        Ok(String::new())
    }

    fn prepare<'a>(&'a self, spec: &'a Spec) -> Task<'a, Result<Box<dyn Function>, String>> {
        Box::pin(async move {
            let Source::Container(from, settings) = &spec.source else {
                return Err("this is not a container".into());
            };
            let architecture = self.architecture(spec.limits.memory).await?;
            let image = self.fetcher.image(&spec.name, from, &architecture).await;
            let (digest, used) = image?;
            let about = about(&spec.name);
            let shared = Arc::new(Shared {
                turntable: self.turntable.clone(),
                fetcher: self.fetcher.clone(),
                name: spec.name.clone(),
                log: Log::new(about, &spec.secrets),
                from: from.clone(),
                digest,
                settings: settings.clone(),
                env: spec.env.clone(),
                limits: spec.limits,
                waiting: AtomicU32::new(0),
                current: Mutex::default(),
                starts: tokio::sync::Mutex::default(),
                _files: used,
            });
            if !self.only_checks {
                // Now, so that the first call waits only for the start.
                match shared.fetch().await {
                    Ok(()) => {}
                    Err(Problem::Away(problem)) => warn!(
                        about: &shared.about(),
                        "its image is fetched once turntable is there: {problem}"
                    ),
                    Err(problem) => return Err(format!("{from}: {problem}")),
                }
            }
            Ok(Box::new(ContainerFunction(shared)) as Box<dyn Function>)
        })
    }
}

/// Being dropped, it lets go of its instance, which is stopped once its calls have ended.
struct ContainerFunction(Arc<Shared>);

/// What calls, and the tasks that go on without them, have in common.
struct Shared {
    turntable: Arc<Turntable>,
    fetcher: Arc<Fetcher>,
    name: String,
    log: Log,
    from: Reference,
    /// Of the image for this machine, with its `sha256:`.
    digest: String,
    settings: Container,
    env: BTreeMap<String, String>,
    limits: Limits,
    /// Calls that no instance has taken yet.
    waiting: AtomicU32,
    /// The instance that calls go to.
    current: Mutex<Option<Arc<Instance>>>,
    /// Held while one is started, so that there is only one.
    starts: tokio::sync::Mutex<Starts>,
    /// Kept for as long as it is.
    _files: Vec<Use>,
}

/// How starting went.
#[derive(Default)]
struct Starts {
    /// In a row.
    failures: u32,
    /// It is not tried before this, and why.
    rest: Option<(Instant, String)>,
}

impl Starts {
    fn failed(&mut self, reason: &str) -> CallError {
        let rest = 1_u64 << self.failures.min(6);
        let rest = Duration::from_secs(rest.min(LONGEST_REST));
        self.failures += 1;
        self.rest = Some((Instant::now() + rest, reason.into()));
        CallError::NotStarted(reason.into(), rest)
    }
}

/// A running container. It is stopped when the last one who has this is done with it.
struct Instance {
    id: String,
    address: String,
    /// Closed when it gets no more calls.
    places: Arc<Semaphore>,
    /// Whether it has ever taken a connection.
    ready: Arc<AtomicBool>,
    /// Why it cannot answer any more.
    over: Arc<watch::Sender<Option<String>>>,
    turntable: Arc<Turntable>,
}

impl Instance {
    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    /// Waits until it cannot answer any more, and says why.
    async fn over(&self) -> String {
        let mut over = self.over.subscribe();
        let reason = over.wait_for(Option::is_some).await;
        // The sender is here, so there is always a reason.
        reason.ok().and_then(|why| why.clone()).unwrap_or_default()
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.turntable.stop(std::mem::take(&mut self.id));
    }
}

/// Counts a call while it waits.
struct Waiting<'a>(&'a AtomicU32);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// An instance with a place on it, and the connection.
type Reached = (Arc<Instance>, OwnedSemaphorePermit, UnixStream);

impl Shared {
    fn about(&self) -> String {
        about(&self.name)
    }

    fn current(&self) -> std::sync::MutexGuard<'_, Option<Arc<Instance>>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The instance, if it still takes calls.
    fn open(&self) -> Option<Arc<Instance>> {
        let current = self.current().clone();
        current.filter(|instance| !instance.places.is_closed())
    }

    /// A place on an instance that is ready, if one is free. Nobody who waits is overtaken: a place that
    /// becomes free is theirs at once.
    fn free(&self) -> Option<(Arc<Instance>, OwnedSemaphorePermit)> {
        let instance = self.open().filter(|instance| instance.is_ready())?;
        let place = instance.places.clone().try_acquire_owned().ok()?;
        Some((instance, place))
    }

    /// Gives `instance` no more calls. Those that it has are finished.
    fn leave(&self, instance: &str, places: &Semaphore) {
        places.close();
        let mut current = self.current();
        let left = current.take_if(|current| current.id == instance);
        drop(current);
        drop(left);
    }

    fn late(&self) -> CallError {
        let time = self.settings.start_timeout;
        CallError::NotStarted(format!("it was not ready within {time:?}"), SECOND)
    }

    /// Finds or starts an instance that has a place, and connects to it.
    async fn reach(self: &Arc<Self>, until: Instant) -> Result<Reached, CallError> {
        let mut found = self.free();
        let mut waiting = None;
        loop {
            let (instance, place) = if let Some(found) = found.take() {
                found
            } else {
                if waiting.is_none() {
                    let before = self.waiting.fetch_add(1, Ordering::Relaxed);
                    waiting = Some(Waiting(&self.waiting));
                    if before >= self.settings.max_waiting {
                        return Err(CallError::Busy);
                    }
                }
                let instance = timeout_at(until, self.instance()).await;
                let instance = instance.map_err(|_| self.late())??;
                let place = instance.places.clone().acquire_owned();
                match timeout_at(until, place).await {
                    Ok(Ok(place)) => (instance, place),
                    Ok(Err(_)) if instance.is_ready() => continue,
                    Ok(Err(_)) => return Err(self.not_started(instance.over().await).await),
                    Err(_) if instance.is_ready() => return Err(CallError::Busy),
                    Err(_) => return Err(self.late()),
                }
            };
            let port = self.settings.port;
            let connected = tokio::select! {
                connected = self.turntable.connect(&instance.address, port, until) => connected,
                reason = instance.over() => match instance.is_ready() {
                    true => continue,
                    false => return Err(self.not_started(reason).await),
                },
            };
            match connected {
                Ok(stream) => {
                    if !instance.ready.swap(true, Ordering::Relaxed) {
                        *self.starts.lock().await = Starts::default();
                    }
                    return Ok((instance, place, stream));
                }
                Err(Problem::Away(problem)) => {
                    return Err(CallError::NotStarted(problem, AWAY));
                }
                Err(Problem::Refused(_, problem)) => {
                    let time = self.settings.start_timeout;
                    let reason = format!(
                        "it took no connection on port {port} within {time:?} ({problem}); one that \
                         listens only on 127.0.0.1 cannot be reached"
                    );
                    return Err(self.give_up(&instance, reason).await);
                }
            }
        }
    }

    /// The instance, started if there is none.
    async fn instance(self: &Arc<Self>) -> Result<Arc<Instance>, CallError> {
        if let Some(instance) = self.open() {
            return Ok(instance);
        }
        // On its own, so that a caller who leaves does not leave an instance that nobody knows.
        let shared = self.clone();
        let started = tokio::spawn(async move {
            let mut starts = shared.starts.lock().await;
            if let Some(instance) = shared.open() {
                return Ok(instance);
            }
            if let Some((until, reason)) = &starts.rest {
                let left = until.saturating_duration_since(Instant::now());
                if !left.is_zero() {
                    return Err(CallError::NotStarted(reason.clone(), left));
                }
            }
            match shared.start().await {
                Ok(started) => Ok(shared.follow(started)),
                Err(Problem::Away(problem)) => Err(CallError::NotStarted(problem, AWAY)),
                Err(problem) => Err(starts.failed(&problem.to_string())),
            }
        });
        let failed = |problem: tokio::task::JoinError| CallError::Crashed(problem.to_string());
        started.await.map_err(failed)?
    }

    async fn fetch(&self) -> Result<(), Problem> {
        let wanted = || {
            let token = self.fetcher.token(&self.name, &self.from)?;
            Ok(json!({
                "registry": self.from.registry, "repository": self.from.repository,
                "digest": self.digest, "token": token,
            }))
        };
        self.turntable.fetch(wanted).await
    }

    async fn start(&self) -> Result<Started, Problem> {
        let (tenant, function) = parts(&self.name);
        let wanted = json!({
            "tenant": tenant, "function": function, "image": self.digest,
            "command": self.settings.command, "env": self.env,
            "port": self.settings.port, "memory": self.limits.memory,
        });
        match self.turntable.start(&wanted).await {
            Err(Problem::Refused(StatusCode::CONFLICT, _)) => {
                self.fetch().await?;
                self.turntable.start(&wanted).await
            }
            started => started,
        }
    }

    /// Takes an instance into use, and follows what it writes until it ends.
    fn follow(self: &Arc<Self>, started: Started) -> Arc<Instance> {
        let places = self.settings.per_instance as usize;
        let instance = Arc::new(Instance {
            id: started.id,
            address: started.address,
            places: Arc::new(Semaphore::new(places)),
            ready: Arc::default(),
            over: Arc::new(watch::Sender::new(None)),
            turntable: self.turntable.clone(),
        });
        *self.current() = Some(instance.clone());
        // It does not hold the instance, which would never be stopped then.
        let follower = Follower {
            shared: Arc::downgrade(self),
            turntable: self.turntable.clone(),
            log: self.log.clone(),
            id: instance.id.clone(),
            places: instance.places.clone(),
            ready: instance.ready.clone(),
            over: instance.over.clone(),
        };
        tokio::spawn(follower.run());
        instance
    }

    /// Ends the wait for an instance that is not ready in time.
    async fn give_up(&self, instance: &Instance, reason: String) -> CallError {
        let mut starts = self.starts.lock().await;
        // Another call may have done it.
        let first = !instance.places.is_closed();
        self.leave(&instance.id, &instance.places);
        if first {
            let failed = starts.failed(&reason);
            instance.over.send_replace(Some(reason));
            return failed;
        }
        drop(starts);
        self.not_started(reason).await
    }

    /// For a call that waited for an instance that someone else found to have failed.
    async fn not_started(&self, reason: String) -> CallError {
        let starts = self.starts.lock().await;
        let until = starts.rest.as_ref().map(|(until, _)| *until);
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        CallError::NotStarted(reason, left.unwrap_or(SECOND))
    }

    /// Sends the call, whose time starts now.
    async fn exchange(
        &self,
        instance: &Instance,
        stream: UnixStream,
        request: Request<Bytes>,
    ) -> Result<Response<Bytes>, CallError> {
        let answered = async {
            tokio::select! {
                biased;
                answer = answer(stream, request, self.limits.response) => match answer {
                    // If the instance ended, that says more than that the connection closed.
                    Err(CallError::Crashed(problem)) => {
                        let reason = timeout(REASON, instance.over()).await;
                        Err(CallError::Crashed(reason.unwrap_or(problem)))
                    }
                    answer => answer,
                },
                // Nobody closes the connection of an instance with a kernel of its own.
                reason = instance.over() => Err(CallError::Crashed(reason)),
            }
        };
        let answered = timeout(self.limits.time, answered).await;
        answered.unwrap_or_else(|_| {
            // It may go on with this call for good.
            self.leave(&instance.id, &instance.places);
            Err(CallError::TimedOut)
        })
    }
}

impl Function for ContainerFunction {
    /// Dropping the task does not stop the work, as nothing can stop a call inside a container. It
    /// keeps its place until it is answered or its time is up.
    fn call(
        &self,
        request: Request<Bytes>,
        _: Arc<Ids>,
        usage: Arc<Usage>,
    ) -> Task<'_, Result<Response<Bytes>, CallError>> {
        Box::pin(async move {
            usage.waits();
            let until = Instant::now() + self.0.settings.start_timeout;
            let (instance, place, stream) = self.0.reach(until).await?;
            usage.runs();
            let shared = self.0.clone();
            let answer = tokio::spawn(async move {
                let answer = shared.exchange(&instance, stream, request).await;
                drop(place);
                answer
            });
            let failed = |problem: tokio::task::JoinError| CallError::Crashed(problem.to_string());
            answer.await.map_err(failed)?
        })
    }
}

/// Sends a request and reads the answer, which is given on without what is about this connection.
async fn answer(
    stream: UnixStream,
    request: Request<Bytes>,
    most: usize,
) -> Result<Response<Bytes>, CallError> {
    let (mut head, body) = request.into_parts();
    head.version = Version::HTTP_11;
    // The body was read already.
    head.headers.remove(EXPECT);
    let close = HeaderValue::from_static("close");
    head.headers.insert(CONNECTION, close);
    let request = Request::from_parts(head, Full::new(body));
    let answer = once(stream, request).await;
    let answer = answer.map_err(|problem| {
        let problem = describe(&problem);
        CallError::Crashed(format!("it gave no answer: {problem}"))
    })?;
    let status = answer.status();
    if status.is_informational() {
        let problem = format!("it answered {}", status.as_u16());
        return Err(CallError::Crashed(problem));
    }
    let (mut head, body) = answer.into_parts();
    head.version = Version::HTTP_11;
    head.extensions.clear();
    remove_hops(&mut head.headers);
    match Limited::new(body, most).collect().await {
        Ok(body) => Ok(Response::from_parts(head, body.to_bytes())),
        Err(problem) if problem.is::<LengthLimitError>() => Err(CallError::ResponseTooLarge),
        Err(problem) => {
            let problem = describe(&*problem);
            Err(CallError::Crashed(format!(
                "its answer broke off: {problem}"
            )))
        }
    }
}

fn remove_hops(headers: &mut HeaderMap) {
    let named: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    for name in named {
        // Without its length, the answer to a `HEAD` would say less, and nobody else may name it.
        if name != "content-length" {
            headers.remove(name.as_str());
        }
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
}

/// Reads what one instance writes, and learns from it when it ends.
struct Follower {
    shared: Weak<Shared>,
    turntable: Arc<Turntable>,
    log: Log,
    id: String,
    places: Arc<Semaphore>,
    ready: Arc<AtomicBool>,
    over: Arc<watch::Sender<Option<String>>>,
}

impl Follower {
    async fn run(self) {
        let mut minute = Minute::new();
        let mut seen = 0;
        let reason = loop {
            match self.read(&mut seen, &mut minute).await {
                Ok(Some(ended)) => break ending(&ended),
                // turntable or the engine went away, and not the instance.
                Ok(None) | Err(Problem::Away(_)) => sleep(AGAIN).await,
                Err(Problem::Refused(..)) => break "it was removed".into(),
            }
        };
        // Otherwise it was let go, and this is no news.
        let sudden = !self.places.is_closed();
        if let Some(shared) = self.shared.upgrade().filter(|_| sudden) {
            if self.ready.load(Ordering::Relaxed) {
                self.log.write(reason.as_bytes(), Some(Level::Warn), None);
                shared.leave(&self.id, &self.places);
            } else {
                // Before anyone hears of it, so that the next call does not try at once.
                let mut starts = shared.starts.lock().await;
                shared.leave(&self.id, &self.places);
                starts.failed(&reason);
            }
        }
        self.places.close();
        self.over.send_if_modified(|over| {
            let first = over.is_none();
            over.get_or_insert(reason);
            first
        });
    }

    /// Logs lines until there are no more, and gives what the last says of the end. It starts from the
    /// beginning each time, so the first `seen` are known.
    async fn read(&self, seen: &mut usize, minute: &mut Minute) -> Result<Option<Value>, Problem> {
        let mut body = self.turntable.output(&self.id).await?.into_body();
        let mut known = *seen;
        let mut rest = Vec::new();
        while let Some(Ok(frame)) = body.frame().await {
            let Ok(bytes) = frame.into_data() else {
                continue;
            };
            rest.extend_from_slice(&bytes);
            while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = rest.drain(..=end).collect();
                let line: Value = serde_json::from_slice(&line).unwrap_or_default();
                if let Some(ended) = line.get("ended") {
                    return Ok(Some(ended.clone()));
                }
                if known > 0 {
                    known -= 1;
                    continue;
                }
                *seen += 1;
                if let Some(text) = line["text"].as_str() {
                    minute.write(&self.log, text);
                }
            }
        }
        Ok(None)
    }
}

/// Keeps an instance from filling the log.
struct Minute {
    began: Instant,
    left: usize,
    /// Lines that were not shown.
    dropped: usize,
}

impl Minute {
    fn new() -> Self {
        Self {
            began: Instant::now(),
            left: MOST,
            dropped: 0,
        }
    }

    fn write(&mut self, log: &Log, text: &str) {
        if self.began.elapsed() > MINUTE {
            if self.dropped > 0 {
                let note = format!("({} lines were not shown)", self.dropped);
                log.write(note.as_bytes(), Some(Level::Warn), None);
            }
            *self = Self::new();
        }
        if self.dropped == 0 && text.len() <= self.left {
            self.left -= text.len();
            log.write(text.as_bytes(), None, None);
            return;
        }
        if self.dropped == 0 {
            let note = b"(it printed too much; the rest of this minute is not shown)";
            log.write(note, Some(Level::Warn), None);
        }
        self.dropped += 1;
    }
}
