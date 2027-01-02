//! The calls of a participant against the database, as a model makes them.
use super::*;
use crate::{
	database::test_root,
	identity::TestBroker,
	registry::tests::{participant, publish, skill_package, without_a_runner},
	testing::{connect, in_tenant, tenant_of, workspace},
	worker::scratch::volume,
};
use aidash_application::{
	plugins::{pin, save_and_enable},
	ports::blob_store::StorageGeneration,
	workspace_files::{Blob, NewUpload},
};
use aidash_domain::{
	CandidateId, PluginSource, WorkspaceId,
	agent_plugin::{PluginFile, schema_digest},
	agent_result::AgentStatus,
	candidate::Submission,
	duties::{DutyStatus, Trigger},
	ids::{ConnectionId, GoalRevision, IdentityId},
	provider::ToolCall,
	task::{GoalText, specialist::WorkingSet},
};
use aidash_harness::{Runtime as _, recovery::ScratchStorage as _};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use uuid::Uuid;

struct Desk<'a> {
	store: &'a Store,
	auth: RunAuthority,
	/// The submission that a judge examines.
	judged: Option<CompletionCandidate>,
}

impl<'a> Desk<'a> {
	fn of(store: &'a Store, auth: RunAuthority) -> Self {
		Self {
			store,
			auth,
			judged: None,
		}
	}

	fn invocation(&self, name: &str, arguments: Value) -> Invocation {
		Invocation {
			id: Uuid::new_v4(),
			authority: self.auth,
			call: ToolCall {
				id: "call".into(),
				name: name.into(),
				arguments,
			},
			investigating: self.judged.clone(),
			started_in: Some(self.auth.generation),
		}
	}

	async fn call(&self, outside: &mut OutsideTx, name: &str, arguments: Value) -> ToolOutcome {
		let invocation = self.invocation(name, arguments);
		execute(self.store, outside, invocation, false)
			.await
			.unwrap_or_else(|error| panic!("{name}: {error}"))
	}

	/// What a Worker does with the call when it takes over a Run that was lost during it.
	async fn recovered(
		&self,
		outside: &mut OutsideTx,
		name: &str,
		arguments: Value,
	) -> ToolOutcome {
		let host = crate::worker::host(self.store).unwrap();
		host.reconcile(outside, self.invocation(name, arguments))
			.await
			.unwrap_or_else(|error| panic!("{name}: {error}"))
	}

	async fn done(&self, outside: &mut OutsideTx, name: &str, arguments: Value) -> Value {
		let (ToolOutcome::Returned(result)
		| ToolOutcome::Read { result, .. }
		| ToolOutcome::Image { result, .. }) = self.call(outside, name, arguments).await
		else {
			panic!("{name} does not wait");
		};
		match result {
			AgentResult::Done { data } => data,
			other => panic!("{name}: {other:?}"),
		}
	}

	async fn refused(&self, outside: &mut OutsideTx, name: &str, arguments: Value) -> String {
		let ToolOutcome::Returned(result) = self.call(outside, name, arguments.clone()).await
		else {
			panic!("{name} does not wait");
		};
		assert_eq!(result.status(), AgentStatus::Rejected, "{name} {arguments}");
		serde_json::to_string(&result).unwrap()
	}
}

fn reminder(title: &str) -> DutyDefinition {
	DutyDefinition {
		title: title.into(),
		goal: GoalText::parse("Report the open questions.").unwrap(),
		input: Default::default(),
		trigger: Trigger::Webhook {},
		connection_id: None,
		poll_script_tool_id: None,
		filter_script_tool_id: None,
		coalesce_by_key: false,
		roster: serde_json::from_value(
			serde_json::json!([{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":1}]),
		)
		.unwrap(),
		initial_participants: 1,
	}
}

#[tokio::test]
async fn private_files_are_saved_patched_and_read_back() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "editor", Default::default()).await;
		store.mount(outside, auth, None).await.unwrap();
		assert!(volume(&store, outside, auth).await.unwrap().is_dir());
		let desk = Desk::of(&store, auth);

		let saved = desk
			.done(
				outside,
				"file_save",
				json!({"path": "notes/a.txt", "content": "one two two"}),
			)
			.await;
		assert_eq!(saved, json!({"path": "notes/a.txt", "bytes": 11}));
		let patch = |old: &str, new: &str, all: bool| {
			json!({"path": "notes/a.txt", "old_text": old, "new_text": new, "replace_all": all})
		};
		let patched = desk
			.done(outside, "apply_patch", patch("one", "zero", false))
			.await;
		assert_eq!(patched["replacements"], 1);
		// Neither of these may change the file.
		for (arguments, why) in [
			(patch("", "x", false), "must not be empty"),
			(patch("three", "x", false), "not found"),
			(patch("two", "x", false), "multiple times"),
		] {
			let told = desk.refused(outside, "apply_patch", arguments).await;
			assert!(told.contains(why), "{told}");
		}
		let patched = desk
			.done(outside, "apply_patch", patch("two", "2", true))
			.await;
		assert_eq!(patched["replacements"], 2);
		let read = desk
			.done(outside, "file_read", json!({"path": "notes/a.txt"}))
			.await;
		assert_eq!(read["content"], "zero 2 2");

		let encoded = STANDARD.encode([0xff, 0x00]);
		desk.done(
			outside,
			"file_save",
			json!({"path": "raw.bin", "content_base64": encoded}),
		)
		.await;
		let read = desk
			.done(outside, "file_read", json!({"path": "raw.bin"}))
			.await;
		assert_eq!(read["content_base64"], json!(encoded));
		let binary = json!({"path": "raw.bin", "old_text": "a", "new_text": "b"});
		let told = desk.refused(outside, "apply_patch", binary).await;
		assert!(told.contains("not UTF-8"), "{told}");

		for arguments in [
			json!({"path": "x"}),
			json!({"path": "x", "content": "a", "content_base64": "YQ=="}),
			json!({"path": "x", "content_base64": "%"}),
			json!({"content": "a"}),
			json!({"path": "../x", "content": "a"}),
			json!({"path": ".aidash/x", "content": "a"}),
		] {
			desk.refused(outside, "file_save", arguments).await;
		}
		desk.refused(outside, "file_read", json!({"path": "missing"}))
			.await;
	})
	.await;
}

#[tokio::test]
async fn a_private_file_becomes_an_artifact_and_comes_back_whole() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "author", Default::default()).await;
		store.mount(outside, auth, None).await.unwrap();
		let desk = Desk::of(&store, auth);
		let content = "é".repeat(10);
		desk.done(
			outside,
			"file_save",
			json!({"path": "report.md", "content": content}),
		)
		.await;
		let artifact = desk
			.done(
				outside,
				"artifact_publish",
				json!({"name": "report.md", "path": "report.md", "media_type": "text/markdown"}),
			)
			.await;
		desk.refused(outside, "artifact_publish", json!({"name": "report.md"}))
			.await;

		let listed = desk.done(outside, "file_search", json!({})).await;
		assert_eq!(listed["artifacts"].as_array().unwrap().len(), 1);
		let of = |more: Value| {
			let mut arguments = json!({
				"artifact_id": artifact["id"], "version": artifact["version"],
			});
			arguments
				.as_object_mut()
				.unwrap()
				.extend(more.as_object().unwrap().clone());
			arguments
		};
		let imported = desk
			.done(
				outside,
				"file_import",
				of(json!({"path": "copy/report.md"})),
			)
			.await;
		assert_eq!(
			imported["sha256"],
			json!(format!("{:x}", Sha256::digest(content.as_bytes())))
		);
		let copy = desk
			.done(outside, "file_read", json!({"path": "copy/report.md"}))
			.await;
		assert_eq!(copy["content"], json!(content));

		// An External Agent gets the bytes themselves, in parts.
		let ToolOutcome::Read { source_bytes, .. } = desk
			.call(outside, "file_import", of(json!({"max_bytes": 5})))
			.await
		else {
			panic!("the bytes of an Artifact count as read");
		};
		assert_eq!(source_bytes, 4);
		desk.refused(outside, "file_import", json!({"path": "nothing"}))
			.await;
		let unknown = json!({"artifact_id": Uuid::new_v4(), "version": 1});
		desk.refused(outside, "file_read", unknown).await;
	})
	.await;
}

#[tokio::test]
async fn questions_go_to_the_board_and_are_found_there() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "asker", Default::default()).await;
		let desk = Desk::of(&store, auth);
		desk.done(
			outside,
			"goal_propose",
			json!({"proposed_text": "Report in French", "reason": "The reader asked"}),
		)
		.await;
		desk.done(
			outside,
			"connection_request",
			json!({
				"name": "Tracker", "destinations": ["tracker.example"],
				"operations": ["POST"], "reason": "To file the finding",
			}),
		)
		.await;

		let found = async |outside: &mut OutsideTx, arguments: Value| {
			let data = desk.done(outside, "message_search", arguments).await;
			data["messages"].as_array().unwrap().clone()
		};
		let french = found(outside, json!({"query": "FRENCH"})).await;
		assert_eq!(french.len(), 1);
		assert!(
			french[0]["body"]
				.as_str()
				.unwrap()
				.contains("The reader asked")
		);
		let asked = found(outside, json!({"board_kind": "question"})).await;
		assert_eq!(asked.len(), 2);
		assert!(
			asked[0]["body"]
				.as_str()
				.unwrap()
				.contains("tracker.example")
		);
		let latest = found(outside, json!({"board_kind": "question", "limit": 1})).await;
		assert_eq!(latest, asked[..1]);
		assert!(
			found(outside, json!({"board_kind": "finding"}))
				.await
				.is_empty()
		);
		desk.refused(outside, "message_search", json!({"board_kind": "gossip"}))
			.await;
		desk.done(outside, "message_read", json!({"view": "board"}))
			.await;
		desk.refused(outside, "no_such_tool", json!({})).await;
		desk.refused(outside, "mcp__probe__search", json!({})).await;
	})
	.await;
}

/// Regression: an update skipped every check that a new draft gets, and changed the drafts of other
/// people.
#[tokio::test]
async fn a_run_revises_only_valid_drafts_of_its_own_requester() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "planner", Default::default()).await;
		let desk = Desk::of(&store, auth);
		let drafted = desk
			.done(
				outside,
				"duty_create",
				json!({"definition": reminder("Weekly report")}),
			)
			.await;
		let id: DutyId = serde_json::from_value(drafted["id"].clone()).unwrap();
		let update = |title: &str| json!({"duty_id": id, "definition": reminder(title)});

		let revised = desk
			.done(outside, "duty_update", update("Daily report"))
			.await;
		assert_eq!(revised["definition"]["title"], "Daily report");
		desk.refused(outside, "duty_update", update("  ")).await;
		let unknown = json!({"duty_id": Uuid::new_v4(), "definition": reminder("Other")});
		desk.refused(outside, "duty_update", unknown).await;

		let somebody = IdentityId::from(Uuid::new_v4());
		let refusals = store
			.transact(outside, ws, move |state, now| {
				let before = state.duties.duties[&id].clone();
				let mut refusals = vec![];
				for change in [
					|duty: &mut aidash_domain::Duty, somebody| {
						duty.requester_identity_id = Some(somebody)
					},
					|duty: &mut aidash_domain::Duty, _| duty.status = DutyStatus::Enabled,
				] {
					change(state.duties.duties.get_mut(&id).unwrap(), somebody);
					let revised = state.revise_duty(auth, id, reminder("Taken"), now);
					refusals.push(revised.map(drop).unwrap_err());
					assert_eq!(state.duties.duties[&id].definition.title, "Daily report");
					state.duties.duties.insert(id, before.clone());
				}
				Ok(refusals)
			})
			.await
			.unwrap();
		assert!(matches!(
			refusals[0],
			Error::ForbiddenBecause(ForbiddenReason::RequesterOnly)
				| Error::Domain(aidash_domain::Error::ForbiddenBecause(
					ForbiddenReason::RequesterOnly
				))
		));
		let listed = desk.done(outside, "duty_list", json!({})).await;
		assert_eq!(listed[0]["definition"]["title"], "Daily report");
	})
	.await;
}

#[test]
fn a_refusal_names_its_reason_and_a_takeover_does_not_take_it_for_the_outcome() {
	let unknown = || Error::ToolRefused(Box::new(ArgumentRefusal::UnknownTool.into()));
	let stale = |current: Option<CandidateId>| Error::StaleCandidate {
		current,
		goal_revision: GoalRevision::FIRST,
	};
	let other = Some(CandidateId::from(Uuid::from_u128(7)));
	for (error, code) in [
		(unknown(), "unknown_tool"),
		(stale(other), "candidate_stale"),
		(stale(None), "candidate_not_pending"),
	] {
		let ToolOutcome::Returned(result) = map_tool_error(error, false).unwrap() else {
			panic!("{code} is an answer");
		};
		assert_eq!(result.repeat_code().map(|code| code.as_str()), Some(code));
	}
	// The call may have worked before the Worker was lost.
	for error in [unknown(), stale(other)] {
		assert!(map_tool_error(error, true).is_err());
	}
	// The Agent cannot do anything about these.
	let down = map_tool_error(Error::Unavailable("Runner disabled".into()), false);
	assert!(matches!(down, Err(Error::Unavailable(_))));
}

#[test]
fn a_judge_is_offered_no_tool_that_changes_the_task_and_a_dreaming_run_none_at_all() {
	let names = |role| -> Vec<String> { catalog(role).into_iter().map(|tool| tool.name).collect() };
	let (all, judge) = (names(RunKind::Participant), names(RunKind::GoalJudge));
	for kept in ["file_read", "message_read", "plugin_check", "shell"] {
		assert!(judge.iter().any(|name| name == kept), "{kept}");
	}
	for taken in ["candidate_submit", "goal_propose", "connection_call"] {
		assert!(all.iter().any(|name| name == taken), "{taken}");
		assert!(!judge.iter().any(|name| name == taken), "{taken}");
	}
	assert!(names(RunKind::Dreaming).is_empty());
}

/// How many external operations the Task of `auth` has.
async fn operations(store: &Store, outside: &mut OutsideTx, auth: RunAuthority) -> usize {
	store
		.read_workspace(outside, auth.workspace_id, move |state, _| {
			Ok(state.task(auth.task_id)?.operations.len())
		})
		.await
		.unwrap()
}

/// `person` agrees to the call that waits for it.
async fn agree(store: &Store, outside: &mut OutsideTx, auth: RunAuthority, person: IdentityId) {
	store
		.transact(outside, auth.workspace_id, move |state, now| {
			let task = state.task(auth.task_id)?;
			let consent = task.consents.last().unwrap().id;
			let shown = task.operations.last().unwrap().call();
			state.decide_consent(person, auth.task_id, consent, &shown, true, now)
		})
		.await
		.unwrap();
}

/// A participant with a Connection to `service.test` that allows `operation`.
async fn caller_of(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	operation: &str,
) -> (RunAuthority, ConnectionId) {
	let connection = ConnectionId::from(Uuid::new_v4());
	connect(store, outside, ws, connection, "service.test", operation).await;
	let uses = WorkingSet {
		connections: [connection].into(),
		..Default::default()
	};
	let auth = participant(store, outside, ws, person, "sender", uses).await;
	(auth, connection)
}

/// Only a proven-unsent operation can retry, and the same consent must still cover it.
#[rstest::rstest]
#[case::accepted(200, "succeeded", false)]
#[case::refused_by_the_service(422, "failed_after_send", false)]
#[case::unclear(500, "dispatched_outcome_unknown", false)]
#[case::too_many_requests(429, "definitely_not_sent", false)]
#[case::new_approval_required(429, "definitely_not_sent", true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outside_call_respects_consent_and_the_dispatch_outcome(
	#[case] status: u16,
	#[case] settled: &str,
	#[case] invalidate: bool,
) {
	let (_database, mut store, ws, person) = workspace().await;
	let tenant = test_root(async |outside| tenant_of(&store, outside, ws).await).await;
	let service = MockServiceWorker::new();
	let route = regex::Regex::new("/v1/forward").unwrap();
	let first = std::sync::atomic::AtomicBool::new(true);
	service.handle(rest::post(route).respond_with(move |_| {
		let status = if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
			status
		} else {
			200
		};
		MockResponse::json(json!({"order": 7}))
			.with_status(status)
			.with_header("retry-after", "7")
	}));
	service.start().await;
	let base = format!("{}/v1/forward", service.url());
	let _broker = TestBroker::install(&mut store, tenant, &base);

	test_root(async |outside| {
		let (auth, connection) = caller_of(&store, outside, ws, person, "POST").await;
		let desk = Desk::of(&store, auth);
		let order = json!({
			"connection_id": connection, "destination": "service.test", "operation": "POST",
			"target": "/orders", "arguments": {"title": "Sample"},
		});
		let ToolOutcome::WaitingForOperation(id) =
			desk.call(outside, "connection_call", order.clone()).await
		else {
			panic!("a person decides first");
		};
		assert!(service.all_calls().is_empty());
		agree(&store, outside, auth, person).await;

		// A Worker that takes over only looks.
		let ToolOutcome::Returned(AgentResult::Done { data }) = desk
			.recovered(outside, "connection_call", order.clone())
			.await
		else {
			panic!("a look at the operation is an answer");
		};
		assert_eq!(
			data,
			json!({"operation_id": id, "state": "reserved", "sent": false})
		);
		assert!(service.all_calls().is_empty());

		let answer = desk.call(outside, "connection_call", order.clone()).await;
		{
			let sent = service.all_calls();
			let [request] = sent.as_slice() else {
				panic!("{} requests", sent.len());
			};
			assert_eq!(request.body_json::<Value>().unwrap(), order["arguments"]);
			let header = |name: &str| request.headers.get(name).cloned().unwrap_or_default();
			assert_eq!(header("idempotency-key"), id.to_string());
			assert_eq!(header("x-aidash-secret-call"), "managed-call-capability");
		}
		match (status, answer) {
			(200, ToolOutcome::Returned(AgentResult::Done { data })) => {
				assert_eq!(data, json!({"order": 7}));
			}
			(422, ToolOutcome::Returned(result)) => {
				assert_eq!(result.status(), AgentStatus::Failed, "{result:?}");
			}
			(500, ToolOutcome::WaitingForOperation(waits_for)) => assert_eq!(waits_for, id),
			(429, ToolOutcome::Returned(AgentResult::Done { data })) => {
				assert_eq!(data["state"], settled);
				assert_eq!(data["retry_after_ms"], 7000);
			}
			_ => panic!("{status} is not told as {settled}"),
		}

		let (settled, requests) = if status == 429 {
			let ToolOutcome::Returned(AgentResult::Done { data }) = desk
				.recovered(outside, "connection_call", order.clone())
				.await
			else {
				panic!("recovery should observe the unsent receipt");
			};
			assert_eq!(data["operation_id"], json!(id));
			assert_eq!(data["state"], settled);
			assert_eq!(service.all_calls().len(), 1);
			if invalidate {
				store
					.transact(outside, ws, move |state, _| {
						let task = state.task_mut(auth.task_id)?;
						task.consents.last_mut().unwrap().status =
							aidash_domain::consent::ConsentStatus::Invalidated;
						Ok(())
					})
					.await
					.unwrap();
				assert!(matches!(
					desk.call(outside, "connection_call", order.clone()).await,
					ToolOutcome::WaitingForOperation(waiting) if waiting == id
				));
				assert_eq!(service.all_calls().len(), 1);
				agree(&store, outside, auth, person).await;
			}
			assert_eq!(
				desk.done(outside, "connection_call", order.clone()).await,
				json!({"order": 7})
			);
			let sent = service.all_calls();
			assert_eq!(sent.len(), 2);
			assert_eq!(
				sent[1].headers.get("idempotency-key"),
				sent[0].headers.get("idempotency-key")
			);
			assert_eq!(sent[1].body_json::<Value>().unwrap(), order["arguments"]);
			("succeeded", 2)
		} else {
			(settled, 1)
		};

		// A sent call is never dispatched again.
		match desk.call(outside, "connection_call", order).await {
			ToolOutcome::Returned(AgentResult::Done { data }) => {
				assert_eq!(data["operation_id"], json!(id));
				assert_eq!(data["state"], settled);
			}
			ToolOutcome::WaitingForOperation(waits_for) => {
				assert_eq!((waits_for, status), (id, 500));
			}
			_ => panic!("the operation is known"),
		}
		assert_eq!(service.all_calls().len(), requests);
		assert_eq!(operations(&store, outside, auth).await, 1);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outside_call_that_cannot_leave_reserves_nothing_or_tells_that_it_was_not_sent() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		// The Connection has no key here, so that nothing can leave with it.
		let (auth, connection) = caller_of(&store, outside, ws, person, "send").await;
		let desk = Desk::of(&store, auth);
		let digest = schema_digest(&json!({"type": "object"}));
		let send = |changes: Value| {
			let mut call = json!({
				"connection_id": connection, "destination": "service.test", "operation": "send",
				"target": "inbox", "arguments": {"text": "Hello"}, "schema_digest": digest,
			});
			for (name, value) in changes.as_object().unwrap() {
				call[name] = value.clone();
			}
			call
		};
		for changes in [
			json!({"operation": "POST"}),
			json!({"schema_digest": null}),
			json!({"schema_digest": "newest"}),
			json!({"target": null}),
			json!({"connection_id": Uuid::new_v4()}),
		] {
			desk.refused(outside, "connection_call", send(changes))
				.await;
		}
		assert_eq!(operations(&store, outside, auth).await, 0);

		let call = send(json!({}));
		assert!(matches!(
			desk.call(outside, "connection_call", call.clone()).await,
			ToolOutcome::WaitingForOperation(_)
		));
		agree(&store, outside, auth, person).await;
		let told = desk.done(outside, "connection_call", call).await;
		assert_eq!(told["state"], "definitely_not_sent");
	})
	.await;
}

/// A File of the Workspace that holds `abc`, as a call names it. Its row says that it has `size`
/// bytes.
async fn upload(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	path: &'static str,
	size: u64,
) -> Value {
	let generation = StorageGeneration::new(2).unwrap();
	let staged = store
		.blobs
		.stage_stream(outside, ws, Box::pin(&b"abc"[..]))
		.await
		.unwrap();
	let blob = Blob {
		digest: staged.digest(),
		generation,
		size,
	};
	store
		.blobs
		.publish_staged(outside, staged, generation)
		.await
		.unwrap();
	store
		.transact(outside, ws, move |state, now| {
			let new = NewUpload {
				file_name: path.into(),
				media_type: "text/markdown".into(),
				total_bytes: size as i64,
				expires_at: now + chrono::Duration::hours(1),
			};
			let upload = state.create_upload(person, new, now)?;
			let row = state.files.uploads.get_mut(&upload).unwrap();
			row.parts = vec![blob.clone()];
			row.received_bytes = size as i64;
			row.completed = Some((blob, now));
			let file = state.publish_file(person, upload, path, None, now)?;
			Ok(json!({"file_id": file.id, "version": file.version}))
		})
		.await
		.unwrap()
}

#[tokio::test]
async fn a_judge_reads_the_task_and_the_submission_but_not_the_other_drafts() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let file = upload(&store, outside, ws, person, "book.md", 3).await;
		let author = participant(&store, outside, ws, person, "author", Default::default()).await;
		let mut published = vec![];
		for name in ["report.md", "draft.md"] {
			let data = json!({
				"invocation_id": Uuid::new_v4(), "name": name, "media_type": "text/markdown",
			});
			let bytes = name.as_bytes().to_vec();
			let artifact = crate::tasks::publish(&store, outside, author, data, bytes)
				.await
				.unwrap();
			published.push(artifact);
		}
		let version = published[0].reference();
		let (auth, judged) = store
			.transact(outside, ws, move |state, now| {
				let new = Submission {
					id: Uuid::new_v4().into(),
					goal_revision: GoalRevision::FIRST,
					answer_text: "The report is ready".into(),
					artifact_versions: vec![version],
					replaces: None,
				};
				state.submit(author, new, now)?;
				let task = state.task(author.task_id)?;
				let judged = task.candidates[0].clone();
				let run = task.judgments[0].judge_run_id;
				let lease = chrono::Duration::minutes(5);
				let auth = state.acquire(author.task_id, run, "judge", lease, now)?;
				Ok((auth, judged))
			})
			.await
			.unwrap();
		let judge = Desk {
			judged: Some(judged.clone()),
			..Desk::of(&store, auth)
		};

		let read = judge.done(outside, "file_read", file).await;
		assert_eq!(
			(&read["content"], &read["name"]),
			(&json!("abc"), &json!("book.md"))
		);
		let listed = judge.done(outside, "file_search", json!({})).await;
		assert_eq!(listed["files"].as_array().unwrap().len(), 1);
		let artifacts = listed["artifacts"].as_array().unwrap();
		assert_eq!(artifacts.len(), 1);
		assert_eq!(artifacts[0]["name"], "report.md");
		let [report, draft] = [0, 1].map(|at: usize| {
			let artifact = &published[at];
			json!({"artifact_id": artifact.id, "version": artifact.version})
		});
		let read = judge.done(outside, "file_read", report).await;
		assert_eq!(read["content"], "report.md");
		judge.refused(outside, "file_read", draft).await;

		let messages = judge.done(outside, "message_read", json!({})).await;
		assert!(messages.to_string().contains("The report is ready"));
		let query = json!({"query": "report is READY"});
		let found = judge.done(outside, "message_search", query).await;
		assert!(found.to_string().contains("The report is ready"));

		// Neither a judge that wants to act nor a participant that says it judges gets the tool.
		let told = judge.refused(outside, "connection_call", json!({})).await;
		assert!(told.contains("unknown_tool"), "{told}");
		let pretender = Desk {
			judged: Some(judged),
			..Desk::of(&store, author)
		};
		let told = pretender.refused(outside, "file_search", json!({})).await;
		assert!(told.contains("unknown_tool"), "{told}");
	})
	.await;
}

#[tokio::test]
async fn a_skill_shows_the_files_of_its_own_folder_and_nothing_else() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let mut package = skill_package();
		package.push(PluginFile {
			path: "skills/probe/notes.md".into(),
			bytes: b"Ask for the date.".to_vec(),
		});
		let artifact = publish(&store, outside, ws, person, &package).await;
		let access = store
			.read_workspace(outside, ws, move |state, _| state.access(person))
			.await
			.unwrap();
		let registrar = in_tenant(&store, outside, ws, move |state, _| state.access(person)).await;
		let source = PluginSource::Artifact {
			artifact_id: artifact.id,
			version: artifact.version,
		};
		let plugin = pin(outside, &store, registrar, source, Some(access))
			.await
			.unwrap();
		save_and_enable(&store, registrar, plugin.id, Some(true))
			.await
			.unwrap();
		let uses = WorkingSet {
			plugins: [plugin.id.to_string()].into(),
			..Default::default()
		};
		let reader = participant(&store, outside, ws, person, "reader", uses).await;
		let desk = Desk::of(&store, reader);
		let asset = |directory: &str, path: &str| {
			json!({"plugin_id": plugin.id, "directory": directory, "path": path})
		};

		let skill = desk
			.done(outside, "skill_asset_read", asset("probe", "SKILL.md"))
			.await;
		assert_eq!(skill["files"], json!(["notes.md"]));
		let notes = desk
			.done(outside, "skill_asset_read", asset("probe", "notes.md"))
			.await;
		assert_eq!(notes["content"], "Ask for the date.");
		for (directory, path) in [
			("probe", "missing.md"),
			("probe", "../../plugin.json"),
			("other", "SKILL.md"),
		] {
			desk.refused(outside, "skill_asset_read", asset(directory, path))
				.await;
		}
		// The Tenant has the Plugin, but this Agent does not use it.
		let stranger =
			participant(&store, outside, ws, person, "stranger", Default::default()).await;
		Desk::of(&store, stranger)
			.refused(outside, "skill_asset_read", asset("probe", "SKILL.md"))
			.await;
	})
	.await;
}

#[tokio::test]
async fn a_call_that_names_nothing_usable_is_refused_with_its_reason() {
	if !without_a_runner().await {
		return;
	}
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let damaged = upload(&store, outside, ws, person, "damaged.md", 4).await;
		let auth = participant(&store, outside, ws, person, "asker", Default::default()).await;
		let desk = Desk::of(&store, auth);
		let package = json!({"artifact_id": Uuid::new_v4(), "version": 1, "calls": "all"});
		for (name, arguments, why) in [
			("file_read", damaged, "integrity"),
			("plugin_check", package, "Invalid calls"),
			(
				"live_preview_start",
				json!({"command": "", "port": 3000}),
				"",
			),
			(
				"script_invoke",
				json!({"script_tool_id": Uuid::new_v4(), "input": {}}),
				"not_found",
			),
		] {
			let told = desk.refused(outside, name, arguments).await;
			assert!(told.contains(why), "{name}: {told}");
		}
		// Without a Runner no Pod can take these. The Agent cannot repair that.
		for (name, arguments) in [
			("shell", json!({"command": "true"})),
			("code_interpreter", json!({"code": "pass"})),
		] {
			let invocation = desk.invocation(name, arguments);
			let answer = execute(&store, outside, invocation, false).await;
			assert!(matches!(answer, Err(Error::Unavailable(_))), "{name}");
		}

		// Nothing says that the preview of a lost Worker started.
		let start = json!({"command": "serve", "port": 3000});
		let ToolOutcome::Returned(result) =
			desk.recovered(outside, "live_preview_start", start).await
		else {
			panic!("a preview is not waited for");
		};
		assert_eq!(result.status(), AgentStatus::Rejected);
	})
	.await;
}

#[tokio::test]
async fn file_read_as_image_validates_png_jpeg_webp_and_rejects_oversized_or_invalid() {
	use aidash_domain::provider::ContentPart;

	// Minimal valid 1x1 PNG, JPEG, lossless WebP (VP8L), and GIF89a fixtures.
	const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVQI12P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC";
	const TINY_JPEG_B64: &str = "/9j/4AAQSkZJRgABAQAASABIAAD/4QBMRXhpZgAATU0AKgAAAAgAAYdpAAQAAAABAAAAGgAAAAAAA6ABAAMAAAABAAEAAKACAAQAAAABAAAAAaADAAQAAAABAAAAAQAAAAD/7QA4UGhvdG9zaG9wIDMuMAA4QklNBAQAAAAAAAA4QklNBCUAAAAAABDUHYzZjwCyBOmACZjs+EJ+/8AAEQgAAQABAwEiAAIRAQMRAf/EAB8AAAEFAQEBAQEBAAAAAAAAAAABAgMEBQYHCAkKC//EALUQAAIBAwMCBAMFBQQEAAABfQECAwAEEQUSITFBBhNRYQcicRQygZGhCCNCscEVUtHwJDNicoIJChYXGBkaJSYnKCkqNDU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6g4SFhoeIiYqSk5SVlpeYmZqio6Slpqeoqaqys7S1tre4ubrCw8TFxsfIycrS09TV1tfY2drh4uPk5ebn6Onq8fLz9PX29/j5+v/EAB8BAAMBAQEBAQEBAQEAAAAAAAABAgMEBQYHCAkKC//EALURAAIBAgQEAwQHBQQEAAECdwABAgMRBAUhMQYSQVEHYXETIjKBCBRCkaGxwQkjM1LwFWJy0QoWJDThJfEXGBkaJicoKSo1Njc4OTpDREVGR0hJSlNUVVZXWFlaY2RlZmdoaWpzdHV2d3h5eoKDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uLj5OXm5+jp6vLz9PX29/j5+v/bAEMAAgICAgICAwICAwUDAwMFBgUFBQUGCAYGBgYGCAoICAgICAgKCgoKCgoKCgwMDAwMDA4ODg4ODw8PDw8PDw8PD//bAEMBAgICBAQEBwQEBxALCQsQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEP/dAAQAAf/aAAwDAQACEQMRAD8A+L6KKK/lM/38P//Z";
	const TINY_WEBP: &[u8] = &[
		0x52, 0x49, 0x46, 0x46, 0x1a, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
		0x4c, 0x0d, 0x00, 0x00, 0x00, 0x2f, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10, 0x11, 0x11, 0x88,
		0x88, 0xfe, 0x07, 0x00,
	];
	const TINY_GIF: &[u8] = &[
		0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00,
		0x00, 0xff, 0xff, 0xff, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02,
		0x02, 0x44, 0x01, 0x00, 0x3b,
	];

	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "viewer", Default::default()).await;
		store.mount(outside, auth, None).await.unwrap();
		let desk = Desk::of(&store, auth);

		for (filename, expected_mime, raw) in [
			(
				"slides/slide-1.png",
				"image/png",
				STANDARD.decode(TINY_PNG_B64).unwrap(),
			),
			(
				"slides/slide-2.jpg",
				"image/jpeg",
				STANDARD.decode(TINY_JPEG_B64).unwrap(),
			),
			("slides/slide-3.webp", "image/webp", TINY_WEBP.to_vec()),
		] {
			desk.done(
				outside,
				"file_save",
				json!({"path": filename, "content_base64": STANDARD.encode(&raw)}),
			)
			.await;

			let ToolOutcome::Image {
				result,
				source_bytes,
				media,
			} = desk
				.call(
					outside,
					"file_read",
					json!({"path": filename, "as": "image"}),
				)
				.await
			else {
				panic!("expected ToolOutcome::Image for {filename}");
			};
			assert_eq!(source_bytes, None);
			let AgentResult::Done { data } = result else {
				panic!("expected Done result for {filename}");
			};
			assert_eq!(data["path"], filename);
			assert_eq!(data["as"], "image");
			assert_eq!(data["media_type"], expected_mime);
			assert_eq!(data["width"], 1);
			assert_eq!(data["height"], 1);
			assert_eq!(data["bytes"], raw.len());
			match &media.part {
				ContentPart::EncodedImage {
					media_type,
					size,
					base64,
					sha256,
				} => {
					assert_eq!(media_type, expected_mime);
					assert_eq!(*size, raw.len());
					assert_eq!(base64, &STANDARD.encode(&raw));
					assert_eq!(sha256, data["sha256"].as_str().unwrap());
				}
				other => panic!("expected EncodedImage, got {other:?}"),
			}

			// Cross-lease resolution reproduces the exact same EncodedImage while the file is intact.
			let resolved = super::resolve_media(&store, outside, auth, &media.reference)
				.await
				.unwrap()
				.expect("intact scratch image must re-resolve");
			assert!(matches!(resolved, ContentPart::EncodedImage { .. }));
		}

		// Modifying the file invalidates digest-pinned cross-lease re-resolution.
		let ToolOutcome::Image {
			media: png_media, ..
		} = desk
			.call(
				outside,
				"file_read",
				json!({"path": "slides/slide-1.png", "as": "image"}),
			)
			.await
		else {
			panic!("expected image");
		};
		desk.done(
			outside,
			"file_save",
			json!({"path": "slides/slide-1.png", "content": "overwritten"}),
		)
		.await;
		assert!(
			super::resolve_media(&store, outside, auth, &png_media.reference)
				.await
				.unwrap()
				.is_none()
		);

		// Reject corrupt/non-image content, GIF, >5 MiB files, range arguments, and invalid `as`.
		desk.done(
			outside,
			"file_save",
			json!({"path": "bad.png", "content": "plain text pretending to be png"}),
		)
		.await;
		let refused_bad = desk
			.refused(
				outside,
				"file_read",
				json!({"path": "bad.png", "as": "image"}),
			)
			.await;
		assert!(
			refused_bad.contains("valid PNG, JPEG, or WebP"),
			"{refused_bad}"
		);

		desk.done(
			outside,
			"file_save",
			json!({"path": "anim.gif", "content_base64": STANDARD.encode(TINY_GIF)}),
		)
		.await;
		desk.refused(
			outside,
			"file_read",
			json!({"path": "anim.gif", "as": "image"}),
		)
		.await;

		let oversized = vec![0u8; aidash_integrations::media::MAX_VISUAL_IMAGE_BYTES + 1];
		super::scratch::save(&store, outside, auth, "huge.png", oversized)
			.await
			.unwrap();
		let refused_huge = desk
			.refused(
				outside,
				"file_read",
				json!({"path": "huge.png", "as": "image"}),
			)
			.await;
		assert!(refused_huge.contains("limit"), "{refused_huge}");

		desk.refused(
			outside,
			"file_read",
			json!({"path": "slides/slide-2.jpg", "as": "image", "offset": 0}),
		)
		.await;
		desk.refused(
			outside,
			"file_read",
			json!({"path": "slides/slide-2.jpg", "as": "video"}),
		)
		.await;
	})
	.await;
}
