// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

#[path = "support/database.rs"]
mod support;
use aidash_application::{
	OutsideTx,
	coordination::InferenceRoute,
	ports::WorkspaceRepository,
	sign_in::Repository,
	workspaces::{self, WorkspaceDirectory},
};
use aidash_domain::{
	WorkspaceId,
	budgets::{NewReservation, Purpose},
	identity::dashboard::SignIn,
	ids::IdentityId,
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
	workspace::WorkspaceSlug,
};
use aidash_enterprise_server::{BUILD, billing};
use aidash_server::{
	Store,
	database::{scope::DatabaseScope, test_root},
	http::{Actor, Request},
};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

async fn person(store: &Store, outside: &mut OutsideTx) -> IdentityId {
	let now = Utc::now();
	store
		.identify(
			outside,
			&SignIn {
				issuer: "https://sign-in.example.test".into(),
				subject: Uuid::new_v4().to_string(),
				auth_time: now,
				verified_email: None,
				display_name: None,
			},
			now,
		)
		.await
		.unwrap()
		.id
		.into()
}

async fn workspace(store: &Store, outside: &mut OutsideTx, owner: IdentityId) -> WorkspaceId {
	workspaces::create_shared(
		outside,
		store,
		owner,
		WorkspaceSlug::parse(Uuid::new_v4().to_string()).unwrap(),
		"Shared".into(),
		Utc::now(),
	)
	.await
	.unwrap()
	.id
}

async fn report(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
	body: Option<Value>,
) -> aidash_server::Result<Value> {
	let actor = Actor {
		person,
		run: None,
		script: None,
		subject: String::new(),
		email: None,
	};
	let req = Request {
		method: if body.is_some() { "PATCH" } else { "GET" }.into(),
		path: format!("/api/workspaces/{ws}/billing"),
		headers: Default::default(),
		query: Default::default(),
		body: serde_json::to_vec(&body)?.into(),
	};
	let reply = billing::handle(store, outside, &actor, ws, &req).await?;
	Ok(serde_json::from_slice(&reply.body)?)
}

#[tokio::test]
async fn only_the_current_owner_can_change_the_workspace_limit() {
	let f = support::database().await;
	let store = &f.store;
	test_root(async |outside| {
		let owner = person(store, outside).await;
		let member = person(store, outside).await;
		let ws = workspace(store, outside, owner).await;
		let other = workspace(store, outside, member).await;
		let updated = report(store, outside, owner, ws, Some(json!({"slot_limit":2})))
			.await
			.unwrap();
		assert_eq!(updated["effective_slots"], 2);
		// Use the same query and key in both scopes. Only the database policy differs.
		for (scope, expected) in [(ws, Some(2)), (other, None)] {
			store
				.pool
				.atomic_with(outside, &DatabaseScope::of(scope), async |tx| {
					let now = aidash_server::lock_workspace(tx, scope).await?;
					assert_eq!(billing::effective_slots(tx, ws, now).await?, expected);
					Ok(())
				})
				.await
				.unwrap();
		}
		assert!(report(store, outside, member, ws, None).await.is_err());
		assert!(
			report(store, outside, member, other, None).await.unwrap()["effective_slots"].is_null()
		);

		let recipient = "member@example.test";
		let (_, token) = store
			.transact(outside, ws, |s, now| {
				s.invite(owner, recipient.into(), true, now)
			})
			.await
			.unwrap();
		workspaces::join_workspace(outside, store, store, member, recipient, &token, true)
			.await
			.unwrap();
		assert_eq!(
			report(store, outside, member, ws, None).await.unwrap()["effective_slots"],
			2
		);
		assert!(
			report(store, outside, member, ws, Some(json!({"slot_limit":null})))
				.await
				.unwrap_err()
				.is_forbidden()
		);
		for invalid in [
			json!({}),
			json!({"slot_limit":0}),
			json!({"slot_limit":1,"subscription_slots":10}),
		] {
			assert!(
				report(store, outside, owner, ws, Some(invalid))
					.await
					.is_err()
			);
		}
		assert_eq!(
			report(store, outside, owner, ws, None).await.unwrap()["slot_limit"],
			2
		);
		store
			.transact(outside, ws, |state, now| {
				state.transfer_ownership(owner, member, now)
			})
			.await
			.unwrap();
		assert!(
			report(store, outside, owner, ws, Some(json!({"slot_limit":null})))
				.await
				.unwrap_err()
				.is_forbidden()
		);
		assert!(
			report(store, outside, member, ws, Some(json!({"slot_limit":null})))
				.await
				.unwrap()["effective_slots"]
				.is_null()
		);
		store.delete_owned(outside, ws, member).await.unwrap();
		assert!(report(store, outside, owner, ws, None).await.is_err());
	})
	.await;
}

#[tokio::test]
async fn owners_cannot_override_a_subscription_or_extend_its_grace_period() {
	use billing::{Status, Subscription, apply_subscription};
	let f = support::database().await;
	let store = &f.store;
	test_root(async |outside| {
		let owner = person(store, outside).await;
		let ws = workspace(store, outside, owner).await;
		let subscription = |status| Subscription {
			tier: "team".into(),
			slots: 3.try_into().unwrap(),
			status,
		};
		apply_subscription(store, outside, ws, subscription(Status::Active))
			.await
			.unwrap();
		for (value, expected) in [(json!(2), 2), (json!(8), 3), (Value::Null, 3)] {
			let changed = report(store, outside, owner, ws, Some(json!({"slot_limit":value})))
				.await
				.unwrap();
			assert_eq!(changed["effective_slots"], expected);
		}
		let now = Utc::now();
		for (status, expected) in [
			(
				Status::PastDue {
					grace_ends_at: now + Duration::hours(1),
				},
				3,
			),
			(Status::PastDue { grace_ends_at: now }, 0),
			(Status::Suspended, 0),
			(Status::Canceled, 0),
		] {
			apply_subscription(store, outside, ws, subscription(status))
				.await
				.unwrap();
			let changed = report(store, outside, owner, ws, Some(json!({"slot_limit":8})))
				.await
				.unwrap();
			assert_eq!(changed["effective_slots"], expected);
			assert_eq!(changed["subscription_slots"], 3);
		}
	})
	.await;
}

#[tokio::test]
async fn one_workspace_shares_slots_and_settles_the_original_attempt_once() {
	let mut f = support::database().await;
	BUILD.extension.install(&mut f.store).unwrap();
	let store = &f.store;
	test_root(async |outside| {
		let owner = person(store, outside).await;
		let ws = workspace(store, outside, owner).await;
		report(store, outside, owner, ws, Some(json!({"slot_limit":1})))
			.await
			.unwrap();
		let (first, other, peer) = store
			.transact(outside, ws, |state, now| {
				state.change_settings(
					owner,
					workspaces::Settings {
						monthly_budget_nanocredits: Some(Some(100)),
						label: None,
						dreaming_enabled: None,
					},
					now,
				)?;
				let agent = state.register_agent(
					owner,
					NewSpecialist {
						agent: AgentRef {
							agent_id: "writer".into(),
							agent_version: "1.0".into(),
						},
						name: "Writer".into(),
						instructions: "Publish results".into(),
						uses: Default::default(),
					},
					now,
				)?;
				let mut start = || {
					let id = state.start_task(
						NewTask {
							id: Uuid::new_v4().into(),
							workspace_id: ws,
							requester: owner,
							title: "Summary".into(),
							goal: GoalText::parse("Summarize the evidence")?,
							limits: TaskLimits {
								initial_participants: 1,
								judge_headroom_nanocredits: Some(5),
								..Default::default()
							},
							duty_event_id: None,
						},
						std::slice::from_ref(&agent),
						now,
					)?;
					Ok::<_, aidash_application::Error>((
						id,
						*state.tasks[&id].runs.keys().next().unwrap(),
					))
				};
				let (task, run) = start()?;
				let (other, peer) = start()?;
				let first = state.acquire(task, run, "first", Duration::minutes(5), now)?;
				Ok((first, other, peer))
			})
			.await
			.unwrap();
		let acquire = |state: &mut aidash_application::coordination::WorkspaceState, now| {
			state.acquire(other, peer, "second", Duration::minutes(5), now)
		};
		assert!(matches!(
			store.transact(outside, ws, acquire).await,
			Err(aidash_application::Error::Conflict(_))
		));
		let attempt = Uuid::new_v4().into();
		store
			.transact(outside, ws, |state, now| {
				let unsent = Uuid::new_v4().into();
				state.reserve_inference(
					NewReservation {
						attempt_id: unsent,
						authority: first,
						purpose: Purpose::Work,
						request_digest: "c".repeat(64),
						estimate_nanocredits: 15,
					},
					InferenceRoute {
						model: "chat".into(),
						connection_id: None,
					},
					now,
				)?;
				assert!(state.release_unsent(unsent, now)?);
				state.reserve_inference(
					NewReservation {
						attempt_id: attempt,
						authority: first,
						purpose: Purpose::Work,
						request_digest: "e".repeat(64),
						estimate_nanocredits: 80,
					},
					InferenceRoute {
						model: "chat".into(),
						connection_id: None,
					},
					now,
				)?;
				state.mark_unknown(attempt)?;
				Ok(())
			})
			.await
			.unwrap();
		let statement = report(store, outside, owner, ws, None).await.unwrap();
		assert_eq!(statement["active_slots"], 1);
		assert_eq!(statement["monthly_budget_nanocredits"], 100);
		assert_eq!(statement["reserved_nanocredits"], 80);
		store
			.transact(outside, ws, |state, now| {
				state
					.task_mut(first.task_id)?
					.runs
					.get_mut(&first.run_id)
					.unwrap()
					.lease_expires_at = Some(now);
				Ok(())
			})
			.await
			.unwrap();
		let next = store.transact(outside, ws, acquire).await.unwrap();
		let over_budget = store
			.transact(outside, ws, |state, now| {
				state.reserve_inference(
					NewReservation {
						attempt_id: Uuid::new_v4().into(),
						authority: next,
						purpose: Purpose::Work,
						request_digest: "d".repeat(64),
						estimate_nanocredits: 11,
					},
					InferenceRoute {
						model: "chat".into(),
						connection_id: None,
					},
					now,
				)
			})
			.await;
		assert!(matches!(
			over_budget,
			Err(aidash_application::Error::BudgetExhausted { .. })
		));
		billing::apply_subscription(
			store,
			outside,
			ws,
			billing::Subscription {
				tier: "team".into(),
				slots: 1.try_into().unwrap(),
				status: billing::Status::Suspended,
			},
		)
		.await
		.unwrap();
		for expected in [true, false] {
			let changed = store
				.transact(outside, ws, |state, now| state.settle(attempt, 61, now))
				.await
				.unwrap();
			assert_eq!(changed, expected);
		}
		let statement = report(store, outside, owner, ws, None).await.unwrap();
		assert_eq!(statement["active_slots"], 1);
		assert_eq!(statement["reserved_nanocredits"], 0);
		assert_eq!(statement["spent_nanocredits"], 61);
		assert_eq!(statement["effective_slots"], 0);
	})
	.await;
}
