//! Files that are kept while they are used, and for a while after: compiled functions, and code from
//! a registry.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use telegraph::warn;

use crate::config::Storage;

/// A directory with files whose names start with the hash of what they come from.
pub struct Kept {
    dir: PathBuf,
    /// How long a file is kept after it was last used.
    ttl: Duration,
    /// The files in use, by name.
    used: Mutex<BTreeMap<String, Weak<()>>>,
}

/// A file is in use for as long as someone has this.
#[derive(Clone)]
pub struct Use(#[allow(dead_code)] Arc<()>);

impl Kept {
    /// Nobody else may write to the directory, as what is in it is run.
    pub fn open(storage: &Storage, name: &str) -> Result<Self, String> {
        let dir = storage.path.join(name);
        let failed = |error: io::Error| format!("{}: {error}", dir.display());
        make_dir(&dir).map_err(failed)?;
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

    /// Where the file called `name` is, or would be. It is not removed while the [`Use`] is there.
    pub fn path(&self, name: &str) -> (PathBuf, Use) {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        let shared = used.get(name).and_then(Weak::upgrade).unwrap_or_default();
        used.insert(name.into(), Arc::downgrade(&shared));
        (self.dir.join(name), Use(shared))
    }

    /// Puts a file in place whole, or not at all. Without it the next start is slower, or needs the
    /// registry, and that is all.
    pub fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.dir.join(name);
        let unfinished = self.dir.join(format!("{name}.{}.part", std::process::id()));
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
            .and_then(|()| fs::rename(&unfinished, &path));
        if let Err(problem) = written {
            let _ = fs::remove_file(&unfinished);
            warn!("cannot keep {}: {problem}", path.display());
        }
    }

    /// Removes the files that have not been used for a while. A problem costs only space or time.
    pub fn tidy(&self) {
        let now = SystemTime::now();
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        used.retain(|_, by| by.strong_count() > 0);
        // The time a file was changed says when it was last used, also after a restart.
        for name in used.keys() {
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
            if !used.contains_key(name) && age.is_some_and(|age| age > self.ttl) {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}

/// Makes a directory and those that it is in, for this user alone.
pub fn make_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// In hexadecimal digits.
pub fn sha256(bytes: &[u8]) -> String {
    let digits = Sha256::digest(bytes);
    digits.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether a file was written here, going by its name, finished or not.
fn ours(name: &str) -> bool {
    let hash = name.split('.').next().unwrap_or_default();
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}
