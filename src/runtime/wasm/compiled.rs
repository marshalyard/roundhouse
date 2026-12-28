//! Compiled functions kept on disk, as loading one is much faster than compiling it again.
//!
//! Wasmtime runs these files without checking them, so they are only ever written here, in a
//! directory that nobody else may write to.

use wasmtime::component::Component;
use wasmtime::Engine;

use crate::config::Storage;
use crate::kept::{sha256, Kept};

pub(super) struct Compiled(Kept);

impl Compiled {
    pub(super) fn open(storage: &Storage) -> Result<Self, String> {
        Kept::open(storage, "compiled").map(Self)
    }

    /// Compiles `bytes`, unless that was done before.
    pub(super) fn component(&self, engine: &Engine, bytes: &[u8]) -> Result<Component, String> {
        let name = sha256(bytes);
        let path = self.0.path(&name);
        if path.exists() {
            // SAFETY: only `write` below puts files here, whole and made by Wasmtime itself.
            // Wasmtime refuses one made by another version or with other settings.
            if let Ok(component) = unsafe { Component::deserialize_file(engine, &path) } {
                return Ok(component);
            }
        }
        let component = super::compile(engine, bytes)?;
        let compiled = component.serialize().map_err(|error| error.to_string())?;
        self.0.write(&name, &compiled);
        Ok(component)
    }

    pub(super) fn tidy(&self) {
        self.0.tidy();
    }
}
