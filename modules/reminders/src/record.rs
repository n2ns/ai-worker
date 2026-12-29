//! What the Host has of each reminder, under `reminder/<a random name>`: `{"changed", "reminder"}`.
//!
//! Without `reminder` it was cancelled, or it came only once and was answered. Such a record stays for
//! [`KEEP`], so that a device that was away learns of it and does not bring the reminder back.
//!
//! If two devices have changed the same reminder, the whole record that was changed last counts, on every
//! device and whatever comes to the Host first. A change is always later than the one that it changes, even
//! if the clocks differ. Of two at the same millisecond the one with the greater text counts.

use crate::when::{self, When};
use nexus_module::Error;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::hash::{BuildHasher, RandomState};

pub const PREFIX: &str = "reminder/";
/// In milliseconds.
pub const KEEP: i64 = 30 * 24 * 3_600_000;

/// All times are in milliseconds since 1970.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub changed: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder: Option<Live>,
}

/// Nothing of how often it has rung, because every device rings by itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Live {
    pub text: String,
    /// Without the next time, which every device finds by itself.
    pub when: When,
    /// The user has put it off to this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub later: Option<i64>,
    /// Whatever was due until then was answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<i64>,
}

impl Record {
    pub fn is_after(&self, other: &Self) -> bool {
        let order = |record: &Self| (record.changed, json!(record).to_string());
        order(self) > order(other)
    }

    pub fn read(value: &Value) -> Result<Self, Error> {
        let mut record = Self::deserialize(value)?;
        if let Some(live) = &mut record.reminder {
            when::check_days(&mut live.when)?;
        }
        Ok(record)
    }
}

/// Whether the Host has something that counts more than `own`.
pub fn is_older(own: &Value, there: &Value) -> bool {
    match (Record::read(own), Record::read(there)) {
        (Ok(own), Ok(there)) => !own.is_after(&there),
        _ => false,
    }
}

pub fn new_name() -> String {
    format!("{:016x}", RandomState::new().hash_one(0))
}
