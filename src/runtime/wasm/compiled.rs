//! Compiled functions kept on disk, as loading one is much faster than compiling it again.
//!
//! Wasmtime runs these files without checking them, so they are only ever written here, in a
//! directory that nobody else may write to.

use std::fmt::Write as _;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use wasmtime::component::Component;
use wasmtime::Engine;

pub(super) struct Compiled(PathBuf);

impl Compiled {
    pub(super) fn open(storage: PathBuf) -> Result<Self, String> {
        let dir = storage.join("compiled");
        let failed = |error: io::Error| format!("{}: {error}", dir.display());
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(failed)?;
        let mode = fs::metadata(&dir).map_err(failed)?.permissions().mode();
        if mode & 0o022 != 0 {
            return Err(format!(
                "{}: others can write to it, and what is in it is run as it is; `chmod 700` it",
                dir.display()
            ));
        }
        Ok(Self(dir))
    }

    /// Compiles `bytes`, unless that was done before.
    pub(super) fn component(&self, engine: &Engine, bytes: &[u8]) -> Result<Component, String> {
        let mut name = String::new();
        for byte in Sha256::digest(bytes) {
            let _ = write!(name, "{byte:02x}");
        }
        let path = self.0.join(name);
        if path.exists() {
            // SAFETY: only `write` below puts files here, whole and made by Wasmtime itself.
            // Wasmtime refuses one made by another version or with other settings.
            if let Ok(component) = unsafe { Component::deserialize_file(engine, &path) } {
                return Ok(component);
            }
        }
        let component = super::compile(engine, bytes)?;
        let compiled = component.serialize().map_err(|error| error.to_string())?;
        // Without it the next start is slower, and that is all.
        if let Err(problem) = write(&path, &compiled) {
            eprintln!("warning: cannot keep {}: {problem}", path.display());
        }
        Ok(component)
    }
}

/// Puts a file in place whole, or not at all.
fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let unfinished = path.with_extension(format!("{}.part", std::process::id()));
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&unfinished)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&unfinished, path));
    if written.is_err() {
        let _ = fs::remove_file(&unfinished);
    }
    written
}
