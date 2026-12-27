//! Versioned collections, static App API GraphQL, and Aidash data (#1655, #1866).

pub mod aidash_audit;
pub mod aidash_data;
pub mod aidash_models;
pub mod app_api_script;
pub(crate) mod data_flows;
pub mod drive_content;
pub mod graphql;
pub mod maintenance;
pub mod models;
pub mod openapi;
pub mod query_builder;
pub mod repository;
pub mod scope_token;
pub mod service;
pub mod tools;
pub mod urls;

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> crate::Error {
	crate::Error::from(error.into())
}

#[cfg(test)]
mod aidash_data_tests;
#[cfg(test)]
mod app_agents_tests;
#[cfg(test)]
mod app_changes_tests;
#[cfg(test)]
mod app_duties_tests;
#[cfg(test)]
mod app_listings_tests;
#[cfg(test)]
mod app_reach_tests;
#[cfg(test)]
mod app_trials_tests;
#[cfg(test)]
mod data_flow_tests;
#[cfg(test)]
mod script_dispatch_tests;
#[cfg(test)]
mod tests;
