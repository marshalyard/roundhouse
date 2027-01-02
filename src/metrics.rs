//! Counts of what has happened, served in the Prometheus text format.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use telegraph::connection::Usage as Totals;
use telegraph::guard::Guard;
use telegraph::metrics::Text;
use telegraph::tenant::parts;

use crate::runtime::{Instances, Usage};

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Ok,
    /// The function answered, with a 5xx status.
    Error,
    Crashed,
    TimedOut,
    TooLarge,
    /// Too many waited already.
    Busy,
    NotStarted,
    /// The caller left first.
    Cancelled,
}

const RESULTS: [(Ended, &str); 8] = [
    (Ended::Ok, "ok"),
    (Ended::Error, "error"),
    (Ended::Crashed, "crashed"),
    (Ended::TimedOut, "timed_out"),
    (Ended::TooLarge, "too_large"),
    (Ended::Busy, "busy"),
    (Ended::NotStarted, "not_started"),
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
pub struct Metrics {
    counts: Mutex<All>,
    /// What tenants used, for signalbox. Kept apart, so that removing a function takes nothing back.
    totals: Totals,
}

#[derive(Default)]
struct All {
    functions: BTreeMap<String, Counts>,
    /// Requests that reached no function, by status.
    refused: BTreeMap<u16, u64>,
    /// Of each function, the run time that does not make a whole millisecond yet, in microseconds.
    spare: BTreeMap<String, u128>,
    /// Applied, and refused.
    reloads: [u64; 2],
    /// Let in with the single token although stationmaster is asked.
    old_token: u64,
}

struct Counts {
    calls: [u64; RESULTS.len()],
    running: u64,
    throttled: u64,
    seconds: Histogram,
    memory: Histogram,
    /// Of calls that waited for an instance, or could have.
    waited: Histogram,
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
            waited: Histogram::new(SECONDS),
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

    pub fn old_token(&self) {
        self.all().old_token += 1;
    }

    pub fn throttled(&self, function: &str) {
        self.count(function, |counts| counts.throttled += 1);
        self.used(function, "throttled", 1);
    }

    /// Where what is used is counted.
    pub fn totals(&self) -> Totals {
        self.totals.clone()
    }

    /// `function` is as it is called here: with its tenant, unless it has none.
    fn used(&self, function: &str, measure: &str, by: u64) {
        let (tenant, name) = parts(function);
        let resource = format!("function/{name}");
        self.totals.add(tenant, &resource, measure, by);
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
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `spans` is how many were sent and dropped, when tracing is on. `instances` are those of functions
    /// that have any.
    pub fn render(
        &self,
        spans: Option<(u64, u64)>,
        guard: Option<&Guard>,
        instances: &[(&str, Instances)],
    ) -> String {
        let all = self.all();
        let mut text = Text::default();
        let functions: Vec<_> = all
            .functions
            .iter()
            .map(|(key, counts)| {
                let (tenant, name) = parts(key);
                (format!("tenant=\"{tenant}\",function=\"{name}\""), counts)
            })
            .collect();
        let mut each = |name: &str, kind: &str, help: &str, line: &dyn Fn(&Counts) -> String| {
            text.head(name, kind, help);
            for (labels, counts) in &functions {
                text.sample(name, labels, line(counts));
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
        text.head(
            name,
            "counter",
            "Calls that were started, by how they ended.",
        );
        for (labels, counts) in &functions {
            for ((_, result), count) in RESULTS.iter().zip(counts.calls) {
                text.sample(name, &format!("{labels},result=\"{result}\""), count);
            }
        }
        let name = "roundhouse_call_seconds";
        text.head(name, "histogram", "How long calls ran.");
        for (labels, counts) in &functions {
            counts.seconds.render(&mut text, name, labels);
        }
        let name = "roundhouse_call_peak_memory_bytes";
        let help = "The most memory that each call used.";
        text.head(name, "histogram", help);
        for (labels, counts) in &functions {
            counts.memory.render(&mut text, name, labels);
        }
        render_instances(&mut text, &all, instances);
        let name = "roundhouse_refused_requests_total";
        let help = "Requests that reached no function, by the status answered.";
        text.head(name, "counter", help);
        for (status, count) in &all.refused {
            text.sample(name, &format!("status=\"{status}\""), count);
        }
        let mut both = |name: &str, help: &str, results: [(&str, u64); 2]| {
            text.head(name, "counter", help);
            for (result, count) in results {
                text.sample(name, &format!("result=\"{result}\""), count);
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
        if let Some(guard) = guard {
            let name = "roundhouse_old_token_requests_total";
            let help = "Requests let in with the single token. Remove it when this stands still.";
            text.head(name, "counter", help);
            text.sample(name, "", all.old_token);
            guard.metrics("roundhouse", &mut text);
        }
        text.finish()
    }
}

/// What only functions in containers have. Without any, nothing is said.
fn render_instances(text: &mut Text, all: &All, instances: &[(&str, Instances)]) {
    if instances.is_empty() {
        return;
    }
    let instances = instances.iter().map(|(key, now)| {
        let (tenant, name) = parts(key);
        let labels = format!("tenant=\"{tenant}\",function=\"{name}\"");
        (*key, labels, now)
    });
    let instances: Vec<_> = instances.collect();
    let name = "roundhouse_instances";
    text.head(name, "gauge", "Containers of the function, by state.");
    for (_, labels, now) in &instances {
        for (state, count) in [
            ("starting", now.starting),
            ("busy", now.busy),
            ("idle", now.idle),
        ] {
            text.sample(name, &format!("{labels},state=\"{state}\""), count);
        }
    }
    let name = "roundhouse_starts_total";
    text.head(name, "counter", "Containers started, by how that went.");
    for (_, labels, now) in &instances {
        for (result, count) in [("ok", now.started), ("failed", now.failed)] {
            text.sample(name, &format!("{labels},result=\"{result}\""), count);
        }
    }
    let name = "roundhouse_start_seconds_total";
    let help = "How long the starts took that went well, until the container took a connection.";
    text.head(name, "counter", help);
    for (_, labels, now) in &instances {
        text.sample(name, labels, now.start_time.as_secs_f64());
    }
    let name = "roundhouse_calls_waiting";
    text.head(name, "gauge", "Calls that wait for a container.");
    for (_, labels, now) in &instances {
        text.sample(name, labels, now.waiting);
    }
    let name = "roundhouse_wait_seconds";
    text.head(name, "histogram", "How long calls waited for a container.");
    for (key, labels, _) in &instances {
        if let Some(counts) = all.functions.get(*key) {
            counts.waited.render(text, name, labels);
        }
    }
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
        let ran = self.usage.ran(self.started);
        let waited = self.usage.waited(self.started);
        let seconds = ran.as_secs_f64();
        #[allow(clippy::cast_precision_loss)]
        let memory = self.usage.peak_memory() as f64;
        self.metrics.count(self.function, |counts| {
            // Another function of this name may have come after this one was removed.
            counts.running = counts.running.saturating_sub(1);
            for ((ended, _), count) in RESULTS.iter().zip(&mut counts.calls) {
                *count += u64::from(*ended == self.ended);
            }
            counts.seconds.add(seconds);
            if let Some(waited) = waited {
                counts.waited.add(waited.as_secs_f64());
            }
            // Containers do not say it of one call.
            if memory > 0.0 {
                counts.memory.add(memory);
            }
        });
        self.metrics.used(self.function, "calls", 1);
        // Not one that the caller gave up on: whose fault that is cannot be told.
        let failed = !matches!(self.ended, Ended::Ok | Ended::Cancelled | Ended::Busy);
        self.metrics
            .used(self.function, "failed", u64::from(failed));
        // Many short calls make up what none of them does alone.
        let whole = {
            let mut all = self.metrics.all();
            let spare = all.spare.entry(self.function.into()).or_default();
            *spare += ran.as_micros();
            let whole = *spare / 1000;
            *spare %= 1000;
            whole
        };
        let whole = u64::try_from(whole).unwrap_or(u64::MAX);
        self.metrics.used(self.function, "run_ms", whole);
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

    fn render(&self, text: &mut Text, name: &str, labels: &str) {
        let bounds = self.bounds.iter().map(ToString::to_string);
        let bucket = format!("{name}_bucket");
        let mut total = 0;
        // Each includes the ones before it.
        for (bound, count) in bounds.chain(["+Inf".into()]).zip(&self.counts) {
            total += count;
            text.sample(&bucket, &format!("{labels},le=\"{bound}\""), total);
        }
        text.sample(&format!("{name}_sum"), labels, self.sum);
        text.sample(&format!("{name}_count"), labels, total);
    }
}
