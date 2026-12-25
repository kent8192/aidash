//! The Duty tools as a test calls them. A tool call borrows the `OutsideTx` of
//! the worker step it runs in; a test has no step, so each call opens a root.
#![allow(dead_code)] // Each test binary calls some of them.
use aidash_domain::Run;
use aidash_server::{
	Result,
	apps::workspaces::services::{duties, duty_events},
	database::{run_owner, run_root},
	federation::Federation,
	store::Store,
};
use serde_json::Value;
use uuid::Uuid;

pub async fn agent_tool(
	f: &Federation,
	run: &Run,
	key: &str,
	operation: &str,
	input: Value,
) -> Result<Value> {
	run_owner(run_root(async |outside| {
		duties::agent_tool(outside, f, run, key, operation, input).await
	}))
	.await
}

pub async fn emit(f: &Federation, run: &Run, key: &str, input: Value) -> Result<Value> {
	run_owner(run_root(async |outside| {
		duty_events::emit(outside, f, run, key, input).await
	}))
	.await
}

pub async fn cancel(f: &Federation, run: &Run, input: Value) -> Result<Value> {
	run_owner(run_root(async |outside| {
		duty_events::cancel(outside, f, run, input).await
	}))
	.await
}

pub async fn book(store: &Store, run: &Run, trigger: Uuid) -> Result<Value> {
	run_owner(run_root(async |outside| {
		duty_events::book(outside, store, run, trigger).await
	}))
	.await
}

pub async fn notify(f: &Federation, run: &Run, input: Value) -> Result<Value> {
	run_owner(run_root(async |outside| {
		duty_events::notify(outside, f, run, input).await
	}))
	.await
}
