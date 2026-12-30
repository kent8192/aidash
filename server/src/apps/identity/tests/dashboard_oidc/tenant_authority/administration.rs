use super::*;

#[rstest::rstest]
#[tokio::test]
async fn members_read_tenant_limits_and_only_an_authorized_mapping_can_change_them(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, document) =
		t.d.as_person(
			&t.alice,
			"GET",
			"/api/openapi.json",
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200);
	let model = json!({"id":"team-judge","version":"1.0.0"});
	let tenant = aidash_domain::tenancy::TenantName::new(&t.tenant).unwrap();
	let entry = serde_json::from_value(json!({
		"id":model["id"],"version":model["version"],"kind":"model",
		"name":{"en":"Goal judge"},"description":{"en":"Judge fixture"},
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1",
			"context_window":262144,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	crate::common::register_entry(&t.d.federation.registry, &tenant, entry).await;
	for (route, update) in [
		("subnode-limits", json!({"remote_runs_may_create":true})),
		("credential-maximum", json!({"seconds":7200})),
		(
			"goal-judge-model",
			json!({"model":model,"goal_judge_models":[model],"require_distinct_judge_family":false,"investigation":{
				"defaults":{"dispatches":32,"active_seconds":600},
				"ceilings":{"dispatches":45,"active_seconds":1200},
				"tasks":{"00000000-0000-0000-0000-000000000001":{"dispatches":42,"active_seconds":800}},
				"queues":{"00000000-0000-0000-0000-000000000002":{"pages":{"dispatches":44,"active_seconds":1000}}}
			}}),
		),
	] {
		let path = format!("/api/tenants/{}/{route}", t.tenant);
		let get = async || {
			t.d.as_person(&t.bob, "GET", &path, Some(&t.bob_context), Value::Null)
				.await
		};
		let (status, before) = get().await;
		assert_eq!(status, 200, "{route}: {before}");
		assert_ne!(before, update);
		let (status, denied) =
			t.d.as_person(&t.bob, "PUT", &path, Some(&t.bob_context), update.clone())
				.await;
		assert_eq!(status, 403, "{route}: {denied}");
		assert_eq!(get().await, (200, before.clone()));
		let (status, saved) =
			t.d.as_person(
				&t.alice,
				"PUT",
				&path,
				Some(&t.alice_context),
				update.clone(),
			)
			.await;
		assert_eq!(status, 200, "{route}: {saved}");
		let contract = &document["paths"][format!("/api/tenants/{{tenant}}/{route}")];
		for (schema, value) in [
			(
				&contract["get"]["responses"]["200"]["content"]["application/json"]["schema"],
				&before,
			),
			(
				&contract["put"]["requestBody"]["content"]["application/json"]["schema"],
				&update,
			),
			(
				&contract["put"]["responses"]["200"]["content"]["application/json"]["schema"],
				&saved,
			),
		] {
			assert!(schema.is_object(), "{route} is missing a payload schema");
			let schema = json!({"components":document["components"],"allOf":[schema]});
			jsonschema::validator_for(&schema)
				.unwrap()
				.validate(value)
				.unwrap();
		}
		if route == "goal-judge-model" {
			assert_eq!(
				before["investigation"]["defaults"],
				json!({"dispatches":40,"active_seconds":900})
			);
			assert_eq!(
				before["investigation"]["ceilings"],
				before["investigation"]["defaults"]
			);
			let mut over = update.clone();
			over["model"] = Value::Null;
			over["goal_judge_models"] = json!([]);
			over["investigation"]["queues"]["00000000-0000-0000-0000-000000000002"]["pages"]["dispatches"] =
				json!(46);
			let (status, denied) =
				t.d.as_person(&t.alice, "PUT", &path, Some(&t.alice_context), over)
					.await;
			assert_eq!(status, 400, "{denied}");
			assert_eq!(get().await, (200, update.clone()));
			// An older client changing only the model must preserve existing limits.
			let (status, same) =
				t.d.as_person(
					&t.alice,
					"PUT",
					&path,
					Some(&t.alice_context),
					json!({"model":model}),
				)
				.await;
			assert_eq!(status, 200, "{same}");
			assert_eq!(same, update);
		}
		assert_eq!(saved, update);
		assert_eq!(get().await, (200, update));
	}
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn rejecting_an_invited_registration_requires_live_tenant_authority(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let applicant = t.d.person("carol").await;
	let (status, invitation) =
		t.d.as_person(
			&t.alice,
			"POST",
			&format!("/api/tenants/{}/invitations", t.tenant),
			Some(&t.alice_context),
			json!({"join_directly":false}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, registration) =
		t.d.as_person(
			&applicant,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":t.tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	let id = registration["id"].as_str().unwrap();
	let path = format!("/api/tenants/{}/registrations", t.tenant);
	let reject = format!("{path}/{id}/reject");
	let (status, denied) =
		t.d.as_person(&t.bob, "POST", &reject, Some(&t.bob_context), Value::Null)
			.await;
	assert_eq!(status, 403, "{denied}");
	let pending = async || {
		t.d.as_person(&t.alice, "GET", &path, Some(&t.alice_context), Value::Null)
			.await
	};
	let (status, queue) = pending().await;
	assert_eq!(status, 200, "{queue}");
	assert_eq!(queue[0]["id"], id);
	assert_eq!(queue[0]["identity"]["id"], json!(applicant.identity));
	let (status, rejected) =
		t.d.as_person(
			&t.alice,
			"POST",
			&reject,
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{rejected}");
	assert_eq!(rejected["id"], id);
	assert_eq!(rejected["status"], "rejected");
	assert_eq!(rejected["tenant"], t.tenant);
	assert_eq!(pending().await, (200, json!([])));
	let (status, stale) =
		t.d.as_person(
			&t.alice,
			"POST",
			&reject,
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 409, "{stale}");
	assert!(t.d.context_or_none(&applicant, &t.tenant).await.is_none());
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn catalog_mail_preference_belongs_to_the_person_in_the_session(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let path = format!("/api/tenants/{}/approval-request-mail/mine", t.tenant);
	let read = async |person: &Person, context: &str| {
		t.d.as_person(person, "GET", &path, Some(context), Value::Null)
			.await
	};
	assert_eq!(
		read(&t.bob, &t.bob_context).await,
		(200, json!({"enabled":true}))
	);
	let changed =
		t.d.as_person(
			&t.bob,
			"POST",
			&path,
			Some(&t.bob_context),
			json!({"enabled":false}),
		)
		.await;
	assert_eq!(changed, (200, json!({"enabled":false})));
	assert_eq!(read(&t.bob, &t.bob_context).await, changed);
	assert_eq!(
		read(&t.alice, &t.alice_context).await,
		(200, json!({"enabled":true}))
	);
	let (status, body) =
		t.d.as_deployment_administrator("POST", &path, json!({"enabled":true}))
			.await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(read(&t.bob, &t.bob_context).await, changed);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_disabled_identity_must_be_restored_before_it_can_receive_a_deployment_grant(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let person = d.person("operator").await;
	sqlx::query("UPDATE dashboard_identities SET disabled_at = clock_timestamp() WHERE id = $1")
		.bind(person.identity)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	let identity = format!("/api/dashboard/identities/{}", person.identity);
	let restore = format!("{identity}/restore");
	let grant = format!("{identity}/deployment-administrator-grant");
	let grants = "/api/dashboard/deployment-administrator-grants";
	let read = async |path: &str| {
		d.as_deployment_administrator("GET", path, Value::Null)
			.await
	};
	let set = async |revision, enabled| {
		d.as_deployment_administrator(
			"POST",
			&grant,
			json!({"enabled":enabled,"expected_revision":revision}),
		)
		.await
	};
	// The acting administrator's own grant is listed too; only the person's matters here.
	let person_grants = async || {
		let (status, all) = read(grants).await;
		let own: Vec<Value> = all
			.as_array()
			.unwrap()
			.iter()
			.filter(|grant| grant["identity_id"] == json!(person.identity))
			.cloned()
			.collect();
		(status, Value::Array(own))
	};
	let (status, disabled) = read(&identity).await;
	assert_eq!(status, 200, "{disabled}");
	assert_eq!(disabled["id"], json!(person.identity));
	assert!(disabled["disabled_at"].is_string());
	assert_eq!(set(0, true).await.0, 409);
	assert_eq!(person_grants().await, (200, json!([])));
	let restored = d
		.as_deployment_administrator("POST", &restore, Value::Null)
		.await;
	assert_eq!(restored, (204, Value::Null));
	let (status, active) = read(&identity).await;
	assert_eq!(status, 200);
	assert!(active["disabled_at"].is_null());
	assert_eq!(
		d.as_deployment_administrator("POST", &restore, Value::Null)
			.await
			.0,
		409
	);
	let enabled = json!({"identity_id":person.identity,"revision":1,"enabled":true});
	assert_eq!(set(0, true).await, (200, enabled.clone()));
	assert_eq!(set(0, false).await.0, 409);
	assert_eq!(person_grants().await, (200, json!([enabled])));
	let disabled = json!({"identity_id":person.identity,"revision":2,"enabled":false});
	assert_eq!(set(1, false).await, (200, disabled.clone()));
	assert_eq!(person_grants().await, (200, json!([disabled])));
	d.finish().await;
}
