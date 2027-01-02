//! Logs what functions print, without their secrets.

use std::sync::Arc;

use telegraph::log::{Level, Line};

use super::Ids;

/// Shorter values are not looked for, as they would spoil other text.
const SHORTEST_SECRET: usize = 8;

/// The log of one function.
#[derive(Clone)]
pub struct Log {
    about: Arc<str>,
    /// The longest first, so that one inside another does not leave a part of it.
    secrets: Arc<[String]>,
    /// The container that writes, if it is one of several.
    instance: Option<Arc<str>>,
}

impl Log {
    /// For lines about `about`. The values to hide are `secrets`. One of several lines, such as a key
    /// from a file, is looked for line by line.
    pub fn new(about: String, secrets: &[String]) -> Self {
        let mut secrets: Vec<String> = secrets
            .iter()
            .flat_map(|value| value.lines())
            .filter(|line| line.chars().count() >= SHORTEST_SECRET)
            .map(String::from)
            .collect();
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        Self {
            about: about.into(),
            secrets: secrets.into(),
            instance: None,
        }
    }

    /// The same, for what one container writes.
    pub fn of(&self, instance: &str) -> Self {
        Self {
            instance: Some(instance.into()),
            ..self.clone()
        }
    }

    /// Writes a line, of the call `ids` if that is known.
    pub fn write(&self, line: &[u8], level: Option<Level>, ids: Option<&Ids>) {
        let mut text = String::from_utf8_lossy(line).into_owned();
        for secret in &*self.secrets {
            if text.contains(secret.as_str()) {
                text = text.replace(secret.as_str(), "***");
            }
        }
        let line = match ids {
            Some(ids) => ids.line(&self.about, level),
            None => Line {
                level,
                instance: self.instance.as_deref(),
                ..Line::about(&self.about)
            },
        };
        line.write(&text);
    }
}
