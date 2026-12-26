//! Runs WebAssembly components that export `wasi:http/incoming-handler`, with Wasmtime.
//!
//! Every call gets a fresh instance, which has no files, no sockets, no way to send requests and
//! only its own environment variables.

mod compiled;
mod output;

use std::convert::Infallible;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, ResourceLimiter, Store,
};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::p2::bindings::http::types::Scheme;
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::{
    Error, RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView,
};

use super::{CallError, Function, Limits, Runtime, Spec, Task};
use crate::config::Source;
use compiled::Compiled;
use output::Output;

/// How long a busy function runs before others get a turn.
const TURN: Duration = Duration::from_millis(10);
/// The most entries in the tables of one call, which a memory limit does not cover.
const TABLE_ENTRIES: usize = 100_000;
/// The most handles one call may hold, to requests, headers and the like. What is behind them is in
/// our memory and not the function's, at up to 128 KiB each.
const HANDLES: usize = 1000;

pub struct Wasm {
    engine: Engine,
    compiled: Option<Compiled>,
}

impl Wasm {
    /// Has room for `calls` at once, using up to `memory` bytes each. Compiled functions are kept
    /// under `storage`, if there is one.
    pub fn new(calls: u32, memory: usize, storage: Option<PathBuf>) -> Result<Self, String> {
        let mut pool = PoolingAllocationConfig::default();
        // A component is made of several modules, each with its own instance and tables.
        pool.total_component_instances(calls)
            .total_stacks(calls)
            .total_core_instances(calls * 20)
            .total_tables(calls * 20)
            .table_elements(TABLE_ENTRIES)
            .total_memories(calls * 2)
            .max_memory_size(memory);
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
        })
    }

    fn load(&self, path: &PathBuf) -> Result<ProxyPre<State>, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let component = match &self.compiled {
            Some(compiled) => compiled.component(&self.engine, &bytes)?,
            None => compile(&self.engine, &bytes)?,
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

impl Runtime for Wasm {
    fn prepare<'a>(&'a self, spec: &'a Spec) -> Task<'a, Result<Box<dyn Function>, String>> {
        Box::pin(async move {
            let Source::Wasm(path) = &spec.source;
            // Compiling is slow, and there is nothing else to do meanwhile.
            let pre = tokio::task::block_in_place(|| self.load(path))?;
            let function = WasmFunction {
                pre,
                name: spec.name.as_str().into(),
                env: spec.env.clone().into_iter().collect(),
                limits: spec.limits,
            };
            // Finds out now, rather than at the first call, whether it fits the limits.
            let mut store = function.store();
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
    name: Arc<str>,
    env: Vec<(String, String)>,
    limits: Limits,
}

impl Function for WasmFunction {
    fn call(&self, request: Request<Bytes>) -> Task<'_, Result<Response<Bytes>, CallError>> {
        Box::pin(async move {
            // Stops a function that waits. One that is busy gives way at every turn, and so is
            // stopped here too.
            tokio::time::timeout(self.limits.time, self.run(request))
                .await
                .unwrap_or(Err(CallError::TimedOut))
        })
    }
}

impl WasmFunction {
    fn store(&self) -> Store<State> {
        let output = Output::new(self.name.clone());
        let mut table = ResourceTable::new();
        table.set_max_capacity(HANDLES);
        let wasi = WasiCtx::builder()
            .envs(&self.env)
            .stdout(output.clone())
            .stderr(output)
            .build();
        let state = State {
            wasi,
            http: WasiHttpCtx::new(),
            hooks: NoRequests,
            table,
            memory: Memory {
                used: 0,
                limit: self.limits.memory,
            },
        };
        let mut store = Store::new(self.pre.engine(), state);
        store.limiter(|state| &mut state.memory);
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        store
    }

    async fn run(&self, request: Request<Bytes>) -> Result<Response<Bytes>, CallError> {
        let crashed = |error: wasmtime::Error| CallError::Crashed(error.root_cause().to_string());
        let mut store = self.store();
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
            let (head, body) = response.into_parts();
            match Limited::new(body, self.limits.response).collect().await {
                Ok(body) => Ok(Response::from_parts(head, body.to_bytes())),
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
    hooks: NoRequests,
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
            hooks: &mut self.hooks,
        }
    }
}

/// Refuses every request a function tries to send.
struct NoRequests;

type Sent = (
    Response<WasiBody>,
    Box<dyn Future<Output = Result<(), Error>> + Send>,
);

impl WasiHttpHooks for NoRequests {
    fn send_request(
        &mut self,
        _request: Request<WasiBody>,
        _options: Option<RequestOptions>,
        _done: Box<dyn Future<Output = Result<(), Error>> + Send>,
    ) -> Box<dyn Future<Output = Result<Sent, Error>> + Send> {
        Box::new(async { Err(Error::HttpRequestDenied) })
    }
}

/// Counts all the memories of a call against one limit.
struct Memory {
    used: usize,
    limit: usize,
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
