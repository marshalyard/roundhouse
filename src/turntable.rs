//! Asks turntable for instances, and its gate for a way to them. Both are behind files that only this
//! component can open.
//!
//! turntable alone decides what an instance may do. Here is only when there is one.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use serde::Deserialize;
use serde_json::{json, Value};
use telegraph::client::{describe, once};
use telegraph::tenant::key;
use telegraph::{info, warn};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout, Instant};

use crate::config;
use crate::used::Used;

/// Stopping an instance takes up to 10 s, and the engine may be busy.
const PATIENCE: Duration = Duration::from_secs(45);
const MOST_ANSWER: usize = 4 << 20;
/// How often turntable hears from us. After a minute without, it removes everything.
const EVERY: Duration = Duration::from_secs(10);
/// How often it is looked for while it is away.
const SOON: Duration = Duration::from_secs(2);
/// How often a fetch is asked about.
const FETCHING: Duration = Duration::from_millis(250);
/// How often a gate that is away is tried.
const KNOCK: Duration = Duration::from_millis(100);
/// How long the gate may take after the time that it was given: for its last try, and a bit.
const LAST_TRY: Duration = Duration::from_millis(1500);
/// How long what the gate refused waits for its instance to be known.
const EARLY: Duration = Duration::from_secs(5);
const MOST_EARLY: usize = 64;
/// A longer answer of the gate is not one.
const LONGEST_LINE: usize = 512;

/// Why something was not done.
#[derive(Debug, Clone)]
pub enum Problem {
    /// turntable, its engine or its gate is not there, which is nobody's fault who asks.
    Away(String),
    Refused(StatusCode, String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Away(text) => write!(to, "turntable: {text}"),
            Self::Refused(_, text) => write!(to, "turntable refused it: {text}"),
        }
    }
}

type Result<T> = std::result::Result<T, Problem>;

/// Instances belong to it, and are removed when it is over.
#[derive(Debug, Deserialize)]
pub struct Session {
    #[serde(rename = "session")]
    id: String,
    /// Of the engine's machine, as Linux names it.
    pub architecture: String,
    pub limits: Limits,
}

#[derive(Debug, Deserialize)]
pub struct Limits {
    pub memory_per_instance: u64,
}

/// An instance that was started, which does not mean that it listens.
#[derive(Debug, Deserialize)]
pub struct Started {
    pub id: String,
    pub address: String,
}

/// Gets what the gate refused one instance.
type Listener = Box<dyn FnMut(&str) + Send>;

#[derive(Default)]
struct Refusals {
    /// By the address of the instance, with its ID, as another can get the address later.
    listeners: HashMap<String, (String, Listener)>,
    /// Of addresses that nobody has yet: a program can call out before we know that it was started.
    early: VecDeque<(Instant, String, String)>,
}

pub struct Turntable {
    pub used: Arc<Used>,
    /// The processor time of each instance, in ms, as far as it was counted.
    counted: Mutex<HashMap<String, u64>>,
    refusals: Mutex<Refusals>,
    settings: config::Turntable,
    session: tokio::sync::Mutex<Option<Arc<Session>>>,
    /// Why no function can run in a container at the moment, if none can.
    trouble: Mutex<Option<String>>,
    /// Set at the end, when everything is stopped at once.
    closed: AtomicBool,
}

impl Turntable {
    /// What instances use is added to `used`.
    pub fn new(settings: config::Turntable, used: Arc<Used>) -> Arc<Self> {
        Arc::new(Self {
            used,
            counted: Mutex::default(),
            refusals: Mutex::default(),
            settings,
            session: tokio::sync::Mutex::default(),
            trouble: Mutex::default(),
            closed: AtomicBool::new(false),
        })
    }

    /// Sends one request, and gives its answer as soon as it starts.
    async fn open(
        &self,
        method: Method,
        path: &str,
        session: Option<&Session>,
        body: Option<&Value>,
    ) -> Result<Response<Incoming>> {
        let away = |text: String| Problem::Away(text);
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "turntable");
        if let Some(session) = session {
            request = request.header("session", &session.id);
        }
        let body = body.map(Value::to_string).unwrap_or_default();
        let request = request.body(Full::new(Bytes::from(body)));
        let request = request.map_err(|problem| away(problem.to_string()))?;
        let socket = &self.settings.socket;
        let answer = async {
            let stream = UnixStream::connect(socket).await;
            let stream =
                stream.map_err(|problem| away(format!("{}: {problem}", socket.display())))?;
            let answer = once(stream, request).await;
            answer.map_err(|problem| away(describe(&problem)))
        };
        let answer = timeout(PATIENCE, answer).await;
        let answer = answer.unwrap_or_else(|_| Err(away("no answer in time".into())))?;
        let status = answer.status();
        if status.is_success() {
            return Ok(answer);
        }
        let text = String::from_utf8_lossy(&whole(answer).await?)
            .trim()
            .to_string();
        Err(match status {
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE => Problem::Away(text),
            _ => Problem::Refused(status, text),
        })
    }

    /// The session that is on, or a new one.
    pub async fn session(&self) -> Result<Arc<Session>> {
        let mut session = self.session.lock().await;
        if let Some(session) = &*session {
            return Ok(session.clone());
        }
        let begun = self.open(Method::POST, "/v1/session", None, None).await;
        // Whatever it is, no function can do anything about it.
        let begun = begun.map_err(|problem| match problem {
            Problem::Refused(_, text) => Problem::Away(text),
            away @ Problem::Away(_) => away,
        })?;
        let begun = Arc::new(parse::<Session>(&whole(begun).await?)?);
        *session = Some(begun.clone());
        Ok(begun)
    }

    /// Notes that `over` is over, as someone else began one or we were not heard for too long.
    async fn lose(&self, over: &Arc<Session>) {
        let mut session = self.session.lock().await;
        session.take_if(|session| Arc::ptr_eq(session, over));
    }

    /// Asks within the session, and begins another if it is over.
    async fn ask(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Bytes> {
        let session = self.session().await?;
        let answer = self.open(method.clone(), path, Some(&session), body).await;
        let answer = match answer {
            Err(Problem::Refused(StatusCode::CONFLICT, _)) => {
                self.lose(&session).await;
                let session = self.session().await?;
                self.open(method, path, Some(&session), body).await?
            }
            answer => answer?,
        };
        whole(answer).await
    }

    /// Whether it can start instances, without disturbing anyone.
    pub async fn ready(&self) -> Result<()> {
        let answer = self.open(Method::GET, "/readyz", None, None).await?;
        whole(answer).await.map(|_| ())
    }

    /// Has an image fetched, and waits until it is there. `wanted` is made anew each time, as a token in
    /// it does not last.
    pub async fn fetch(
        &self,
        wanted: impl Fn() -> std::result::Result<Value, String>,
    ) -> Result<()> {
        let failed = |text: String| Problem::Refused(StatusCode::UNPROCESSABLE_ENTITY, text);
        loop {
            let wanted = wanted().map_err(failed)?;
            match self.ask(Method::PUT, "/v1/images", Some(&wanted)).await {
                Ok(answer) => {
                    let answer: Value = parse(&answer)?;
                    match answer["state"].as_str() {
                        Some("ready") => return Ok(()),
                        Some("fetching") => {}
                        _ => {
                            let problem = answer["problem"].as_str();
                            let problem = problem.unwrap_or("the image was not fetched");
                            return Err(failed(problem.into()));
                        }
                    }
                }
                // As many as it fetches at once are on their way.
                Err(Problem::Refused(StatusCode::TOO_MANY_REQUESTS, _)) => {}
                Err(problem) => return Err(problem),
            }
            sleep(FETCHING).await;
        }
    }

    /// Starts an instance. `CONFLICT` means that the image is not there, or the session over, and
    /// [`Turntable::fetch`] helps with both.
    pub async fn start(&self, wanted: &Value) -> Result<Started> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Problem::Away("roundhouse is stopping".into()));
        }
        let session = self.session().await?;
        let (path, body) = ("/v1/instances", Some(wanted));
        let answer = self.open(Method::POST, path, Some(&session), body).await?;
        parse(&whole(answer).await?)
    }

    /// What an instance writes, as it comes.
    pub async fn output(&self, id: &str) -> Result<Response<Incoming>> {
        let session = self.session().await?;
        let path = format!("/v1/instances/{id}/output");
        self.open(Method::GET, &path, Some(&session), None).await
    }

    /// Stops an instance, in the background. It is tried until turntable is there.
    pub fn stop(self: &Arc<Self>, id: String) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let turntable = self.clone();
        runtime.spawn(async move {
            while let Err(Problem::Away(problem)) = turntable.remove(&id).await {
                warn!("cannot stop an instance yet: {problem}");
                sleep(EVERY).await;
            }
        });
    }

    /// Stops an instance and waits for that.
    pub async fn remove(&self, id: &str) -> Result<()> {
        let session = self.session().await?;
        let path = format!("/v1/instances/{id}");
        // That it is gone, or its session over, is as good.
        let answer = self.open(Method::DELETE, &path, Some(&session), None);
        whole(answer.await?).await.map(|_| ())
    }

    /// Stops all instances, and waits for that. None can be started any more.
    pub async fn close(self: &Arc<Self>) {
        self.closed.store(true, Ordering::Relaxed);
        let Some(session) = self.session.lock().await.clone() else {
            return;
        };
        let all = self.open(Method::GET, "/v1/instances", Some(&session), None);
        let all = async { parse::<Vec<Value>>(&whole(all.await?).await?) };
        // turntable removes what is left after a minute.
        let all = all.await.unwrap_or_default();
        let mut stopping = JoinSet::new();
        for id in all.iter().filter_map(|one| one["id"].as_str()) {
            let (turntable, id) = (self.clone(), id.to_string());
            stopping.spawn(async move { turntable.remove(&id).await });
        }
        stopping.join_all().await;
    }

    /// Counts the processor time that is new since the last time.
    fn count(&self, all: &[Value]) {
        let mut counted = self.counted.lock().unwrap_or_else(PoisonError::into_inner);
        let before = std::mem::take(&mut *counted);
        for one in all {
            let text = |name: &str| one[name].as_str();
            let (Some(id), Some(tenant), Some(function)) =
                (text("id"), text("tenant"), text("function"))
            else {
                continue;
            };
            let known = before.get(id).copied().unwrap_or(0);
            // Absent from one that has ended.
            let now = one["processor_ms"].as_u64().unwrap_or(0).max(known);
            if now > known {
                self.used
                    .add(&key(tenant, function), "processor_ms", now - known);
            }
            counted.insert(id.into(), now);
        }
    }

    /// Tells turntable that we are there, and looks whether it and its gate are.
    pub async fn look(&self) {
        let gate = &self.settings.gate;
        let found = async {
            let heard = self.ask(Method::GET, "/v1/instances", None).await;
            let heard = heard.and_then(|all| parse::<Vec<Value>>(&all));
            self.count(&heard.map_err(|problem| problem.to_string())?);
            let there = UnixStream::connect(gate).await;
            there.map_err(|problem| format!("turntable's gate: {}: {problem}", gate.display()))?;
            Ok::<_, String>(())
        };
        let found = found.await.err();
        let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        match (&*trouble, &found) {
            (None, Some(problem)) => warn!("no function can run in a container: {problem}"),
            (Some(_), None) => info!("functions can run in containers again"),
            _ => {}
        }
        *trouble = found;
    }

    /// Goes on with [`Turntable::look`] for as long as it runs.
    pub async fn follow(self: Arc<Self>) {
        loop {
            sleep(if self.trouble().is_some() {
                SOON
            } else {
                EVERY
            })
            .await;
            self.look().await;
        }
    }

    fn refusals(&self) -> MutexGuard<'_, Refusals> {
        self.refusals.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has `listener` get what the gate refuses the instance `id`, which has this address.
    pub fn tell(&self, address: &str, id: &str, mut listener: impl FnMut(&str) + Send + 'static) {
        let mut refusals = self.refusals();
        refusals.early.retain(|(when, whose, refusal)| {
            let its = whose == address && when.elapsed() < EARLY;
            if its {
                listener(refusal);
            }
            !its
        });
        let listener = (id.to_string(), Box::new(listener) as Listener);
        refusals.listeners.insert(address.into(), listener);
    }

    pub fn tell_no_more(&self, address: &str, id: &str) {
        let mut refusals = self.refusals();
        let found = refusals.listeners.get(address);
        if found.is_some_and(|(whose, _)| whose == id) {
            refusals.listeners.remove(address);
        }
    }

    /// Passes on what the gate refuses, for as long as it runs.
    pub async fn hear(self: Arc<Self>) {
        loop {
            // That the gate is away is said by `look`.
            let _ = self.listen().await;
            sleep(SOON).await;
        }
    }

    async fn listen(&self) -> io::Result<()> {
        let mut stream = UnixStream::connect(&self.settings.gate).await?;
        stream.write_all(b"refusals\n").await?;
        let mut lines = BufReader::new(stream).lines();
        // An older gate does not know this, and says so.
        if lines.next_line().await?.as_deref() != Some("ok") {
            return Ok(());
        }
        while let Some(line) = lines.next_line().await? {
            let Some((address, refusal)) = line.split_once(' ') else {
                continue;
            };
            let mut refusals = self.refusals();
            if let Some((_, listener)) = refusals.listeners.get_mut(address) {
                listener(refusal);
                continue;
            }
            if refusals.early.len() == MOST_EARLY {
                refusals.early.pop_front();
            }
            let early = (Instant::now(), address.into(), refusal.into());
            refusals.early.push_back(early);
        }
        Ok(())
    }

    /// What was in the way when it was last looked.
    pub fn trouble(&self) -> Option<String> {
        let trouble = self.trouble.lock();
        trouble.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// A connection to an instance, as soon as it takes one. It is tried until `until`.
    pub async fn connect(&self, address: &str, port: u16, until: Instant) -> Result<UnixStream> {
        loop {
            let problem = match knock(&self.settings.gate, address, port, until).await {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(reason)) => {
                    return Err(Problem::Refused(StatusCode::SERVICE_UNAVAILABLE, reason))
                }
                Err(problem) => problem,
            };
            // It may just be starting again.
            if Instant::now() + KNOCK > until {
                let gate = self.settings.gate.display();
                return Err(Problem::Away(format!("its gate: {gate}: {problem}")));
            }
            sleep(KNOCK).await;
        }
    }
}

/// Asks the gate once. The inner error is its own answer.
async fn knock(
    gate: &Path,
    address: &str,
    port: u16,
    until: Instant,
) -> io::Result<std::result::Result<UnixStream, String>> {
    let mut stream = UnixStream::connect(gate).await?;
    let patience = until.saturating_duration_since(Instant::now());
    let line = format!("{address} {port} {}\n", patience.as_millis());
    stream.write_all(line.as_bytes()).await?;
    // Byte by byte, as what follows is the instance's.
    let answer = async {
        let mut line = Vec::new();
        while line.len() < LONGEST_LINE {
            match stream.read_u8().await? {
                b'\n' => break,
                byte => line.push(byte),
            }
        }
        Ok::<_, io::Error>(String::from_utf8_lossy(&line).into_owned())
    };
    let answer = timeout(patience + LAST_TRY, answer).await;
    let answer = answer.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    Ok(match answer.strip_prefix("no ") {
        _ if answer == "ok" => Ok(stream),
        Some(reason) => Err(reason.into()),
        None => Err(format!("the gate said `{answer}`")),
    })
}

async fn whole(answer: Response<Incoming>) -> Result<Bytes> {
    let body = Limited::new(answer.into_body(), MOST_ANSWER).collect();
    let body = timeout(PATIENCE, body).await;
    let body = body.map_err(|_| Problem::Away("its answer did not end".into()))?;
    let body = body.map_err(|problem| Problem::Away(problem.to_string()))?;
    Ok(body.to_bytes())
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let parsed = serde_json::from_slice(bytes);
    parsed.map_err(|problem| Problem::Away(format!("it answered something else: {problem}")))
}

/// How an instance ended, by the last line of its output.
pub fn ending(ended: &Value) -> String {
    if ended["out_of_memory"] == json!(true) {
        return "it was out of memory".into();
    }
    match ended["code"].as_i64() {
        // The engine does not always notice why.
        Some(137) => "it ended with code 137: killed, perhaps because it was out of memory".into(),
        Some(127) => "it ended with code 127; is its command in the image?".into(),
        Some(code) => format!("it ended with code {code}"),
        None => "it was stopped".into(),
    }
}
