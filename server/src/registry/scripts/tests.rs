//! How a call ends for everyone who asks for it, and what an administrator does with the Scripts of
//! the Registry.
use super::*;
use crate::{
	database::test_root,
	registry::tests::{participant, without_a_runner},
	testing::{in_tenant, tenant_of, workspace},
};
use http::StatusCode;
use std::collections::BTreeSet;

fn config(effects: &[&str]) -> Value {
	json!({
		"language": "python", "source": "print('{}')", "replay": "unsafe",
		"declared_effects": effects, "input_schema": {}, "output_schema": {},
		"examples": [{"name": "smoke", "input": {}, "expected_output": {}}],
	})
}

fn request(method: &str, body: Value) -> Request {
	Request {
		method: method.into(),
		path: String::new(),
		headers: Default::default(),
		body: body.to_string().into(),
		query: Default::default(),
	}
}

struct Desk<'a> {
	store: &'a Store,
	ws: WorkspaceId,
	person: IdentityId,
}

impl Desk<'_> {
	async fn access(&self, outside: &mut OutsideTx) -> TenantAccess {
		let person = self.person;
		in_tenant(self.store, outside, self.ws, move |state, _| {
			state.access(person)
		})
		.await
	}

	/// A version that is in the Registry without a Runner having tried it.
	async fn save(
		&self,
		outside: &mut OutsideTx,
		(name, version): (&str, &str),
		effects: &[&str],
	) -> app::Result<ScriptVersion> {
		let by = self.access(outside).await;
		let saved = ScriptVersion {
			tenant_id: by.tenant_id(),
			id: Uuid::now_v7(),
			reference: QualifiedRef {
				id: name.into(),
				version: version.into(),
			},
			description: "Reads".into(),
			config: serde_json::from_value(config(effects)).unwrap(),
			artifacts: vec![],
		};
		self.store.save(by, &saved).await?;
		Ok(saved)
	}

	fn call(&self, tool: Uuid, key: &str) -> ScriptCall {
		ScriptCall {
			workspace_id: self.ws,
			caller: ScriptCaller::Person(self.person),
			script_tool_id: tool,
			idempotency_key: key.into(),
			input: json!({}),
		}
	}

	async fn start(&self, call: &ScriptCall) -> Uuid {
		let digest = call.request_sha256().unwrap();
		let ScriptAdmission::Execute {
			operation_id,
			resumed: false,
			..
		} = self.store.reserve(call, &digest).await.unwrap()
		else {
			panic!("a new call has to start");
		};
		operation_id
	}

	async fn registry(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &[&str],
		body: Value,
	) -> Result<Reply> {
		let tenant = tenant_of(self.store, outside, self.ws).await;
		let request = request(method, body);
		crate::registry::tenant(self.store, outside, self.person, tenant, path, &request).await
	}

	/// The name and version of each Script that the Registry offers.
	async fn offered(&self, outside: &mut OutsideTx) -> Vec<(String, String)> {
		let reply = self
			.registry(outside, "GET", &["scripts"], Value::Null)
			.await
			.unwrap();
		let rows: Vec<Value> = serde_json::from_slice(&reply.body).unwrap();
		let text = |value: &Value| value.as_str().unwrap().to_owned();
		rows.iter()
			.map(|row| (text(&row["name"]), text(&row["version"])))
			.collect()
	}
}

fn receipt(operation_id: Uuid, status: ScriptStatus) -> ScriptOutcome {
	let is_done = status == ScriptStatus::Completed;
	let has_ended = status != ScriptStatus::Running;
	ScriptOutcome::Ended(ScriptReceipt {
		operation_id,
		status,
		ok: is_done,
		output: is_done.then(|| json!({"stable": true})),
		error: (has_ended && !is_done).then(|| "exit 1".into()),
		image_digest: has_ended.then(|| format!("sha256:{}", "e".repeat(64))),
		termination_confirmed: has_ended,
	})
}

#[tokio::test]
async fn every_end_of_a_call_is_told_again_to_whoever_repeats_it() {
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let tool = desk
			.save(outside, ("probe", "1.0.0"), &[])
			.await
			.unwrap()
			.id;
		let raw = tool.to_string();
		let by = Principal::Person(person);
		type End = (
			&'static str,
			fn(Uuid) -> ScriptOutcome,
			StatusCode,
			&'static str,
		);
		let ends: [End; 5] = [
			(
				"failed",
				|id| receipt(id, ScriptStatus::Failed),
				StatusCode::UNPROCESSABLE_ENTITY,
				"exit 1",
			),
			(
				"timed out",
				|id| receipt(id, ScriptStatus::TimedOut),
				StatusCode::UNPROCESSABLE_ENTITY,
				"exit 1",
			),
			(
				"cancelled",
				|id| receipt(id, ScriptStatus::Cancelled),
				StatusCode::UNPROCESSABLE_ENTITY,
				"exit 1",
			),
			(
				"refused",
				|_| ScriptOutcome::Refused("no room".into()),
				StatusCode::UNPROCESSABLE_ENTITY,
				"no room",
			),
			(
				"lost",
				|_| ScriptOutcome::Unknown("no answer".into()),
				StatusCode::CONFLICT,
				"Script outcome uncertain",
			),
		];
		for (key, end, status, reason) in ends {
			let call = desk.call(tool, key);
			let operation = desk.start(&call).await;
			let outcome = end(operation);
			let told = store.settle(&call, operation, outcome.clone()).await;
			assert_eq!(told.unwrap(), outcome, "{key}");
			// What comes later changes nothing.
			let late = receipt(operation, ScriptStatus::Completed);
			let told = store.settle(&call, operation, late).await;
			assert_eq!(told.unwrap(), outcome, "{key}");
			let digest = call.request_sha256().unwrap();
			let ScriptAdmission::Settled(told) = store.reserve(&call, &digest).await.unwrap()
			else {
				panic!("{key}: an ended call cannot restart");
			};
			assert_eq!(told, outcome, "{key}");

			let again = json!({"version": "1.0.0", "idempotency_key": key, "input": {}});
			let path = ["scripts", raw.as_str(), "invoke"];
			let again = request("POST", again);
			let refused = route(&store, outside, ws, by, None, &path, &again).await;
			let refused = refused.unwrap_err().http_response();
			assert_eq!(refused.status, status, "{key}");
			let body: Value = serde_json::from_slice(&refused.body).unwrap();
			assert_eq!(body, json!({"error": reason}), "{key}");
		}
	})
	.await;
}

#[tokio::test]
async fn a_call_stays_open_until_a_receipt_of_its_own_shows_the_end() {
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let tool = desk
			.save(outside, ("probe", "1.0.0"), &[])
			.await
			.unwrap()
			.id;
		let call = desk.call(tool, "one");
		let operation = desk.start(&call).await;
		let running = receipt(operation, ScriptStatus::Running);
		let refused = store.settle(&call, operation, running).await;
		assert!(
			matches!(&refused, Err(app::Error::Invalid(why)) if why == "Script still running"),
			"{refused:?}"
		);
		let other = Uuid::now_v7();
		let foreign = receipt(other, ScriptStatus::Completed);
		let refused = store.settle(&call, operation, foreign.clone()).await;
		assert!(
			matches!(refused, Err(app::Error::Invalid(_))),
			"{refused:?}"
		);
		let refused = store.settle(&call, other, foreign).await;
		assert!(
			matches!(refused, Err(app::Error::NotFound(_))),
			"{refused:?}"
		);
		let done = receipt(operation, ScriptStatus::Completed);
		let told = store.settle(&call, operation, done.clone()).await;
		assert_eq!(told.unwrap(), done);
	})
	.await;
}

#[tokio::test]
async fn a_script_calls_another_one_only_if_it_declares_that() {
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let helper = desk
			.save(outside, ("helper", "1.0.0"), &[])
			.await
			.unwrap()
			.id;
		let effects = ["scripts:invoke"];
		let caller = desk.save(outside, ("caller", "1.0.0"), &effects).await;
		let caller = desk.start(&desk.call(caller.unwrap().id, "outer")).await;
		let quiet = desk
			.save(outside, ("quiet", "1.0.0"), &[])
			.await
			.unwrap()
			.id;
		let quiet = desk.start(&desk.call(quiet, "outer")).await;

		let auth = participant(&store, outside, ws, person, "alpha", Default::default()).await;
		let nested = ScriptCall {
			caller: ScriptCaller::Run(auth),
			..desk.call(helper, "nested")
		};
		let operation = desk.start(&nested).await;
		let done = receipt(operation, ScriptStatus::Completed);
		store.settle(&nested, operation, done).await.unwrap();

		let raw = helper.to_string();
		let path = ["scripts", raw.as_str(), "invoke"];
		let by = Principal::Run(auth);
		let body = json!({"version": "1.0.0", "idempotency_key": "nested", "input": {}});
		let invoke = request("POST", body);
		let told = route(&store, outside, ws, by, Some(caller), &path, &invoke).await;
		assert_eq!(told.unwrap(), json!({"output": {"stable": true}}));
		let refused = route(&store, outside, ws, by, Some(quiet), &path, &invoke).await;
		assert!(refused.unwrap_err().is_forbidden());

		// The input was written for the version that the caller has seen.
		let body = json!({"version": "2.0.0", "idempotency_key": "nested", "input": {}});
		let other = request("POST", body);
		let refused = route(&store, outside, ws, by, None, &path, &other).await;
		assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");

		let nothing = request("GET", Value::Null);
		let refused = route(&store, outside, ws, by, None, &path, &nothing).await;
		assert!(matches!(refused, Err(Error::NotFound(_))), "{refused:?}");
	})
	.await;
}

#[tokio::test]
async fn the_registry_offers_the_latest_version_until_the_name_is_retired() {
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let other = desk.save(outside, ("other", "1.0.0"), &[]).await.unwrap();
		let by = desk.access(outside).await;
		let first = ScriptVersion {
			id: Uuid::now_v7(),
			reference: QualifiedRef {
				id: "probe".into(),
				version: "1.0.0".into(),
			},
			artifacts: vec![ScriptArtifact {
				ecosystem: "npm".into(),
				name: "left".into(),
				version: "1.0.0".into(),
				filename: "left.tgz".into(),
				size: 1,
				digest: raw_hex_sha256(b"a"),
				data: STANDARD.encode(b"a"),
			}],
			..other.clone()
		};
		store.save(by, &first).await.unwrap();
		let second = desk.save(outside, ("probe", "2.0.0"), &[]).await.unwrap();
		let again = desk.save(outside, ("probe", "2.0.0"), &[]).await;
		assert!(
			matches!(again, Err(app::Error::Conflict(_))),
			"a pinned version is never replaced"
		);
		let pair = |name: &str, version: &str| (name.to_owned(), version.to_owned());
		assert_eq!(
			desk.offered(outside).await,
			[pair("other", "1.0.0"), pair("probe", "2.0.0")]
		);
		// The Configurator reads every version, without the files that one of them brings.
		let listed = ScriptRepository::list(&store, by).await.unwrap();
		let ids = |versions: &[ScriptVersion]| {
			let ids = versions.iter().map(|version| version.id);
			ids.collect::<BTreeSet<_>>()
		};
		assert_eq!(
			ids(&listed),
			BTreeSet::from([first.id, other.id, second.id])
		);
		assert!(listed.iter().all(|version| version.artifacts.is_empty()));
		let call = desk.call(first.id, "one");
		let (_, whole) = store.version(&call).await.unwrap();
		assert_eq!(whole.artifacts, first.artifacts);

		// Every version of the name goes, whichever one is named.
		let raw = second.id.to_string();
		let path = ["scripts", raw.as_str()];
		let reply = desk.registry(outside, "DELETE", &path, Value::Null).await;
		assert_eq!(reply.unwrap().status, StatusCode::NO_CONTENT);
		assert_eq!(desk.offered(outside).await, [pair("other", "1.0.0")]);
		let listed = ScriptRepository::list(&store, by).await.unwrap();
		assert_eq!(ids(&listed), BTreeSet::from([other.id]));
		let refused = store.version(&call).await.err();
		assert!(
			matches!(refused, Some(app::Error::NotFound(_))),
			"{refused:?}"
		);
		for method in ["DELETE", "PATCH", "GET"] {
			let gone = desk.registry(outside, method, &path, json!({})).await;
			let gone = gone.err().unwrap().http_response();
			assert_eq!(gone.status, StatusCode::NOT_FOUND, "{method}");
		}
	})
	.await;
}

#[tokio::test]
async fn a_script_that_was_not_tried_out_leaves_the_registry_as_it_was() {
	if !without_a_runner().await {
		return;
	}
	let (_fixture, store, ws, person) = workspace().await;
	let desk = Desk {
		store: &store,
		ws,
		person,
	};
	let with = |changes: Value| {
		let mut body = config(&[]);
		body["name"] = json!("probe");
		let fields = body.as_object_mut().unwrap();
		fields.extend(changes.as_object().unwrap().clone());
		body
	};
	let needs = |ecosystem: &str| {
		let dependency = json!({"ecosystem": ecosystem, "name": "left", "version": "1.0.0"});
		with(json!({"dependencies": [dependency]}))
	};
	test_root(async |outside| {
		let old = desk.save(outside, ("probe", "1.0.0"), &[]).await.unwrap();
		let raw = old.id.to_string();
		let one = ["scripts", raw.as_str()];
		let all = ["scripts"];
		let wrong = StatusCode::UNPROCESSABLE_ENTITY;
		// This server has no Runner, and nothing is kept that no Runner has tried.
		let later = StatusCode::SERVICE_UNAVAILABLE;
		let assigned = "The version of a Script is assigned";
		for (method, path, body, status, reason) in [
			("POST", &all[..], json!([]), wrong, "expected a Script"),
			("POST", &all[..], config(&[]), wrong, "missing Script name"),
			(
				"POST",
				&all[..],
				with(json!({"name": 3})),
				wrong,
				"expected a string",
			),
			(
				"POST",
				&all[..],
				with(json!({"version": "2"})),
				wrong,
				"exact semantic version",
			),
			(
				"POST",
				&all[..],
				with(json!({"examples": []})),
				wrong,
				"at least one example",
			),
			(
				"POST",
				&all[..],
				needs("cargo"),
				wrong,
				"has no package registry",
			),
			(
				"POST",
				&all[..],
				needs("pypi"),
				wrong,
				"must pin a sha256 digest",
			),
			(
				"POST",
				&all[..],
				with(json!({})),
				later,
				"temporarily unavailable",
			),
			(
				"PATCH",
				&one[..],
				json!({"version": "3.0.0"}),
				wrong,
				assigned,
			),
			(
				"PATCH",
				&one[..],
				json!({"created_at": null}),
				wrong,
				assigned,
			),
			(
				"PATCH",
				&one[..],
				json!({"examples": []}),
				wrong,
				"at least one example",
			),
			(
				"PATCH",
				&one[..],
				json!({"name": "renamed"}),
				later,
				"temporarily unavailable",
			),
		] {
			let refused = desk.registry(outside, method, path, body.clone()).await;
			let refused = refused.err().unwrap().http_response();
			let told = String::from_utf8_lossy(&refused.body);
			assert_eq!(refused.status, status, "{method} {body}: {told}");
			assert!(told.contains(reason), "{method} {body}: {told}");
		}
		assert_eq!(
			desk.offered(outside).await,
			[("probe".to_owned(), "1.0.0".to_owned())]
		);
	})
	.await;
}

fn row(name: &str, version: &str) -> TenantScriptTools {
	let source = "print('{}')";
	let mut config = config(&[]);
	config.as_object_mut().unwrap().remove("source");
	TenantScriptTools {
		id: Uuid::now_v7(),
		tenant_id: Uuid::from_u128(1),
		name: name.into(),
		version: version.into(),
		description: String::new(),
		definition: json!({"config": config, "artifacts": []}),
		source_code: source.into(),
		sha256: raw_hex_sha256(source.as_bytes()),
		enabled: true,
		created_by: Uuid::from_u128(2),
		created_at: Utc::now(),
	}
}

#[test]
fn a_new_version_follows_every_version_that_the_name_ever_had() {
	let retired = TenantScriptTools {
		enabled: false,
		..row("probe", "4.2.0")
	};
	let rows = [
		row("probe", "2.0.0"),
		retired,
		row("probe", "draft"),
		row("other", "9.0.0"),
	];
	assert_eq!(next_version(&rows, "probe").unwrap(), "5.0.0");
	assert_eq!(next_version(&rows, "new").unwrap(), "1.0.0");
	let last = [row("probe", &format!("{}.0.0", u64::MAX))];
	assert!(matches!(
		next_version(&last, "probe"),
		Err(Error::Invalid(_))
	));
}

#[test]
fn a_version_whose_source_changed_is_not_run() {
	let saved = row("probe", "1.0.0");
	assert_eq!(script_version(&saved).unwrap().config.source, "print('{}')");
	let changed = TenantScriptTools {
		source_code: "print('other')".into(),
		..saved
	};
	assert!(matches!(script_version(&changed), Err(Error::Conflict(_))));
}

#[test]
fn a_stored_call_that_does_not_say_how_it_ended_has_no_outcome() {
	let now = Utc::now();
	let call = ScriptCalls {
		id: Uuid::now_v7(),
		workspace_id: Uuid::from_u128(1),
		tenant_id: Uuid::from_u128(2),
		script_tool_id: Uuid::from_u128(3),
		caller_identity_id: Some(Uuid::from_u128(4)),
		run_id: None,
		duty_id: None,
		idempotency_key: Some("one".into()),
		request_sha256: String::new(),
		input: json!({}),
		output: None,
		error: None,
		logs: json!([]),
		image_digest: None,
		status: String::new(),
		started_at: now,
		ended_at: Some(now),
	};
	for status in ["refused", "uncertain", "running"] {
		let call = ScriptCalls {
			status: status.into(),
			..call.clone()
		};
		assert!(matches!(ending(&call), Err(Error::Internal(_))), "{status}");
	}
	// It names no image, so nobody knows what ran.
	let done = ScriptCalls {
		status: "succeeded".into(),
		..call
	};
	assert!(matches!(ending(&done), Err(Error::Invalid(_))));
}
