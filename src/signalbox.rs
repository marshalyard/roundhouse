//! Takes the functions from signalbox. It says which there are, one at a time, and keeps the connection
//! open for what changes; telegraph holds a copy on disk and tells signalbox what became of each.
//!
//! Fetching code can take minutes, so it is done beside the connection, and each function on its own.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::Value;
use telegraph::client::http;
use telegraph::connection::{Apply, Id, Item, Progress, Server, Times};
use telegraph::guard::component;
use telegraph::identity::Identity;
use telegraph::tenant::key;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{self, named, Function, Signalbox};
use crate::runtime::wasm::Wasm;
use crate::runtime::Runtime;
use crate::server::{Hosted, State};

/// The signalbox of the config, to be followed by `me`.
pub fn to_follow(signalbox: &Signalbox, me: Identity) -> std::io::Result<Server> {
    let plain = signalbox.url.scheme_str() == Some("http");
    Ok(Server {
        url: signalbox.url.clone(),
        client: http(!plain)?.0,
        identity: me,
        name: component("signalbox").expect("a name"),
        key: signalbox.key.clone(),
        times: Times::default(),
    })
}

/// Serves what signalbox says.
pub struct Told {
    signalbox: Signalbox,
    server: config::Server,
    state: Arc<State>,
    wasm: Arc<Wasm>,
    /// While the copy on disk is loaded, before anything is answered. Each is waited for then.
    starting: Arc<AtomicBool>,
    jobs: BTreeMap<Id, Job>,
    ended: mpsc::UnboundedReceiver<Ended>,
    end: mpsc::UnboundedSender<Ended>,
}

/// The loading of one function.
struct Job {
    spec: Value,
    /// Absent once it has ended.
    running: Option<JoinHandle<()>>,
    loaded: Option<Result<Hosted, String>>,
    /// Why it failed before, if it is tried again. It goes on being refused until it works.
    failed: Option<String>,
}

struct Ended {
    id: Id,
    spec: Value,
    loaded: Result<Hosted, String>,
}

impl Told {
    pub fn new(
        signalbox: Signalbox,
        server: &config::Server,
        state: Arc<State>,
        wasm: Arc<Wasm>,
        starting: Arc<AtomicBool>,
    ) -> Self {
        let (end, ended) = mpsc::unbounded_channel();
        Self {
            signalbox,
            server: server.clone(),
            state,
            wasm,
            starting,
            jobs: BTreeMap::new(),
            ended,
            end,
        }
    }

    fn read(&self, item: &Item) -> Result<(String, Function), String> {
        if item.id.kind != "function" {
            return Err(format!("this roundhouse knows no `{}`", item.id.kind));
        }
        let env = |name: &str| std::env::var(name).ok();
        let most = self.server.max_memory;
        self.signalbox
            .function(&item.id.name, &item.spec, most, &env)
    }

    fn serve(&mut self, name: &str, function: Hosted) {
        self.state.put(name, Some(function));
        self.wasm.tidy();
    }

    /// Ends the loading of a function that is no longer wanted.
    fn forget(&mut self, id: &Id) {
        if let Some(handle) = self.jobs.remove(id).and_then(|job| job.running) {
            handle.abort();
        }
    }

    /// Loads in the background. [`Apply::ended`] says when it is done.
    fn start(&mut self, item: &Item, name: String, function: Function, failed: Option<String>) {
        let wasm = self.wasm.clone();
        let response = self.server.max_response_size;
        let old = self.state.loaded().functions.get(&name).cloned();
        let (end, id, spec) = (self.end.clone(), item.id.clone(), item.spec.clone());
        let running = tokio::spawn(async move {
            let loaded = Hosted::load(&*wasm, &name, &function, response, old.as_ref()).await;
            let _ = end.send(Ended { id, spec, loaded });
        });
        let job = Job {
            spec: item.spec.clone(),
            running: Some(running),
            loaded: None,
            failed,
        };
        self.jobs.insert(item.id.clone(), job);
    }
}

impl Apply for Told {
    async fn set(&mut self, item: &Item) -> Result<Progress, String> {
        let working = || Ok(Progress::Working("fetching its code".into()));
        let same = self
            .jobs
            .get_mut(&item.id)
            .filter(|job| job.spec == item.spec);
        let mut failed = None;
        if let Some(job) = same {
            match job.loaded.take() {
                Some(Ok(function)) => {
                    let (name, _) = self.read(item)?;
                    self.jobs.remove(&item.id);
                    self.serve(&name, function);
                    return Ok(Progress::Done);
                }
                Some(Err(reason)) => {
                    job.running = None;
                    job.failed = Some(reason.clone());
                    return Err(reason);
                }
                None if job.running.is_some() => {
                    return job.failed.clone().map_or_else(working, Err);
                }
                None => failed.clone_from(&job.failed),
            }
        }
        self.forget(&item.id);
        let (name, function) = self.read(item)?;
        if self.starting.load(Ordering::Relaxed) {
            let response = self.server.max_response_size;
            let loaded = Hosted::load(&*self.wasm, &name, &function, response, None).await?;
            self.serve(&name, loaded);
            return Ok(Progress::Done);
        }
        self.start(item, name, function, failed.clone());
        failed.map_or_else(working, Err)
    }

    async fn remove(&mut self, id: &Id) -> Result<Progress, String> {
        self.forget(id);
        if let Ok((tenant, own)) = named(&id.name) {
            self.state.put(&key(&tenant, &own), None);
            self.wasm.tidy();
        }
        Ok(Progress::Done)
    }

    // Dropped and called again often, so nothing is awaited after something was taken.
    async fn ended(&mut self) -> Id {
        loop {
            let Some(ended) = self.ended.recv().await else {
                // `end` is held here, so this is not reached.
                return std::future::pending().await;
            };
            // One that was replaced meanwhile says nothing about what is wanted now.
            let job = self.jobs.get_mut(&ended.id);
            if let Some(job) = job.filter(|job| job.spec == ended.spec) {
                job.loaded = Some(ended.loaded);
                return ended.id;
            }
        }
    }
}
