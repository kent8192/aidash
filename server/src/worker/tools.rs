//! The harness owns peer coordination and judgment. These adapters provide
//! the Workspace resources a call can actually read or publish.
use super::{binding, scratch};
use crate::Store;
use aidash_application::{
	Error, OutsideTx, Result,
	external_operations::{Action, OperationReply, send_external},
	ports::{WorkspaceRepository, blob_store::FencedBlobs},
	script_tools::{ScriptCall, ScriptCaller, ScriptOutcome},
};
use aidash_domain::{
	ArtifactVersionRef, ForbiddenReason, RunKind,
	agent_result::AgentResult,
	consent::CallEffect,
	external_operations::{OperationState, Payload},
	provider::ToolSpec,
	tool::{ArgumentRefusal, Replay, ToolConfig},
};
use aidash_harness::{Invocation, ToolOutcome};
use aidash_integrations::tools::ToolClients;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

fn spec(name: &str, description: &str, fields: &str) -> ToolSpec {
	let mut properties = json!({});
	let mut required = Vec::new();
	for field in fields.split_whitespace() {
		let (key, kind) = field.split_once(':').unwrap_or((field, "string"));
		let name = key.trim_end_matches('?');
		if key == name {
			required.push(name)
		}
		properties[name] = match kind {
			"array" => json!({"type":"array","items":{"type":"object"}}),
			"strings" => json!({"type":"array","items":{"type":"string"}}),
			_ => json!({"type":kind}),
		};
	}
	ToolSpec {
		name: name.into(),
		description: description.into(),
		parameters: json!({
			"type":"object","properties":properties,"required":required,"additionalProperties":false
		}),
	}
}

pub(super) fn catalog(role: RunKind) -> Vec<ToolSpec> {
	let mut specs = vec![
		spec(
			"candidate_submit",
			"Submit an answer for independent judgment. Pin each Artifact with artifact_id and version.",
			"goal_revision:integer answer_text artifact_versions?:array replaces_candidate_id?",
		),
		spec(
			"message_post",
			"Share progress or a question with equal peers.",
			"body board_kind? reply_to_id? artifact_refs?:array",
		),
		spec(
			"message_read",
			"Read Task messages, or view=board to see current Claims.",
			"view?",
		),
		spec(
			"task_wait",
			"Wait for a Duty event.",
			"duty_id external_event_key",
		),
		spec("human_request", "Ask the Requester a question.", "question"),
		spec("retire", "Leave this Task.", ""),
		spec(
			"agent_discover",
			"List available agents and their versions.",
			"",
		),
		spec(
			"specialist_create",
			"Define a Task specialist. Use agent_id and agent_version inside agent.",
			"agent:object name instructions uses:object",
		),
		spec(
			"help_request",
			"Invite another peer by agent_id and agent_version.",
			"agent:object need",
		),
		spec(
			"work_claim",
			"Claim exclusive work over one resource and input version.",
			"resource_kind resource_key input_version",
		),
		spec(
			"work_claim_release",
			"Release a Work Claim.",
			"claim_id claim_generation:integer",
		),
		spec(
			"work_claim_renew",
			"Renew using a hold and a newly published Artifact version.",
			"hold:object published:object",
		),
		spec(
			"memory_lookup",
			"Find Workspace notes by text, identifier or tags.",
			"query? id? tags?:strings limit?:integer",
		),
		spec(
			"file_save",
			"Write a private file from text or base64.",
			"path content? content_base64?",
		),
		spec(
			"file_search",
			"List Workspace Files and shared Task Artifacts.",
			"",
		),
		spec(
			"file_read",
			"Read a private path, or a file_id or artifact_id and version.",
			"path? file_id? artifact_id? version?:integer",
		),
		spec(
			"artifact_publish",
			"Publish content, content_base64 or a private path as an immutable Artifact.",
			"name path? content? content_base64? media_type? artifact_id? input_version? completed_range?:object files_manifest?:array claim?:object",
		),
		spec(
			"skill_asset_read",
			"Read a Skill file from an enabled Plugin pinned by this Agent.",
			"plugin_id directory path",
		),
		spec(
			"live_preview_start",
			"Start a live preview from this Run's private files.",
			"command port:integer",
		),
		spec(
			"script_invoke",
			"Run a Workspace Script on its Runner.",
			"script_tool_id input:object",
		),
		spec(
			"connection_call",
			"Reserve one exact operation. Use POST for HTTP, or an MCP operation name and its pinned schema_digest. After consent repeat the identical call.",
			"connection_id destination operation target arguments:object request? claim?:object schema_digest?",
		),
	];
	match role {
		RunKind::GoalJudge => specs.retain(|spec| {
			matches!(
				spec.name.as_str(),
				"file_read" | "file_save" | "memory_lookup"
			)
		}),
		RunKind::Dreaming => specs.clear(),
		RunKind::Participant => {}
	}
	specs
}

fn field<T: DeserializeOwned>(data: &Value, name: &str) -> Result<T> {
	serde_json::from_value(data[name].clone())
		.map_err(|_| Error::Invalid(format!("Invalid {name}")))
}
fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

fn done(data: Value) -> ToolOutcome {
	ToolOutcome::Returned(AgentResult::Done { data })
}

pub(super) async fn execute(
	store: &Store,
	outside: &mut OutsideTx,
	invocation: Invocation,
	recovering: bool,
) -> Result<ToolOutcome> {
	match call(store, outside, invocation, recovering).await {
		Err(Error::Invalid(words)) => Ok(ToolOutcome::Returned(AgentResult::rejected(
			&ArgumentRefusal::NotDecoded { words },
		))),
		Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => Ok(ToolOutcome::Returned(
			AgentResult::rejected(&ArgumentRefusal::UnknownTool),
		)),
		other => other,
	}
}

async fn call(
	store: &Store,
	outside: &mut OutsideTx,
	invocation: Invocation,
	recovering: bool,
) -> Result<ToolOutcome> {
	let auth = invocation.authority;
	let ws = auth.workspace_id;
	let judge = invocation.investigating.is_some();
	let mut args = invocation.call.arguments;
	let tool = invocation.call.name.as_str();
	let current = store
		.transact(outside, ws, move |state, now| {
			let run = state.admit(auth, now)?;
			match (run.role_kind, judge, tool) {
				(RunKind::GoalJudge, true, "file_read" | "file_save")
				| (RunKind::Participant, false, _) => Ok(run.clone()),
				_ => Err(denied()),
			}
		})
		.await?;
	if binding::removed(store, outside, &current)
		.await?
		.contains(tool)
	{
		return Err(denied());
	}
	let data = match tool {
		"message_read" => {
			store
				.transact(outside, ws, |state, now| {
					state.participant(auth, now)?;
					let task = state.task(auth.task_id)?;
					Ok(if args["view"] == "board" {
						json!(task.board(now))
					} else {
						json!(task.messages)
					})
				})
				.await?
		}
		"file_search" => {
			store
				.transact(outside, ws, |state, now| {
					state.participant(auth, now)?;
					let task = state.task(auth.task_id)?;
					let files = state
						.files
						.versions
						.values()
						.filter(|v| v.file.deleted_at.is_none())
						.map(|v| &v.file)
						.collect::<Vec<_>>();
					let artifacts = task
						.artifacts
						.iter()
						.filter(|a| !task.withdrawn.contains(&a.reference()))
						.map(crate::tasks::public)
						.collect::<Vec<_>>();
					Ok(json!({"files":files,"artifacts":artifacts}))
				})
				.await?
		}
		"file_read" => {
			let bytes = if args.get("artifact_id").is_some() {
				let version: ArtifactVersionRef = serde_json::from_value(args)
					.map_err(|_| Error::Invalid("Expected Artifact version".into()))?;
				if invocation
					.investigating
					.is_some_and(|c| !c.artifact_versions.contains(&version))
				{
					return Err(denied());
				}
				crate::tasks::read(store, outside, auth, version).await?
			} else if args.get("file_id").is_some() {
				if judge {
					return Err(denied());
				}
				let id = field(&args, "file_id")?;
				let version = field(&args, "version")?;
				let blob = store
					.transact(outside, ws, |s, n| {
						Ok(s.run_file_version(auth, id, version, n)?.blob.clone())
					})
					.await?;
				let mut bytes = Vec::new();
				if store
					.blobs
					.read_generation(outside, ws, blob.digest, blob.generation, None, &mut bytes)
					.await? != Some(blob.size)
					|| *blob.digest.as_bytes() != <[u8; 32]>::from(Sha256::digest(&bytes))
				{
					return Err(Error::Conflict("File integrity check failed".into()));
				}
				store
					.transact(outside, ws, |s, n| {
						if s.run_file_version(auth, id, version, n)?.blob != blob {
							return Err(denied());
						}
						Ok(())
					})
					.await?;
				bytes
			} else {
				let path: String = field(&args, "path")?;
				scratch::read(store, outside, auth, &path).await?
			};
			match std::str::from_utf8(&bytes) {
				Ok(text) => json!({"content":text}),
				Err(_) => json!({"content_base64":STANDARD.encode(bytes)}),
			}
		}
		"file_save" | "artifact_publish" => {
			let object = args
				.as_object_mut()
				.ok_or_else(|| Error::Invalid("Expected file input".into()))?;
			let path = object
				.remove("path")
				.and_then(|v| v.as_str().map(str::to_owned));
			let bytes = match (object.remove("content"), object.remove("content_base64")) {
				(Some(Value::String(text)), None) => text.into_bytes(),
				(None, Some(Value::String(encoded))) => STANDARD
					.decode(encoded)
					.map_err(|_| Error::Invalid("Invalid base64".into()))?,
				(None, None) if tool == "artifact_publish" => {
					let source = path
						.as_deref()
						.ok_or_else(|| Error::Invalid("Missing private path".into()))?;
					scratch::read(store, outside, auth, source).await?
				}
				_ => return Err(Error::Invalid("Provide one source".into())),
			};
			if tool == "file_save" {
				let path = path.ok_or_else(|| Error::Invalid("Missing private path".into()))?;
				let size = bytes.len();
				scratch::save(store, outside, auth, &path, bytes).await?;
				json!({"path":path,"bytes":size})
			} else {
				args["invocation_id"] = json!(invocation.id);
				crate::tasks::public(
					&crate::tasks::publish(store, outside, auth, args, bytes).await?,
				)
			}
		}
		"skill_asset_read" => {
			let id: aidash_domain::ids::PluginId = field(&args, "plugin_id")?;
			let path: String = field(&args, "path")?;
			let directory: String = field(&args, "directory")?;
			store
				.transact(outside, ws, |state, now| {
					let run = state.participant(auth, now)?;
					if !binding::agent(state, run)?
						.1
						.plugins
						.contains(&id.to_string())
					{
						return Err(denied());
					}
					Ok(())
				})
				.await?;
			let plugin = binding::package(store, outside, &current, id).await?;
			let skill = plugin
				.skills
				.into_iter()
				.find(|skill| skill.directory == directory)
				.ok_or_else(denied)?;
			if path == "SKILL.md" {
				json!({"content":skill.instructions,"files":skill.files.iter().map(|f|&f.path).collect::<Vec<_>>()})
			} else {
				let file = skill
					.files
					.into_iter()
					.find(|f| f.path == path)
					.ok_or_else(denied)?;
				json!(file)
			}
		}
		"live_preview_start" if recovering => crate::preview::status(store, outside, auth).await?,
		"live_preview_start" => {
			crate::preview::start(store, outside, auth, invocation.id, args).await?
		}
		"script_invoke" => {
			let script = ScriptCall {
				workspace_id: ws,
				caller: ScriptCaller::Run(auth),
				script_tool_id: field(&args, "script_tool_id")?,
				idempotency_key: invocation.id.to_string(),
				input: args["input"].take(),
			};
			match aidash_application::script_tools::invoke(outside, store, store, &script).await? {
				ScriptOutcome::Ended(receipt) => json!(receipt),
				ScriptOutcome::Refused(reason) => json!({"refused":reason}),
				ScriptOutcome::Unknown(reason) => json!({"unknown":reason}),
			}
		}
		"connection_call" => return external(store, outside, auth, args, recovering).await,
		_ => return Err(Error::Invalid("No such tool".into())),
	};
	Ok(done(data))
}

async fn external(
	store: &Store,
	outside: &mut OutsideTx,
	auth: aidash_domain::RunAuthority,
	args: Value,
	recovering: bool,
) -> Result<ToolOutcome> {
	let id = field(&args, "connection_id")?;
	let operation: String = field(&args, "operation")?;
	let target: String = field(&args, "target")?;
	let payload = Payload {
		destination: field(&args, "destination")?,
		arguments: field(&args, "arguments")?,
	};
	let endpoint = format!("https://{}/", payload.destination);
	let replay = Replay::Unsafe;
	let configuration = if operation == "POST" && args.get("schema_digest").is_none() {
		ToolConfig::Http { endpoint, replay }
	} else if operation != "POST" {
		ToolConfig::Mcp {
			endpoint,
			replay,
			tool_name: operation.clone(),
			schema_digest: field(&args, "schema_digest")?,
			idempotency_argument: None,
		}
	} else {
		return Err(denied());
	};
	configuration.validate()?;
	let action = Action {
		request: field(&args, "request")?,
		connection_id: id,
		operation,
		target,
		payload,
		effect: CallEffect::Uncertain,
		claim: field(&args, "claim")?,
		attempt_id: None,
	};
	let op = store
		.transact(outside, auth.workspace_id, move |state, now| {
			let run = state.participant(auth, now)?;
			if !binding::agent(state, run)?.1.connections.contains(&id) {
				return Err(denied());
			}
			state.reserve_external(auth, action, now)
		})
		.await?;
	if op.state != OperationState::Reserved || op.dispatcher_run_id != auth.run_id {
		return Ok(if op.holds_up_dependents() {
			ToolOutcome::WaitingForOperation(op.id)
		} else {
			done(json!({"operation_id":op.id,"state":op.state,"receipts":op.receipts}))
		});
	}
	if recovering {
		return Ok(done(
			json!({"operation_id":op.id,"state":op.state,"sent":false}),
		));
	}
	let transport = crate::egress::transport(
		store,
		auth,
		op.call(),
		configuration,
		binding::origins()?,
		ToolClients::new()?,
	)?;
	let reply = send_external(
		outside,
		store,
		&transport,
		auth,
		op.id,
		CallEffect::Uncertain,
	)
	.await?;
	Ok(match reply {
		OperationReply::ConsentRequired(_)
		| OperationReply::Observed {
			state: OperationState::DispatchedOutcomeUnknown,
			..
		} => ToolOutcome::WaitingForOperation(op.id),
		OperationReply::Observed {
			state: OperationState::FailedAfterSend | OperationState::Succeeded,
			output,
			..
		} => ToolOutcome::Returned(AgentResult::from_transport(output)),
		OperationReply::Observed {
			state,
			output,
			retry_after,
		} => done(json!({
			"operation_id":op.id,"state":state,"output":output,
			"retry_after_ms":retry_after.map(|d|d.as_millis())
		})),
	})
}
