//! What a screen asks for while a Run of the same Tenant holds its locks.
use super::*;
use aidash_domain::task::{GoalText, NewTask, TaskLimits};
use reinhardt::db::orm::AtomicTransaction as Tx;
use secrecy::ExposeSecret;
use std::{
	sync::atomic::{AtomicUsize, Ordering},
	time::Duration,
};

/// Every GET at `paths`, once before and once while somebody else has the locks of the Tenant and
/// of `ws`. A path is `(as a Run or not, path)`. The answers have to be the same.
async fn stays_readable(browser: &Browser, ws: WorkspaceId, run: &str, paths: &[(bool, String)]) {
	let ask = async |is_run: bool, path: &str| {
		let mut request = browser.request("GET", path, Value::Null);
		if is_run {
			let bearer = format!("Bearer {run}").parse().unwrap();
			request.headers.insert("authorization", bearer);
		}
		test_root(async |outside| Box::pin(dispatch(&browser.store, outside, &request)).await).await
	};
	let mut before = Vec::new();
	for (is_run, path) in paths {
		let reply = ask(*is_run, path).await;
		let reply = reply.unwrap_or_else(|error| panic!("{path}: {error:?}"));
		assert_eq!(reply.status, StatusCode::OK, "{path}");
		before.push(reply.body);
	}
	let rival = rival(&browser.store, ws).await;
	let mut waited = Vec::new();
	for ((is_run, path), before) in paths.iter().zip(before) {
		match tokio::time::timeout(Duration::from_secs(2), ask(*is_run, path)).await {
			Ok(reply) => assert_eq!(reply.unwrap().body, before, "{path}"),
			Err(_) => waited.push((is_run, path)),
		}
	}
	rival.rollback().await.unwrap();
	assert!(waited.is_empty(), "waited for a lock: {waited:#?}");
}

/// Regression for #2099: with 16 Runs at work a change of screen took more than 8 seconds, because
/// its reads stood in line for the row of the Tenant.
#[tokio::test]
async fn reading_waits_for_no_change_of_the_tenant_or_the_workspace() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	let (owner, ws, run, own, shared) = test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		// Only a Personal Tenant has accounts of External Agents and a ChatGPT plan.
		let session = owner.get(outside, "/api/session").await;
		let tenant = format!(
			"/api/tenants/{}",
			session["default_tenant_id"].as_str().unwrap()
		);
		let spaces = owner.get(outside, &format!("{tenant}/workspaces")).await;
		let space = format!("/api/workspaces/{}", spaces[0]["id"].as_str().unwrap());
		let ws = workspace_of(&space);

		let agent = hire(&store, outside, ws, "writer", "Write a summary.").await;
		let new = json!({"slug": "people", "label": "People"});
		owner
			.send(outside, "POST", &format!("{space}/collections"), new)
			.await
			.unwrap();
		let sessions = format!("{tenant}/configurator/sessions");
		let configuring = owner.post(outside, &sessions, json!({})).await;
		let configuring = configuring["session"]["id"].as_str().unwrap().to_owned();
		let person = owner.person;
		let auth = store
			.transact(outside, ws, move |state, now| {
				let task = NewTask {
					id: Uuid::new_v4().into(),
					workspace_id: ws,
					requester: person,
					title: "Summarize".into(),
					goal: GoalText::parse("Summarize the book.")?,
					limits: TaskLimits::default(),
					duty_event_id: None,
				};
				let id = task.id;
				state.start_task(task, &[agent], now)?;
				let run = *state.task(id)?.runs.keys().next().unwrap();
				state.acquire(id, run, "worker", chrono::Duration::minutes(5), now)
			})
			.await
			.unwrap();
		let run = crate::egress::issue(&store, auth).unwrap();
		let run = run.expose_secret().to_owned();

		let mut own = vec![(false, "/api/inbox".to_owned())];
		own.extend(
			[
				"",
				"/members",
				"/workspaces",
				"/models",
				"/skills",
				"/agents",
				"/plugins",
				"/scripts",
				"/connections",
				"/secrets",
				"/plan-connections/chatgpt",
				"/external-agent-profiles",
				"/configurator/status",
				"/configurator/sessions",
			]
			.map(|tail| (false, format!("{tenant}{tail}"))),
		);
		own.push((false, format!("{sessions}/{configuring}")));
		own.extend(
			[
				"",
				"/members",
				"/files",
				"/memory/notes",
				"/memory/search?q=book",
				"/collections",
				"/collections/people/records",
				"/scripts",
				"/plugins",
				"/duties",
			]
			.map(|tail| (false, format!("{space}{tail}"))),
		);
		own.extend(
			[
				"/members",
				"/files",
				"/memory/search?q=book",
				"/collections",
				"/scripts",
				"/plugins",
				"/duties",
			]
			.map(|tail| (true, format!("{space}{tail}"))),
		);

		let (tenant, space) = owner.tenant(outside).await;
		let invite = json!({
			"role": "member", "workspace_ids": [], "history_disclosure_accepted": true,
		});
		let invited = owner
			.post(outside, &format!("{tenant}/invitations"), invite)
			.await;
		let token = invited["token"].as_str().unwrap();
		let shared = (
			workspace_of(&space),
			vec![(false, format!("/api/invitations/{token}"))],
		);
		(owner, ws, run, own, shared)
	})
	.await;
	stays_readable(&owner, ws, &run, &own).await;
	stays_readable(&owner, shared.0, "", &shared.1).await;
}

/// A read that a commit tore runs again, and in the end with the locks, where nothing can tear it.
/// What it refuses for another reason is its answer at once.
#[tokio::test]
async fn a_torn_look_ends_under_the_locks() {
	let (_db, store, ws, _) = workspace().await;
	let looks = AtomicUsize::new(0);
	let torn = async |_: &mut Tx, _| {
		looks.fetch_add(1, Ordering::Relaxed);
		Err::<(), _>(Error::Internal("torn".into()))
	};
	let absent = async |_: &mut Tx, _| {
		looks.fetch_add(1, Ordering::Relaxed);
		Err::<(), _>(Error::NotFound("Record".into()))
	};
	let rival = rival(&store, ws).await;
	let look = test_root(async |outside| store.look(outside, ws, &torn).await);
	let waits = tokio::time::timeout(Duration::from_secs(2), look).await;
	assert!(waits.is_err(), "the last look takes the locks");
	assert_eq!(looks.swap(0, Ordering::Relaxed), 3);
	let refused = test_root(async |outside| store.look(outside, ws, &absent).await).await;
	assert!(matches!(refused, Err(Error::NotFound(_))));
	assert_eq!(looks.swap(0, Ordering::Relaxed), 1);
	rival.rollback().await.unwrap();
	let refused = test_root(async |outside| store.look(outside, ws, &torn).await).await;
	assert!(matches!(refused, Err(Error::Internal(_))));
	assert_eq!(looks.load(Ordering::Relaxed), 4);
}
