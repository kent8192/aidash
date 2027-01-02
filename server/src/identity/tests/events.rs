use super::*;
use crate::testing::in_tenant;
use aidash_domain::tenant::InvitedRole;
use std::time::Duration as Wait;
use tokio::{net::TcpListener, sync::watch, time::timeout};

#[tokio::test]
async fn other_workspaces_read_no_events_or_event_streams_and_revocation_ends_live_delivery() {
	let (_db, mut store, ws, owner) = crate::testing::workspace().await;
	let provider = Provider::start().await;
	let (session, person) = test_root(async |outside| {
		let login = begin(
			&mut store,
			outside,
			&provider,
			Answer::Token(json!({
				"sub":"stream-user","email":"reader@example.test","email_verified":true,"name":"Reader"
			})),
		)
		.await;
		let signed = auth(&store, outside, &login.callback).await.unwrap();
		let session = cookie(&signed, "aidash-session=");
		let profile = body(
			&auth(
				&store,
				outside,
				&request("GET", "/api/session", json!({}), &session),
			)
			.await
			.unwrap(),
		);
		let person: IdentityId = serde_json::from_value(profile["identity_id"].clone()).unwrap();
		(session, person)
	})
	.await;
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let root = format!("http://{}", listener.local_addr().unwrap());
	let (stop, rx) = watch::channel(false);
	let serving = tokio::spawn(crate::http::serve(store.clone(), listener, rx, false));
	let client = reqwest::Client::builder().no_proxy().build().unwrap();
	let history = || {
		client
			.get(format!("{root}/api/workspaces/{ws}/events"))
			.header("cookie", &session)
	};
	let stream = || history().header("accept", "text/event-stream");
	for route in [history(), stream()] {
		assert_eq!(
			route.send().await.unwrap().status(),
			http::StatusCode::FORBIDDEN
		);
	}
	test_root(async |outside| {
		let token = in_tenant(&store, outside, ws, |state, now| {
			let (_, token) = state.invite(owner, InvitedRole::Member, &[ws].into(), true, now)?;
			Ok(token)
		})
		.await;
		in_tenant(&store, outside, ws, |state, now| {
			state.accept_invitation(person, &token, true, now)
		})
		.await;
	})
	.await;
	assert_eq!(
		history()
			.send()
			.await
			.unwrap()
			.json::<Value>()
			.await
			.unwrap(),
		json!([])
	);
	let opened = stream().send().await.unwrap();
	assert_eq!(opened.status(), http::StatusCode::OK);
	assert_eq!(opened.headers()["content-type"], "text/event-stream");
	test_root(async |outside| {
		in_tenant(&store, outside, ws, |state, now| {
			state.remove_member(owner, person, now)
		})
		.await;
	})
	.await;
	let end = timeout(Wait::from_secs(5), opened.text())
		.await
		.expect("membership was revoked")
		.unwrap();
	assert!(end.starts_with(": current\n\n") && !end.contains("data:"));
	for route in [history(), stream()] {
		assert_eq!(
			route.send().await.unwrap().status(),
			http::StatusCode::FORBIDDEN
		);
	}
	stop.send_replace(true);
	serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_browser_can_save_a_skill_a_model_and_an_agent_and_start_a_task_in_its_personal_tenant() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let provider = Provider::start().await;
	let (session, csrf) = test_root(async |outside| {
		let login = begin(
			&mut store,
			outside,
			&provider,
			Answer::Token(json!({
				"sub":"web-user","email":"browser@example.test","email_verified":true,"name":"Browser"
			})),
		)
		.await;
		let signed = auth(&store, outside, &login.callback).await.unwrap();
		assert_eq!(signed.status, http::StatusCode::SEE_OTHER);
		assert_eq!(signed.headers["location"], "/tasks");
		(
			cookie(&signed, "aidash-session="),
			cookie(&signed, "aidash-csrf="),
		)
	})
	.await;
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let root = format!("http://{}/api", listener.local_addr().unwrap());
	let (stop, rx) = watch::channel(false);
	let serving = tokio::spawn(crate::http::serve(store.clone(), listener, rx, false));
	let client = reqwest::Client::builder().no_proxy().build().unwrap();
	let call = async |method: reqwest::Method, path: &str, body: Value| {
		let response = client
			.request(method, format!("{root}{path}"))
			.header("cookie", &session)
			.header("origin", ORIGIN)
			.header("x-aidash-csrf", csrf.split_once('=').unwrap().1)
			.json(&body)
			.send()
			.await
			.unwrap();
		let status = response.status();
		let data = response.json::<Value>().await.unwrap();
		assert_eq!(status, http::StatusCode::OK, "{path} {data}");
		data
	};
	use reqwest::Method;
	let all = call(Method::GET, "/workspaces", json!({})).await;
	let id = all[0]["id"].as_str().unwrap();
	assert_eq!(all[0]["tenant_kind"], "personal");
	let tenant = all[0]["tenant_id"].as_str().unwrap();
	let skill = call(
		Method::POST,
		&format!("/tenants/{tenant}/skills"),
		json!({"name":"Evidence","description":"Sources","instructions":"Cite the source"}),
	)
	.await;
	let model = call(
		Method::POST,
		&format!("/tenants/{tenant}/models"),
		json!({"slug":"gpt-fixture","label":"Plan","source":{"kind":"chatgpt_plan"}}),
	)
	.await;
	let models = call(Method::GET, &format!("/tenants/{tenant}/models"), json!({})).await;
	assert_eq!(models, json!({"models":[model]}));
	let agent=call(Method::POST,&format!("/tenants/{tenant}/agents"),json!({
        "name":"Reader","description":"Read documents","instructions":"Read carefully","engine":{"kind":"internal_model","model_id":model["id"]},
        "skill_ids":[skill["id"]],"plugin_ids":[],"removed_default_tools":[]
    })).await;
	let agents = call(Method::GET, &format!("/tenants/{tenant}/agents"), json!({})).await;
	assert_eq!(agents, json!([agent]));
	let task = call(
		Method::POST,
		&format!("/workspaces/{id}/tasks"),
		json!({"request":"Read the documents","initial_participants":2,"max_concurrency":2}),
	)
	.await;
	let task_id = task["id"].as_str().unwrap();
	let detail = call(
		Method::GET,
		&format!("/workspaces/{id}/tasks/{task_id}"),
		json!({}),
	)
	.await;
	assert_eq!(detail["goals"].as_array().unwrap().len(), 1);
	assert_eq!(detail["runs"].as_array().unwrap().len(), 2);
	stop.send_replace(true);
	serving.await.unwrap().unwrap();
}
