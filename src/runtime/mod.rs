//! What every runtime has to do, whatever it runs.

pub mod wasm;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response};

use crate::config::{Origin, Source};

/// An `async fn` of a trait whose implementations are chosen while running.
pub type Task<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One way of running functions.
pub trait Runtime: Send + Sync {
    /// Loads and checks a function, once, before it is called.
    fn prepare<'a>(&'a self, spec: &'a Spec) -> Task<'a, Result<Box<dyn Function>, String>>;
}

/// A function that is ready to be called.
pub trait Function: Send + Sync {
    /// Makes one call. Dropping the task stops the work.
    fn call(&self, request: Request<Bytes>) -> Task<'_, Result<Response<Bytes>, CallError>>;
}

/// A function to prepare.
#[derive(Debug, Clone)]
pub struct Spec {
    pub name: String,
    pub source: Source,
    pub env: BTreeMap<String, String>,
    /// Where it may send HTTP requests. Every other request is refused.
    pub allow_http: Vec<Origin>,
    pub limits: Limits,
}

/// What one call may use.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub time: Duration,
    pub memory: usize,
    pub response: usize,
}

/// Why a call gave no response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// It failed, ran out of memory or did not answer.
    Crashed(String),
    TimedOut,
    ResponseTooLarge,
}
