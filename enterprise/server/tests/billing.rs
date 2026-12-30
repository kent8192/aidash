// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

#[path = "support/database.rs"]
mod support;
use aidash_application::{
	OutsideTx,
	configurator::{
		AuthorKind, ConfiguratorMessage, ConfiguratorRepository, ConfiguratorSession, Entry, Turn,
	},
	coordination::{InferenceRoute, WorkspaceState},
	ports::{TenantRepository, WorkspaceRepository},
	sign_in::Repository,
	tenants::{self, NewTenant, NewWorkspace, TenantSettings},
	test_support::keyless_model,
};
use aidash_domain::{
	AgentEngine, RunAuthority, TenantId, WorkspaceId,
	budgets::{NewReservation, Purpose},
	identity::dashboard::SignIn,
	ids::{AttemptId, IdentityId, RunId, TaskId},
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
	tenant::{InvitedRole, TenantRole},
	workspace::WorkspaceAccessMode,
};
use aidash_enterprise_server::{
	BUILD,
	billing::{self, Status, Subscription, apply_subscription},
};
use aidash_server::{
	Store,
	database::{scope::DatabaseScope, test_root},
	http::{Actor, Request},
	lock_tenant,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

/// The Slots of an installation that sets none, which bound a Tenant without a subscription.
const INSTALLATION_SLOTS: u32 = 1024;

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

async fn tenant(
	store: &Store,
	outside: &mut OutsideTx,
	owner: IdentityId,
) -> (TenantId, WorkspaceId) {
	let new = NewTenant {
		label: "Shared".into(),
		slug: None,
		monthly_budget_nanocredits: None,
	};
	let (tenant, first) = tenants::create_shared(outside, store, owner, new, Utc::now())
		.await
		.unwrap();
	(tenant.id, first.id)
}

async fn report(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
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
		path: format!("/api/tenants/{tenant}/billing"),
		headers: Default::default(),
		query: Default::default(),
		body: serde_json::to_vec(&body)?.into(),
	};
	let reply = billing::handle(store, outside, &actor, tenant, &req).await?;
	Ok(serde_json::from_slice(&reply.body)?)
}

fn subscription(slots: u16, status: Status) -> Subscription {
	Subscription {
		plan: "team".into(),
		slots: slots.try_into().unwrap(),
		monthly_cap_nanocredits: None,
		portal_url: None,
		status,
	}
}

#[tokio::test]
async fn only_a_current_owner_can_change_the_tenant_limit() {
	let f = support::database().await;
	let store = &f.store;
	test_root(async |outside| {
		let owner = person(store, outside).await;
		let member = person(store, outside).await;
		let (shared, _) = tenant(store, outside, owner).await;
		let (other, _) = tenant(store, outside, member).await;
		let updated = report(store, outside, owner, shared, Some(json!({"slot_limit":2})))
			.await
			.unwrap();
		assert_eq!(
			updated,
			json!({
				"plan": "none",
				"status": "unsubscribed",
				"slots": 2,
				"monthly_budget_nanocredits": null,
				"portal_url": null,
				"owner_name": null,
			})
		);
		// Use the same query and key in both scopes. Only the database policy differs.
		for (scope, expected) in [(shared, Some(2)), (other, None)] {
			store
				.pool
				.atomic_with(outside, &DatabaseScope::Tenant(scope.get()), async |tx| {
					let now = lock_tenant(tx, scope).await?;
					assert_eq!(billing::effective_slots(tx, shared, now).await?, expected);
					Ok(())
				})
				.await
				.unwrap();
		}
		assert!(report(store, outside, member, shared, None).await.is_err());
		assert_eq!(
			report(store, outside, member, other, None).await.unwrap()["slots"],
			INSTALLATION_SLOTS
		);

		let (_, token) = tenants::change_tenant(outside, store, shared, |state, now| {
			state.invite(
				owner,
				InvitedRole::Administrator,
				&BTreeSet::new(),
				true,
				now,
			)
		})
		.await
		.unwrap();
		tenants::accept_invitation(outside, store, store, member, &token, true)
			.await
			.unwrap();
		assert_eq!(
			report(store, outside, member, shared, None).await.unwrap()["slots"],
			2
		);
		// An Administrator manages Connections, and never the bill.
		assert!(
			report(
				store,
				outside,
				member,
				shared,
				Some(json!({"slot_limit":null}))
			)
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
				report(store, outside, owner, shared, Some(invalid))
					.await
					.is_err()
			);
		}
		assert_eq!(
			report(store, outside, owner, shared, None).await.unwrap()["slots"],
			2
		);
		tenants::change_tenant(outside, store, shared, |state, now| {
			state.assign_role(owner, member, TenantRole::Owner, now)?;
			state.assign_role(member, owner, TenantRole::Administrator, now)
		})
		.await
		.unwrap();
		assert!(
			report(
				store,
				outside,
				owner,
				shared,
				Some(json!({"slot_limit":null}))
			)
			.await
			.unwrap_err()
			.is_forbidden()
		);
		assert_eq!(
			report(
				store,
				outside,
				member,
				shared,
				Some(json!({"slot_limit":null}))
			)
			.await
			.unwrap()["slots"],
			INSTALLATION_SLOTS
		);
		tenants::delete_tenant(outside, store, store, member, shared)
			.await
			.unwrap();
		assert!(report(store, outside, owner, shared, None).await.is_err());
	})
	.await;
}

#[tokio::test]
async fn owners_cannot_override_a_subscription_or_extend_its_grace_period() {
	let f = support::database().await;
	let store = &f.store;
	test_root(async |outside| {
		let owner = person(store, outside).await;
		let (shared, _) = tenant(store, outside, owner).await;
		apply_subscription(store, outside, shared, subscription(3, Status::Active))
			.await
			.unwrap();
		for (value, expected) in [(json!(2), 2), (json!(8), 3), (Value::Null, 3)] {
			let changed = report(
				store,
				outside,
				owner,
				shared,
				Some(json!({"slot_limit":value})),
			)
			.await
			.unwrap();
			assert_eq!(changed["slots"], expected);
			assert_eq!(changed["plan"], "team");
		}
		let now = Utc::now();
		for (status, name, expected) in [
			(
				Status::PastDue {
					grace_ends_at: now + Duration::hours(1),
				},
				"past_due",
				3,
			),
			(Status::PastDue { grace_ends_at: now }, "past_due", 0),
			(Status::Suspended, "suspended", 0),
			(Status::Canceled, "canceled", 0),
		] {
			apply_subscription(store, outside, shared, subscription(3, status))
				.await
				.unwrap();
			let changed = report(store, outside, owner, shared, Some(json!({"slot_limit":8})))
				.await
				.unwrap();
			assert_eq!(changed["slots"], expected);
			assert_eq!(changed["status"], name);
		}
	})
	.await;
}

#[tokio::test]
async fn members_see_the_tighter_budget_and_only_an_owner_gets_the_payment_portal() {
	let f = support::database().await;
	let store = &f.store;
	test_root(async |outside| {
		let owner = person(store, outside).await;
		let member = person(store, outside).await;
		let (shared, _) = tenant(store, outside, owner).await;
		let (_, token) = tenants::change_tenant(outside, store, shared, |state, now| {
			state.invite(owner, InvitedRole::Member, &BTreeSet::new(), true, now)
		})
		.await
		.unwrap();
		tenants::accept_invitation(outside, store, store, member, &token, true)
			.await
			.unwrap();
		let portal = "https://billing.example.test/session";
		for invalid in [
			Subscription {
				portal_url: Some("http://billing.example.test".into()),
				..subscription(3, Status::Active)
			},
			Subscription {
				monthly_cap_nanocredits: Some(-1),
				..subscription(3, Status::Active)
			},
			Subscription {
				plan: " ".into(),
				..subscription(3, Status::Active)
			},
		] {
			assert!(
				apply_subscription(store, outside, shared, invalid)
					.await
					.is_err()
			);
		}
		apply_subscription(
			store,
			outside,
			shared,
			Subscription {
				monthly_cap_nanocredits: Some(500),
				portal_url: Some(portal.into()),
				..subscription(3, Status::Active)
			},
		)
		.await
		.unwrap();
		for (own, expected) in [(None, 500), (Some(900), 500), (Some(200), 200)] {
			tenants::change_tenant(outside, store, shared, |state, now| {
				let change = TenantSettings {
					label: None,
					monthly_budget_nanocredits: Some(own),
				};
				state.change_settings(owner, change, now)
			})
			.await
			.unwrap();
			for (person, link) in [(owner, json!(portal)), (member, Value::Null)] {
				let seen = report(store, outside, person, shared, None).await.unwrap();
				assert_eq!(seen["monthly_budget_nanocredits"], expected);
				assert_eq!(seen["portal_url"], link);
			}
		}
	})
	.await;
}

/// A Task with one Run in `workspace`, for the Agent `writer@1.0`.
fn start(
	state: &mut WorkspaceState,
	requester: IdentityId,
	now: DateTime<Utc>,
) -> aidash_application::Result<(TaskId, RunId)> {
	let task = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: state.workspace.id,
		requester,
		title: "Summary".into(),
		goal: GoalText::parse("Summarize the evidence")?,
		limits: TaskLimits {
			initial_participants: 1,
			judge_headroom_nanocredits: Some(5),
			..Default::default()
		},
		duty_event_id: None,
	};
	let id = state.start_task(task, &[writer()], now)?;
	Ok((id, *state.tasks[&id].runs.keys().next().unwrap()))
}

fn writer() -> AgentRef {
	AgentRef {
		agent_id: "writer".into(),
		agent_version: "1.0".into(),
	}
}

fn reserve(
	state: &mut WorkspaceState,
	authority: RunAuthority,
	attempt_id: AttemptId,
	estimate_nanocredits: i64,
	now: DateTime<Utc>,
) -> aidash_application::Result<()> {
	let new = NewReservation {
		attempt_id,
		tenant_id: state.tenant.id,
		authority,
		purpose: Purpose::Participant,
		request_digest: "e".repeat(64),
		estimate_nanocredits,
	};
	let route = InferenceRoute {
		model: "chat".into(),
		connection_id: None,
	};
	state.reserve_inference(new, route, now).map(drop)
}

#[tokio::test]
async fn two_workspaces_share_the_slots_and_the_plan_of_their_tenant() {
	let mut f = support::database().await;
	BUILD.extension.install(&mut f.store).unwrap();
	let store = &f.store;
	test_root(async |outside| {
		let owner = person(store, outside).await;
		let (shared, first_ws) = tenant(store, outside, owner).await;
		let (other_tenant, other_ws) = tenant(store, outside, owner).await;
		let mut second_ws = None;
		for id in [shared, other_tenant] {
			let created = tenants::change_tenant(outside, store, id, |state, now| {
				let model =
					state.register_model(owner, "Local".into(), keyless_model(), None, now)?;
				let definition = NewSpecialist {
					agent: writer(),
					name: "Writer".into(),
					instructions: "Publish results".into(),
					engine: AgentEngine::InternalModel { model_id: model.id },
					uses: Default::default(),
				};
				state.register_agent(owner, definition, now)?;
				let second = NewWorkspace {
					label: "Second".into(),
					slug: None,
					access_mode: WorkspaceAccessMode::Open,
					dreaming_enabled: None,
					monthly_budget_nanocredits: None,
					member_ids: BTreeSet::new(),
					history_disclosure_accepted: true,
				};
				state.create_workspace(owner, second, now)
			})
			.await
			.unwrap();
			second_ws.get_or_insert(created.id);
		}
		let second_ws = second_ws.unwrap();
		let plan = |status| Subscription {
			monthly_cap_nanocredits: Some(100),
			..subscription(1, status)
		};
		for id in [shared, other_tenant] {
			apply_subscription(store, outside, id, plan(Status::Active))
				.await
				.unwrap();
		}
		let first = store
			.transact(outside, first_ws, |state, now| {
				let (task, run) = start(state, owner, now)?;
				state.acquire(task, run, "first", Duration::minutes(5), now)
			})
			.await
			.unwrap();
		let (task, run) = store
			.transact(outside, second_ws, |state, now| start(state, owner, now))
			.await
			.unwrap();
		let acquire = |state: &mut WorkspaceState, now| {
			state.acquire(task, run, "second", Duration::minutes(5), now)
		};
		// The sibling Workspace holds the only Slot of the Tenant.
		assert!(matches!(
			store.transact(outside, second_ws, acquire).await,
			Err(aidash_application::Error::Conflict(_))
		));
		// Another Tenant has its own.
		store
			.transact(outside, other_ws, |state, now| {
				let (task, run) = start(state, owner, now)?;
				state.acquire(task, run, "elsewhere", Duration::minutes(5), now)
			})
			.await
			.unwrap();

		let attempt = Uuid::new_v4().into();
		store
			.transact(outside, first_ws, |state, now| {
				let unsent = Uuid::new_v4().into();
				reserve(state, first, unsent, 15, now)?;
				assert!(state.release_unsent(unsent, now)?);
				reserve(state, first, attempt, 80, now)?;
				state.mark_unknown(attempt)
			})
			.await
			.unwrap();
		store
			.transact(outside, first_ws, |state, now| {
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
		// An expired lease frees the Slot for the sibling.
		let next = store.transact(outside, second_ws, acquire).await.unwrap();
		// What the first Workspace may still owe counts against the plan in the second.
		let over = store
			.transact(outside, second_ws, |state, now| {
				reserve(state, next, Uuid::new_v4().into(), 21, now)
			})
			.await;
		assert!(matches!(
			over,
			Err(aidash_application::Error::BudgetExhausted { .. })
		));
		store
			.transact(outside, second_ws, |state, now| {
				reserve(state, next, Uuid::new_v4().into(), 5, now)
			})
			.await
			.unwrap();

		// Configurator turns on a Tenant Connection share the same plan monthly cap.
		let session = store
			.open_session(outside, shared, |_, now| {
				Ok(ConfiguratorSession {
					id: Uuid::now_v7(),
					tenant_id: shared,
					title: String::new(),
					created_by: owner,
					selected_engine: None,
					created_at: now,
					updated_at: now,
				})
			})
			.await
			.unwrap();
		let over_configurator = store
			.transact_session(outside, shared, session.id, |_, conversation, now| {
				conversation.messages.push(Entry {
					message: ConfiguratorMessage {
						id: Uuid::now_v7(),
						session_id: session.id,
						sequence: 0,
						author_kind: AuthorKind::Configurator,
						author_id: Some(owner),
						body: String::new(),
						tool_calls: Vec::new(),
						diffs: Vec::new(),
						action_cards: Vec::new(),
						created_at: now,
					},
					turn: Some(Turn {
						reserved_nanocredits: 16,
						..Turn::default()
					}),
				});
				Ok(())
			})
			.await;
		assert!(matches!(
			over_configurator,
			Err(aidash_application::Error::BudgetExhausted { .. })
		));

		// A charge reaches its original attempt after the takeover and the end of the plan.
		apply_subscription(store, outside, shared, plan(Status::Suspended))
			.await
			.unwrap();
		for expected in [true, false] {
			let changed = store
				.transact(outside, first_ws, |state, now| {
					state.settle(attempt, 61, now)
				})
				.await
				.unwrap();
			assert_eq!(changed, expected);
		}
		let usage = store
			.transact_tenant(outside, shared, |state, now| Ok(state.usage_summary(now)))
			.await
			.unwrap();
		assert_eq!(usage.settled_nanocredits, 61);
		assert_eq!(usage.reserved_nanocredits, 5);
		assert_eq!(
			report(store, outside, owner, shared, None).await.unwrap()["slots"],
			0
		);
	})
	.await;
}
