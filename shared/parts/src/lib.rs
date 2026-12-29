//! Model providers and request routing for the built-in task engine.

mod account;
mod cloud;
mod gate;
#[cfg(test)]
mod plan_tests;
mod relay;
mod responses;
mod trouble;
mod web;

pub use account::{Account, LoginError};
pub use cloud::{account_problem, plan_used_up, thinking_rejected};
pub use gate::space_requests;
use nexus_core::{Brain, Error};
pub use nexus_services::chatgpt::USAGE_PAGE;
use nexus_settings::Provider;
use std::sync::Arc;
pub use trouble::{Problem, problem};

/// A brain that asks these providers in this order until one answers, see [`Config::line`]. `report`
/// gets the place of the one that has begun to answer, in the thread of the request. `not_asked` is for
/// the log, see [`Config::not_asked`].
///
/// [`Config::line`]: nexus_settings::Config::line
/// [`Config::not_asked`]: nexus_settings::Config::not_asked
pub fn brain(
    line: Vec<Provider>,
    not_asked: String,
    report: impl Fn(usize) + Send + Sync + 'static,
) -> Result<Arc<dyn Brain>, Error> {
    for provider in &line {
        log::info!("use the model {} of {}", provider.model, provider.name);
    }
    log::info!("models that are not asked: {not_asked}");
    let mut relay = relay::Relay::new(line)?;
    relay.not_asked = not_asked;
    relay.report = Box::new(report);
    Ok(Arc::new(relay))
}

/// The models that this provider offers. This waits for the network, and fails if the provider cannot
/// be reached or does not take the key.
pub fn models(provider: &Provider) -> Result<Vec<String>, Error> {
    cloud::Cloud::new(provider.clone())?.models()
}
