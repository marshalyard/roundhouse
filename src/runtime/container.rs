//! Runs container images that answer HTTP. turntable starts them, and its gate passes the calls on.
//!
//! An instance is started for the first call and then used again. So unlike with WebAssembly, a call may
//! find what an earlier one left in memory. More are started when calls wait, and those that nobody
//! needs are stopped.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, EXPECT};
use http::{HeaderValue, Request, Response, StatusCode, Version};
use http_body_util::{BodyExt, Full, LengthLimitError};
use serde_json::{json, Value};
use telegraph::client::{describe, once};
use telegraph::log::Level;
use telegraph::outside::Origin;
use telegraph::server::remove_hops;
use telegraph::tenant::parts;
use telegraph::warn;
use tokio::net::UnixStream;
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout, timeout_at, Instant};

use super::answer::{read, Sink};
use super::output::Log;
use super::pool::{self, Entered, Given, Pool};
use super::{about, CallError, Function, Ids, Instances, Limits, Runtime, Spec, Task, Usage};
use crate::config::{Container, Source};
use crate::kept::Use;
use crate::registry::{Fetcher, Reference};
use crate::turntable::{ending, Problem, Started, Turntable};
use crate::used::Used;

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
/// Before another is started only to be warm, after there was no room for one.
const WARM_AGAIN: Duration = Duration::from_secs(60);
const SECOND: Duration = Duration::from_secs(1);
/// So that a call hears why an instance was not ready, which is known at the last moment.
const GRACE: Duration = Duration::from_millis(500);

pub struct Containers {
    turntable: Arc<Turntable>,
    fetcher: Arc<Fetcher>,
    neighbours: Arc<Neighbours>,
    /// Only to see whether functions could run. Nothing is fetched or started.
    only_checks: bool,
}

impl Containers {
    pub fn new(turntable: Arc<Turntable>, fetcher: Arc<Fetcher>, only_checks: bool) -> Self {
        Self {
            turntable,
            fetcher,
            neighbours: Arc::default(),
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
                neighbours: self.neighbours.clone(),
                name: spec.name.clone(),
                log: Log::new(about, &spec.secrets),
                from: from.clone(),
                digest,
                settings: settings.clone(),
                env: spec.env.clone(),
                allow_http: spec.allow_http.clone(),
                limits: spec.limits,
                inside: Mutex::new(Inside {
                    pool: Pool::new(pool::Limits {
                        per_instance: settings.per_instance,
                        instances: settings.instances,
                        waiting: settings.max_waiting,
                        warm: settings.min_instances,
                    }),
                    failures: 0,
                    rest: None,
                    cold: None,
                    closed: false,
                    started: 0,
                    failed: 0,
                    start_time: Duration::ZERO,
                }),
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
                self.neighbours.add(&shared);
                shared.grow();
                let idle = Shared::rest(Arc::downgrade(&shared), settings.idle_after);
                tokio::spawn(idle);
            }
            Ok(Box::new(ContainerFunction(shared)) as Box<dyn Function>)
        })
    }
}

/// Being dropped, it lets go of its instances. Each is stopped once its calls have ended.
struct ContainerFunction(Arc<Shared>);

impl Drop for ContainerFunction {
    fn drop(&mut self) {
        let mut inside = self.0.inside();
        inside.closed = true;
        let gone = inside.pool.retire(|_| true);
        drop(inside);
        let_go(&gone);
    }
}

/// What calls, and the tasks that go on without them, have in common.
struct Shared {
    turntable: Arc<Turntable>,
    fetcher: Arc<Fetcher>,
    neighbours: Arc<Neighbours>,
    name: String,
    log: Log,
    from: Reference,
    /// Of the image for this machine, with its `sha256:`.
    digest: String,
    settings: Container,
    env: BTreeMap<String, String>,
    allow_http: Vec<Origin>,
    limits: Limits,
    inside: Mutex<Inside>,
    /// Kept for as long as it is.
    _files: Vec<Use>,
}

type Waiter = oneshot::Sender<Result<Grant, CallError>>;

struct Inside {
    pool: Pool<Arc<Instance>, Waiter>,
    /// Starts that failed in a row.
    failures: u32,
    /// None is started before this, and why.
    rest: Option<(Instant, String)>,
    /// None is started before this only to be warm.
    cold: Option<Instant>,
    /// The function is gone, and needs no more instances.
    closed: bool,
    started: u64,
    failed: u64,
    start_time: Duration,
}

impl Inside {
    /// Why nothing is started at the moment, if nothing is.
    fn resting(&self) -> Option<CallError> {
        let (until, reason) = self.rest.as_ref()?;
        let left = until.saturating_duration_since(Instant::now());
        (!left.is_zero()).then(|| CallError::NotStarted(reason.clone(), left))
    }

    /// Notes that one did not start, which is the function's own fault.
    fn rests(&mut self, reason: String) -> CallError {
        // Of several that failed together, one counts.
        if let Some(resting) = self.resting() {
            return resting;
        }
        let rest = Duration::from_secs((1 << self.failures.min(6)).min(LONGEST_REST));
        self.failures += 1;
        self.rest = Some((Instant::now() + rest, reason.clone()));
        CallError::NotStarted(reason, rest)
    }
}

/// The functions that could give up an instance for another.
#[derive(Default)]
struct Neighbours(Mutex<Vec<Weak<Shared>>>);

impl Neighbours {
    fn all(&self) -> MutexGuard<'_, Vec<Weak<Shared>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, one: &Arc<Shared>) {
        let mut all = self.all();
        all.retain(|one| one.strong_count() > 0);
        all.push(Arc::downgrade(one));
    }

    /// Stops the instance that has been idle for the longest, one that is to stay warm last, and says whether there was one.
    async fn make_room(&self) -> bool {
        let all: Vec<_> = self.all().iter().filter_map(Weak::upgrade).collect();
        let idle = all.iter().filter_map(|one| {
            let idle = one.inside().pool.idle_since()?;
            Some((idle, one))
        });
        let Some(((_, since), one)) = idle.min_by_key(|(idle, _)| *idle) else {
            return false;
        };
        let gone = {
            let mut inside = one.inside();
            // Or it could take the room again before the other does.
            inside.cold = Some(Instant::now() + WARM_AGAIN);
            inside.pool.idle(since, false)
        };
        let_go(&gone);
        for instance in &gone {
            instance.stop().await;
        }
        // If a call was quicker, another may be idle.
        true
    }
}

/// A running container. It is stopped when the last one who has this is done with it.
struct Instance {
    id: String,
    address: String,
    /// Why it cannot answer any more.
    over: Arc<watch::Sender<Option<String>>>,
    /// That it ends is what we wanted.
    let_go: Arc<AtomicBool>,
    stopped: AtomicBool,
    turntable: Arc<Turntable>,
    kept: Kept,
}

/// The memory that is kept for an instance, whether it has calls or not.
struct Kept {
    function: String,
    memory: usize,
    /// Until when it was counted.
    until: Mutex<Instant>,
    used: Arc<Used>,
}

impl Kept {
    fn count(&self) {
        let mut until = self.until.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        self.used
            .kept(&self.function, self.memory, now.duration_since(*until));
        *until = now;
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.count();
    }
}

fn let_go(instances: &[Arc<Instance>]) {
    for instance in instances {
        instance.let_go.store(true, Ordering::Relaxed);
    }
}

impl Instance {
    /// Waits until it cannot answer any more, and says why.
    async fn over(&self) -> String {
        let mut over = self.over.subscribe();
        let reason = over.wait_for(Option::is_some).await;
        // The sender is here, so there is always a reason.
        reason.ok().and_then(|why| why.clone()).unwrap_or_default()
    }

    /// Stops it and waits for that, rather than in the background.
    async fn stop(&self) {
        if self.turntable.remove(&self.id).await.is_ok() {
            self.stopped.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if !*self.stopped.get_mut() {
            self.turntable.stop(std::mem::take(&mut self.id));
        }
    }
}

/// A call's place on an instance, which the next one gets when this is dropped.
struct Place {
    shared: Arc<Shared>,
    member: u64,
    instance: Arc<Instance>,
}

impl Drop for Place {
    fn drop(&mut self) {
        let given = self.shared.inside().pool.left(self.member, Instant::now());
        self.shared.hand_out(given, None);
    }
}

/// A place, and a connection if there is one already.
struct Grant(Place, Option<UnixStream>);

/// Takes a call out of the queue when it no longer waits.
struct Waiting<'a>(&'a Shared, u64);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.inside().pool.forget(self.1);
    }
}

impl Shared {
    fn about(&self) -> String {
        about(&self.name)
    }

    /// Nothing that is dropped while this is held may be a [`Place`], which needs it too.
    fn inside(&self) -> MutexGuard<'_, Inside> {
        self.inside.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives places to those who waited. The first gets `stream`, which is to the same instance. Whoever
    /// has gone meanwhile drops the place, and the next one gets it.
    fn hand_out(
        self: &Arc<Self>,
        given: Vec<Given<Arc<Instance>, Waiter>>,
        mut stream: Option<UnixStream>,
    ) {
        for (waiter, member, instance) in given {
            let shared = self.clone();
            let place = Place {
                shared,
                member,
                instance,
            };
            let _ = waiter.send(Ok(Grant(place, stream.take())));
        }
    }

    /// Starts as many instances as are missing, or says to those who wait that there will be none.
    fn grow(self: &Arc<Self>) {
        let mut inside = self.inside();
        if inside.closed {
            return;
        }
        if let Some(problem) = inside.resting() {
            let waiting = inside.pool.hopeless();
            drop(inside);
            refuse(waiting, &problem);
            return;
        }
        let warm = inside.cold.is_none_or(|until| until <= Instant::now());
        let missing = inside.pool.missing(warm);
        drop(inside);
        for _ in 0..missing {
            tokio::spawn(self.clone().start_one());
        }
    }

    /// Starts an instance and waits until it takes a connection, on its own, so that callers who leave do
    /// not leave half of one.
    async fn start_one(self: Arc<Self>) {
        let began = Instant::now();
        let problem = match self.start().await {
            Ok(started) => {
                let instance = self.follow(started);
                match self.first_connection(&instance).await {
                    Ok(stream) => {
                        let mut inside = self.inside();
                        inside.failures = 0;
                        inside.rest = None;
                        inside.started += 1;
                        inside.start_time += began.elapsed();
                        if inside.closed {
                            drop(inside);
                            let_go(&[instance]);
                            return;
                        }
                        let given = inside.pool.ready(instance, Instant::now());
                        drop(inside);
                        self.hand_out(given, Some(stream));
                        return;
                    }
                    Err(problem) => {
                        let_go(&[instance]);
                        problem
                    }
                }
            }
            Err(Some(problem)) => problem,
            Err(None) => {
                let mut inside = self.inside();
                inside.cold = Some(Instant::now() + WARM_AGAIN);
                inside.pool.cancelled();
                drop(inside);
                // A call may have come since.
                self.grow();
                return;
            }
        };
        let mut inside = self.inside();
        inside.failed += 1;
        let (problem, own) = match problem {
            // It is worth trying as soon as turntable is there.
            Problem::Away(problem) => {
                inside.cold = Some(Instant::now() + AWAY);
                (CallError::NotStarted(problem, AWAY), false)
            }
            Problem::Refused(_, problem) => (inside.rests(problem), true),
        };
        let waiting = inside.pool.failed();
        drop(inside);
        if own && waiting.is_empty() {
            // Otherwise each call says it.
            let text = problem.to_string();
            self.log.write(text.as_bytes(), Some(Level::Warn), None);
        }
        refuse(waiting, &problem);
    }

    async fn first_connection(&self, instance: &Instance) -> Result<UnixStream, Problem> {
        let (port, time) = (self.settings.port, self.settings.start_timeout);
        let until = Instant::now() + time;
        let refused = |text| Problem::Refused(StatusCode::SERVICE_UNAVAILABLE, text);
        tokio::select! {
            connected = self.turntable.connect(&instance.address, port, until) => match connected {
                Err(Problem::Refused(_, problem)) => Err(refused(format!(
                    "it took no connection on port {port} within {time:?} ({problem}); one that listens \
                     only on 127.0.0.1 cannot be reached"
                ))),
                connected => connected,
            },
            reason = instance.over() => Err(refused(reason)),
        }
    }

    /// Waits for a place, until `until`.
    async fn place(self: &Arc<Self>, until: Instant, usage: &Usage) -> Result<Grant, CallError> {
        let (waiter, given) = oneshot::channel();
        let entered = self.inside().pool.enter(waiter);
        let number = match entered {
            Entered::Here(member, instance) => {
                let shared = self.clone();
                let place = Place {
                    shared,
                    member,
                    instance,
                };
                return Ok(Grant(place, None));
            }
            Entered::Full => return Err(CallError::Busy),
            Entered::Waits(number) => number,
        };
        let span = usage.part("wait");
        let _waiting = Waiting(self, number);
        self.grow();
        let given = match timeout_at(until + GRACE, given).await {
            Ok(Ok(given)) => given,
            Ok(Err(_)) => Err(CallError::NotStarted("it was removed".into(), SECOND)),
            Err(_) => {
                let [_, busy, _, _] = self.inside().pool.counts();
                if busy > 0 {
                    Err(CallError::Busy)
                } else {
                    let time = self.settings.start_timeout;
                    let reason = format!("it was not ready within {time:?}");
                    Err(CallError::NotStarted(reason, SECOND))
                }
            }
        };
        if let Some(span) = span {
            span.end(given.as_ref().err().map(ToString::to_string));
        }
        given
    }

    /// Waits for a place and connects.
    async fn reach(
        self: &Arc<Self>,
        until: Instant,
        usage: &Usage,
    ) -> Result<(Place, UnixStream), CallError> {
        loop {
            let Grant(place, stream) = self.place(until, usage).await?;
            if let Some(stream) = stream {
                return Ok((place, stream));
            }
            let instance = place.instance.clone();
            let port = self.settings.port;
            let problem = tokio::select! {
                connected = self.turntable.connect(&instance.address, port, until) => match connected {
                    Ok(stream) => return Ok((place, stream)),
                    Err(problem) => problem,
                },
                // Nothing was sent yet, so another can have it.
                _ = instance.over() => continue,
            };
            return Err(match problem {
                Problem::Away(problem) => CallError::NotStarted(problem, AWAY),
                Problem::Refused(_, problem) => {
                    self.retire(&instance.id);
                    let reason = format!("it takes no more connections on port {port}: {problem}");
                    CallError::NotStarted(reason, SECOND)
                }
            });
        }
    }

    /// Gives an instance no more calls, and replaces it if calls wait. Says whether it had any to get.
    fn retire(self: &Arc<Self>, id: &str) -> bool {
        let gone = self.inside().pool.retire(|one| one.id == id);
        let_go(&gone);
        self.grow();
        !gone.is_empty()
    }

    /// Stops instances that had no call for a while, for as long as the function is there.
    async fn rest(shared: Weak<Self>, after: Duration) {
        let every = (after / 10).clamp(Duration::from_millis(50), Duration::from_secs(5));
        loop {
            sleep(every).await;
            let Some(shared) = shared.upgrade() else {
                return;
            };
            if let Some(then) = Instant::now().checked_sub(after) {
                let gone = shared.inside().pool.idle(then, true);
                let_go(&gone);
            }
            for instance in shared.inside().pool.all() {
                instance.kept.count();
            }
            // Some may be missing since a start failed, or one that is to stay warm ended.
            shared.grow();
        }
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

    /// Starts one. Fails with `None` if there is no room and no call that waits for it.
    async fn start(&self) -> Result<Started, Option<Problem>> {
        let (tenant, function) = parts(&self.name);
        let mut wanted = json!({
            "tenant": tenant, "function": function, "image": self.digest,
            "command": self.settings.command, "env": self.env,
            "port": self.settings.port, "memory": self.limits.memory,
        });
        if !self.allow_http.is_empty() {
            let origins = self.allow_http.iter().map(Origin::to_string);
            wanted["allow_http"] = Value::from_iter(origins);
        }
        let mut fetched = false;
        loop {
            match self.turntable.start(&wanted).await {
                Err(Problem::Refused(StatusCode::CONFLICT, _)) if !fetched => {
                    self.fetch().await?;
                    fetched = true;
                }
                // An idle instance costs its function a slower call later. Without room, this one fails.
                Err(Problem::Refused(StatusCode::TOO_MANY_REQUESTS, problem)) => {
                    if !self.inside().pool.waits() {
                        return Err(None);
                    }
                    if !self.neighbours.make_room().await {
                        let status = StatusCode::TOO_MANY_REQUESTS;
                        return Err(Some(Problem::Refused(status, problem)));
                    }
                }
                started => return started.map_err(Some),
            }
        }
    }

    /// Follows what an instance writes, until it ends.
    fn follow(self: &Arc<Self>, started: Started) -> Arc<Instance> {
        let instance = Arc::new(Instance {
            id: started.id,
            address: started.address,
            over: Arc::new(watch::Sender::new(None)),
            let_go: Arc::default(),
            stopped: AtomicBool::new(false),
            turntable: self.turntable.clone(),
            kept: Kept {
                function: self.name.clone(),
                memory: self.limits.memory,
                until: Mutex::new(Instant::now()),
                used: self.turntable.used.clone(),
            },
        });
        let log = self.log.of(&instance.id);
        // It does not hold the instance, which would never be stopped then.
        let follower = Follower {
            shared: Arc::downgrade(self),
            turntable: self.turntable.clone(),
            log: log.clone(),
            id: instance.id.clone(),
            address: instance.address.clone(),
            over: instance.over.clone(),
            let_go: instance.let_go.clone(),
        };
        // Before anything else can happen, as it may be calling out already.
        let mut minute = Minute::new();
        self.turntable
            .tell(&instance.address, &instance.id, move |refusal| {
                minute.write(&log, refusal, Some(Level::Error));
            });
        tokio::spawn(follower.run());
        instance
    }

    /// Sends the call, whose time starts now.
    async fn exchange(
        self: &Arc<Self>,
        instance: &Instance,
        stream: UnixStream,
        request: Request<Bytes>,
        to: Option<&Sink>,
    ) -> Result<Response<Bytes>, CallError> {
        let answered = async {
            tokio::select! {
                biased;
                answer = answer(stream, request, self.limits.response, to) => match answer {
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
            self.retire(&instance.id);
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
        to: Option<Arc<Sink>>,
    ) -> Task<'_, Result<Response<Bytes>, CallError>> {
        Box::pin(async move {
            usage.waits();
            let until = Instant::now() + self.0.settings.start_timeout;
            let (place, stream) = self.0.reach(until, &usage).await?;
            usage.runs();
            let shared = self.0.clone();
            let answer = tokio::spawn(async move {
                // The place is free when this ends.
                let to = to.as_deref();
                shared.exchange(&place.instance, stream, request, to).await
            });
            let failed = |problem: tokio::task::JoinError| CallError::Crashed(problem.to_string());
            answer.await.map_err(failed)?
        })
    }

    fn instances(&self) -> Option<Instances> {
        let inside = self.0.inside();
        let [starting, busy, idle, waiting] = inside.pool.counts();
        Some(Instances {
            starting,
            busy,
            idle,
            waiting,
            started: inside.started,
            failed: inside.failed,
            start_time: inside.start_time,
        })
    }
}

fn refuse(waiting: Vec<Waiter>, problem: &CallError) {
    for waiter in waiting {
        let _ = waiter.send(Err(problem.clone()));
    }
}

/// Sends a request and reads the answer, which is given on without what is about this connection.
async fn answer(
    stream: UnixStream,
    request: Request<Bytes>,
    most: usize,
    to: Option<&Sink>,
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
    match read(Response::from_parts(head, body), most, to).await {
        Ok(answer) => Ok(answer),
        Err(problem) if problem.is::<LengthLimitError>() => Err(CallError::ResponseTooLarge),
        Err(problem) => {
            let problem = describe(&*problem);
            Err(CallError::Crashed(format!(
                "its answer broke off: {problem}"
            )))
        }
    }
}

/// Reads what one instance writes, and learns from it when it ends.
struct Follower {
    shared: Weak<Shared>,
    turntable: Arc<Turntable>,
    log: Log,
    id: String,
    address: String,
    over: Arc<watch::Sender<Option<String>>>,
    let_go: Arc<AtomicBool>,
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
        self.turntable.tell_no_more(&self.address, &self.id);
        let sudden = !self.let_go.load(Ordering::Relaxed);
        if let Some(shared) = self.shared.upgrade().filter(|_| sudden) {
            // One that was still starting is not there yet, and whoever started it says so.
            if shared.retire(&self.id) {
                self.log.write(reason.as_bytes(), Some(Level::Warn), None);
            }
        }
        // After that, so that whoever hears it gets another.
        self.over.send_replace(Some(reason));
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
                    minute.write(&self.log, text, None);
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

    fn write(&mut self, log: &Log, text: &str, level: Option<Level>) {
        if self.began.elapsed() > MINUTE {
            if self.dropped > 0 {
                let note = format!("({} lines were not shown)", self.dropped);
                log.write(note.as_bytes(), Some(Level::Warn), None);
            }
            *self = Self::new();
        }
        if self.dropped == 0 && text.len() <= self.left {
            self.left -= text.len();
            log.write(text.as_bytes(), level, None);
            return;
        }
        if self.dropped == 0 {
            let note = b"(it printed too much; the rest of this minute is not shown)";
            log.write(note, Some(Level::Warn), None);
        }
        self.dropped += 1;
    }
}
