//! Compiled functions kept on disk, as loading one is much faster than compiling it again.
//!
//! Wasmtime runs these files without checking them, so they are only ever written here, in a
//! directory that nobody else may write to.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use wasmtime::component::Component;
use wasmtime::Engine;

use crate::config::Storage;

pub(super) struct Compiled {
    dir: PathBuf,
    /// How long a file is kept after it was last used.
    ttl: Duration,
    /// The names of the files in use.
    used: Mutex<BTreeSet<String>>,
}

impl Compiled {
    pub(super) fn open(storage: &Storage) -> Result<Self, String> {
        let dir = storage.path.join("compiled");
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
        Ok(Self {
            dir,
            ttl: storage.compiled_ttl,
            used: Mutex::default(),
        })
    }

    /// Compiles `bytes`, unless that was done before.
    pub(super) fn component(&self, engine: &Engine, bytes: &[u8]) -> Result<Component, String> {
        let mut name = String::new();
        for byte in Sha256::digest(bytes) {
            let _ = write!(name, "{byte:02x}");
        }
        let path = self.dir.join(&name);
        let used = self.used.lock();
        used.unwrap_or_else(PoisonError::into_inner).insert(name);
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

    /// Removes the files that have not been used for a while. A problem costs only space or time.
    pub(super) fn tidy(&self) {
        let now = SystemTime::now();
        let used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        // The time a file was changed says when it was last used, also after a restart.
        for name in used.iter() {
            let file = OpenOptions::new().write(true).open(self.dir.join(name));
            let _ = file.and_then(|file| file.set_modified(now));
        }
        let Ok(files) = fs::read_dir(&self.dir) else {
            return;
        };
        for file in files.flatten() {
            let name = file.file_name();
            let Some(name) = name.to_str().filter(|name| ours(name)) else {
                continue;
            };
            let changed = file.metadata().and_then(|about| about.modified());
            let age = changed.ok().and_then(|then| now.duration_since(then).ok());
            if !used.contains(name) && age.is_some_and(|age| age > self.ttl) {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}

/// Whether a file was written here, going by its name, finished or not.
fn ours(name: &str) -> bool {
    let hash = name.split('.').next().unwrap_or_default();
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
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
