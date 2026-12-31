//! The calls of a participant against the database, as a model makes them.
use super::*;
use crate::{
	database::test_root, registry::tests::participant, testing::workspace, worker::scratch::volume,
};
use aidash_domain::{
	agent_result::AgentStatus,
	duties::{DutyStatus, Trigger},
	ids::IdentityId,
	provider::ToolCall,
	task::GoalText,
};
use aidash_harness::recovery::ScratchStorage as _;
use uuid::Uuid;

struct Desk<'a> {
	store: &'a Store,
	auth: RunAuthority,
}

impl Desk<'_> {
	async fn call(&self, outside: &mut OutsideTx, name: &str, arguments: Value) -> ToolOutcome {
		let invocation = Invocation {
			id: Uuid::new_v4(),
			authority: self.auth,
			call: ToolCall {
				id: "call".into(),
				name: name.into(),
				arguments,
			},
			investigating: None,
			started_in: Some(self.auth.generation),
		};
		execute(self.store, outside, invocation, false)
			.await
			.unwrap_or_else(|error| panic!("{name}: {error}"))
	}

	async fn done(&self, outside: &mut OutsideTx, name: &str, arguments: Value) -> Value {
		let (ToolOutcome::Returned(result) | ToolOutcome::Read { result, .. }) =
			self.call(outside, name, arguments).await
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
		let desk = Desk { store: &store, auth };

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
		let desk = Desk {
			store: &store,
			auth,
		};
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
		let desk = Desk {
			store: &store,
			auth,
		};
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
		let desk = Desk {
			store: &store,
			auth,
		};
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
