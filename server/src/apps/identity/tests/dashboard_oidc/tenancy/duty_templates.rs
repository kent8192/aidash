//! Duty templates in the Marketplace (#1011 D4), over HTTP and PostgreSQL:
//! a person publishes one of their Duties as a template, another person
//! installs it from their Thread as their own Duty, and a later version
//! is offered, never applied by itself.
use super::*;

/// A Tenant where alice (its creator) and bob (a member) can start the
/// Tenant's `reporter` Agent, and a Thread of each of them.
struct Fixture {
	d: Deployment,
	alice: Person,
	bob: Person,
	alice_context: String,
	bob_context: String,
	alice_thread: String,
	bob_thread: String,
}

impl Fixture {
	async fn new(runtime: common::RuntimeFuture) -> Self {
		let mut d = Deployment::new(runtime, open_rules()).await;
		common::configure_webhook_store(&mut d.federation).await;
		d.app.context.set_singleton(d.federation.clone());
		let alice = d.person("alice").await;
		let bob = d.person("bob").await;
		let (tenant, alice_context) = d.tenant_of(&alice, "Team").await;
		let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;
		let name = aidash_domain::tenancy::TenantName::new(&tenant).unwrap();
		aidash_server::database::test_root(async |outside| {
			d.federation.registry.seed(outside, &name).await
		})
		.await
		.unwrap();
		let mut agent = None;
		for (kind, key, config) in [
			(
				"model",
				"reporter-model",
				json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
			),
			(
				"agent",
				"reporter",
				json!({"model":{"id":"reporter-model","version":"1.0.0"},"instructions":"Report","bindings":[],"remove_default":[]}),
			),
		] {
			let entry: aidash_server::registry::Entry = serde_json::from_value(json!({"id":key,"version":"1.0.0","kind":kind,"name":{"en":key},"description":{"en":"Duty template fixture"},"schema":{},"config":config})).unwrap();
			aidash_server::database::test_root(async |outside| {
				d.federation
					.registry
					.register(outside, &name, entry.clone())
					.await
			})
			.await
			.unwrap();
			agent = Some(entry);
		}
		common::approve_agent(&d.federation, &tenant, &agent.unwrap()).await;
		let mut threads = vec![];
		for (person, context) in [(&alice, &alice_context), (&bob, &bob_context)] {
			let (status, thread) = d
				.as_person(
					person,
					"POST",
					"/api/threads",
					Some(context),
					json!({"title":"Operations","request":"Operate the team","target_kind":"node","target":{"id":common::default_node(&d.federation.store, &tenant).await.node,"version":"1"}}),
				)
				.await;
			assert_eq!(status, 200, "{thread}");
			threads.push(thread["id"].as_str().unwrap().to_owned());
		}
		let bob_thread = threads.pop().unwrap();
		let alice_thread = threads.pop().unwrap();
		Self {
			d,
			alice,
			bob,
			alice_context,
			bob_context,
			alice_thread,
			bob_thread,
		}
	}

	async fn alice(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
		self.d
			.as_person(&self.alice, method, path, Some(&self.alice_context), body)
			.await
	}

	async fn bob(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
		self.d
			.as_person(&self.bob, method, path, Some(&self.bob_context), body)
			.await
	}

	/// Alice's Duty with a time trigger, a Router and a webhook trigger.
	async fn alice_duty(&self, procedure: &str) -> String {
		let (status, duty) = self
			.alice(
				"POST",
				&format!("/api/threads/{}/duties", self.alice_thread),
				json!({
					"title": "GitHub CI duty",
					"mission": "Fix failing CI runs on main.",
					"procedure": procedure,
					"agent": {"id":"reporter","version":"1.0.0"},
					"trigger": {"kind":"interval","every_seconds":3600},
					"router": {"language":"python","source":"print('{\"action\":\"task\",\"title\":\"CI\",\"description\":\"run\"}')"}
				}),
			)
			.await;
		assert_eq!(status, 200, "{duty}");
		let id = duty["id"].as_str().unwrap().to_owned();
		let (status, trigger) = self
			.alice(
				"POST",
				&format!("/api/duties/{id}/triggers"),
				json!({"kind":"webhook"}),
			)
			.await;
		assert_eq!(status, 200, "{trigger}");
		id
	}

	async fn publish(&self, duty: &str, version: &str) -> Value {
		let (status, published) = self
			.alice(
				"POST",
				&format!("/api/duties/{duty}/template"),
				json!({
					"package_id": "github-ci-duty",
					"version": version,
					"author": "Acme Platform",
					"triggers": [
						{"kind":"time","instruction":"Hourly is enough for most repositories."},
						{"kind":"webhook","instruction":"Add the URL as a workflow_run webhook in GitHub."}
					],
					"idempotency_key": Uuid::new_v4(),
				}),
			)
			.await;
		assert_eq!(status, 200, "{published}");
		published
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_published_duty_installs_as_the_installers_own_duty(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	// Arrange: alice's Duty, and the template it would publish as.
	let f = Fixture::new(runtime).await;
	let duty = f.alice_duty("1. Read the failed job.").await;
	let (status, draft) = f
		.alice("GET", &format!("/api/duties/{duty}/template"), Value::Null)
		.await;
	assert_eq!(status, 200, "{draft}");
	assert_eq!(draft["triggers"][0]["kind"], "interval");
	assert_eq!(draft["triggers"][1]["kind"], "webhook");
	assert_eq!(draft["agent"]["id"], "reporter");
	// Act: alice publishes it.
	let published = f.publish(&duty, "1.0.0").await;
	let key = published["key"].as_str().unwrap().to_owned();
	// Assert: bob, a member, finds it among the Tenant's packages and reads
	// a template that names no person, secret or Duty id.
	let (status, packages) = f
		.bob("GET", "/api/marketplace/packages?q=github", Value::Null)
		.await;
	assert_eq!(status, 200, "{packages}");
	let summary = packages
		.as_array()
		.unwrap()
		.iter()
		.find(|package| package["key"] == key)
		.unwrap_or_else(|| panic!("{packages}"));
	assert_eq!(summary["kind"], "duty_template");
	assert!(
		summary["actions"]
			.as_array()
			.unwrap()
			.iter()
			.any(|action| action == "install"),
		"{summary}"
	);
	let (status, detail) = f
		.bob(
			"GET",
			&format!("/api/marketplace/packages/{key}"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{detail}");
	let manifest = detail["manifest"].to_string();
	// Alice is the Tenant Creator, the subject `owner`.
	for absent in [
		duty.as_str(),
		"\"owner\"",
		"secret",
		"requester",
		"credential",
	] {
		assert!(!manifest.contains(absent), "{absent} in {manifest}");
	}
	let digest = detail["summary"]["digest"].as_str().unwrap().to_owned();
	// Act: bob installs it from his Thread with the suggested Agent.
	let request = json!({
		"digest": digest,
		"thread_id": f.bob_thread,
		"idempotency_key": Uuid::new_v4(),
	});
	let (status, installed) = f
		.bob(
			"POST",
			&format!("/api/marketplace/packages/{key}/duty"),
			request.clone(),
		)
		.await;
	// Assert: bob's own Duty with the template's work, the time trigger as
	// given and the webhook left for him to create.
	assert_eq!(status, 200, "{installed}");
	let mine = &installed["duty"];
	assert_eq!(mine["requester"], "bob");
	assert_eq!(mine["origin_thread_id"], f.bob_thread.as_str());
	assert_eq!(mine["mission"], "Fix failing CI runs on main.");
	assert_eq!(mine["procedure"], "1. Read the failed job.");
	assert_eq!(mine["trigger"]["every_seconds"], 3600);
	assert_eq!(mine["router"]["language"], "python");
	assert_eq!(mine["agent"]["id"], "reporter");
	assert_eq!(mine["template"]["key"], key.as_str());
	assert_eq!(mine["template"]["version"], "1.0.0");
	assert!(mine["template"].get("install_key").is_none(), "{mine}");
	assert_eq!(
		installed["triggers_to_create"],
		json!([{"kind":"webhook","instruction":"Add the URL as a workflow_run webhook in GitHub."}])
	);
	let bob_duty = mine["id"].as_str().unwrap().to_owned();
	let (status, triggers) = f
		.bob(
			"GET",
			&format!("/api/duties/{bob_duty}/triggers"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{triggers}");
	assert_eq!(triggers, json!([]));
	let (status, edited) = f
		.bob(
			"PATCH",
			&format!("/api/duties/{bob_duty}"),
			json!({"title":"Bob's CI duty","trigger":{"kind":"interval","every_seconds":7200}}),
		)
		.await;
	assert_eq!(status, 200, "{edited}");
	assert_eq!(edited["trigger"]["every_seconds"], 7200);
	// Act + Assert: a retried install returns the same Duty and reports
	// that its own Thread was deleted.
	assert_eq!(mine["thread_deleted"], false);
	let own_thread = mine["thread_id"].as_str().unwrap();
	let (status, deleted) = f
		.bob(
			"POST",
			&format!("/api/threads/{own_thread}/delete"),
			json!({"idempotency_key": Uuid::new_v4()}),
		)
		.await;
	assert_eq!(status, 200, "{deleted}");
	let (status, again) = f
		.bob(
			"POST",
			&format!("/api/marketplace/packages/{key}/duty"),
			request,
		)
		.await;
	assert_eq!(status, 200, "{again}");
	assert_eq!(again["duty"]["id"], bob_duty.as_str());
	assert_eq!(again["duty"]["thread_deleted"], true);
	// Act + Assert: a Duty template is never installed as a Registry copy.
	let (status, refused) = f
		.bob(
			"POST",
			&format!("/api/marketplace/packages/{key}/install"),
			json!({"digest": digest, "idempotency_key": Uuid::new_v4()}),
		)
		.await;
	assert_eq!(status, 400, "{refused}");
	// Act: alice publishes a later version.
	let (status, edited) = f
		.alice(
			"PATCH",
			&format!("/api/duties/{duty}"),
			json!({"mission":"Fix failing CI runs and report them.","router":{"kind":"none"}}),
		)
		.await;
	assert_eq!(status, 200, "{edited}");
	assert!(edited["router"].is_null());
	f.publish(&duty, "1.1.0").await;
	// Assert: bob's Duty is offered the update and still has the old work.
	let (status, page) = f
		.bob("GET", &format!("/api/duties/{bob_duty}"), Value::Null)
		.await;
	assert_eq!(status, 200, "{page}");
	assert_eq!(page["template_update"]["version"], "1.1.0");
	assert_eq!(page["duty"]["mission"], "Fix failing CI runs on main.");
	// Act: bob applies it.
	let next = page["template_update"]["key"].as_str().unwrap().to_owned();
	let (status, next_detail) = f
		.bob(
			"GET",
			&format!("/api/marketplace/packages/{next}"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{next_detail}");
	// Act + Assert: an update applies exactly the version the person reviewed.
	// A digest that is not that version's (here the installed 1.0.0's) is
	// refused, as is a version that does not exist; neither changes the Duty.
	let (status, stale) = f
		.bob(
			"POST",
			&format!("/api/duties/{bob_duty}/template-update"),
			json!({"key": next, "digest": digest}),
		)
		.await;
	assert_eq!(status, 409, "{stale}");
	let (status, unknown) = f
		.bob(
			"POST",
			&format!("/api/duties/{bob_duty}/template-update"),
			json!({"key": format!("{next}-unknown"), "digest": next_detail["summary"]["digest"]}),
		)
		.await;
	assert_eq!(status, 403, "{unknown}");
	let (status, page) = f
		.bob("GET", &format!("/api/duties/{bob_duty}"), Value::Null)
		.await;
	assert_eq!(status, 200, "{page}");
	assert_eq!(page["duty"]["mission"], "Fix failing CI runs on main.");
	assert_eq!(page["duty"]["template"]["version"], "1.0.0");
	let (status, updated) = f
		.bob(
			"POST",
			&format!("/api/duties/{bob_duty}/template-update"),
			json!({"key": next, "digest": next_detail["summary"]["digest"]}),
		)
		.await;
	// Assert
	assert_eq!(status, 200, "{updated}");
	assert_eq!(updated["mission"], "Fix failing CI runs and report them.");
	assert_eq!(updated["template"]["version"], "1.1.0");
	assert_eq!(updated["requester"], "bob");
	assert_eq!(updated["thread_deleted"], false);
	let (status, persisted) = f
		.bob("GET", &format!("/api/duties/{bob_duty}"), Value::Null)
		.await;
	assert_eq!(status, 200, "{persisted}");
	assert_eq!(persisted["duty"]["title"], "Bob's CI duty");
	assert_eq!(persisted["duty"]["agent"]["id"], "reporter");
	assert_eq!(persisted["duty"]["trigger"]["every_seconds"], 7200);
	assert!(persisted["duty"]["router"].is_null(), "{persisted}");
	f.d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_duty_template_requires_a_safe_instruction_for_each_trigger(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	// Arrange
	let f = Fixture::new(runtime).await;
	let duty = f.alice_duty("1. Read the failed job.").await;
	let key = Uuid::new_v4();
	let publish = |extra: Value| {
		let mut body = json!({
			"package_id": "github-ci-duty",
			"version": "1.0.0",
			"author": "Acme Platform",
			"triggers": [
				{"kind":"time","instruction":"Hourly."},
				{"kind":"webhook","instruction":"Add the URL as a webhook."}
			],
			"idempotency_key": key,
		});
		for (field, value) in extra.as_object().unwrap() {
			body[field] = value.clone();
		}
		body
	};
	// Act + Assert: a template has no place for a secret or a Requester; the
	// body is refused as it is parsed.
	for extra in [
		json!({"webhook_secret": "s3cr3t"}),
		json!({"requester": "alice"}),
		json!({"triggers": [{"kind":"webhook","instruction":"x","secret":"s3cr3t"}]}),
	] {
		let (status, refused) = f
			.alice(
				"POST",
				&format!("/api/duties/{duty}/template"),
				publish(extra.clone()),
			)
			.await;
		assert_eq!(status, 422, "{extra}: {refused}");
	}
	for (extra, reason) in [
		(
			json!({"triggers":[{"kind":"time","instruction":"Hourly."}]}),
			"the webhook trigger needs an instruction",
		),
		(
			json!({"triggers":[{"kind":"time","instruction":"Hourly."},{"kind":"time","instruction":"Daily."}]}),
			"two instructions for the time trigger",
		),
		(
			json!({"triggers":[{"kind":"duty_completed","instruction":"Select a Duty."}]}),
			"the Duty has no duty_completed trigger",
		),
		(
			json!({"triggers":[{"kind":"time","instruction":"Hourly."},{"kind":"webhook","instruction":"Unsafe\u{0001}text"}]}),
			"the webhook trigger needs an instruction",
		),
		(
			json!({"version":"latest"}),
			"a template's version is a semantic version",
		),
		(
			json!({"description":"sk-proj-0123456789abcdefABCDEF0123456789abcd"}),
			"carries no secrets",
		),
	] {
		let (status, refused) = f
			.alice(
				"POST",
				&format!("/api/duties/{duty}/template"),
				publish(extra),
			)
			.await;
		assert_eq!(status, 400, "{refused}");
		assert!(
			refused["error"].as_str().unwrap().contains(reason),
			"{refused}"
		);
	}
	// Act + Assert: a credential written into the Duty's procedure stays home.
	let leaky = f
		.alice_duty("1. export GITHUB_TOKEN=ghp_0123456789abcdefABCDEF0123456789abcd")
		.await;
	let (status, refused) = f
		.alice(
			"POST",
			&format!("/api/duties/{leaky}/template"),
			publish(json!({})),
		)
		.await;
	assert_eq!(status, 400, "{refused}");
	assert!(
		refused.to_string().contains("carries no secrets"),
		"{refused}"
	);
	// Act + Assert: only a Duty's Requester publishes it.
	let (status, refused) = f
		.bob(
			"POST",
			&format!("/api/duties/{duty}/template"),
			publish(json!({})),
		)
		.await;
	assert!(matches!(status, 400 | 403 | 404), "{status}: {refused}");
	// Assert: nothing was published.
	let published =
		f.d.count("SELECT count(*) FROM marketplace_versions WHERE kind = 'duty_template'")
			.await;
	assert_eq!(published, 0);
	// A corrected submission can reuse the key of an invalid attempt.
	let (status, corrected) = f
		.alice(
			"POST",
			&format!("/api/duties/{duty}/template"),
			publish(json!({})),
		)
		.await;
	assert_eq!(status, 200, "{corrected}");
	let published =
		f.d.count("SELECT count(*) FROM marketplace_versions WHERE kind = 'duty_template'")
			.await;
	assert_eq!(published, 1);
	f.d.finish().await;
}
