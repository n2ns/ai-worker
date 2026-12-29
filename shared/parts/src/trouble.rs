//! What was wrong with each service when it was last asked, to show it where the user picks a model.

use nexus_settings::Provider;
use std::{collections::BTreeMap, sync::Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Nothing is left of what the user may use, or of the credit.
    UsedUp,
    /// It gets too many requests, which is over soon.
    Busy,
    /// It does not take the key or the account.
    Refused,
    Unreachable,
}

/// By the address, and whether the plan of an account pays.
static PROBLEMS: Mutex<BTreeMap<(String, bool), Problem>> = Mutex::new(BTreeMap::new());

/// None if it has answered the last time, or was not asked since the start of the program.
pub fn problem(provider: &Provider) -> Option<Problem> {
    PROBLEMS.lock().unwrap().get(&key(provider)).copied()
}

pub(crate) fn note(provider: &Provider, problem: Option<Problem>) {
    let mut problems = PROBLEMS.lock().unwrap();
    match problem {
        Some(problem) => problems.insert(key(provider), problem),
        None => problems.remove(&key(provider)),
    };
}

fn key(provider: &Provider) -> (String, bool) {
    let address = provider.base_url.trim_end_matches('/');
    (address.into(), provider.plan)
}
