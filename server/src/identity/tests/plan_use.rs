//! Who may use a person's plan: the Runs and the Configurator of their own Tenant, and the routes
//! that show, connect and end it.
use super::{
	plan_repository::{connected, registered},
	*,
};
use crate::testing::hire;
use aidash_domain::{
	RunAuthority, WorkspaceId,
	plan_connections::{Failure, PASTE_PORT, PlanConnection, State},
	task::{GoalText, NewTask, TaskLimits},
};
use app::{plan_connections::Repository, ports::WorkspaceRepository};

async fn start(store: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> RunAuthority {
	let agent = hire(store, outside, ws, "reader", "Read the receipt.").await;
	store
		.transact(outside, ws, move |state, now| {
			let new = NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester: state.tenant.owner_identity_id,
				title: "Check receipt".into(),
				goal: GoalText::parse("Report the receipt number")?,
				limits: TaskLimits {
					initial_participants: 1,
					..Default::default()
				},
				duty_event_id: None,
			};
			let task = state.start_task(new, &[agent], now)?;
			let run = *state.tasks[&task].runs.keys().next().unwrap();
			state.acquire(task, run, "original", Duration::minutes(2), now)
		})
		.await
		.unwrap()
}

/// Another worker continues the Run after the lease of `first` ended.
async fn take_over(store: &Store, outside: &mut OutsideTx, first: RunAuthority) -> RunAuthority {
	let ws = first.workspace_id;
	store
		.transact(outside, ws, move |state, now| {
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
	store
		.transact(outside, ws, move |state, now| {
			state.acquire(
				first.task_id,
				first.run_id,
				"replacement",
				Duration::minutes(2),
				now,
			)
		})
		.await
		.unwrap()
}

#[tokio::test]
async fn a_run_keeps_the_plan_it_began_with_and_only_while_it_is_admitted() {
	let (_db, store, shared, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let foreign = start(&store, outside, shared).await;
		assert!(matches!(
			Box::pin(plan_access(&store, outside, foreign)).await,
			Err(app::Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		let (tenant, workspace) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let run = start(&store, outside, workspace.id).await;
		assert!(matches!(
			Box::pin(plan_access(&store, outside, run)).await,
			Err(app::Error::Plan(Failure::NotConnected))
		));

		let (scope, row) = connected(&store, outside, person).await;
		assert_eq!(scope.tenant_id(), tenant.id);
		let access = Box::pin(plan_access(&store, outside, run)).await.unwrap();
		assert_eq!(access.pin, row.pin());
		assert_eq!(access.scope, scope);
		assert_eq!(access.authority, Some(run));
		let bound = store
			.read_workspace(outside, workspace.id, move |state, _| {
				Ok(state.task(run.task_id)?.contexts[&run.run_id]["personal_plan"].clone())
			})
			.await
			.unwrap();
		assert_eq!(bound, json!(row.id));

		// The adapter asks again before every call that spends the plan.
		store
			.check_run(outside, &scope, run, &access.pin)
			.await
			.unwrap();
		let mut other = access.pin.clone();
		other.account = "another account".into();
		assert!(matches!(
			store.check_run(outside, &scope, run, &other).await,
			Err(app::Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		assert!(matches!(
			store.check_run(outside, &scope, foreign, &access.pin).await,
			Err(app::Error::NotFound(_) | app::Error::ForbiddenBecause(_))
		));
		let next = take_over(&store, outside, run).await;
		assert!(
			store
				.check_run(outside, &scope, run, &access.pin)
				.await
				.is_err(),
			"the former worker has lost the Run"
		);
		let continued = Box::pin(plan_access(&store, outside, next)).await.unwrap();
		assert_eq!(continued.pin, access.pin);

		let ending = store
			.begin_disconnect(outside, &scope, row.revision)
			.await
			.unwrap()
			.unwrap();
		assert!(matches!(
			store.check_run(outside, &scope, next, &access.pin).await,
			Err(app::Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		store
			.finish_disconnect(
				outside,
				&ending.row,
				true,
				"plan_connection.tested",
				"owner",
			)
			.await
			.unwrap();
		assert!(matches!(
			store.check_run(outside, &scope, next, &access.pin).await,
			Err(app::Error::NotFound(_))
		));
		let (_, replaced) = connected(&store, outside, person).await;
		assert_ne!(replaced.id, row.id);
		assert!(
			matches!(
				Box::pin(plan_access(&store, outside, next)).await,
				Err(app::Error::Plan(Failure::NotConnected))
			),
			"a new sign-in does not take over a Run"
		);
	})
	.await;
}

#[tokio::test]
async fn the_configurator_uses_the_plan_of_the_person_whose_tenant_it_is() {
	let (_db, store, shared, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let shared = tenant_of(&store, outside, shared).await;
		let (tenant, _) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		assert!(matches!(
			configurator_plan(&store, outside, tenant.id, person).await,
			Err(app::Error::Plan(Failure::NotConnected))
		));
		let (scope, row) = connected(&store, outside, person).await;
		let access = configurator_plan(&store, outside, tenant.id, person)
			.await
			.unwrap();
		assert_eq!((access.scope, access.pin), (scope, row.pin()));
		assert_eq!(access.authority, None);
		for (tenant, person) in [(shared, person), (tenant.id, Uuid::now_v7().into())] {
			assert!(matches!(
				configurator_plan(&store, outside, tenant, person).await,
				Err(app::Error::ForbiddenBecause(_))
			));
		}

		let ineligible = PlanConnection {
			state: State::Ineligible,
			revision: row.revision + 1,
			..row.clone()
		};
		assert!(
			store
				.save_state(
					outside,
					&scope,
					row.revision,
					&ineligible,
					"plan_connection.tested",
					"owner"
				)
				.await
				.unwrap()
		);
		assert!(matches!(
			configurator_plan(&store, outside, tenant.id, person).await,
			Err(app::Error::Plan(Failure::Ineligible))
		));
	})
	.await;
}

async fn ask(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	method: &str,
	input: Value,
) -> Result<Value> {
	let asked = request(method, "", input, "");
	let reply = Box::pin(plan::handle(store, outside, tenant, person, &asked)).await?;
	assert_eq!(reply.headers["cache-control"], "no-store");
	Ok(body(&reply))
}

#[tokio::test]
async fn a_pasted_sign_in_waits_for_its_own_answer() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (tenant, _) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let tenant = tenant.id;
		assert_eq!(
			ask(&store, outside, tenant, person, "GET", json!({}))
				.await
				.unwrap(),
			json!({"enabled": true, "unavailable": null, "connection": null})
		);
		// Without a Secret Store there is no place for the tokens, and the page says so.
		let mut keyless = store.clone();
		keyless.identity.keys = Default::default();
		assert_eq!(
			ask(&keyless, outside, tenant, person, "GET", json!({}))
				.await
				.unwrap(),
			json!({
				"enabled": false,
				"unavailable": "needs_postgres_secret_store",
				"connection": null,
			})
		);
		let authorize = json!({"step": "authorize"});
		let refused = ask(&keyless, outside, tenant, person, "PUT", authorize.clone()).await;
		assert!(matches!(
			app::Error::from(refused.unwrap_err()),
			app::Error::ConnectionStoreUnavailable
		));

		let no_port = json!({"step": "authorize", "port": 0});
		assert!(
			ask(&store, outside, tenant, person, "PUT", no_port)
				.await
				.is_err()
		);
		let started = ask(&store, outside, tenant, person, "PUT", authorize)
			.await
			.unwrap();
		let redirect = format!("http://127.0.0.1:{PASTE_PORT}/auth/callback");
		assert_eq!(started["redirect_uri"], json!(redirect));
		assert_eq!(started["listening"], false);
		let attempt = &started["attempt_id"];
		let receive = |attempt: &Value| json!({"step": "receive", "attempt_id": attempt});
		assert_eq!(
			ask(&store, outside, tenant, person, "PUT", receive(attempt))
				.await
				.unwrap(),
			json!({"completed": null})
		);
		let mut relayed = receive(attempt);
		relayed["receipt"] = json!("from a listener that this server does not have");
		for input in [receive(&json!(Uuid::now_v7())), relayed] {
			assert!(matches!(
				ask(&store, outside, tenant, person, "PUT", input).await,
				Err(Error::Conflict(_))
			));
		}

		let url = started["authorization_url"].as_str().unwrap();
		let params = oidc_provider::authorization(url);
		let state = &params["state"];
		let complete = json!({
			"step": "complete",
			"attempt_id": attempt,
			"callback_url": format!("{redirect}?state={state}&error=server_error"),
		});
		assert_eq!(
			ask(&store, outside, tenant, person, "PUT", complete)
				.await
				.unwrap(),
			json!({"outcome": "failed", "connection": null})
		);
		assert!(matches!(
			ask(&store, outside, tenant, person, "PUT", receive(attempt)).await,
			Err(Error::Conflict(_))
		));
	})
	.await;
}

#[tokio::test]
async fn a_person_sees_and_ends_their_plan() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (scope, row) = registered(&store, outside, person).await;
		let tenant = scope.tenant_id();
		let vault = plan::service(&store).unwrap().store;
		vault.create_plan(outside, tenant, row.id).await.unwrap();

		let shown = ask(&store, outside, tenant, person, "GET", json!({}))
			.await
			.unwrap();
		let shown = &shown["connection"];
		assert_eq!(shown["id"], json!(row.id));
		assert_eq!(shown["state"], "needs_reconnection");
		assert!(shown.get("client_id").is_none() && shown.get("account").is_none());
		assert!(matches!(
			ask(&store, outside, tenant, person, "PATCH", json!({})).await,
			Err(Error::NotFound(_))
		));

		let end = |revision: i64| json!({"expected_revision": revision});
		assert!(matches!(
			ask(
				&store,
				outside,
				tenant,
				person,
				"DELETE",
				end(row.revision + 1)
			)
			.await,
			Err(Error::Conflict(_))
		));
		// It never had a token that the provider could confirm the end of.
		assert_eq!(
			ask(&store, outside, tenant, person, "DELETE", end(row.revision))
				.await
				.unwrap(),
			json!({"revoked": false})
		);
		assert!(matches!(
			ask(&store, outside, tenant, person, "DELETE", end(row.revision)).await,
			Err(Error::NotFound(_))
		));
		let token = SecretString::from("late token");
		assert!(
			vault
				.add_version(outside, tenant, &row.secret_resource, &token)
				.await
				.is_err(),
			"nothing is stored for a plan that has ended"
		);
	})
	.await;
}
