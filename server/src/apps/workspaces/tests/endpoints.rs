use crate::endpoint::{EndpointFixture, assert_json, endpoint, thread};
use aidash_server::apps::workspaces::models::{Task, TaskDependency, Thread};
use http::Method;
use reinhardt::db::orm::Model;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

#[rstest]
#[tokio::test]
async fn scratch_membership_controls_discovery_and_thread_selection(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let owner = crate::endpoint::tenant_subject(&app, "owner").await;
	let policy_path = "/api/authorization/endpoint";
	let policy = assert_json(
		app.deployment_administrator.get(policy_path).await.unwrap(),
		200,
	);
	let mut bundle = policy["bundle"].clone();
	bundle["subjects"]["guest"] = json!({"kind":"user"});
	assert_json(
		app.deployment_administrator
			.post(
				policy_path,
				&json!({"expected_revision":policy["revision"],"bundle":bundle}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let guest = reinhardt::test::fixtures::api_client_from_url(&app.server.url);
	let token = crate::endpoint::subject_credential(&app.runtime.store, "endpoint", "guest").await;
	guest
		.set_header("Authorization", &format!("Bearer {token}"))
		.await
		.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("endpoint");
	let space = assert_json(
		owner
			.post(
				"/api/scratch-spaces",
				&json!({"node":node,"name":"Shared research"}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let id = &space["id"];
	let path = format!("/api/scratch-spaces/{}", id.as_str().unwrap());
	let list = format!("/api/scratch-spaces?node={node}");
	let members = format!("{path}/members");
	let selection = json!({
		"title":"Shared research thread","request":"Use the shared Scratch Space",
		"target_kind":"node","target":{"id":node,"version":"1"},"scratch_space_id":id,
		"completion_review":false
	});

	let mut used_by = None;
	for (membership_change, expected_status) in [
		(None, 403),
		(Some(members.clone()), 200),
		(Some(format!("{members}/remove")), 403),
	] {
		if let Some(change) = membership_change {
			assert_json(
				owner
					.post(&change, &json!({"subject":"guest"}), "json")
					.await
					.unwrap(),
				200,
			);
		}
		let listed = assert_json(guest.get(&list).await.unwrap(), 200);
		assert!(
			listed
				.as_array()
				.unwrap()
				.iter()
				.any(|space| space["is_default"] == true)
		);
		assert_eq!(
			listed
				.as_array()
				.unwrap()
				.iter()
				.any(|space| &space["id"] == id),
			expected_status == 200,
			"{listed}"
		);
		assert_json(guest.get(&path).await.unwrap(), expected_status);
		// Only someone who may use the space learns which Threads use it (#724).
		assert_json(
			guest.get(&format!("{path}/threads")).await.unwrap(),
			expected_status,
		);
		let created = assert_json(
			guest
				.post("/api/threads", &selection, "json")
				.await
				.unwrap(),
			expected_status,
		);
		if expected_status == 200 {
			assert_eq!(&created["scratch_space_id"], id);
			assert_eq!(created["completion_review"], false);
			assert_eq!(created["revision"], 0);
			used_by = created["id"].as_str().map(str::to_owned);
			let listed = assert_json(owner.get(&format!("{path}/threads")).await.unwrap(), 200);
			assert_eq!(listed["node_default"], false);
			assert_eq!(listed["cards"][0]["thread_id"], created["id"], "{listed}");
			assert_json(
				guest.request(Method::DELETE, &path).send().await.unwrap(),
				403,
			);
		}
	}
	let current = assert_json(owner.get(&path).await.unwrap(), 200);
	assert_eq!(current["state"], "active");
	let settings_path = format!("{path}/settings");
	let mut invalid = current["settings"].clone();
	invalid["execution_image"] = json!("example.invalid/runner:latest");
	let refused = assert_json(
		owner
			.put(
				&settings_path,
				&json!({"revision":current["revision"],"settings":invalid}),
				"json",
			)
			.await
			.unwrap(),
		400,
	);
	assert_eq!(refused["code"], "scratch_settings_invalid");
	assert!(
		refused["details"]["violations"]
			.as_array()
			.unwrap()
			.iter()
			.any(|v| v["kind"] == "invalid_execution_image"),
		"{refused}"
	);
	let mut settings = current["settings"].clone();
	settings["capacity_bytes"] = json!(1_048_576);
	settings["completion_review"] = json!(true);
	settings["fold_verification"] =
		json!({"integration_criteria":"Every subtotal matches its rows."});
	let update = json!({"revision":current["revision"],"settings":settings});
	assert_json(
		owner.put(&settings_path, &update, "json").await.unwrap(),
		200,
	);
	let stale = assert_json(
		owner.put(&settings_path, &update, "json").await.unwrap(),
		409,
	);
	assert_eq!(
		stale["error"],
		"Scratch Space settings changed; reload and retry"
	);
	let saved = assert_json(owner.get(&path).await.unwrap(), 200);
	assert_eq!(saved["revision"], current["revision"].as_i64().unwrap() + 1);
	assert_eq!(saved["settings"], settings);
	assert_json(
		owner.request(Method::DELETE, &path).send().await.unwrap(),
		200,
	);
	assert_json(owner.get(&path).await.unwrap(), 403);
	// A Thread in the deleted space refuses a person's message at once
	// instead of starting a Task that cannot run (#724 decision 6).
	let used_by = used_by.expect("a Thread in the named space");
	let refused = assert_json(
		guest
			.post(
				&format!("/api/threads/{used_by}/channel-messages"),
				&json!({"content":"Continue","idempotency_key":uuid::Uuid::new_v4()}),
				"json",
			)
			.await
			.unwrap(),
		409,
	);
	assert!(
		refused["error"]
			.as_str()
			.unwrap_or_default()
			.contains("Scratch Space was deleted"),
		"{refused}"
	);
}

#[rstest]
#[tokio::test]
async fn thread_round_trip_and_revision_conflict_preserve_saved_state(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let created = thread(&member, "Thread over HTTP").await;
	let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
	let path = format!("/api/threads/{id}");
	let scratch: Uuid = serde_json::from_value(created["scratch_space_id"].clone()).unwrap();
	// Act
	let updated = member
		.patch(
			&path,
			&json!({"revision":0,"title":"Step","completion_review":true}),
			"json",
		)
		.await
		.unwrap();
	let stale = member
		.patch(&path, &json!({"revision":0,"title":"Second step"}), "json")
		.await
		.unwrap();
	let snapshot = member.get(&path).await.unwrap();
	// Assert
	assert_eq!(assert_json(updated, 200)["revision"], 1);
	assert_json(stale, 409);
	let snapshot = assert_json(snapshot, 200);
	assert_eq!(snapshot["thread"]["title"], "Step");
	assert_eq!(snapshot["thread"]["scratch_space_id"], json!(scratch));
	let saved = Thread::objects()
		.filter(Thread::field_id().eq(id))
		.get_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(saved.scratch_space_id, scratch);
	assert_eq!(saved.revision, 1);
	assert_eq!(saved.title, "Step");
	assert_eq!(saved.completion_review, Some(true));
	assert_eq!(snapshot["thread"]["completion_review"], true);
	let renamed = assert_json(
		member
			.patch(&path, &json!({"revision":1,"title":"Next"}), "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(renamed["completion_review"], true);
	let inherited = assert_json(
		member
			.patch(
				&path,
				&json!({"revision":2,"title":"Next","completion_review":null}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert!(inherited["completion_review"].is_null());
	assert_eq!(inherited["revision"], 3);
}

#[rstest]
#[tokio::test]
async fn task_dependencies_are_projected_once_and_cycles_are_rejected_over_http(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let thread = thread(&member, "Task graph").await;
	let thread_id = thread["id"].as_str().unwrap();
	let path = format!("/api/threads/{thread_id}/tasks");
	let ancestor = assert_json(
		member
			.post(
				&path,
				&json!({"title":"Ancestor","description":"Root","parent_id":thread["task"]["id"]}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let dependent_input = json!({"title":"Dependent","description":"Wait for ancestor","dependencies":[ancestor["id"],ancestor["id"]],"parent_id":thread["task"]["id"]});
	// Act
	let dependent = assert_json(
		member
			.request(Method::POST, &path)
			.header("idempotency-key", "endpoint-task")
			.json(&dependent_input)
			.send()
			.await
			.unwrap(),
		200,
	);
	let repeated = member
		.request(Method::POST, &path)
		.header("idempotency-key", "endpoint-task")
		.json(&dependent_input)
		.send()
		.await
		.unwrap();
	let cycle = member.post(&path, &json!({"title":"Cycle","description":"Reject","parent_id":ancestor["id"],"dependencies":[dependent["id"]]}), "json").await.unwrap();
	// Assert
	assert_eq!(assert_json(repeated, 200)["id"], dependent["id"]);
	// The development baseline enforces combined cycles with a DB trigger.
	// Keep its public error envelope while checking the atomic rollback below.
	assert_eq!(
		assert_json(cycle, 500)["error"],
		"operation failed; see server logs"
	);
	let id = serde_json::from_value::<Uuid>(dependent["id"].clone()).unwrap();
	let links = TaskDependency::objects()
		.filter(TaskDependency::field_task_key().eq(id))
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(links.len(), 1);
	let snapshot = assert_json(
		member
			.get(&format!("/api/threads/{thread_id}"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(snapshot["tasks"].as_array().unwrap().len(), 3);
}

#[rstest]
#[tokio::test]
async fn invalid_json_and_path_parameters_do_not_create_records(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	// Act
	let malformed = member
		.post_raw("/api/threads", b"{", "application/json")
		.await
		.unwrap();
	let unknown = member
		.post(
			"/api/threads",
			&json!({"title":"Rejected","unexpected":true}),
			"json",
		)
		.await
		.unwrap();
	let invalid_id = member.get("/api/threads/not-a-uuid").await.unwrap();
	// Assert
	assert_eq!(malformed.status_code(), 400, "{}", malformed.text());
	assert_eq!(unknown.status_code(), 422, "{}", unknown.text());
	assert_eq!(invalid_id.status_code(), 400, "{}", invalid_id.text());
	assert!(
		Thread::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.is_empty()
	);
}

#[rstest]
#[tokio::test]
async fn thread_and_task_content_reject_unicode_blank_strings_over_http(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let home = thread(&member, "Validation boundary").await;
	let path = format!("/api/threads/{}/tasks", home["id"].as_str().unwrap());
	let whitespace: Vec<_> = (0..=0x10ffff)
		.filter_map(char::from_u32)
		.filter(|c| c.is_whitespace())
		.collect();
	let mut blanks: Vec<String> = whitespace.iter().map(char::to_string).collect();
	blanks.extend([whitespace.iter().collect(), String::new()]);
	for blank in blanks {
		for field in ["title"] {
			let mut input = json!({"title":"Thread","request":"Validate the title",
				"target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("endpoint"),"version":"1"}});
			input[field] = json!(blank);
			let response = member.post("/api/threads", &input, "json").await.unwrap();
			assert_eq!(
				response.status_code(),
				400,
				"{field}={blank:?}: {}",
				response.text()
			);
		}
		for field in ["title", "description"] {
			let mut input =
				json!({"title":"Task","description":"Work","parent_id":home["task"]["id"]});
			input[field] = json!(blank);
			let response = member.post(&path, &input, "json").await.unwrap();
			assert_eq!(
				response.status_code(),
				400,
				"{field}={blank:?}: {}",
				response.text()
			);
		}
	}
	assert_eq!(
		Thread::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		1
	);
	let saved = Task::objects()
		.all()
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(saved.len(), 1);
	assert_eq!(json!(saved[0].id), home["task"]["id"]);
	for content in ["\t\u{a0}content\u{3000}\n", "\u{200b}"] {
		let created = assert_json(
			member
				.post(
					&path,
					&json!({"title":content,"description":content,"parent_id":home["task"]["id"]}),
					"json",
				)
				.await
				.unwrap(),
			200,
		);
		assert_eq!(created["title"], content);
		assert_eq!(created["description"], content);
	}
}
