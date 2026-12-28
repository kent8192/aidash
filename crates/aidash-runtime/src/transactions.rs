//! Independently scheduled recovery keeps unreachable aborted history off active work.
use crate::background::Passes;
use aidash_application::{
	OutsideTx, Result, TaskGroup,
	transactions::{coordination::Coordinator, participation::Participant},
};
use std::time::Duration;

/// Bootstrap supplies separate storage capacity for active and aborted work.
/// Both loops remain alive while workers drain; the supervisor owns cancellation.
pub async fn run_coordinator(
	outside: &mut OutsideTx,
	active: Coordinator,
	aborted: Coordinator,
) -> Result<()> {
	let mut group = TaskGroup::new();
	group.spawn_root(outside, move |child| {
		Box::pin(async move { (recover(child, active, false).await, child.is_usable()) })
	});
	group.spawn_root(outside, move |child| {
		Box::pin(async move { (recover(child, aborted, true).await, child.is_usable()) })
	});
	let outcome = group.join_first().await;
	outcome.apply_refusal_note();
	let (ended, usable) = outcome.value;
	if !usable {
		// The caller starts both loops over.
		outside.poison("transaction recovery");
	}
	ended
}

async fn recover(outside: &mut OutsideTx, coordinator: Coordinator, aborted: bool) -> Result<()> {
	let mut passes = if aborted {
		Passes::new(
			"transactions.coordinator.aborted",
			Duration::from_millis(1000),
		)
	} else {
		Passes::new(
			"transactions.coordinator.active",
			Duration::from_millis(100),
		)
	};
	loop {
		// A failed pass keeps the transaction decisions it could not act on.
		// Run each pass under a separately owned, drained token so an
		// unconfirmed disposal ends only that pass rather than stopping recovery.
		let pass_coordinator = coordinator.clone();
		let outcome = aidash_application::task_group::spawn_isolated_root(outside, move |child| {
			Box::pin(async move {
				let result = pass_coordinator.recover_kind(child, aborted).await;
				let _ = child.require_disposed("the next pass");
				result
			})
		})
		.join()
		.await;
		outcome.apply_refusal_note();
		passes.run(async { outcome.value }).await;
		outside.require_disposed("the next pass")?;
		passes.wait().await;
	}
}

/// The supervisor retains recovery during drain and cancels the owned loop afterward.
pub async fn run_participant(outside: &mut OutsideTx, participant: Participant) -> Result<()> {
	let mut passes = Passes::new("transactions.participant", Duration::from_secs(1));
	loop {
		// A failed pass keeps the barriers it could not release.
		// Run each pass under a separately owned, drained token so an
		// unconfirmed disposal ends only that pass rather than stopping recovery.
		let pass_participant = participant.clone();
		let outcome = aidash_application::task_group::spawn_isolated_root(outside, move |child| {
			Box::pin(async move {
				let result = pass_participant.recover_once(child).await;
				let _ = child.require_disposed("the next pass");
				result
			})
		})
		.join()
		.await;
		outcome.apply_refusal_note();
		passes.run(async { outcome.value }).await;
		outside.require_disposed("the next pass")?;
		passes.wait().await;
	}
}
