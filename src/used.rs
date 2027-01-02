//! What functions used, as signalbox is told.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use telegraph::connection::Usage as Totals;
use telegraph::tenant::parts;

/// What is added is never taken back, also if the function is removed.
#[derive(Default)]
pub struct Used {
    totals: Totals,
    /// Of each function and measure, what does not make a whole one yet.
    spare: Mutex<BTreeMap<(String, &'static str), u128>>,
}

impl Used {
    /// Where it is counted, for who tells signalbox.
    pub fn totals(&self) -> Totals {
        self.totals.clone()
    }

    /// `function` is as it is called here: with its tenant, unless it has none.
    pub fn add(&self, function: &str, measure: &str, by: u64) {
        let (tenant, name) = parts(function);
        let resource = format!("function/{name}");
        self.totals.add(tenant, &resource, measure, by);
    }

    /// Adds `by` parts, of which `whole` make one. Many small ones make up what none of them does alone.
    fn add_parts(&self, function: &str, measure: &'static str, by: u128, whole: u128) {
        let mut all = self.spare.lock().unwrap_or_else(PoisonError::into_inner);
        let spare = all.entry((function.into(), measure)).or_default();
        *spare += by;
        let add = *spare / whole;
        *spare %= whole;
        drop(all);
        self.add(function, measure, u64::try_from(add).unwrap_or(u64::MAX));
    }

    /// That a call ran for so long.
    pub fn ran(&self, function: &str, time: Duration) {
        self.add_parts(function, "run_ms", time.as_micros(), 1000);
    }

    /// That so many bytes of memory were kept for so long.
    pub fn kept(&self, function: &str, memory: usize, time: Duration) {
        let whole = (1 << 20) * 1_000_000;
        let parts = memory as u128 * time.as_micros();
        self.add_parts(function, "memory_mib_s", parts, whole);
    }
}
