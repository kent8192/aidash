use super::*;
use crate::{
	database::test_root,
	testing::{hire_with, in_tenant, tenant_of, workspace},
};
use aidash_domain::registry::bindings::QualifiedRef;
use app::{
	ports::WorkspaceRepository,
	script_tools::{
		ScriptAdmission, ScriptCall, ScriptCaller, ScriptOutcome, ScriptReceipt, ScriptRepository,
		ScriptStatus, ScriptVersion,
	},
};
use serde_json::json;
use std::time::Duration;

async fn call(store: &Store, ws: WorkspaceId, person: IdentityId) -> (ScriptCall, String, Uuid) {
	script(store, ws, person, "print('{}')", &["records:read"]).await
}

async fn script(
	store: &Store,
	ws: WorkspaceId,
	person: IdentityId,
	source: &str,
	effects: &[&str],
) -> (ScriptCall, String, Uuid) {
	let access = test_root(async |outside| {
		in_tenant(store, outside, ws, |state, _| state.access(person)).await
	})
	.await;
	let version = ScriptVersion {
		tenant_id: access.tenant_id(),
		description: "Read the records".into(),
		id: Uuid::now_v7(),
		reference: QualifiedRef {
			id: "probe".into(),
			version: "1.0.0".into(),
		},
		config: serde_json::from_value(json!({
			"language":"python","source":source,"replay":"unsafe",
			"declared_effects":effects,
			"input_schema":{},"output_schema":{},
			"examples":[{"name":"smoke","input":{},"expected_output":{}}]
		}))
		.unwrap(),
		artifacts: vec![],
	};
	store.save(access, &version).await.unwrap();
	let request = ScriptCall {
		workspace_id: ws,
		caller: ScriptCaller::Person(person),
		script_tool_id: version.id,
		idempotency_key: "one".into(),
		input: json!({}),
	};
	let hash = request.request_sha256().unwrap();
	let ScriptAdmission::Execute {
		operation_id,
		resumed: false,
		..
	} = store.reserve(&request, &hash).await.unwrap()
	else {
		panic!("first call must execute")
	};
	(request, hash, operation_id)
}

fn receipt(operation_id: Uuid) -> ScriptOutcome {
	ScriptOutcome::Ended(ScriptReceipt {
		operation_id,
		status: ScriptStatus::Completed,
		ok: true,
		output: Some(json!({"stable":true})),
		error: None,
		image_digest: Some(format!("sha256:{}", "e".repeat(64))),
		termination_confirmed: true,
	})
}

#[tokio::test]
async fn one_worker_decides_what_becomes_of_a_call() {
	let (_fixture, store, ws, owner) = workspace().await;
	let (mut request, hash, id) = call(&store, ws, owner).await;
	let left = receipt(id);
	let right = ScriptOutcome::Unknown("Runner reply lost".into());
	let (a, b) = tokio::join!(
		store.settle(&request, id, left.clone()),
		store.settle(&request, id, right.clone())
	);
	let winner = a.unwrap();
	assert_eq!(winner, b.unwrap());
	assert!(winner == left || winner == right);
	let ScriptAdmission::Settled(stored) = store.reserve(&request, &hash).await.unwrap() else {
		panic!("an ended call cannot restart")
	};
	assert_eq!(stored, winner);
	request.input = json!({"changed":true});
	assert!(matches!(
		store
			.reserve(&request, &request.request_sha256().unwrap())
			.await,
		Err(app::Error::Conflict(_))
	));
}

#[tokio::test]
async fn a_repeat_waits_for_an_earlier_repeat_of_the_same_request() {
	let (_fixture, store, ws, owner) = workspace().await;
	let (request, hash, id) = call(&store, ws, owner).await;
	// Lose the original Worker during dispatch. The first repeat may
	// observe only that command. A second repeat must wait for it.
	test_root(async |outside| {
		store
			.workspace_tx(outside, ws, async |tx| {
				let mut row = scripts::find_call(tx, &request, &hash).await?.unwrap();
				row.started_at -= chrono::Duration::hours(1);
				row.put(tx).await
			})
			.await
			.unwrap()
	})
	.await;
	let ScriptAdmission::Execute {
		operation_id,
		resumed: true,
		..
	} = store.reserve(&request, &hash).await.unwrap()
	else {
		panic!("a replacement can only observe an existing command")
	};
	assert_eq!(operation_id, id);
	let repeated = store.reserve(&request, &hash);
	tokio::pin!(repeated);
	assert!(
		tokio::time::timeout(Duration::from_millis(200), &mut repeated)
			.await
			.is_err()
	);
	let result = store.settle(&request, id, receipt(id)).await.unwrap();
	let ScriptAdmission::Settled(stored) = tokio::time::timeout(Duration::from_secs(5), repeated)
		.await
		.unwrap()
		.unwrap()
	else {
		panic!("a repeat must reuse the first Worker’s receipt")
	};
	assert_eq!(stored, result);
	assert_eq!(result, receipt(id));
}

#[tokio::test]
async fn sdk_credentials_expire_with_the_call_and_never_grant_undeclared_effects() {
	let (_fixture, store, ws, owner) = workspace().await;
	let (request, _, id) = call(&store, ws, owner).await;
	let token = sdk::issue(&store, &request, id).unwrap();
	test_root(async |outside| {
		let route = ["collections", "items", "records"];
		assert_eq!(
			sdk_identity(&store, outside, ws, &token.0, "GET", &route)
				.await
				.unwrap(),
			(owner, None, id)
		);
		assert!(
			sdk_identity(&store, outside, ws, &token.0, "POST", &route)
				.await
				.is_err()
		);
		assert!(
			sdk_identity(&store, outside, ws, &token.0, "GET", &["members"])
				.await
				.is_err()
		);
		store.settle(&request, id, receipt(id)).await.unwrap();
		let by = Principal::Person(owner);
		let registrar = in_tenant(&store, outside, ws, |state, _| state.access(owner)).await;
		let (_, mut next) = store.version(&request).await.unwrap();
		next.id = Uuid::now_v7();
		next.reference.version = "2.0.0".into();
		store.save(registrar, &next).await.unwrap();
		let versions = scripts::route(
			&store,
			outside,
			ws,
			by,
			None,
			&["scripts"],
			&input("GET", json!({})),
		)
		.await
		.unwrap();
		let versions = versions.as_array().unwrap();
		assert_eq!(
			versions.len(),
			1,
			"an old version is not offered next to the new one"
		);
		assert_eq!(versions[0]["version"], "2.0.0");
		let script_id = request.script_tool_id.to_string();
		let path = ["scripts", &script_id, "invoke"];
		let invoke = |version: &str| {
			input(
				"POST",
				json!({"input":{},"version":version,"idempotency_key":request.idempotency_key}),
			)
		};
		assert!(matches!(
			scripts::route(&store, outside, ws, by, None, &path, &invoke("2.0.0")).await,
			Err(Error::Conflict(_))
		));
		let replay = scripts::route(&store, outside, ws, by, None, &path, &invoke("1.0.0"))
			.await
			.unwrap();
		assert_eq!(replay, json!({"output":{"stable":true}}));
		assert!(
			sdk_identity(&store, outside, ws, &token.0, "GET", &route)
				.await
				.is_err()
		);
	})
	.await;
}

fn input(method: &str, body: serde_json::Value) -> Request {
	Request {
		method: method.into(),
		path: String::new(),
		body: body.to_string().into(),
		headers: Default::default(),
		query: Default::default(),
	}
}

#[tokio::test]
async fn record_replay_keeps_the_original_answer_and_patch_checks_its_observed_version() {
	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
		let by = Principal::Person(owner);
		let collection = input(
			"POST",
			json!({
				"slug":"measurements","label":"Measurements",
				"rules":[{"kind":"unique","field_path":"name"},{"kind":{"type":"integer"},"field_path":"n"}],
			}),
		);
		let saved =
			collections::route(&store, outside, ws, by, None, &["collections"], &collection)
				.await
				.unwrap();
		assert_eq!(saved["rules"].as_array().unwrap().len(), 2);
		let path = ["collections", "measurements", "records"];
		let data = json!({"name":"speed","n":5,"stale":true});
		let create = input(
			"POST",
			json!({"idempotency_key":"add","expected_version":0,"data":data}),
		);
		let original = collections::route(&store, outside, ws, by, None, &path, &create)
			.await
			.unwrap();
		assert_eq!(original["version"], 1);
		let patch_path = [
			"collections",
			"measurements",
			"records",
			original["id"].as_str().unwrap(),
		];
		let update = |key: &str| {
			input(
				"PATCH",
				json!({"idempotency_key":key,"expected_version":1,"patch":{"stale":null,"n":7}}),
			)
		};
		let revised =
			collections::route(&store, outside, ws, by, None, &patch_path, &update("edit"))
				.await
				.unwrap();
		assert_eq!(revised["version"], 2);
		assert_eq!(revised["data"], json!({"name":"speed","n":7}));
		let stale = collections::route(&store, outside, ws, by, None, &patch_path, &update("stale"))
		    .await.unwrap_err().http_response();
        assert_eq!(stale.status,409);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&stale.body).unwrap()["current_version"],2);
        let invalid = input("POST",json!({"idempotency_key":"wrong-type","expected_version":0,"data":{"name":"reading","n":"7"}}));
        let invalid = collections::route(&store,outside,ws,by,None,&path,&invalid).await.unwrap_err().http_response();
        assert_eq!(invalid.status,422);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&invalid.body).unwrap()["violations"][0]["field_path"],"n");
        let referenced = input("POST",json!({"slug":"observations","label":"Observations","rules":[{"field_path":"source","kind":{"reference":{"target_collection_id":saved["id"]}}}]}));
        collections::route(&store,outside,ws,by,None,&["collections"],&referenced).await.unwrap();
        let link=|key:&str,id:&str| input("POST",json!({"idempotency_key":key,"expected_version":0,"data":{"source":id}}));
        let refs = ["collections","observations","records"];
        let missing=link("link",&Uuid::now_v7().to_string());
        assert!(matches!(collections::route(&store,outside,ws,by,None,&refs,&missing).await, Err(Error::RecordViolations(v)) if v.len()==1 && v[0].field_path=="source"));
        let valid=link("link",patch_path[3]);
        assert_eq!(collections::route(&store,outside,ws,by,None,&refs,&valid).await.unwrap()["data"]["source"],patch_path[3]);
		let duplicate = input(
			"POST",
			json!({"idempotency_key":"duplicate","expected_version":0,"data":data}),
		);
		assert!(matches!(
			collections::route(&store, outside, ws, by, None, &path, &duplicate).await,
			Err(Error::Conflict(_))
		));
		let replay = collections::route(&store, outside, ws, by, None, &path, &create)
			.await
			.unwrap();
		assert_eq!(original, replay);
		let found = collections::route(
			&store,
			outside,
			ws,
			by,
			None,
			&path,
			&input("GET", json!({})),
		)
		.await
		.unwrap();
		assert_eq!(found, json!([revised]));
	})
	.await;
}

#[tokio::test]
async fn a_check_does_not_enable_the_package_and_only_one_data_writer_advances_a_version() {
	use aidash_domain::{
		PluginSource,
		agent_plugin::{self, PluginFile, check::Required},
	};
	use app::plugins::{self as pins, DataKey, Needs, PluginRepository};
	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
		let access = store
			.transact(outside, ws, |state, _| state.access(owner))
			.await
			.unwrap();
		let by = Principal::Person(owner);
		let registrar = in_tenant(&store, outside, ws, |state, _| state.access(owner)).await;
		let registry = By::Tenant(registrar);
		let files = vec![
			PluginFile {
				path: "plugin.json".into(),
				bytes:
					json!({"$schema":agent_plugin::PLUGIN_SCHEMA,"name":"probe","version":"1.0.0"})
						.to_string()
						.into_bytes(),
			},
			PluginFile {
				path: "skills/probe/SKILL.md".into(),
				bytes: b"---\nname: probe\ndescription: Search docs.\n---\n\nCall search.\n"
					.to_vec(),
			},
			PluginFile {
				path: "skills/broken/SKILL.md".into(),
				bytes: b"no frontmatter".to_vec(),
			},
		];
		let artifact = Box::pin(publish(&store, outside, ws, owner, &files)).await;
		let source = PluginSource::Artifact {
			artifact_id: artifact.id,
			version: artifact.version,
		};
		let current = pins::pin(outside, &store, registrar, source.clone(), Some(access))
			.await
			.unwrap();
		assert_eq!(current.package.source, source);
		assert_eq!(
			store
				.pinned_files(outside, registry, &current)
				.await
				.unwrap(),
			files
		);
		assert!(
			pins::pin(
				outside,
				&store,
				registrar,
				PluginSource::Artifact {
					artifact_id: artifact.id,
					version: artifact.version + 1
				},
				Some(access)
			)
			.await
			.is_err()
		);
		let report = pins::test(
			outside,
			&store,
			&trial::host(&store).unwrap(),
			registrar,
			current.id,
			Needs::Everything(vec![]),
		)
		.await
		.unwrap();
		assert!(!report.passed());
		let again = PluginRepository::get(&store, registry, current.id)
			.await
			.unwrap();
		assert_eq!(again.last_check, Some(report));
		assert!(!again.enabled);
		let required = Required {
			components: [agent_plugin::Component::Skill("probe".into())].into(),
			calls: vec![],
		};
		let passed = pins::test(
			outside,
			&store,
			&trial::host(&store).unwrap(),
			registrar,
			current.id,
			Needs::Exactly(required),
		)
		.await
		.unwrap();
		assert!(passed.passed(), "{:?}", passed.problems);
		let tested = PluginRepository::get(&store, registry, current.id)
			.await
			.unwrap();
		assert_eq!(tested.last_check, Some(passed));
		assert!(!tested.enabled && !tested.keeps_data && tested.saved_by.is_none());
		let key = DataKey {
			workspace_id: ws,
			plugin_id: current.id,
			agent_id: "alpha",
		};
		pins::save_and_enable(&store, registrar, current.id, Some(false))
			.await
			.unwrap();
		assert!(pins::save_data(&store, by, key, 0, &files).await.is_err());
		pins::save_and_enable(&store, registrar, current.id, Some(true))
			.await
			.unwrap();
		let (a, b) = tokio::join!(
			pins::save_data(&store, by, key, 0, &files),
			pins::save_data(&store, by, key, 0, &[])
		);
		let (expected, lost) = match (a, b) {
			(Ok(1), Err(lost)) => (files.clone(), lost),
			(Err(lost), Ok(1)) => (vec![], lost),
			other => panic!("one compare-and-save must win: {other:?}"),
		};
		let answer = Error::from(lost).http_response();
		assert_eq!(answer.status, http::StatusCode::CONFLICT);
		let actual = pins::load_data(&store, by, key).await.unwrap();
		assert_eq!(actual.version, 1);
		assert_eq!(actual.files, expected);
		assert_eq!(
			pins::save_data(&store, by, key, 1, &files).await.unwrap(),
			2
		);
		let other = pins::load_data(
			&store,
			by,
			DataKey {
				agent_id: "beta",
				..key
			},
		)
		.await
		.unwrap();
		assert_eq!(other.version, 0);
		assert!(other.files.is_empty());
	})
	.await;
}

#[tokio::test]
async fn runner_proxy_auth_reaches_the_workspace_api_with_only_the_running_scripts_effects() {
	use tokio::{net::TcpListener, sync::watch};
	let (_fixture, store, ws, owner) = workspace().await;
	let (request, _, id) = call(&store, ws, owner).await;
	let token = sdk::proxy_credential(&store, &request, id).unwrap();
	let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (shutdown, drain) = watch::channel(false);
	let serve = crate::egress::serve(store.clone(), listener, drain);
	let exercise = async {
		let proxy = reqwest::Proxy::http(format!("http://{addr}"))
			.unwrap()
			.basic_auth("aidash", &token.0);
		let client = reqwest::Client::builder()
			.proxy(proxy)
			.timeout(Duration::from_secs(10))
			.build()
			.unwrap();
		let route = format!("http://api.aidash.internal/api/workspaces/{ws}/collections");
		let reply = client.get(&route).send().await.unwrap();
		assert_eq!(reply.status(), 200);
		assert_eq!(reply.text().await.unwrap(), "[]");
		let reply = client
			.post(format!("{route}/data/records"))
			.json(&json!({}))
			.send()
			.await
			.unwrap();
		assert_eq!(reply.status(), 403);
		store.settle(&request, id, receipt(id)).await.unwrap();
		let reply = client.get(route).send().await.unwrap();
		assert_eq!(reply.status(), 403);
		shutdown.send(true).unwrap();
	};
	let (result, _) = tokio::join!(serve, exercise);
	result.unwrap();
}

/// True in a child process whose Deployment has no Runner. The parent, which may have one, gets
/// false once the child has passed.
pub(crate) async fn without_a_runner() -> bool {
	if std::env::var("AIDASH_TEST_CHILD").ok().as_deref() == std::thread::current().name() {
		return true;
	}
	let folder = tempfile::tempdir().unwrap();
	let profile = folder.path().join("profile.json");
	std::fs::write(&profile, "{}").unwrap();
	let profile = [("AIDASH_CAPABILITY_PROFILE", profile.to_str().unwrap())];
	aidash_test_infra::isolated::isolated_process(&profile).await
}

pub(crate) async fn participant(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	owner: IdentityId,
	name: &str,
	uses: aidash_domain::task::specialist::WorkingSet,
) -> RunAuthority {
	use aidash_domain::task::{GoalText, NewTask};
	let agent = hire_with(store, outside, ws, name, "Prepare a Plugin package", uses).await;
	store
		.transact(outside, ws, |state, now| {
			let task = state.start_task(
				NewTask {
					id: Uuid::new_v4().into(),
					workspace_id: ws,
					requester: owner,
					title: "Probe".into(),
					goal: GoalText::parse("Publish the package")?,
					limits: Default::default(),
					duty_event_id: None,
				},
				&[agent],
				now,
			)?;
			let run = *state.task(task)?.runs.keys().next().unwrap();
			state.acquire(task, run, "author", chrono::Duration::minutes(3), now)
		})
		.await
		.unwrap()
}

pub(crate) async fn publish(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	owner: IdentityId,
	files: &[aidash_domain::agent_plugin::PluginFile],
) -> aidash_domain::Artifact {
	let author = participant(store, outside, ws, owner, "alpha", Default::default()).await;
	publish_as(store, outside, author, files).await
}

pub(crate) async fn publish_as(
	store: &Store,
	outside: &mut OutsideTx,
	author: RunAuthority,
	files: &[aidash_domain::agent_plugin::PluginFile],
) -> aidash_domain::Artifact {
	let mut tar = tar::Builder::new(vec![]);
	let mut manifest = vec![];
	for file in files {
		let mut header = tar::Header::new_gnu();
		header.set_mode(0o644);
		header.set_size(file.bytes.len() as u64);
		header.set_cksum();
		tar.append_data(&mut header, &file.path, file.bytes.as_slice())
			.unwrap();
		manifest.push(json!({"path":file.path,"sha256":aidash_domain::digest::raw_hex_sha256(&file.bytes),"size_bytes":file.bytes.len()}));
	}
	crate::tasks::publish(
		store,
		outside,
		author,
		json!({"name":"probe.tar","media_type":"application/x-tar","files_manifest":manifest}),
		tar.into_inner().unwrap(),
	)
	.await
	.unwrap()
}

#[tokio::test]
async fn python_sdk_races_conditional_edits_replays_the_winner_and_stays_inside_the_workspace() {
	use tokio::{net::TcpListener, process::Command, sync::watch};

	// Exercise the SDK distributed to the Runner, through the same proxy and
	// request dispatch as a real command. Only this fixed fixture runs locally.
	const PROGRAM: &str = r#"
import os, sys
from concurrent.futures import ThreadPoolExecutor
from uuid import uuid4
sys.path.insert(0, sys.argv[1])
from aidash import AidashError, WorkspaceClient

sdk = WorkspaceClient()
row = sdk.create_record("samples", {"value": 0}, idempotency_key="seed")

def patch(n):
    return WorkspaceClient().update_record("samples", row["id"], {"value": n},
        expected_version=row["version"], idempotency_key=f"edit-{n}")

def race(n):
    try:
        return patch(n)
    except AidashError as e:
        assert e.status == 409 and e.details["current_version"] == 2
        return None

with ThreadPoolExecutor(max_workers=2) as pool:
    candidates = list(pool.map(race, [1, 2]))
winner, = [answer for answer in candidates if answer is not None]
assert winner["version"] == 2 and patch(winner["data"]["value"]) == winner
assert sdk.records("samples") == [winner]
assert sdk.create_record("samples", {"value": 0}, idempotency_key="seed") == row
os.environ["AIDASH_WORKSPACE_ID"] = str(uuid4())
try:
    WorkspaceClient().records("samples")
except AidashError as e:
    assert e.status == 403
else:
    raise AssertionError("credential did not remain bound to one Workspace")
print("{}")
"#;
	let (_fixture, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let data = input(
			"POST",
			json!({"slug":"samples","label":"Samples","rules":[]}),
		);
		collections::route(
			&store,
			outside,
			ws,
			Principal::Person(person),
			None,
			&["collections"],
			&data,
		)
		.await
		.unwrap();
	})
	.await;
	let (request, _, id) = script(
		&store,
		ws,
		person,
		PROGRAM,
		&["records:read", "records:write"],
	)
	.await;
	let token = sdk::proxy_credential(&store, &request, id).unwrap();
	let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (shutdown, drain) = watch::channel(false);
	let serve = crate::egress::serve(store.clone(), listener, drain);
	let exercise = async {
		let output = tokio::time::timeout(
			Duration::from_secs(45),
			Command::new("python3")
				.env_clear()
				.env("PATH", std::env::var_os("PATH").unwrap())
				.env("HTTP_PROXY", format!("http://aidash:{}@{addr}", token.0))
				.env("AIDASH_WORKSPACE_ID", ws.to_string())
				.env("AIDASH_OPERATION_ID", id.to_string())
				.args([
					"-I",
					"-B",
					"-c",
					PROGRAM,
					concat!(env!("CARGO_MANIFEST_DIR"), "/../runner/sdk/python"),
				])
				.kill_on_drop(true)
				.output(),
		)
		.await
		.unwrap()
		.unwrap();
		shutdown.send(true).unwrap();
		assert!(
			output.status.success(),
			"{}",
			String::from_utf8_lossy(&output.stderr)
		);
		assert_eq!(output.stdout, b"{}\n");
		store.settle(&request, id, receipt(id)).await.unwrap();
	};
	let (result, _) = tokio::join!(serve, exercise);
	result.unwrap();
}

#[tokio::test]
async fn a_run_script_cannot_switch_accounts_or_acquire_an_undeclared_service() {
	let (_fixture, store, ws, person) = workspace().await;
	let (mut request, _, id) =
		script(&store, ws, person, "print('{}')", &["external:reports"]).await;
	let owner = Caller {
		person,
		subject: String::new(),
		email: None,
		run: None,
		script: None,
	};
	test_root(async |outside| {
        let tenant=tenant_of(&store,outside,ws).await;
        let token=sdk::proxy_credential(&store,&request,id).unwrap();
        assert!(script_scope(&store,outside,&token.0).await.is_err());
        store.settle(&request,id,receipt(id)).await.unwrap();
        let create=async |outside:&mut OutsideTx,name:&str|->Uuid{
            let body=input("POST",json!({"name":name,"provider":"http","destinations":["work.test"],"operations":["GET"],"credential":"private"}));
            let response=crate::identity::handle(&store,outside,&owner,tenant,&["connections"],&body).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&response.body).unwrap()["id"].as_str().unwrap().parse().unwrap()
        };
        let reports=create(outside,"reports").await;
        let other=create(outside,"other").await;
        let auth=participant(&store,outside,ws,person,"alpha",aidash_domain::task::specialist::WorkingSet{
            connections:[reports.into(),other.into()].into(), ..Default::default()
        }).await;
        request.caller=ScriptCaller::Run(auth);
        request.idempotency_key="run".into();
        let ScriptAdmission::Execute{operation_id,..}=store.reserve(&request,&request.request_sha256().unwrap()).await.unwrap() else { panic!("expected one Script operation") };
        let token=sdk::proxy_credential(&store,&request,operation_id).unwrap();
        assert_eq!(script_scope(&store,outside,&token.0).await.unwrap(),(auth,[reports.to_string()].into()));
        // The Workspace lets its Runs reach every host. A Script has only its declared services.
        let run=crate::egress::issue(&store,auth).unwrap();
        assert!(crate::egress::reached(&store,outside,secrecy::ExposeSecret::expose_secret(&run)).await.unwrap().allow_all);
        assert_eq!(crate::egress::reached(&store,outside,&token.0).await.unwrap(),aidash_domain::egress::AllowedHosts::none());
        crate::identity::handle(&store,outside,&owner,tenant,&["connections",&reports.to_string()],&input("DELETE",json!({}))).await.unwrap();
        assert!(script_scope(&store,outside,&token.0).await.is_err());
        assert_ne!(reports,create(outside,"reports").await);
        assert!(script_scope(&store,outside,&token.0).await.is_err());
    }).await;
}

#[tokio::test]
async fn remote_trial_binds_the_port_exact_arguments_and_disposal_to_one_session() {
	use aidash_domain::agent_plugin::{
		self, McpServer, PluginFile, PluginSource, check::TrialCall,
	};
	use app::{
		ports::tools::{PluginServer, SessionScope, StdioInvocation, TrialPlace},
		workspace_secrets::CallSecret,
	};
	use secrecy::ExposeSecret;
	let (_fixture, store, ws, person) = workspace().await;
	test_root(async |outside| {
        let owner=Caller{person,subject:String::new(),email:None,run:None,script:None};
        let tenant=tenant_of(&store,outside,ws).await;
        let create=input("POST",json!({"name":"catalog","provider":"mcp","destinations":["docs.example.org:8443"],"operations":["tools/list","lookup"],"credential":"trial-documentation-key"}));
        crate::identity::handle(&store,outside,&owner,tenant,&["connections"],&create).await.unwrap();
        let files=[
            PluginFile{path:"plugin.json".into(),bytes:json!({"$schema":agent_plugin::PLUGIN_SCHEMA,"name":"docs"}).to_string().into_bytes()},
            PluginFile{path:"mcp.json".into(),bytes:json!({"$schema":agent_plugin::MCP_SCHEMA,"mcpServers":{"docs":{"type":"streamable-http","url":"https://docs.example.org:8443/mcp"}}}).to_string().into_bytes()},
        ];
        let access=store.transact(outside,ws,|state,_|state.access(person)).await.unwrap();
        let registrar=in_tenant(&store,outside,ws,|state,_|state.access(person)).await;
        let by=By::Workspace(ws,Principal::Person(person));
        let artifact=Box::pin(publish(&store,outside,ws,person,&files)).await;
        let source=PluginSource::Artifact{artifact_id:artifact.id,version:artifact.version};
        let plugin=app::plugins::pin(outside,&store,registrar,source,Some(access)).await.unwrap();
        let scope=SessionScope::Trial{place:TrialPlace::Workspace(ws),id:Uuid::new_v4()};
        let calls:Vec<TrialCall>=serde_json::from_value(json!([{"server":"docs","tool":"lookup","arguments":{"id":3}}])).unwrap();
        let server=PluginServer{plugin:plugin.package.name.clone(),server:calls[0].server.clone(),digest:plugin.package.digest.clone()};
        let McpServer::Remote(config)=&plugin.package.servers[&server.server] else {panic!("expected a remote server")};
        let host=trial::host(&store).unwrap().environment;
        let _isolated=host.isolate(outside,by,scope,&plugin.package,&files,&calls).await.unwrap();
        let mut changed=config.clone();
        changed.url.set_port(Some(8444)).unwrap();
        assert!(host.connection(outside,scope,&server,&changed).await.is_err());
        let auth=host.connection(outside,scope,&server,config).await.unwrap().unwrap();
        let CallSecret::Connection{record,source}=&auth else {panic!("expected a bound bearer")};
        assert_eq!(record.host,"docs.example.org");
        assert_eq!(record.resource,config.url.as_str());
        assert_eq!(source.bearer().await.unwrap().expose_secret(),"trial-documentation-key");
        let call=StdioInvocation{tool:"lookup",schema_digest:"probe",arguments:&calls[0].arguments,operation_key:"trial-only"};
        let altered=StdioInvocation{arguments:&json!({"id":4}),..call};
        assert!(host.admit_call(outside,scope,&server,config,Some(&auth),altered).await.is_err());
        host.admit_call(outside,scope,&server,config,Some(&auth),call).await.unwrap();
        assert!(host.admit_call(outside,scope,&server,config,Some(&auth),call).await.is_err());
        host.discard(outside,scope).await.unwrap();
        assert!(source.bearer().await.is_err());

        let mut managed = store.clone();
        let broker = crate::identity::TestBroker::install(&mut managed, tenant, "https://broker.example.org/v1/forward");
        let host = trial::host(&managed).unwrap().environment;
        let scope = SessionScope::Trial { place: TrialPlace::Tenant(tenant), id: Uuid::new_v4() };
        let _managed = host.isolate(outside,By::Tenant(registrar),scope,&plugin.package,&files,&calls).await.unwrap();
        let managed_auth = host.connection(outside,scope,&server,config).await.unwrap().unwrap();
        let CallSecret::BrokeredConnection { record: managed_record, source: managed_source, rest } = &managed_auth else { panic!("expected brokered connection") };
        assert_eq!(managed_record, record);
        assert_eq!(rest, "mcp");
        let route = managed_source.route().await.unwrap();
        assert_eq!(route.tenant_id, tenant);
        assert_eq!(route.token.expose_secret(), "managed-call-capability");
        {
            let forwarded = broker.calls.lock().unwrap();
            let [(owner, connection, grant)] = forwarded.as_slice() else { panic!("expected one broker call") };
            assert_eq!((*owner,connection.get()),(tenant,record.id));
            assert_eq!(grant.destination.origin, "https://docs.example.org:8443");
            assert_eq!(grant.destination.path_prefix, "/");
            assert_eq!(grant.methods, ["GET", "POST", "DELETE"]);
            assert_eq!(grant.subject, aidash_capability::workspace_secret::SecretSubject::Workbench { tenant_id: tenant, call: scope.id() });
        }
        assert!(host.admit_call(outside,scope,&server,config,Some(&auth),call).await.is_err());
        host.admit_call(outside,scope,&server,config,Some(&managed_auth),call).await.unwrap();
        host.discard(outside,scope).await.unwrap();
        assert!(managed_source.route().await.is_err());
        assert_eq!(broker.calls.lock().unwrap().len(), 1);
    }).await;
}

/// A package with one Skill and no server, so that testing it needs no Runner.
pub(crate) fn skill_package() -> Vec<aidash_domain::agent_plugin::PluginFile> {
	use aidash_domain::agent_plugin::{PLUGIN_SCHEMA, PluginFile};
	vec![
		PluginFile {
			path: "plugin.json".into(),
			bytes: json!({"$schema":PLUGIN_SCHEMA,"name":"probe","version":"1.0.0"})
				.to_string()
				.into_bytes(),
		},
		PluginFile {
			path: "skills/probe/SKILL.md".into(),
			bytes: b"---\nname: probe\ndescription: Search docs.\n---\n\nCall search.\n".to_vec(),
		},
	]
}

/// Regression: a check that took longer than one lease was refused, although the Worker had renewed
/// the lease meanwhile.
#[tokio::test]
async fn a_plugin_check_outlives_the_lease_that_it_started_with() {
	use aidash_domain::agent_plugin::{AgentPluginRef, PluginFile, check::TrialCall};
	use app::{
		plugins::PluginTrialHost,
		ports::tools::{PluginSessions, SessionScope},
	};
	use async_trait::async_trait;
	use std::sync::Arc;

	struct Slow {
		store: Store,
		run: RunAuthority,
		is_renewed: bool,
	}
	#[async_trait]
	impl PluginTrialHost for Slow {
		async fn isolate(
			&self,
			outside: &mut OutsideTx,
			by: By,
			scope: SessionScope,
			package: &AgentPluginRef,
			files: &[PluginFile],
			calls: &[TrialCall],
		) -> app::Result<Arc<dyn PluginSessions>> {
			if self.is_renewed {
				lease(&self.store, outside, self.run, 60).await;
			}
			tokio::time::sleep(Duration::from_millis(5_100)).await;
			trial::host(&self.store)?
				.isolate(outside, by, scope, package, files, calls)
				.await
		}
	}
	async fn lease(store: &Store, outside: &mut OutsideTx, run: RunAuthority, seconds: i64) {
		store
			.transact(outside, run.workspace_id, move |state, now| {
				state.heartbeat(run, chrono::Duration::seconds(seconds), now)
			})
			.await
			.unwrap();
	}

	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
		let run = participant(&store, outside, ws, owner, "alpha", Default::default()).await;
		let version = publish_as(&store, outside, run, &skill_package())
			.await
			.reference();
		for is_renewed in [true, false] {
			lease(&store, outside, run, 5).await;
			let host = Slow {
				store: store.clone(),
				run,
				is_renewed,
			};
			let result =
				app::plugins::check_artifact(outside, &store, &host, run, version, vec![]).await;
			if is_renewed {
				let report = result.unwrap();
				assert!(report.passed(), "{:?}", report.problems);
			} else {
				assert!(
					matches!(result, Err(app::Error::ToolRefused(_))),
					"{result:?}"
				);
			}
		}
	})
	.await;
}

mod records;
