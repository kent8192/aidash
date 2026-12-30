//! What brings a Worker to a Workspace where none is at work. Each of these once stayed asleep.
use super::*;
use crate::{
	ports::blob_store::StorageGeneration,
	registry::ConnectionState,
	test_support::connect_model,
	workspace_files::{Blob, NewUpload},
	workspaces::Settings,
};
use aidash_domain::{RunKind, capabilities::Digest};
use rstest::rstest;
use std::sync::Arc;

const LEASE: Duration = Duration::hours(1);

/// A Workspace whose only Task has ended and been delivered.
fn idle() -> (WorkspaceState, RunAuthority) {
	let (mut ws, runs) = participants(1, NOW);
	let (auth, owner) = (runs[0], ws.tenant.owner_identity_id);
	ws.stop_task(auth.task_id, owner, NOW).unwrap();
	ws.task_mut(auth.task_id)
		.unwrap()
		.mark_delivered(NOW)
		.unwrap();
	(ws, auth)
}

/// Regression: only a visit of a Worker reaps uploads, and an abandoned one asked for none.
#[test]
fn an_abandoned_upload_in_an_otherwise_idle_workspace_wakes_demand() {
	let (mut ws, _) = idle();
	let owner = ws.tenant.owner_identity_id;
	let upload = |ws: &mut WorkspaceState, expires_at| {
		let new = NewUpload {
			file_name: "book.md".into(),
			media_type: "text/markdown".into(),
			total_bytes: 3,
			expires_at,
		};
		ws.create_upload(owner, new, NOW).unwrap()
	};
	let part = |number: u8| Blob {
		digest: Digest::from_bytes([number; 32]),
		generation: StorageGeneration::new(2).unwrap(),
		size: 1,
	};
	let abandoned = upload(&mut ws, NOW + LEASE);
	ws.files.uploads.get_mut(&abandoned).unwrap().parts = vec![part(1)];
	let before = NOW + LEASE - Duration::seconds(1);
	assert_eq!(demand(&ws, before).demand_slots, 0);
	assert!(ws.reap_uploads(before).is_empty());

	let later = NOW + LEASE + Duration::minutes(5);
	let units = ws.actionable_units(later).unwrap();
	assert_eq!(
		(units.expired_leases, units.oldest_wait),
		(1, Duration::minutes(5))
	);
	let woken = demand(&ws, later);
	assert_eq!((woken.demand_slots, woken.expired_leases), (1, 1));
	assert_eq!(ws.reap_uploads(later), [part(1)]);
	assert_eq!(demand(&ws, later).demand_slots, 0);

	// The pieces of a finished upload go too, and nobody waits for that.
	let finished = upload(&mut ws, later + LEASE);
	{
		let row = ws.files.uploads.get_mut(&finished).unwrap();
		row.parts = vec![part(2), part(3)];
		row.completed = Some((part(4), later));
	}
	let units = ws.actionable_units(later).unwrap();
	assert_eq!(
		(units.expired_leases, units.oldest_wait),
		(1, Duration::zero())
	);
	assert_eq!(ws.reap_uploads(later).len(), 2);
	assert_eq!(demand(&ws, later).demand_slots, 0);

	let shown = serde_json::to_value(woken).unwrap();
	let fields: Vec<_> = shown.as_object().unwrap().keys().collect();
	assert_eq!(
		fields,
		[
			"active_runs",
			"demand_slots",
			"due_duties",
			"effective_ready_slots",
			"expired_leases",
			"ready_runs",
			"released_waits",
			"undelivered_outcomes",
		],
		"KEDA reads the same answer as before"
	);
}

/// A model call whose Run has gone keeps its money until somebody reconciles it.
#[test]
fn a_call_that_nobody_waits_for_wakes_demand_until_it_is_reconciled() {
	let (mut ws, runs) = participants(1, NOW);
	let (auth, owner) = (runs[0], ws.tenant.owner_identity_id);
	let call = charge(&ws, auth, Purpose::Participant, 5);
	ws.reserve(call.clone(), NOW).unwrap();
	assert_eq!(demand(&ws, NOW).expired_leases, 0, "it is still under way");
	assert_eq!(
		demand(&ws, NOW + LEASE).expired_leases,
		1,
		"its Run brings a Worker already"
	);
	ws.stop_task(auth.task_id, owner, NOW).unwrap();
	ws.task_mut(auth.task_id)
		.unwrap()
		.mark_delivered(NOW)
		.unwrap();
	assert_eq!(demand(&ws, NOW).demand_slots, 1);
	assert_eq!(
		ws.reconcile_stale_dispatches(NOW).unwrap(),
		[call.attempt_id]
	);
	assert_eq!(demand(&ws, NOW).demand_slots, 0);
	assert_eq!(ws.spending(NOW).reserved_nanocredits, 5);
}

/// Regression: once its outcome was delivered, nothing looked at an ended Task again.
#[rstest]
#[case::budget(true)]
#[case::model(false)]
fn deferred_dreaming_survives_outcome_delivery_and_starts_once_budget_or_model_recovers(
	#[case] lacks_money: bool,
) {
	let (mut ws, runs) = participants(1, NOW);
	let (task, owner) = (runs[0].task_id, ws.tenant.owner_identity_id);
	let (connection, _) = connect_model(&mut ws, NOW);
	let free = *ws
		.registry
		.models
		.iter()
		.find(|(_, model)| model.connection_id.is_none())
		.unwrap()
		.0;
	in_tenant(&mut ws, NOW, |tenant| tenant.disable_model(owner, free)).unwrap();
	let settings = |budget| Settings {
		dreaming_enabled: Some(true),
		monthly_budget_nanocredits: Some(budget),
		..Settings::default()
	};
	let set_connection = |ws: &mut WorkspaceState, connected: bool| {
		let registry = Arc::make_mut(&mut ws.registry);
		registry.connections.get_mut(&connection).unwrap().state = if connected {
			ConnectionState::Active
		} else {
			ConnectionState::NeedsReconnection
		};
	};
	ws.change_settings(owner, settings(lacks_money.then_some(1)), NOW)
		.unwrap();
	set_connection(&mut ws, lacks_money);
	ws.stop_task(task, owner, NOW).unwrap();
	ws.task_mut(task).unwrap().mark_delivered(NOW).unwrap();

	let later = NOW + Duration::hours(1);
	for now in [NOW, later] {
		assert!(ws.tasks[&task].dreaming_pending);
		assert_eq!(demand(&ws, now).demand_slots, 0);
		assert!(ws.acquire_next("learner", LEASE, now).unwrap().is_none());
	}

	ws.change_settings(owner, settings(None), later).unwrap();
	set_connection(&mut ws, true);
	let woken = demand(&ws, later);
	assert_eq!((woken.demand_slots, woken.ready_runs), (1, 1));
	let auth = ws.acquire_next("learner", LEASE, later).unwrap().unwrap();
	assert_eq!(auth.task_id, task);
	assert_eq!(
		ws.tasks[&task].runs[&auth.run_id].role_kind,
		RunKind::Dreaming
	);
	assert!(!ws.tasks[&task].dreaming_pending);
	assert_eq!(demand(&ws, later).active_runs, 1);
	ws.leave(auth, Leave::Done, later).unwrap();
	assert_eq!(demand(&ws, later).demand_slots, 0);
	assert!(ws.acquire_next("learner", LEASE, later).unwrap().is_none());
}

#[test]
fn a_workspace_that_stops_dreaming_forgets_what_it_put_off() {
	let (mut ws, runs) = participants(1, NOW);
	let (task, owner) = (runs[0].task_id, ws.tenant.owner_identity_id);
	let dreaming = |enabled| Settings {
		dreaming_enabled: Some(enabled),
		..Settings::default()
	};
	ws.change_settings(owner, dreaming(true), NOW).unwrap();
	ws.stop_task(task, owner, NOW).unwrap();
	assert!(ws.tasks[&task].dreaming_pending);
	ws.change_settings(owner, dreaming(false), NOW).unwrap();
	ws.change_settings(owner, dreaming(true), NOW).unwrap();
	ws.task_mut(task).unwrap().mark_delivered(NOW).unwrap();
	assert_eq!(demand(&ws, NOW).demand_slots, 0);
}

#[rstest]
#[case::at_once(0, 1)]
#[case::when_the_provider_says(7, 7)]
#[case::much_later(3_600, 60)]
fn a_refused_model_call_is_made_again_within_a_second_to_a_minute(
	#[case] asked: i64,
	#[case] waits: i64,
) {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	ws.wait_model_retry(auth, Duration::seconds(asked), NOW)
		.unwrap();
	let run = &ws.tasks[&auth.task_id].runs[&auth.run_id];
	assert_eq!(
		(run.phase, run.wait_reason),
		(
			RunPhase::WaitingForOperation,
			Some(WaitReason::ExternalOperation)
		)
	);
	let due = NOW + Duration::seconds(waits);
	let early = due - Duration::milliseconds(1);
	assert_eq!(demand(&ws, early).demand_slots, 0);
	assert!(ws.acquire_next("free", LEASE, early).unwrap().is_none());
	assert!(
		ws.acquire(auth.task_id, auth.run_id, "free", LEASE, early)
			.is_err()
	);

	let later = due + Duration::seconds(5);
	let units = ws.actionable_units(later).unwrap();
	assert_eq!(
		(units.released_waits, units.oldest_wait),
		(1, Duration::seconds(5))
	);
	let next = ws.acquire_next("free", LEASE, later).unwrap().unwrap();
	assert_eq!(next.run_id, auth.run_id);
	let state = &ws.tasks[&auth.task_id];
	assert!(state.retry_waits.is_empty() && state.wait_keys.is_empty());
	assert_eq!(demand(&ws, later).released_waits, 0);
}

#[test]
fn a_run_whose_agent_left_the_registry_does_not_wait_for_a_model() {
	let (mut ws, runs) = participants(2, NOW);
	let owner = ws.tenant.owner_identity_id;
	assert!(
		!ws.wait_model_unbound(runs[0], NOW).unwrap(),
		"its model can be called"
	);
	let models: Vec<_> = ws.registry.models.keys().copied().collect();
	in_tenant(&mut ws, NOW, |tenant| {
		tenant.disable_model(owner, models[0])
	})
	.unwrap();
	assert!(ws.wait_model_unbound(runs[0], NOW).unwrap());
	let phase =
		|ws: &WorkspaceState, auth: RunAuthority| ws.tasks[&auth.task_id].runs[&auth.run_id].phase;
	assert_eq!(phase(&ws, runs[0]), RunPhase::WaitingForOperation);
	assert_eq!(demand(&ws, NOW + LEASE).released_waits, 0);

	in_tenant(&mut ws, NOW, |tenant| tenant.remove_agent(owner, "reader")).unwrap();
	assert!(ws.wait_model_unbound(runs[1], NOW).unwrap());
	assert_eq!(phase(&ws, runs[1]), RunPhase::Failed);
	assert_eq!(
		demand(&ws, NOW).released_waits,
		1,
		"the first Run wakes to find out the same"
	);
	let next = ws.acquire_next("free", LEASE, NOW).unwrap().unwrap();
	assert_eq!(next.run_id, runs[0].run_id);
	assert!(ws.wait_model_unbound(next, NOW).unwrap());
	assert_eq!(phase(&ws, runs[0]), RunPhase::Failed);
}

/// An account says when its allowance is back, which may be days away. Somebody may buy more.
#[rstest]
#[case::already_back(-5, 1)]
#[case::soon(300, 300)]
#[case::in_days(200_000, 3_600)]
fn a_used_up_allowance_is_looked_at_again_within_the_hour(
	#[case] resets_in: i64,
	#[case] waits: i64,
) {
	let (mut ws, runs) = participants(1, NOW);
	ws.wait_allowance(runs[0], NOW + Duration::seconds(resets_in), NOW)
		.unwrap();
	let due = NOW + Duration::seconds(waits);
	assert_eq!(demand(&ws, due - Duration::milliseconds(1)).demand_slots, 0);
	assert_eq!(demand(&ws, due).demand_slots, 1);
}
