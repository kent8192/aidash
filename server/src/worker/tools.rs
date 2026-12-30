//! The harness owns peer coordination and judgment. These adapters provide
//! the Workspace resources a call can actually read or publish.
use super::{binding, pod_tools, scratch};
use crate::Store;
use aidash_application::{
	Error, OutsideTx, Result,
	external_operations::{Action, OperationReply, send_external},
	plugins as app_plugins,
	ports::{WorkspaceRepository, blob_store::FencedBlobs},
	script_tools::{ScriptCall, ScriptCaller, ScriptOutcome},
};
use aidash_domain::{
	ArtifactVersionRef, BoardEntryKind, ForbiddenReason, PluginSource, RunKind,
	agent_plugin::check::Required,
	agent_result::AgentResult,
	consent::CallEffect,
	duties::Definition as DutyDefinition,
	external_operations::{OperationState, Payload},
	identity::Principal,
	ids::DutyId,
	message::NewMessage,
	provider::ToolSpec,
	task::Actor as DomainActor,
	tool::{ArgumentRefusal, BuiltinTool, Replay, ToolConfig},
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
			"boolean" => json!({"type":"boolean"}),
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
			"message_search",
			"Search Task messages by text or board_kind.",
			"query? board_kind? limit?:integer",
		),
		spec(
			"task_wait",
			"Wait for a Duty event.",
			"duty_id external_event_key",
		),
		spec("human_request", "Ask the Requester a question.", "question"),
		spec(
			"goal_propose",
			"Propose a Goal revision to the Requester with rationale.",
			"proposed_text reason",
		),
		spec(
			"connection_request",
			"Ask the Workspace Owner to configure an external Connection.",
			"name destinations:strings operations:strings reason",
		),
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
			"plugin_check",
			"Validate and trial-test a published Plugin tar/tar.gz Artifact in an isolated sandbox.",
			"artifact_id version:integer calls?:array",
		),
		spec(
			"duty_list",
			"List Workspace Duties and their current status.",
			"",
		),
		spec(
			"duty_create",
			"Draft a disabled Workspace Duty for a person to review and enable.",
			"definition:object",
		),
		spec(
			"duty_update",
			"Update a drafted or disabled Workspace Duty definition for review.",
			"duty_id definition:object",
		),
		spec(
			"file_save",
			"Write a private file from text or base64.",
			"path content? content_base64?",
		),
		spec(
			"apply_patch",
			"Replace exact text in a private Scratch file.",
			"path old_text new_text replace_all?:boolean",
		),
		spec(
			"file_search",
			"List Workspace Files and shared Task Artifacts.",
			"",
		),
		spec(
			"file_import",
			"Copy an immutable Workspace File (file_id + version) or Task Artifact (artifact_id + version) into a private Scratch path.",
			"path file_id? artifact_id? version:integer",
		),
		spec(
			"file_read",
			"Read a private path, or a file_id or artifact_id and version, with optional byte offset and max_bytes.",
			"path? file_id? artifact_id? version?:integer offset?:integer max_bytes?:integer",
		),
		spec(
			"shell",
			"Run a shell command inside this Run's isolated gVisor Sandbox Pod.",
			"command cwd? timeout_seconds?:integer",
		),
		spec(
			"code_interpreter",
			"Run Python 3 code inside this Run's isolated gVisor Sandbox Pod.",
			"code cwd? timeout_seconds?:integer",
		),
		spec(
			"artifact_publish",
			"Publish content, content_base64 or a private path as an immutable Artifact. Optional completed_range uses {unit, from, through}; optional files_manifest items require {path, sha256, size_bytes}.",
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
			BuiltinTool::parse(&spec.name).is_some_and(|tool| tool.available_to(RunKind::GoalJudge))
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

fn map_tool_error(error: Error, recovering: bool) -> Result<ToolOutcome> {
	let rejected = match error {
		Error::ToolRefused(reason) if !recovering => AgentResult::rejected(reason.as_ref()),
		Error::StaleCandidate { current, .. } if !recovering => {
			use aidash_domain::candidate::CandidateRefusal;
			AgentResult::rejected(&match current {
				Some(current) => CandidateRefusal::Stale { current },
				None => CandidateRefusal::NothingToReplace,
			})
		}
		Error::Json(error) => AgentResult::rejected(&ArgumentRefusal::NotDecoded {
			words: error.to_string(),
		}),
		Error::Domain(aidash_domain::Error::Invalid(words))
		| Error::Invalid(words)
		| Error::Unprocessable(words)
		| Error::Domain(aidash_domain::Error::Conflict(words))
		| Error::Conflict(words) => AgentResult::rejected(&ArgumentRefusal::NotDecoded { words }),
		Error::NotFound(_) => AgentResult::rejected(&aidash_domain::forbidden::not_found()),
		Error::ForbiddenBecause(
			reason @ (ForbiddenReason::AuthorityChanged | ForbiddenReason::AccountSuspended),
		) => return Err(Error::ForbiddenBecause(reason)),
		Error::ForbiddenBecause(reason) => AgentResult::rejected(&reason),
		other => return Err(other),
	};
	Ok(ToolOutcome::Returned(rejected))
}

pub(super) async fn execute(
	store: &Store,
	outside: &mut OutsideTx,
	invocation: Invocation,
	recovering: bool,
) -> Result<ToolOutcome> {
	match call(store, outside, invocation, recovering).await {
		Ok(outcome) => Ok(outcome),
		Err(error) => map_tool_error(error, recovering),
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
	let (current, allowed_for_role) = store
		.transact(outside, ws, move |state, now| {
			let run = state.admit(auth, now)?;
			let allowed_for_role = match (run.role_kind, judge) {
				(RunKind::GoalJudge, true) => BuiltinTool::parse(tool)
					.is_some_and(|builtin| builtin.available_to(RunKind::GoalJudge)),
				(RunKind::Participant, false) => true,
				_ => false,
			};
			Ok((run.clone(), allowed_for_role))
		})
		.await?;
	if !allowed_for_role
		|| binding::removed(store, outside, &current)
			.await?
			.contains(tool)
	{
		return Ok(ToolOutcome::Returned(AgentResult::rejected(
			&ArgumentRefusal::UnknownTool,
		)));
	}
	let data = match tool {
		"message_read" => {
			store
				.transact(outside, ws, |state, now| {
					if !judge {
						state.participant(auth, now)?;
					}
					let task = state.task(auth.task_id)?;
					Ok(if args["view"] == "board" {
						json!(task.board(now))
					} else {
						json!(task.messages)
					})
				})
				.await?
		}
		"message_search" => {
			let needle = args
				.get("query")
				.and_then(Value::as_str)
				.map(str::to_lowercase);
			let kind_filter = args
				.get("board_kind")
				.filter(|v| !v.is_null())
				.map(|v| serde_json::from_value::<BoardEntryKind>(v.clone()))
				.transpose()
				.map_err(|_| Error::Invalid("Invalid board_kind".into()))?;
			let limit = args
				.get("limit")
				.and_then(Value::as_u64)
				.unwrap_or(50)
				.clamp(1, 200) as usize;
			store
				.transact(outside, ws, move |state, now| {
					if !judge {
						state.participant(auth, now)?;
					}
					let task = state.task(auth.task_id)?;
					let matches: Vec<_> = task
						.messages
						.iter()
						.rev()
						.filter(|m| {
							kind_filter.is_none_or(|k| m.board_kind == Some(k))
								&& needle
									.as_deref()
									.is_none_or(|q| m.body.to_lowercase().contains(q))
						})
						.take(limit)
						.collect();
					Ok(json!({"messages": matches}))
				})
				.await?
		}
		"goal_propose" => {
			let proposed_text: String = field(&args, "proposed_text")?;
			let reason: String = field(&args, "reason")?;
			let body = format!("Goal revision proposal:\n{proposed_text}\n\nReason: {reason}");
			store
				.transact(outside, ws, move |state, now| {
					let posted = state.post_run(
						auth,
						NewMessage {
							id: uuid::Uuid::new_v4().into(),
							reply_to: None,
							board_kind: Some(BoardEntryKind::Question),
							body,
							artifact_refs: vec![],
						},
						now,
					)?;
					Ok(json!(posted))
				})
				.await?
		}
		"connection_request" => {
			let name: String = field(&args, "name")?;
			let destinations: Vec<String> = field(&args, "destinations")?;
			let operations: Vec<String> = field(&args, "operations")?;
			let reason: String = field(&args, "reason")?;
			let body = format!(
				"Connection request `{name}` for destinations {destinations:?} operations {operations:?}: {reason}"
			);
			store
				.transact(outside, ws, move |state, now| {
					let posted = state.post_run(
						auth,
						NewMessage {
							id: uuid::Uuid::new_v4().into(),
							reply_to: None,
							board_kind: Some(BoardEntryKind::Question),
							body,
							artifact_refs: vec![],
						},
						now,
					)?;
					Ok(json!(posted))
				})
				.await?
		}
		"duty_list" => {
			store
				.transact(outside, ws, |state, now| {
					state.participant(auth, now)?;
					Ok(json!(state.duties.duties.values().collect::<Vec<_>>()))
				})
				.await?
		}
		"duty_create" => {
			let definition: DutyDefinition = field(&args, "definition")?;
			store
				.transact(outside, ws, move |state, now| {
					let id = state.draft_duty(Principal::Run(auth), definition, now)?;
					Ok(json!(state.duties.duties.get(&id)))
				})
				.await?
		}
		"duty_update" => {
			let duty_id: DutyId = field(&args, "duty_id")?;
			let definition: DutyDefinition = field(&args, "definition")?;
			store
				.transact(outside, ws, move |state, now| {
					state.participant(auth, now)?;
					let duty = state
						.duties
						.duties
						.get_mut(&duty_id)
						.ok_or_else(|| Error::NotFound("Duty".into()))?;
					if duty.status != aidash_domain::duties::DutyStatus::Draft {
						return Err(Error::Conflict(
							"Only a drafted disabled Duty can be updated by a Run".into(),
						));
					}
					duty.definition = definition;
					duty.updated_at = now;
					Ok(json!(duty.clone()))
				})
				.await?
		}
		"plugin_check" => {
			let artifact_id = field(&args, "artifact_id")?;
			let version: i32 = field(&args, "version")?;
			let reference = ArtifactVersionRef {
				artifact_id,
				version,
			};
			if invocation
				.investigating
				.as_ref()
				.is_some_and(|c| !c.artifact_versions.contains(&reference))
			{
				return Err(denied());
			}
			let calls = match args.get("calls") {
				Some(v) if !v.is_null() => serde_json::from_value(v.clone())
					.map_err(|_| Error::Invalid("Invalid calls".into()))?,
				_ => Vec::new(),
			};
			let by = DomainActor::Run(&current, &auth);
			let plugin = app_plugins::pin(
				outside,
				store,
				ws,
				by,
				PluginSource::Artifact {
					artifact_id,
					version,
				},
			)
			.await?;
			let files =
				app_plugins::PluginRepository::pinned_files(store, outside, by, &plugin).await?;
			let loaded =
				aidash_domain::agent_plugin::load(&files).map_err(aidash_domain::Error::from)?;
			let required = Required::everything(&loaded, calls);
			let host = crate::registry::plugin_trial_host(store, &required)?;
			let report =
				app_plugins::test(outside, store, &host, ws, by, plugin.id, &required).await?;
			json!({
				"plugin_id": plugin.id,
				"digest": report.digest,
				"findings": report.findings,
				"problems": report.problems,
				"checked_at": report.checked_at,
			})
		}
		"file_search" => {
			store
				.transact(outside, ws, |state, now| {
					if !judge {
						state.participant(auth, now)?;
					}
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
						.filter(|a| {
							invocation
								.investigating
								.as_ref()
								.is_none_or(|c| c.artifact_versions.contains(&a.reference()))
						})
						.map(crate::tasks::public)
						.collect::<Vec<_>>();
					Ok(json!({"files":files,"artifacts":artifacts}))
				})
				.await?
		}
		"file_import" => {
			let dest_path: String = field(&args, "path")?;
			let bytes = if args.get("artifact_id").is_some() {
				let reference = ArtifactVersionRef {
					artifact_id: field(&args, "artifact_id")?,
					version: field(&args, "version")?,
				};
				if invocation
					.investigating
					.as_ref()
					.is_some_and(|c| !c.artifact_versions.contains(&reference))
				{
					return Err(denied());
				}
				crate::tasks::read(store, outside, auth, reference).await?
			} else if args.get("file_id").is_some() {
				let id = field(&args, "file_id")?;
				let version = field(&args, "version")?;
				let blob = store
					.transact(outside, ws, |s, n| {
						let requester = s.task(auth.task_id)?.task.requester_identity_id;
						Ok(if judge {
							s.file_version(requester, id, version)?.blob.clone()
						} else {
							s.run_file_version(auth, id, version, n)?.blob.clone()
						})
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
				bytes
			} else {
				return Err(Error::Invalid(
					"Provide file_id or artifact_id with version".into(),
				));
			};
			let size = bytes.len();
			let sha256 = format!("{:x}", Sha256::digest(&bytes));
			scratch::save(store, outside, auth, &dest_path, bytes).await?;
			json!({"path": dest_path, "bytes": size, "sha256": sha256})
		}
		"file_read" => {
			let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
			let max_bytes = args
				.get("max_bytes")
				.and_then(Value::as_u64)
				.unwrap_or(262_144)
				.clamp(1, 1_048_576) as usize;
			let bytes = if args.get("artifact_id").is_some() {
				let version = ArtifactVersionRef {
					artifact_id: field(&args, "artifact_id")?,
					version: field(&args, "version")?,
				};
				if invocation
					.investigating
					.as_ref()
					.is_some_and(|c| !c.artifact_versions.contains(&version))
				{
					return Err(denied());
				}
				crate::tasks::read(store, outside, auth, version).await?
			} else if args.get("file_id").is_some() {
				let id = field(&args, "file_id")?;
				let version = field(&args, "version")?;
				let blob = store
					.transact(outside, ws, |s, n| {
						let requester = s.task(auth.task_id)?.task.requester_identity_id;
						Ok(if judge {
							s.file_version(requester, id, version)?.blob.clone()
						} else {
							s.run_file_version(auth, id, version, n)?.blob.clone()
						})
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
						let requester = s.task(auth.task_id)?.task.requester_identity_id;
						let current_blob = if judge {
							&s.file_version(requester, id, version)?.blob
						} else {
							&s.run_file_version(auth, id, version, n)?.blob
						};
						if current_blob != &blob {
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
			let total_bytes = bytes.len();
			let start = offset.min(total_bytes);
			let raw_end = start.saturating_add(max_bytes).min(total_bytes);
			match std::str::from_utf8(&bytes) {
				Ok(full_text) => {
					let mut s = start;
					while s < total_bytes && !full_text.is_char_boundary(s) {
						s += 1;
					}
					let mut e = raw_end;
					while e > s && !full_text.is_char_boundary(e) {
						e -= 1;
					}
					let next_offset = (e < total_bytes).then_some(e);
					json!({
						"content": &full_text[s..e],
						"total_bytes": total_bytes,
						"offset": s,
						"next_offset": next_offset,
					})
				}
				Err(_) => {
					let next_offset = (raw_end < total_bytes).then_some(raw_end);
					json!({
						"content_base64": STANDARD.encode(&bytes[start..raw_end]),
						"total_bytes": total_bytes,
						"offset": start,
						"next_offset": next_offset,
					})
				}
			}
		}
		"apply_patch" => {
			let path: String = field(&args, "path")?;
			let old_text: String = field(&args, "old_text")?;
			let new_text: String = field(&args, "new_text")?;
			let replace_all = args
				.get("replace_all")
				.and_then(Value::as_bool)
				.unwrap_or(false);
			if old_text.is_empty() {
				return Err(Error::Invalid("old_text must not be empty".into()));
			}
			let current_bytes = scratch::read(store, outside, auth, &path).await?;
			let current_text = String::from_utf8(current_bytes)
				.map_err(|_| Error::Invalid("Target file is not UTF-8 text".into()))?;
			let count = current_text.matches(&old_text).count();
			if count == 0 {
				return Err(Error::Invalid("old_text not found in file".into()));
			}
			if count > 1 && !replace_all {
				return Err(Error::Invalid(
					"old_text matched multiple times; set replace_all=true or provide more context"
						.into(),
				));
			}
			let updated = if replace_all {
				current_text.replace(&old_text, &new_text)
			} else {
				current_text.replacen(&old_text, &new_text, 1)
			};
			let size = updated.len();
			scratch::save(store, outside, auth, &path, updated.into_bytes()).await?;
			json!({"path": path, "replacements": if replace_all { count } else { 1 }, "bytes": size})
		}
		"shell" => {
			let command: String = field(&args, "command")?;
			let cwd = args.get("cwd").and_then(Value::as_str).map(str::to_owned);
			let timeout_seconds = args
				.get("timeout_seconds")
				.and_then(Value::as_u64)
				.and_then(|v| u32::try_from(v).ok());
			pod_tools::execute_command(
				store,
				outside,
				pod_tools::PodExecution {
					auth,
					judge,
					operation_id: invocation.id,
					code: command,
					cwd,
					timeout_seconds,
					recovering,
				},
			)
			.await?
		}
		"code_interpreter" => {
			let code: String = field(&args, "code")?;
			let cwd = args.get("cwd").and_then(Value::as_str).map(str::to_owned);
			let timeout_seconds = args
				.get("timeout_seconds")
				.and_then(Value::as_u64)
				.and_then(|v| u32::try_from(v).ok());
			pod_tools::execute_python(
				store,
				outside,
				pod_tools::PodExecution {
					auth,
					judge,
					operation_id: invocation.id,
					code,
					cwd,
					timeout_seconds,
					recovering,
				},
			)
			.await?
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
		_ if !judge && tool.starts_with("mcp__") => {
			match pod_tools::call_plugin_mcp_tool(
				store,
				outside,
				&current,
				invocation.id,
				tool,
				args,
			)
			.await?
			{
				Some(answer) => answer,
				None => {
					return Ok(ToolOutcome::Returned(AgentResult::rejected(
						&ArgumentRefusal::UnknownTool,
					)));
				}
			}
		}
		_ => {
			return Ok(ToolOutcome::Returned(AgentResult::rejected(
				&ArgumentRefusal::UnknownTool,
			)));
		}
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

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::agent_result::AgentStatus;

	#[test]
	fn tool_conflicts_and_not_found_return_structured_rejections_while_revoked_authority_propagates()
	 {
		let ToolOutcome::Returned(conflict) =
			map_tool_error(Error::Conflict("current record version is 3".into()), false).unwrap()
		else {
			panic!("expected returned rejection for conflict");
		};
		assert_eq!(conflict.status(), AgentStatus::Rejected);

		let ToolOutcome::Returned(missing) =
			map_tool_error(Error::NotFound("artifact".into()), false).unwrap()
		else {
			panic!("expected returned rejection for not found");
		};
		assert_eq!(missing.status(), AgentStatus::Rejected);
		assert_eq!(missing.repeat_code().map(|c| c.as_str()), Some("not_found"));

		let ToolOutcome::Returned(bad_json) = map_tool_error(
			Error::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
			false,
		)
		.unwrap() else {
			panic!("expected returned rejection for malformed json");
		};
		assert_eq!(bad_json.status(), AgentStatus::Rejected);
		assert_eq!(
			bad_json.repeat_code().map(|c| c.as_str()),
			Some("arguments_not_decoded")
		);

		let revoked = map_tool_error(
			Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged),
			false,
		);
		assert!(matches!(
			revoked,
			Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
		));
	}
}
