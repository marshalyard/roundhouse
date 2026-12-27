//! Counts of what has happened, served in the Prometheus text format.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::runtime::Usage;

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Ok,
    /// The function answered, with a 5xx status.
    Error,
    Crashed,
    TimedOut,
    TooLarge,
    /// The caller left first.
    Cancelled,
}

const RESULTS: [(Ended, &str); 6] = [
    (Ended::Ok, "ok"),
    (Ended::Error, "error"),
    (Ended::Crashed, "crashed"),
    (Ended::TimedOut, "timed_out"),
    (Ended::TooLarge, "too_large"),
    (Ended::Cancelled, "cancelled"),
];

const SECONDS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const MIB: f64 = 1_048_576.0;
const MEMORY: &[f64] = &[
    MIB,
    2.0 * MIB,
    4.0 * MIB,
    8.0 * MIB,
    16.0 * MIB,
    32.0 * MIB,
    64.0 * MIB,
    128.0 * MIB,
    256.0 * MIB,
    512.0 * MIB,
    1024.0 * MIB,
];

#[derive(Default)]
pub struct Metrics(Mutex<All>);

#[derive(Default)]
struct All {
    functions: BTreeMap<String, Counts>,
    /// Requests that reached no function, by status.
    refused: BTreeMap<u16, u64>,
    /// Applied, and refused.
    reloads: [u64; 2],
}

struct Counts {
    calls: [u64; RESULTS.len()],
    running: u64,
    throttled: u64,
    seconds: Histogram,
    memory: Histogram,
    prepare_seconds: f64,
}

impl Metrics {
    /// Shows a function from now on, with how long it took to prepare.
    pub fn prepared(&self, function: &str, took: Duration) {
        let mut all = self.all();
        let counts = all.functions.entry(function.into()).or_insert(Counts {
            calls: [0; RESULTS.len()],
            running: 0,
            throttled: 0,
            seconds: Histogram::new(SECONDS),
            memory: Histogram::new(MEMORY),
            prepare_seconds: 0.0,
        });
        counts.prepare_seconds = took.as_secs_f64();
    }

    /// Stops showing every function that is not one of `names`. Its running calls are not counted.
    pub fn keep(&self, names: &[&str]) {
        let mut all = self.all();
        all.functions
            .retain(|name, _| names.contains(&name.as_str()));
    }

    pub fn reloaded(&self, applied: bool) {
        self.all().reloads[usize::from(!applied)] += 1;
    }

    pub fn refused(&self, status: u16) {
        *self.all().refused.entry(status).or_default() += 1;
    }

    pub fn throttled(&self, function: &str) {
        self.count(function, |counts| counts.throttled += 1);
    }

    /// Counts a call as running until the result is dropped.
    pub fn start<'a>(&'a self, function: &'a str) -> Call<'a> {
        self.count(function, |counts| counts.running += 1);
        Call {
            metrics: self,
            function,
            started: Instant::now(),
            usage: Arc::default(),
            ended: Ended::Cancelled,
        }
    }

    fn count(&self, function: &str, add: impl FnOnce(&mut Counts)) {
        if let Some(counts) = self.all().functions.get_mut(function) {
            add(counts);
        }
    }

    fn all(&self) -> MutexGuard<'_, All> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `spans` is how many were sent and dropped, when tracing is on.
    pub fn render(&self, spans: Option<(u64, u64)>) -> String {
        let all = self.all();
        let mut text = String::new();
        // Every function is the default tenant's until there are others (ADR 7).
        let functions: Vec<_> = all
            .functions
            .iter()
            .map(|(name, counts)| (format!("tenant=\"default\",function=\"{name}\""), counts))
            .collect();
        let mut each = |name: &str, kind: &str, help: &str, line: &dyn Fn(&Counts) -> String| {
            head(&mut text, name, kind, help);
            for (labels, counts) in &functions {
                let _ = writeln!(text, "{name}{{{labels}}} {}", line(counts));
            }
        };
        each(
            "roundhouse_calls_running",
            "gauge",
            "Calls that have not ended.",
            &|counts| counts.running.to_string(),
        );
        each(
            "roundhouse_throttled_total",
            "counter",
            "Calls answered 429, as too many were running.",
            &|counts| counts.throttled.to_string(),
        );
        each(
            "roundhouse_prepare_seconds",
            "gauge",
            "How long it took to load the function, and to compile it if that was needed.",
            &|counts| counts.prepare_seconds.to_string(),
        );

        let name = "roundhouse_calls_total";
        head(
            &mut text,
            name,
            "counter",
            "Calls that were started, by how they ended.",
        );
        for (labels, counts) in &functions {
            for ((_, result), count) in RESULTS.iter().zip(counts.calls) {
                let _ = writeln!(text, "{name}{{{labels},result=\"{result}\"}} {count}");
            }
        }
        let name = "roundhouse_call_seconds";
        head(&mut text, name, "histogram", "How long calls ran.");
        for (labels, counts) in &functions {
            counts.seconds.render(&mut text, name, labels);
        }
        let name = "roundhouse_call_peak_memory_bytes";
        let help = "The most memory that each call used.";
        head(&mut text, name, "histogram", help);
        for (labels, counts) in &functions {
            counts.memory.render(&mut text, name, labels);
        }
        let name = "roundhouse_refused_requests_total";
        let help = "Requests that reached no function, by the status answered.";
        head(&mut text, name, "counter", help);
        for (status, count) in &all.refused {
            let _ = writeln!(text, "{name}{{status=\"{status}\"}} {count}");
        }
        let mut both = |name: &str, help: &str, results: [(&str, u64); 2]| {
            head(&mut text, name, "counter", help);
            for (result, count) in results {
                let _ = writeln!(text, "{name}{{result=\"{result}\"}} {count}");
            }
        };
        let [applied, refused] = all.reloads;
        both(
            "roundhouse_config_reloads_total",
            "Config reloads, applied or refused.",
            [("applied", applied), ("refused", refused)],
        );
        if let Some((exported, dropped)) = spans {
            both(
                "roundhouse_spans_total",
                "Spans of sampled traces, by whether they reached the collector or were dropped.",
                [("exported", exported), ("dropped", dropped)],
            );
        }
        text
    }
}

fn head(text: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

/// A running call. It is counted when this is dropped, which happens too if the caller leaves.
pub struct Call<'a> {
    metrics: &'a Metrics,
    function: &'a str,
    started: Instant,
    pub usage: Arc<Usage>,
    pub ended: Ended,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let seconds = self.started.elapsed().as_secs_f64();
        #[allow(clippy::cast_precision_loss)]
        let memory = self.usage.peak_memory() as f64;
        self.metrics.count(self.function, |counts| {
            // Another function of this name may have come after this one was removed.
            counts.running = counts.running.saturating_sub(1);
            for ((ended, _), count) in RESULTS.iter().zip(&mut counts.calls) {
                *count += u64::from(*ended == self.ended);
            }
            counts.seconds.add(seconds);
            counts.memory.add(memory);
        });
    }
}

struct Histogram {
    bounds: &'static [f64],
    /// One for each bound, and one for what is over the last.
    counts: Vec<u64>,
    sum: f64,
}

impl Histogram {
    fn new(bounds: &'static [f64]) -> Self {
        Self {
            bounds,
            counts: vec![0; bounds.len() + 1],
            sum: 0.0,
        }
    }

    fn add(&mut self, value: f64) {
        let at = self.bounds.partition_point(|bound| *bound < value);
        self.counts[at] += 1;
        self.sum += value;
    }

    fn render(&self, text: &mut String, name: &str, labels: &str) {
        let bounds = self.bounds.iter().map(ToString::to_string);
        let mut total = 0;
        // Each includes the ones before it.
        for (bound, count) in bounds.chain(["+Inf".into()]).zip(&self.counts) {
            total += count;
            let _ = writeln!(text, "{name}_bucket{{{labels},le=\"{bound}\"}} {total}");
        }
        let _ = writeln!(text, "{name}_sum{{{labels}}} {}", self.sum);
        let _ = writeln!(text, "{name}_count{{{labels}}} {total}");
    }
}
