//! What calls cost, for a Task, for its Workspace and for the Tenant around them.
use super::*;
use crate::{
	ports::TenantRepository,
	tenants::{NewWorkspace, change_tenant},
	test_support::connect_model,
};
use aidash_domain::{
	WorkspaceAccessMode, WorkspaceId,
	budgets::Payment,
	provider::usage::{ProviderCost, ReportedUsage},
};

fn said(nanocredits: Option<i64>) -> ReportedUsage {
	ReportedUsage {
		input_tokens: Some(10),
		output_tokens: Some(2),
		cost: nanocredits.map(|nanocredits| ProviderCost {
			nanocredits,
			upstream_nanocredits: None,
		}),
		..Default::default()
	}
}

/// The route of the Run's own Model, which asks for no key.
fn keyless() -> InferenceRoute {
	InferenceRoute {
		model: "local".into(),
		connection_id: None,
	}
}

/// Every kind of call counts once, in the one way that tells what is known of its cost.
#[test]
fn a_sum_tells_known_costs_from_unknown_ones_and_from_what_a_plan_covers() {
	let (mut ws, runs) = participants(1, NOW);
	let (auth, task) = (runs[0], runs[0].task_id);
	let mut call = |payment, cost: Option<Option<i64>>| {
		let new = NewReservation {
			payment,
			..charge(&ws, auth, Purpose::Participant)
		};
		let id = new.attempt_id;
		ws.reserve(new, NOW).unwrap();
		ws.inference_usage.insert(
			id,
			InferenceUsage {
				route: keyless(),
				input_tokens: None,
				output_tokens: None,
				cache_read_tokens: None,
			},
		);
		if let Some(cost) = cost {
			assert!(ws.record_usage(id, said(cost), NOW).unwrap());
		}
		id
	};
	call(Payment::Metered, None);
	call(Payment::Metered, Some(Some(7)));
	call(Payment::Metered, Some(Some(0)));
	call(Payment::Metered, Some(None));
	let lost = call(Payment::Metered, None);
	call(Payment::Included, Some(None));
	let unsent = call(Payment::Included, None);
	// The turn of an External Agent and the one request that it made of its model.
	call(Payment::PerRequest, Some(None));
	call(Payment::Metered, Some(Some(30)));
	ws.mark_unknown(lost, NOW).unwrap();
	assert!(ws.release_unsent(unsent, NOW).unwrap());

	let expected = Spending {
		spent_nanocredits: 37,
		unknown_cost_calls: 2,
		included_calls: 1,
		input_tokens: 60,
		output_tokens: 12,
	};
	assert_eq!(ws.spending(NOW), expected);
	assert_eq!(ws.task_spending(task), expected);

	// A receipt that comes next month is still about this month's call.
	let next_month = NOW + Duration::days(31);
	assert!(ws.record_usage(lost, said(Some(5)), next_month).unwrap());
	assert_eq!(ws.spending(next_month), Spending::default());
	let spent = ws.spending(NOW);
	assert_eq!((spent.spent_nanocredits, spent.unknown_cost_calls), (42, 1));
	assert_eq!(ws.task_spending(task), spent);
}

/// Who pays is settled before the call leaves, by the route and not by whoever asks.
#[test]
fn a_call_cannot_claim_another_payment_than_that_of_its_route() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	let as_paid_by = |ws: &WorkspaceState, payment| NewReservation {
		payment,
		..charge(ws, auth, Purpose::Participant)
	};
	let metered = as_paid_by(&ws, Payment::Metered);
	assert!(ws.reserve_inference(metered, keyless(), NOW).is_err());
	let included = as_paid_by(&ws, Payment::Included);
	ws.reserve_inference(included, keyless(), NOW).unwrap();

	let (connection, _) = connect_model(&mut ws, NOW);
	let another = InferenceRoute {
		connection_id: Some(connection),
		..keyless()
	};
	let metered = as_paid_by(&ws, Payment::Metered);
	assert!(
		ws.reserve_inference(metered, another, NOW).is_err(),
		"the Run's own Model uses no Connection"
	);
}

/// A second Workspace of the same Tenant with a Task at work, beside the one of `participants`.
async fn beside(
	outside: &mut OutsideTx,
	store: &MemoryRepository,
	ws: &WorkspaceState,
) -> (WorkspaceId, RunAuthority) {
	let (owner, tenant) = (ws.tenant.owner_identity_id, ws.tenant.id);
	let id = change_tenant(outside, store, tenant, |state, now| {
		let new = NewWorkspace {
			label: "Second".into(),
			slug: None,
			access_mode: WorkspaceAccessMode::Open,
			dreaming_enabled: None,
			network: None,
			member_ids: BTreeSet::new(),
			history_disclosure_accepted: true,
		};
		Ok(state.create_workspace(owner, new, now)?.id)
	})
	.await
	.unwrap();
	let auth = store
		.transact(outside, id, |state, now| {
			let new = task_of(state, owner);
			let task = state.start_task(new, &[], now)?;
			let run = *state.tasks[&task].runs.keys().next().unwrap();
			state.acquire(task, run, "second", Duration::hours(1), now)
		})
		.await
		.unwrap();
	(id, auth)
}

#[tokio::test]
async fn a_tenant_sums_up_what_its_workspaces_spent() {
	OutsideTx::test_root(async |outside| {
		let (ws, runs) = participants(1, NOW);
		let (first, tenant) = (ws.workspace.id, ws.tenant.id);
		let store = MemoryRepository::new(ws.clone());
		let (second, other) = beside(outside, &store, &ws).await;
		for (workspace, auth, cost) in [(first, runs[0], Some(5)), (second, other, None)] {
			let new = charge(&ws, auth, Purpose::Participant);
			store
				.transact(outside, workspace, move |state, now| {
					let id = new.attempt_id;
					state.reserve(new, now)?;
					state.settle(id, cost, now)
				})
				.await
				.unwrap();
		}
		let summary = store
			.transact_tenant(outside, tenant, |state, now| Ok(state.usage_summary(now)))
			.await
			.unwrap();
		assert_eq!(
			serde_json::to_value(summary).unwrap(),
			json!({
				"month": "1970-01",
				"spent_nanocredits": 5,
				"unknown_cost_calls": 1,
				"included_calls": 0,
				"input_tokens": 0,
				"output_tokens": 0,
				"stored_bytes": 0
			})
		);
	})
	.await;
}
