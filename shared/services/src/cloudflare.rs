//! Workers AI. The settings do not offer it, but the user can enter its address.

use crate::{Refusal, Service};
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct Cloudflare;

/// What it says when the free allocation of the day is used up, which is renewed at midnight UTC. The
/// code is 3036 in <https://developers.cloudflare.com/workers-ai/platform/errors/>, but it has been
/// seen with another one.
const SPENT: &str = "daily free allocation";

fn until_midnight() -> Duration {
    const DAY: u64 = 24 * 60 * 60;
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Duration::from_secs(DAY - now.unwrap_or_default().as_secs() % DAY)
}

impl Service for Cloudflare {
    fn serves(&self, address: &str) -> bool {
        address.starts_with("https://api.cloudflare.com/")
    }

    fn refusal(&self, status: u16, body: &str) -> Option<Refusal> {
        let value: Value = serde_json::from_str(body).unwrap_or_default();
        // It can have a list of them.
        let error = value.get("error").unwrap_or(&value["errors"][0]);
        let spent = status == 429 && (error["code"] == 3036 || body.contains(SPENT));
        let message = error["message"].as_str();
        (spent || message.is_some()).then(|| Refusal {
            message: message.unwrap_or(body).into(),
            wait: spent.then(until_midnight),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::of;

    #[test]
    fn a_spent_day_is_recognized_also_behind_a_gateway() {
        let spent = r#"{"errors":[{"message":"no","code":3036}]}"#;
        for address in [
            "https://api.cloudflare.com/client/v4/accounts/a/ai/v1",
            "https://gateway.example/v1",
        ] {
            let refusal = |status, body| of(address).refusal(status, body).unwrap();
            assert_eq!(refusal(429, spent).message, "no");
            assert!(refusal(429, spent).wait.is_some());
            assert!(refusal(400, spent).wait.is_none());
            let other = r#"{"error":{"message":"no","code":1}}"#;
            assert!(refusal(429, other).wait.is_none());
        }
    }
}
