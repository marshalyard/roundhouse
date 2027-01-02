//! Runs WebAssembly components that export `wasi:http/incoming-handler`, with Wasmtime.
//!
//! Every call gets a fresh instance, which has no files, no sockets and only its own environment
//! variables. It can send requests only to the addresses it is allowed.

mod compiled;
mod outgoing;
mod output;

use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full, LengthLimitError};
use telegraph::outside::Origin;
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, ResourceLimiter, Store,
};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::p2::bindings::http::types::Scheme;
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::{Error, WasiHttpCtx, WasiHttpCtxView, WasiHttpView};

use super::answer::{self, Sink};
use super::output::Log;
use super::{about, CallError, Function, Ids, Limits, Runtime, Spec, Task, Usage};
use crate::config::{Code, Source, Storage};
use crate::kept::{sha256, Use};
use crate::registry::Fetcher;
use compiled::Compiled;
use outgoing::{Outgoing, Outside};
use output::Output;

/// How long a busy function runs before others get a turn.
const TURN: Duration = Duration::from_millis(10);
/// The most entries in the tables of one call, which a memory limit does not cover.
const TABLE_ENTRIES: usize = 100_000;
/// The most handles one call may hold, to requests, headers and the like. What is behind them is in
/// our memory and not the function's, at up to 128 KiB each.
const HANDLES: usize = 1000;

/// What the engine reserves when it is made, which cannot change later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Calls at once.
    pub calls: u32,
    /// The most bytes that a call of any function may use.
    pub memory: usize,
}

pub struct Wasm {
    engine: Engine,
    compiled: Option<Compiled>,
    fetcher: Arc<Fetcher>,
    outside: Arc<Outside>,
    /// Held while a function is compiled and started, for which there is room for one at a time.
    preparing: tokio::sync::Mutex<()>,
}

impl Wasm {
    /// Compiled functions are kept under `storage`, if there is one. What is in `internal` can be allowed
    /// to functions although it is not on the public internet.
    pub fn new(
        room: Room,
        storage: Option<&Storage>,
        fetcher: Arc<Fetcher>,
        internal: &[Origin],
    ) -> Result<Self, String> {
        // Every call can run while a function is prepared, which starts it once.
        let calls = room.calls + 1;
        let mut pool = PoolingAllocationConfig::default();
        // A component is made of several modules, each with its own instance and tables.
        pool.total_component_instances(calls)
            .total_stacks(calls)
            .total_core_instances(calls * 20)
            .total_tables(calls * 20)
            .table_elements(TABLE_ENTRIES)
            .total_memories(calls * 2)
            .max_memory_size(room.memory);
        let mut config = Config::new();
        config
            .epoch_interruption(true)
            .allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        let engine = Engine::new(&config).map_err(|error| format!("{error:#}"))?;

        // Ends when the engine is dropped.
        let weak = engine.weak();
        std::thread::spawn(move || {
            while let Some(engine) = weak.upgrade() {
                engine.increment_epoch();
                drop(engine);
                std::thread::sleep(TURN);
            }
        });
        Ok(Self {
            engine,
            compiled: storage.map(Compiled::open).transpose()?,
            fetcher,
            outside: Arc::new(Outside::new(internal).map_err(|problem| problem.to_string())?),
            preparing: tokio::sync::Mutex::default(),
        })
    }

    fn load(&self, bytes: &[u8], used: &mut Vec<Use>) -> Result<ProxyPre<State>, String> {
        let component = match &self.compiled {
            Some(compiled) => {
                let (component, by_us) = compiled.component(&self.engine, bytes)?;
                used.push(by_us);
                component
            }
            None => compile(&self.engine, bytes)?,
        };
        let mut linker = Linker::new(&self.engine);
        let pre = wasmtime_wasi::p2::add_to_linker_async(&mut linker)
            .and_then(|()| wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker))
            .and_then(|()| linker.instantiate_pre(&component))
            .and_then(ProxyPre::new);
        pre.map_err(|error| format!("cannot run it: {error:#}"))
    }
}

fn compile(engine: &Engine, bytes: &[u8]) -> Result<Component, String> {
    // Not `new`, which would also accept the text format.
    Component::from_binary(engine, bytes)
        .map_err(|error| format!("not a WebAssembly component: {error:#}"))
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|problem| format!("{}: {problem}", path.display()))
}

impl Runtime for Wasm {
    fn version(&self, source: &Source) -> Result<String, String> {
        match source {
            Source::Wasm(Code::File(path)) => {
                tokio::task::block_in_place(|| read(path).map(|bytes| sha256(&bytes)))
            }
            // Its digest is in its name.
            _ => Ok(String::new()),
        }
    }

    fn tidy(&self) {
        if let Some(compiled) = &self.compiled {
            compiled.tidy();
        }
    }

    fn prepare<'a>(&'a self, spec: &'a Spec) -> Task<'a, Result<Box<dyn Function>, String>> {
        Box::pin(async move {
            let Source::Wasm(code) = &spec.source else {
                return Err("this is not WebAssembly".into());
            };
            let (bytes, mut used) = match code {
                Code::File(path) => (read(path)?, Vec::new()),
                Code::Registry(reference) => self.fetcher.wasm(&spec.name, reference).await?,
            };
            let _one = self.preparing.lock().await;
            // Compiling is slow, and there is nothing else to do meanwhile.
            let pre = tokio::task::block_in_place(|| self.load(&bytes, &mut used))?;
            let function = WasmFunction {
                pre,
                log: Log::new(about(&spec.name), &spec.secrets),
                env: spec.env.clone().into_iter().collect(),
                allow_http: spec.allow_http.as_slice().into(),
                outside: self.outside.clone(),
                limits: spec.limits,
                _files: used,
            };
            // Finds out now, rather than at the first call, whether it fits the limits.
            let mut store = function.store(None, Arc::default());
            let start = function.pre.instantiate_async(&mut store);
            match tokio::time::timeout(spec.limits.time, start).await {
                Ok(Ok(_)) => {}
                Ok(Err(problem)) => return Err(format!("cannot start it: {problem:#}")),
                Err(_) => return Err("cannot start it: it took too long".into()),
            }
            Ok(Box::new(function) as Box<dyn Function>)
        })
    }
}

struct WasmFunction {
    pre: ProxyPre<State>,
    env: Vec<(String, String)>,
    log: Log,
    allow_http: Arc<[Origin]>,
    outside: Arc<Outside>,
    limits: Limits,
    /// Kept for as long as it is.
    _files: Vec<Use>,
}

impl Function for WasmFunction {
    fn call(
        &self,
        request: Request<Bytes>,
        ids: Arc<Ids>,
        usage: Arc<Usage>,
        to: Option<Arc<Sink>>,
    ) -> Task<'_, Result<Response<Bytes>, CallError>> {
        Box::pin(async move {
            // Stops a function that waits. One that is busy gives way at every turn, and so is
            // stopped here too.
            tokio::time::timeout(
                self.limits.time,
                self.run(request, ids, usage, to.as_deref()),
            )
            .await
            .unwrap_or(Err(CallError::TimedOut))
        })
    }
}

impl WasmFunction {
    fn store(&self, ids: Option<Arc<Ids>>, usage: Arc<Usage>) -> Store<State> {
        let output = Output::new(self.log.clone(), ids);
        let mut table = ResourceTable::new();
        table.set_max_capacity(HANDLES);
        let wasi = WasiCtx::builder()
            .envs(&self.env)
            .stdout(output.clone())
            .stderr(output.clone())
            .build();
        let state = State {
            wasi,
            http: WasiHttpCtx::new(),
            outgoing: Outgoing::new(self.allow_http.clone(), self.outside.clone(), output),
            table,
            memory: Memory {
                used: 0,
                limit: self.limits.memory,
                usage,
            },
        };
        let mut store = Store::new(self.pre.engine(), state);
        store.limiter(|state| &mut state.memory);
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        store
    }

    async fn run(
        &self,
        request: Request<Bytes>,
        ids: Arc<Ids>,
        usage: Arc<Usage>,
        to: Option<&Sink>,
    ) -> Result<Response<Bytes>, CallError> {
        let crashed = |error: wasmtime::Error| CallError::Crashed(error.root_cause().to_string());
        let mut store = self.store(Some(ids), usage);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let request = request.map(|body| Full::new(body).map_err(no_error));
        let mut http = store.data_mut().http();
        let request = http
            .new_incoming_request(Scheme::Http, request)
            .map_err(crashed)?;
        let respond = http.new_response_outparam(sender).map_err(crashed)?;
        let proxy = self.pre.instantiate_async(&mut store).await;
        let proxy = proxy.map_err(crashed)?;

        // Owns the store, which goes when the function ends. It holds the sender of a response that
        // the function never gave, and would be waited for otherwise.
        let handler = async move {
            let handler = proxy.wasi_http_incoming_handler();
            let ended = handler.call_handle(&mut store, request, respond).await;
            ended.map_err(crashed)
        };
        // Read while the function runs, as it may wait for its body to be taken.
        let response = async {
            let response = match receiver.await {
                Ok(Ok(response)) => response,
                Ok(Err(code)) => {
                    return Err(CallError::Crashed(format!("it answered with {code:?}")))
                }
                Err(_) => return Err(CallError::Crashed("it did not answer".into())),
            };
            match answer::read(response, self.limits.response, to).await {
                Ok(response) => Ok(response),
                Err(problem) if problem.is::<LengthLimitError>() => {
                    Err(CallError::ResponseTooLarge)
                }
                Err(problem) => Err(CallError::Crashed(problem.to_string())),
            }
        };
        // Waits for both, so that a crash after answering is not taken for success.
        let ((), response) = tokio::try_join!(handler, response)?;
        Ok(response)
    }
}

/// Reading a body that is already here cannot fail.
fn no_error(never: Infallible) -> Error {
    match never {}
}

/// What belongs to one call.
struct State {
    wasi: WasiCtx,
    http: WasiHttpCtx,
    outgoing: Outgoing,
    table: ResourceTable,
    memory: Memory,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for State {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.outgoing,
        }
    }
}

/// Counts all the memories of a call against one limit.
struct Memory {
    used: usize,
    limit: usize,
    usage: Arc<Usage>,
}

impl ResourceLimiter for Memory {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let used = self.used.saturating_add(desired.saturating_sub(current));
        let fits = used <= self.limit;
        if fits {
            self.used = used;
            self.usage.memory(used);
        }
        Ok(fits)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= TABLE_ENTRIES)
    }
}
