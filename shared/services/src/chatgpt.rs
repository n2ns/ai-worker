//! The models of OpenAI on the plan of a ChatGPT account instead of an API key. The account signs in
//! with the flow for apps that run on the computer of the user:
//! <https://developers.openai.com/siwc/token-sharing-open-source>
//!
//! It has the address of [`crate::openai`], which offers it with [`Service::with_plan`].

use crate::{Protocol, Refusal, Service, Setup, Switch, Thinking};
use serde_json::{Value, json};
use std::time::Duration;

/// Who signs the user in. The other addresses of the sign-in begin with it.
pub const ISSUER: &str = "https://auth.openai.com";
pub const AUTHORIZE: &str = "/api/accounts/authorize";
pub const TOKEN: &str = "/api/accounts/oauth/token";
pub const SIGNING_KEYS: &str = "/.well-known/jwks.json";
/// Tells the address that ends a session.
pub const DISCOVERY: &str = "/.well-known/openid-configuration";
/// Only for the first time. Then the account has a client ID of its own.
pub const NEW_CLIENT: &str = "dynamic_agent_client";
/// How ChatGPT names this program to the user.
pub const AGENT: &str = "Mr Six";
/// The path on this computer to which the browser returns. It must never change, only the port may.
pub const CALLBACK: &str = "/auth/callback";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// Without this one, the account is signed in, but its plan must not be used.
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Where the user sees and limits what this program uses.
pub const USAGE_PAGE: &str = "https://chatgpt.com/settings/usage";
/// The tools have to be in a namespace.
pub const NAMESPACE: &str = "mr_six";

/// For how long the plan is left alone after its limit, unless the service says so itself. It does not
/// tell when the limit ends, and the user can raise it at any time.
const LIMIT_PAUSE: Duration = Duration::from_secs(15 * 60);
/// The same request would only be refused again.
const REFUSAL_PAUSE: Duration = Duration::from_secs(60 * 60);

/// What the user has to know about a refusal. The words of the service are only for a diagnosis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The limit of the plan, or the one that the user has set for this program.
    UsedUp,
    /// Not with this account, workspace, or region.
    NotEligible,
    /// The service does not take the sign-in.
    LoginRefused,
    /// Only for a while.
    Unavailable,
}

impl Trouble {
    /// How long there is no use in asking again.
    pub fn pause(self) -> Option<Duration> {
        match self {
            Self::UsedUp => Some(LIMIT_PAUSE),
            Self::NotEligible => Some(REFUSAL_PAUSE),
            _ => None,
        }
    }
}

/// What a refusal means, by its status and the code in it. None for a problem of the request itself.
/// <https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery>
pub fn trouble(status: u16, code: &str) -> Option<Trouble> {
    match (code, status) {
        ("subscription_sharing_usage_limit_exceeded", _) => Some(Trouble::UsedUp),
        ("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable", _) => {
            Some(Trouble::Unavailable)
        }
        ("subscription_sharing_invalid_user", _) | (_, 401) => Some(Trouble::LoginRefused),
        ("subscription_sharing_user_not_eligible", _) | (_, 403) => Some(Trouble::NotEligible),
        (_, 503) => Some(Trouble::Unavailable),
        _ => None,
    }
}

/// The code in the body of a refusal, or nothing.
pub fn code(body: &str) -> String {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    body["error"]["code"].as_str().unwrap_or_default().into()
}

/// Whether the session is over after this answer to a request for new tokens. After any other problem,
/// the tokens can still be good.
pub fn ends_session(body: &str) -> bool {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    let codes = [&body["error"], &body["error"]["code"], &body["code"]];
    codes.into_iter().filter_map(Value::as_str).any(|code| {
        matches!(
            code,
            "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
        )
    })
}

pub struct ChatGpt;

impl Service for ChatGpt {
    fn serves(&self, address: &str) -> bool {
        crate::openai::OpenAi.serves(address)
    }

    fn protocol(&self) -> Protocol {
        Protocol::Responses
    }

    fn thinking(&self, setup: &Setup) -> Thinking {
        // These refuse the effort "none".
        let always = [
            "gpt-6-astra",
            "gpt-6.1-sol",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
        ];
        if setup.is_one_of(&always) {
            return Thinking {
                switch: Switch::AlwaysOn,
                on: true,
                chat_only: false,
            };
        }
        Thinking {
            // Unlike the chat completions API, this one takes tools also while the model thinks.
            chat_only: false,
            ..crate::openai::OpenAi.thinking(setup)
        }
    }

    /// Nothing but the effort: this way refuses most of the other fields, and they are written for the
    /// chat completions API.
    fn fields(&self, setup: &Setup) -> Value {
        let thinking = self.thinking(setup);
        let chosen = setup.text("/reasoning_effort");
        let effort = match thinking.switch {
            Switch::Unknown => chosen,
            _ if !thinking.on => Some("none"),
            _ => chosen.filter(|effort| *effort != "none").or(Some("low")),
        };
        effort.map_or(json!({}), |effort| json!({"reasoning": {"effort": effort}}))
    }

    /// In the order of the service, and only those that it wants to be shown.
    fn names(&self, answer: &Value) -> Option<Vec<String>> {
        let models = answer["models"].as_array()?.iter();
        let shown = models.filter(|model| model["visibility"] == "list");
        let names = shown.filter_map(|model| model["slug"].as_str());
        Some(names.map(String::from).collect())
    }

    fn refusal(&self, _status: u16, body: &str) -> Option<Refusal> {
        let body: Value = serde_json::from_str(body).ok()?;
        // The second form comes from before the model is asked.
        let message = body["error"]["message"].as_str();
        Some(Refusal {
            message: message.or(body["detail"].as_str())?.into(),
            wait: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(model: &str, extra: Value, thinking: Option<bool>) -> Value {
        ChatGpt.fields(&Setup {
            model,
            extra: &extra,
            thinking,
        })
    }

    #[test]
    fn sends_only_the_effort() {
        let effort = |effort: &str| json!({"reasoning": {"effort": effort}});
        let extra = json!({"temperature": 0.3, "top_p": 1, "max_tokens": 9, "user": "x"});
        assert_eq!(fields("gpt-6-luna", extra.clone(), None), effort("none"));
        assert_eq!(
            fields("gpt-6-luna", extra.clone(), Some(true)),
            effort("low")
        );
        // It cannot be turned off here.
        assert_eq!(
            fields("gpt-6.2-sol", extra.clone(), Some(false)),
            effort("low")
        );
        assert_eq!(fields("something-new", extra, Some(false)), json!({}));
        let high = json!({"reasoning_effort": "high"});
        for model in ["gpt-6-luna", "gpt-6.2-sol", "something-new"] {
            assert_eq!(fields(model, high.clone(), None), effort("high"), "{model}");
        }
    }

    #[test]
    fn tools_work_while_it_thinks() {
        let setup = Setup {
            model: "gpt-6-luna",
            extra: &json!({}),
            thinking: Some(true),
        };
        assert!(ChatGpt.thinking(&setup).on && !ChatGpt.thinking(&setup).chat_only);
        assert!(crate::openai::OpenAi.thinking(&setup).chat_only);
    }

    #[test]
    fn a_refusal_is_known_by_its_code_and_else_by_its_status() {
        let limit =
            r#"{"error":{"message":"no","code":"subscription_sharing_usage_limit_exceeded"}}"#;
        assert_eq!(trouble(429, &code(limit)), Some(Trouble::UsedUp));
        // Within an answer that has begun.
        assert_eq!(trouble(200, &code(limit)), Some(Trouble::UsedUp));
        let early = r#"{"detail":"not here"}"#;
        assert_eq!(trouble(403, &code(early)), Some(Trouble::NotEligible));
        assert_eq!(ChatGpt.refusal(403, early).unwrap().message, "not here");
        assert_eq!(trouble(401, ""), Some(Trouble::LoginRefused));
        assert_eq!(trouble(503, ""), Some(Trouble::Unavailable));
        // Too many at once, which is over soon.
        assert_eq!(trouble(429, "rate_limit_exceeded"), None);
        assert_eq!(
            trouble(400, "subscription_sharing_unsupported_capability"),
            None
        );
    }

    #[test]
    fn only_a_final_answer_ends_the_session() {
        for body in [
            r#"{"error":"invalid_grant"}"#,
            r#"{"error":{"code":"refresh_token_reused"}}"#,
        ] {
            assert!(ends_session(body), "{body}");
        }
        for body in ["", "bad gateway", r#"{"error":"invalid_client"}"#] {
            assert!(!ends_session(body), "{body}");
        }
    }
}
