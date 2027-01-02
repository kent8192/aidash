//! The harness owns peer coordination and judgment. These adapters provide
//! the Workspace resources a call can actually read or publish.
use super::{binding::plugin_package, pod_tools, scratch};
use crate::Store;
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::WorkspaceState,
	external_operations::{Action, OperationReply, send_external},
	plugins::check_artifact,
	ports::{WorkspaceRepository, blob_store::FencedBlobs},
	script_tools::{ScriptCall, ScriptCaller, ScriptOutcome},
};
use aidash_domain::{
	ArtifactVersionRef, BoardEntryKind, CompletionCandidate, ForbiddenReason, RunAuthority,
	RunKind, agent_code,
	agent_result::{AgentResult, Explanation, Quote, QuoteAuthor, SameCall},
	capabilities::operations::FileScope,
	consent::CallEffect,
	duties::Definition as DutyDefinition,
	external_operations::{OperationState, Payload},
	identity::Principal,
	ids::DutyId,
	media::{FileSelection, MediaReference, ModelMedia, ScratchImageSelection},
	message::NewMessage,
	provider::{ContentPart, EncodedImageBuilder, ToolSpec},
	statement,
	tool::{ArgumentRefusal, BuiltinTool, Replay, ToolConfig},
};
use aidash_harness::{Invocation, ToolMedia, ToolOutcome};
use aidash_integrations::{media, tools::ToolClients};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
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
			"body board_kind? reply_to_id? artifact_refs?:array recipient_run_ids?:strings priority? reason?",
		),
		spec(
			"message_read",
			"Read Task messages, or view=board to see current Claims.",
			"view? message_ids?:strings notice_ids?:strings unread_notices?:boolean after_task_seq?:integer limit?:integer",
		),
		spec(
			"participant_list",
			"List current Participants, their Run IDs, work and waits.",
			"",
		),
		spec(
			"recovery_details",
			"Inspect the Run's environment and recovery details: base image, Pod replacement state, latest checkpoint, excluded directories, and OS package history.",
			"",
		),
		spec(
			"peer_wait",
			"Release this Slot until a peer condition matches or the timeout expires.",
			"any_of:array timeout_seconds?:integer",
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
			"Propose a Goal revision. For unrelated work with no authorized Duty, supply independent_title to propose a separate Task in the Requester Inbox. For a subscribed observation.* Duty use observation_topic and case_key instead, with the new observation in proposed_text.",
			"proposed_text reason independent_title? observation_topic? case_key?",
		),
		spec(
			"connection_request",
			"Ask an Administrator of the Tenant to configure an external Connection.",
			"name destinations:strings operations:strings reason",
		),
		spec("retire", "Leave this Task.", ""),
		spec(
			"agent_discover",
			"List the Agents and specialists you can invite, with their versions, names, models, engines and uses. Or set skill to list, discover-work, or a Registry key to read instructions. Use case_key to find related work.",
			"skill? case_key?",
		),
		spec(
			"specialist_create",
			"Define a Task specialist. Use agent_id and agent_version inside agent. Without an engine it works on yours.",
			"agent:object name instructions engine?:object uses:object",
		),
		spec(
			"help_request",
			"Invite another peer by agent_id and agent_version.",
			"agent:object need",
		),
		spec(
			"work_claim",
			"Claim exclusive work over one resource and input version. Optional case_key links this claim and operations using it to a case.",
			"resource_kind resource_key input_version case_key?",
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
			"Draft a disabled Workspace Duty for review. Supply definition.roster with agent (agent_id and agent_version), count (positive for starters, zero for helpers) and optional auto_update (default false). Include at least one starter.",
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
			"Read a private path, or a file_id or artifact_id and version, with optional byte offset and max_bytes. Set as=\"image\" to visually inspect a PNG, JPEG, or WebP image (up to 5 MiB) without offset/max_bytes.",
			"path? file_id? artifact_id? version?:integer offset?:integer max_bytes?:integer as?",
		),
		spec(
			"shell",
			"Run a shell command inside this Run's isolated gVisor Sandbox Pod. In description say in one short line why you run it. People read it beside the command.",
			"command description? cwd? timeout_seconds?:integer",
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

/// `data` holds a part of a File or an Artifact.
fn read(data: Value) -> ToolOutcome {
	let end = data["next_offset"]
		.as_u64()
		.or(data["total_bytes"].as_u64());
	let source_bytes = end
		.unwrap_or_default()
		.saturating_sub(data["offset"].as_u64().unwrap_or_default());
	ToolOutcome::Read {
		result: AgentResult::Done { data },
		source_bytes,
	}
}

/// How much one call reads: what it gets unless it asks, and the most it can ask for.
const READ_BYTES: (u64, u64) = (256 * 1024, 1024 * 1024);
const IMPORT_BYTES: (u64, u64) = (4 * 1024 * 1024, 4 * 1024 * 1024);

/// The part that `args` ask for. Text is never cut within a character.
fn page(bytes: &[u8], args: &Value, (default, limit): (u64, u64)) -> Value {
	let total = bytes.len();
	let offset = args["offset"].as_u64().unwrap_or(0);
	let start = usize::try_from(offset).unwrap_or(total).min(total);
	let asked = args["max_bytes"]
		.as_u64()
		.unwrap_or(default)
		.clamp(4, limit);
	let end = start.saturating_add(asked as usize).min(total);
	let mut data = json!({"total_bytes": total});
	let (start, end) = match std::str::from_utf8(bytes) {
		Ok(text) => {
			let (start, end) = (
				text.ceil_char_boundary(start),
				text.floor_char_boundary(end),
			);
			data["content"] = json!(&text[start..end]);
			(start, end)
		}
		Err(_) => {
			data["content_base64"] = json!(STANDARD.encode(&bytes[start..end]));
			(start, end)
		}
	};
	data["offset"] = json!(start);
	data["next_offset"] = json!((end < total).then_some(end));
	data
}

/// Refuse a judge everything that is no part of the work it judges.
fn investigate(
	investigating: Option<&CompletionCandidate>,
	reference: &ArtifactVersionRef,
) -> Result<()> {
	if investigating.is_some_and(|c| !c.artifact_versions.contains(reference)) {
		return Err(denied());
	}
	Ok(())
}

/// The Files of the Workspace and the Artifacts of the Task that this Run can read.
pub(crate) fn shared_files(
	state: &WorkspaceState,
	auth: RunAuthority,
	investigating: Option<&CompletionCandidate>,
	now: DateTime<Utc>,
) -> Result<Value> {
	state.admit(auth, now)?;
	let task = state.task(auth.task_id)?;
	let files: Vec<_> = state
		.files
		.versions
		.values()
		.filter(|v| v.file.deleted_at.is_none())
		.map(|v| &v.file)
		.collect();
	let artifacts: Vec<_> = task
		.artifacts
		.iter()
		.filter(|a| {
			!task.withdrawn.contains(&a.reference())
				&& investigate(investigating, &a.reference()).is_ok()
		})
		.map(crate::tasks::public)
		.collect();
	Ok(json!({"files": files, "artifacts": artifacts}))
}

struct Shared {
	name: String,
	bytes: Vec<u8>,
	scope: FileScope,
	file_id: uuid::Uuid,
	version: i32,
}

/// The whole File or Artifact that `args` name, if they name one.
async fn shared_bytes(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	investigating: Option<&CompletionCandidate>,
	args: &Value,
) -> Result<Option<Shared>> {
	let is_given = |key: &str| args.get(key).is_some_and(|value| !value.is_null());
	let ws = auth.workspace_id;
	if is_given("artifact_id") {
		let reference = ArtifactVersionRef {
			artifact_id: field(args, "artifact_id")?,
			version: field(args, "version")?,
		};
		investigate(investigating, &reference)?;
		let bytes = crate::tasks::read(store, outside, auth, reference).await?;
		let name = store
			.read_task(outside, ws, auth.task_id, move |state, _| {
				let artifacts = &state.task(auth.task_id)?.artifacts;
				let found = artifacts.iter().find(|a| a.reference() == reference);
				Ok(found.map(|a| a.name.clone()).unwrap_or_default())
			})
			.await?;
		return Ok(Some(Shared {
			name,
			bytes,
			scope: FileScope::Artifacts,
			file_id: reference.artifact_id.get(),
			version: reference.version,
		}));
	}
	if !is_given("file_id") {
		return Ok(None);
	}
	let id = field(args, "file_id")?;
	let version = field(args, "version")?;
	let judge = investigating.is_some();
	let find = move |state: &WorkspaceState, now| {
		let version = if judge {
			let requester = state.task(auth.task_id)?.task.requester_identity_id;
			state.file_version(requester, id, version)?
		} else {
			state.run_file_version(auth, id, version, now)?
		};
		let path = &version.file.path;
		let name = path.rsplit('/').next().unwrap_or(path);
		Ok((name.to_owned(), version.blob.clone()))
	};
	let (name, blob) = store
		.read_workspace(outside, ws, move |state, now| find(state, now))
		.await?;
	let mut bytes = Vec::new();
	if store
		.blobs
		.read_generation(outside, ws, blob.digest, blob.generation, None, &mut bytes)
		.await?
		!= Some(blob.size)
		|| *blob.digest.as_bytes() != <[u8; 32]>::from(Sha256::digest(&bytes))
	{
		return Err(Error::Conflict("File integrity check failed".into()));
	}
	// The right to it may have ended during the read.
	let (_, current) = store
		.read_workspace(outside, ws, move |state, now| find(state, now))
		.await?;
	if current != blob {
		return Err(denied());
	}
	Ok(Some(Shared {
		name,
		bytes,
		scope: FileScope::WorkspaceFiles,
		file_id: id.into(),
		version,
	}))
}

fn encode_visual_image(
	bytes: &[u8],
) -> Result<(&'static str, media::Measurements, ContentPart, String)> {
	let (media_type, measurements) =
		media::validate_visual_image(bytes).map_err(|refusal| match refusal {
			media::Refusal::TooLarge => Error::Invalid(format!(
				"Image exceeds the {} byte or pixel limit for visual inspection",
				media::MAX_VISUAL_IMAGE_BYTES
			)),
			media::Refusal::Undecodable => {
				Error::Invalid("File is not a valid PNG, JPEG, or WebP image".into())
			}
		})?;
	let mut builder = EncodedImageBuilder::new(media_type).map_err(Error::Domain)?;
	builder.push(bytes).map_err(Error::Domain)?;
	let part = builder.finish().map_err(Error::Domain)?;
	let sha256 = match &part {
		ContentPart::EncodedImage { sha256, .. } => sha256.clone(),
		_ => unreachable!("EncodedImageBuilder always returns EncodedImage"),
	};
	Ok((media_type, measurements, part, sha256))
}

/// Re-resolve an anchored media reference across a lease handoff (ADR 0295 AC8).
pub(super) async fn resolve_media(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	reference: &MediaReference,
) -> Result<Option<ContentPart>> {
	let (bytes, expected_digest) = match &reference.selection {
		ModelMedia::ScratchImage(ScratchImageSelection {
			scratch_path,
			expected_digest,
		}) => match scratch::read(store, outside, auth, scratch_path).await {
			Ok(bytes) => (bytes, expected_digest.as_str()),
			Err(Error::NotFound(_)) => return Ok(None),
			Err(error) => return Err(error),
		},
		ModelMedia::File(FileSelection {
			scope,
			file_id,
			version,
			expected_digest,
			..
		}) => {
			let args = match scope {
				FileScope::Artifacts => json!({"artifact_id": file_id, "version": version}),
				FileScope::WorkspaceFiles => json!({"file_id": file_id, "version": version}),
				_ => return Ok(None),
			};
			match shared_bytes(store, outside, auth, None, &args).await {
				Ok(Some(shared)) => (shared.bytes, expected_digest.as_str()),
				Ok(None) | Err(Error::NotFound(_)) => return Ok(None),
				Err(error) => return Err(error),
			}
		}
		ModelMedia::PageImage(_) => return Ok(None),
	};
	let Ok((_, _, part, sha256)) = encode_visual_image(&bytes) else {
		return Ok(None);
	};
	if sha256 != expected_digest {
		return Ok(None);
	}
	Ok(Some(part))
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
	let is_offered = store
		.read_task(outside, ws, auth.task_id, move |state, now| {
			let run = state.admit(auth, now)?;
			let allowed_for_role = match (run.role_kind, judge) {
				(RunKind::GoalJudge, true) => BuiltinTool::parse(tool)
					.is_some_and(|builtin| builtin.available_to(RunKind::GoalJudge)),
				(RunKind::Participant, false) => true,
				_ => false,
			};
			let is_offered =
				allowed_for_role && !state.definition(run)?.removed_default_tools.contains(tool);
			Ok(is_offered)
		})
		.await?;
	if !is_offered {
		return Ok(ToolOutcome::Returned(AgentResult::rejected(
			&ArgumentRefusal::UnknownTool,
		)));
	}
	let data = match tool {
		"message_read" => {
			store
				.read_task(outside, ws, auth.task_id, |state, now| {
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
				.read_task(outside, ws, auth.task_id, move |state, now| {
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
		"goal_propose" if args.get("observation_topic").is_some() => {
			store
				.transact(outside, ws, move |state, now| {
					state.observe(
						auth,
						&field::<String>(&args, "observation_topic")?,
						&field::<String>(&args, "case_key")?,
						&field::<String>(&args, "proposed_text")?,
						now,
					)
				})
				.await?
		}
		"goal_propose" if args.get("independent_title").is_some() => {
			store
				.transact_task(outside, ws, auth.task_id, move |state, now| {
					let id = state.propose_task(
						auth,
						field(&args, "independent_title")?,
						field(&args, "proposed_text")?,
						field(&args, "reason")?,
						now,
					)?;
					Ok(json!({"pending":id}))
				})
				.await?
		}
		"goal_propose" => {
			let proposed_text: String = field(&args, "proposed_text")?;
			let reason: String = field(&args, "reason")?;
			let body = format!("Goal revision proposal:\n{proposed_text}\n\nReason: {reason}");
			store
				.transact_task(outside, ws, auth.task_id, move |state, now| {
					let posted = state.post_run(
						auth,
						NewMessage {
							recipient_run_ids: vec![],
							priority: Default::default(),
							reason: None,
							task_seq: 0,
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
				.transact_task(outside, ws, auth.task_id, move |state, now| {
					let posted = state.post_run(
						auth,
						NewMessage {
							recipient_run_ids: vec![],
							priority: Default::default(),
							reason: None,
							task_seq: 0,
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
				.read_workspace(outside, ws, |state, now| {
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
					Ok(json!(state.revise_duty(auth, duty_id, definition, now)?))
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
			investigate(invocation.investigating.as_ref(), &reference)?;
			let calls = match args.get("calls") {
				Some(v) if !v.is_null() => serde_json::from_value(v.clone())
					.map_err(|_| Error::Invalid("Invalid calls".into()))?,
				_ => Vec::new(),
			};
			let host = crate::registry::plugin_trial_host(store)?;
			let report = check_artifact(outside, store, &host, auth, reference, calls).await?;
			json!({
				"digest": report.digest,
				"findings": report.findings,
				"problems": report.problems,
				"checked_at": report.checked_at,
			})
		}
		"file_search" => {
			store
				.read_workspace(outside, ws, |state, now| {
					if !judge {
						state.participant(auth, now)?;
					}
					shared_files(state, auth, invocation.investigating.as_ref(), now)
				})
				.await?
		}
		"file_import" => {
			let shared = shared_bytes(
				store,
				outside,
				auth,
				invocation.investigating.as_ref(),
				&args,
			)
			.await?
			.ok_or_else(|| Error::Invalid("Provide file_id or artifact_id with version".into()))?;
			let sha256 = format!("{:x}", Sha256::digest(&shared.bytes));
			if args.get("path").is_none_or(Value::is_null) {
				// An External Agent keeps the copy in its own Pod.
				let mut data = page(&shared.bytes, &args, IMPORT_BYTES);
				data["name"] = json!(shared.name);
				data["sha256"] = json!(sha256);
				return Ok(read(data));
			}
			let path: String = field(&args, "path")?;
			let size = shared.bytes.len();
			scratch::save(store, outside, auth, &path, shared.bytes).await?;
			json!({"path": path, "bytes": size, "sha256": sha256})
		}
		"file_read" => {
			let mode = match args.get("as") {
				None | Some(Value::Null) => "text",
				Some(Value::String(mode)) if matches!(mode.as_str(), "text" | "image") => {
					mode.as_str()
				}
				_ => {
					return Err(Error::Invalid(
						"Invalid as mode; expected \"text\" or \"image\"".into(),
					));
				}
			};
			let shared = shared_bytes(
				store,
				outside,
				auth,
				invocation.investigating.as_ref(),
				&args,
			)
			.await?;
			if mode == "image" {
				let has_range = args.get("offset").is_some_and(|v| !v.is_null())
					|| args.get("max_bytes").is_some_and(|v| !v.is_null());
				if has_range {
					return Err(Error::Invalid(
						"offset and max_bytes cannot be used with as=\"image\"".into(),
					));
				}
				if let Some(shared) = shared {
					let (media_type, measurements, part, sha256) =
						encode_visual_image(&shared.bytes)?;
					let size = shared.bytes.len() as u64;
					let reference = MediaReference {
						selection: ModelMedia::File(FileSelection {
							scope: shared.scope,
							file_id: shared.file_id,
							version: shared.version,
							expected_digest: sha256.clone(),
							wav: false,
						}),
						name: shared.name.clone(),
						audio: false,
						unavailable: false,
						format: Some(media_type.to_owned()),
					};
					let data = json!({
						"name": shared.name,
						"as": "image",
						"media_type": media_type,
						"bytes": size,
						"width": measurements.width,
						"height": measurements.height,
						"sha256": sha256,
					});
					return Ok(ToolOutcome::Image {
						result: AgentResult::Done { data },
						source_bytes: Some(size),
						media: Box::new(ToolMedia { reference, part }),
					});
				}
				let path: String = field(&args, "path")?;
				let bytes = scratch::read(store, outside, auth, &path).await?;
				let (media_type, measurements, part, sha256) = encode_visual_image(&bytes)?;
				let size = bytes.len() as u64;
				let reference = MediaReference {
					selection: ModelMedia::ScratchImage(ScratchImageSelection {
						scratch_path: path.clone(),
						expected_digest: sha256.clone(),
					}),
					name: path.clone(),
					audio: false,
					unavailable: false,
					format: Some(media_type.to_owned()),
				};
				let data = json!({
					"path": path,
					"as": "image",
					"media_type": media_type,
					"bytes": size,
					"width": measurements.width,
					"height": measurements.height,
					"sha256": sha256,
				});
				return Ok(ToolOutcome::Image {
					result: AgentResult::Done { data },
					source_bytes: None,
					media: Box::new(ToolMedia { reference, part }),
				});
			}
			if let Some(shared) = shared {
				let mut data = page(&shared.bytes, &args, READ_BYTES);
				data["name"] = json!(shared.name);
				return Ok(read(data));
			}
			let path: String = field(&args, "path")?;
			let bytes = scratch::read(store, outside, auth, &path).await?;
			page(&bytes, &args, READ_BYTES)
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
			let ended = pod_tools::execute_command(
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
					started_in: invocation.started_in,
				},
			)
			.await?;
			return Ok(ToolOutcome::Returned(ended));
		}
		"code_interpreter" => {
			let code: String = field(&args, "code")?;
			let cwd = args.get("cwd").and_then(Value::as_str).map(str::to_owned);
			let timeout_seconds = args
				.get("timeout_seconds")
				.and_then(Value::as_u64)
				.and_then(|v| u32::try_from(v).ok());
			let ended = pod_tools::execute_python(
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
					started_in: invocation.started_in,
				},
			)
			.await?;
			return Ok(ToolOutcome::Returned(ended));
		}
		"file_save" | "artifact_publish" => {
			let object = args
				.as_object_mut()
				.ok_or_else(|| Error::Invalid("Expected file input".into()))?;
			let path = object
				.remove("path")
				.and_then(|v| v.as_str().map(str::to_owned));
			let inline = (object.remove("content"), object.remove("content_base64"));
			if tool == "artifact_publish" {
				args["invocation_id"] = json!(invocation.id);
			}
			let bytes = match inline {
				(Some(Value::String(text)), None) => text.into_bytes(),
				(None, Some(Value::String(encoded))) => STANDARD
					.decode(encoded)
					.map_err(|_| Error::Invalid("Invalid base64".into()))?,
				(None, None) if tool == "artifact_publish" => {
					if recovering
						&& let Some(published) =
							store.published_before(outside, auth, args.clone()).await?
					{
						return Ok(done(crate::tasks::public(&published)));
					}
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
				.read_task(outside, ws, auth.task_id, |state, now| {
					let run = state.reader(auth, now)?;
					let uses = state.definition(run)?.agent.uses;
					if !uses.plugins.contains(&id.to_string()) {
						return Err(denied());
					}
					Ok(())
				})
				.await?;
			let (plugin, _) = plugin_package(store, outside, auth, id).await?;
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
			let outcome =
				aidash_application::script_tools::invoke(outside, store, store, &script).await?;
			return Ok(ToolOutcome::Returned(script_result(outcome)));
		}
		"connection_call" => return external(store, outside, auth, args, recovering).await,
		_ if !judge && tool.starts_with("mcp__") => {
			match pod_tools::call_plugin_mcp_tool(store, outside, auth, invocation.id, tool, args)
				.await?
			{
				Some(answer) => return Ok(ToolOutcome::Returned(answer)),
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

fn script_result(outcome: ScriptOutcome) -> AgentResult {
	let quoted = |reason: String| Quote::new(QuoteAuthor::Unrecorded, reason);
	match outcome {
		ScriptOutcome::Ended(receipt) if receipt.ok => AgentResult::Done {
			data: json!(receipt),
		},
		ScriptOutcome::Ended(receipt) => AgentResult::failed(
			&Explanation::new(
				agent_code!("script_failed"),
				statement!("The script ended without a successful result."),
				SameCall::Unknown,
			)
			.quoting(quoted(json!(receipt).to_string())),
			true,
		),
		ScriptOutcome::Refused(reason) => AgentResult::failed(
			&Explanation::new(
				agent_code!("script_refused"),
				statement!("The Runner refused the script before it ran."),
				SameCall::Unknown,
			)
			.quoting(quoted(reason)),
			false,
		),
		ScriptOutcome::Unknown(reason) => AgentResult::uncertain(
			&Explanation::new(
				agent_code!("script_outcome_unknown"),
				statement!("The script may still be running."),
				SameCall::Unknown,
			)
			.quoting(quoted(reason)),
		),
	}
}

async fn external(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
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
	let (tenant, op, dispatch) = store
		.transact(outside, auth.workspace_id, move |state, now| {
			let run = state.participant(auth, now)?;
			if !state.definition(run)?.agent.uses.connections.contains(&id) {
				return Err(denied());
			}
			let claim = action.claim;
			let op = state.reserve_external(auth, action, now)?;
			// Only a new call may take a proven-unsent operation. The committed
			// dispatch below checks the current consent and authority again.
			let dispatch = match op.state {
				OperationState::DefinitelyNotSent if !recovering && !op.is_stopped() => {
					state.take_dispatch(auth, op.id, claim, now)?;
					true
				}
				OperationState::Reserved => op.dispatcher_run_id == auth.run_id,
				_ => false,
			};
			Ok((state.tenant.id, op, dispatch))
		})
		.await?;
	if !dispatch {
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
		tenant,
		auth,
		op.call(),
		configuration,
		super::origins()?,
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
mod call_tests;
#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::agent_result::AgentStatus;

	#[test]
	fn script_refusal_and_lost_receipt_tell_the_agent_different_outcomes() {
		let refused = script_result(ScriptOutcome::Refused("not admitted".into()));
		assert_eq!(refused.status(), AgentStatus::Failed);
		assert_eq!(refused.explanation().unwrap().may_have_run(), Some(false));
		let unknown = script_result(ScriptOutcome::Unknown("lost".into()));
		assert_eq!(unknown.status(), AgentStatus::Uncertain);
	}

	#[test]
	fn pages_join_up_to_the_whole_file_and_never_split_a_character() {
		for bytes in ["aéあ🦀z".repeat(5).into_bytes(), vec![0xff; 21]] {
			let mut whole = Vec::new();
			let mut args = json!({"max_bytes": 4});
			loop {
				let part = page(&bytes, &args, READ_BYTES);
				match part["content"].as_str() {
					Some(text) => whole.extend_from_slice(text.as_bytes()),
					None => whole.extend(
						STANDARD
							.decode(part["content_base64"].as_str().unwrap())
							.unwrap(),
					),
				}
				let ToolOutcome::Read { source_bytes, .. } = read(part.clone()) else {
					panic!("a page is a read");
				};
				assert!((1..=4).contains(&source_bytes));
				let Some(next) = part["next_offset"].as_u64() else {
					break;
				};
				args["offset"] = json!(next);
			}
			assert_eq!(whole, bytes);
		}
		assert_eq!(
			page(b"short", &json!({"offset": 99}), READ_BYTES)["content"],
			""
		);
	}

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

	/// Regression: a Run that only read something waited for every other Run that saved its step.
	#[tokio::test]
	async fn reading_tools_wait_for_nobody_who_writes_in_the_workspace() {
		use crate::{
			database::test_root,
			testing::{hire, rival, workspace},
		};
		use aidash_application::{
			ports::blob_store::StorageGeneration,
			workspace_files::{Blob, NewUpload},
		};
		use aidash_domain::{
			provider::ToolCall,
			task::{GoalText, NewTask, TaskLimits},
		};
		use uuid::Uuid;

		let (_database, store, ws, person) = workspace().await;
		let (auth, file, artifact) = test_root(async |outside| {
			let agent = hire(&store, outside, ws, "reader", "Read the report.").await;
			let generation = StorageGeneration::new(2).unwrap();
			let staged = store
				.blobs
				.stage_stream(outside, ws, Box::pin(&b"abc"[..]))
				.await
				.unwrap();
			let blob = Blob {
				digest: staged.digest(),
				generation,
				size: 3,
			};
			store
				.blobs
				.publish_staged(outside, staged, generation)
				.await
				.unwrap();
			let (auth, file) = store
				.transact(outside, ws, |state, now| {
					let new = NewUpload {
						file_name: "book.md".into(),
						media_type: "text/markdown".into(),
						total_bytes: 3,
						expires_at: now + chrono::Duration::hours(1),
					};
					let upload = state.create_upload(person, new, now)?;
					let row = state.files.uploads.get_mut(&upload).unwrap();
					row.parts = vec![blob.clone()];
					row.received_bytes = 3;
					row.completed = Some((blob, now));
					let file = state.publish_file(person, upload, "book.md", None, now)?;
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Read the book".into(),
						goal: GoalText::parse("Read the book.")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					let lease = chrono::Duration::minutes(5);
					Ok((state.acquire(task, run, "worker", lease, now)?, file))
				})
				.await
				.unwrap();
			let data = json!({
				"invocation_id": Uuid::new_v4(), "name": "notes.md", "media_type": "text/markdown",
			});
			let artifact = crate::tasks::publish(&store, outside, auth, data, b"abc".to_vec())
				.await
				.unwrap();
			(auth, file, artifact)
		})
		.await;
		let rival = rival(&store, ws).await;

		test_root(async |outside| {
			for (name, arguments) in [
				(
					"file_read",
					json!({"file_id": file.id, "version": file.version}),
				),
				(
					"file_read",
					json!({"artifact_id": artifact.id, "version": artifact.version}),
				),
				("file_search", json!({})),
				("message_read", json!({})),
				("message_search", json!({})),
				("duty_list", json!({})),
			] {
				let invocation = Invocation {
					id: Uuid::new_v4(),
					authority: auth,
					call: ToolCall {
						id: "call".into(),
						name: name.into(),
						arguments: arguments.clone(),
					},
					investigating: None,
					started_in: Some(auth.generation),
				};
				let limit = std::time::Duration::from_secs(20);
				let outcome =
					tokio::time::timeout(limit, execute(&store, outside, invocation, false))
						.await
						.unwrap_or_else(|_| panic!("{name} {arguments} waited for the lock"))
						.unwrap();
				let (ToolOutcome::Returned(result)
				| ToolOutcome::Read { result, .. }
				| ToolOutcome::Image { result, .. }) = outcome
				else {
					panic!("{name} does not wait");
				};
				assert_eq!(result.status(), AgentStatus::Done, "{name}");
			}
		})
		.await;
		rival.rollback().await.unwrap();
	}

	/// Regression: the version was saved, the Worker lost its lease, and the recovered call was
	/// refused because its private file could not be read any more.
	#[tokio::test]
	async fn a_recovered_publication_does_not_read_its_private_file_again() {
		use crate::{
			database::test_root,
			testing::{hire, workspace},
		};
		use aidash_domain::{
			provider::ToolCall,
			task::{GoalText, NewTask, TaskLimits},
		};
		use uuid::Uuid;

		let (_database, store, ws, person) = workspace().await;
		test_root(async |outside| {
			let agent = hire(&store, outside, ws, "reader", "Read the report.").await;
			let auth = store
				.transact(outside, ws, |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Route the skills".into(),
						goal: GoalText::parse("Route the skills.")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
				})
				.await
				.unwrap();
			let id = Uuid::new_v4();
			let mut data = json!({"name": "routed-skills.json", "media_type": "application/json"});
			let mut arguments = data.clone();
			arguments["path"] = json!("gone.json");
			data["invocation_id"] = json!(id);
			let version = crate::tasks::publish(&store, outside, auth, data, b"[]".to_vec())
				.await
				.unwrap();

			let invocation = Invocation {
				id,
				authority: auth,
				call: ToolCall {
					id: "call".into(),
					name: "artifact_publish".into(),
					arguments,
				},
				investigating: None,
				started_in: Some(auth.generation),
			};
			let outcome = execute(&store, outside, invocation, true).await.unwrap();
			let ToolOutcome::Returned(AgentResult::Done { data }) = outcome else {
				panic!("the publication is done");
			};
			assert_eq!(data, crate::tasks::public(&version));
		})
		.await;
	}

	/// Regression: a Goal judge has these tools, and each of them refused it as no participant.
	#[tokio::test]
	async fn a_goal_judge_checks_the_plugin_it_judges_and_changes_nothing() {
		use crate::{
			database::test_root,
			http::{Actor, Request},
			registry::tests::{participant, publish, publish_as, skill_package},
			testing::{in_tenant, rival, workspace},
		};
		use aidash_application::{
			collections::{CollectionCreateInput, CollectionRepository, RecordQueryInput},
			plugins::{DataKey, PluginRepository, pin, save_and_enable},
			script_tools::ScriptRepository,
		};
		use aidash_domain::{
			PluginSource,
			candidate::Submission,
			ids::GoalRevision,
			provider::ToolCall,
			task::{run::RunRefusal, specialist::WorkingSet},
			tool::ReceiptRefusal,
		};
		use uuid::Uuid;

		fn is_no_participant<T>(result: &Result<T>) -> bool {
			let why = ReceiptRefusal::Work(RunRefusal::NotAParticipant.into());
			matches!(result, Err(Error::ToolRefused(refusal)) if **refusal == why)
		}

		let (_database, store, ws, person) = workspace().await;
		let (author, judge, candidate, submitted, unnamed, plugin) = test_root(async |outside| {
			let unnamed = publish(&store, outside, ws, person, &skill_package()).await;
			let access = store
				.transact(outside, ws, |state, _| state.access(person))
				.await
				.unwrap();
			let registrar = in_tenant(&store, outside, ws, |state, _| state.access(person)).await;
			let source = PluginSource::Artifact {
				artifact_id: unnamed.id,
				version: unnamed.version,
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
			let author = participant(&store, outside, ws, person, "beta", uses).await;
			let submitted = publish_as(&store, outside, author, &skill_package()).await;
			let version = submitted.reference();
			let (judge, candidate) = store
				.transact(outside, ws, move |state, now| {
					let new = Submission {
						id: Uuid::new_v4().into(),
						goal_revision: GoalRevision::FIRST,
						answer_text: "The package".into(),
						artifact_versions: vec![version],
						replaces: None,
					};
					state.submit(author, new, now)?;
					let task = state.task(author.task_id)?;
					let candidate = task.candidates[0].clone();
					let run = task.judgments[0].judge_run_id;
					let lease = chrono::Duration::minutes(5);
					Ok((
						state.acquire(author.task_id, run, "judge", lease, now)?,
						candidate,
					))
				})
				.await
				.unwrap();
			(author, judge, candidate, submitted, unnamed, plugin)
		})
		.await;

		// They only read, so they wait for nobody who writes.
		let rival = rival(&store, ws).await;
		test_root(async |outside| {
			let check = |artifact: &aidash_domain::Artifact| {
				(
					"plugin_check",
					json!({"artifact_id": artifact.id, "version": artifact.version}),
				)
			};
			let skill = json!({
				"plugin_id": plugin.id, "directory": "probe", "path": "SKILL.md",
			});
			for (authority, investigating, (name, arguments), status) in [
				(author, None, check(&submitted), AgentStatus::Done),
				(
					author,
					None,
					("skill_asset_read", skill.clone()),
					AgentStatus::Done,
				),
				(
					judge,
					Some(candidate.clone()),
					check(&submitted),
					AgentStatus::Done,
				),
				(
					judge,
					Some(candidate.clone()),
					check(&unnamed),
					AgentStatus::Rejected,
				),
				(
					judge,
					Some(candidate.clone()),
					("skill_asset_read", skill),
					AgentStatus::Done,
				),
			] {
				let invocation = Invocation {
					id: Uuid::new_v4(),
					authority,
					call: ToolCall {
						id: "call".into(),
						name: name.into(),
						arguments,
					},
					investigating,
					started_in: Some(authority.generation),
				};
				let limit = std::time::Duration::from_secs(20);
				let outcome =
					tokio::time::timeout(limit, execute(&store, outside, invocation, false))
						.await
						.unwrap_or_else(|_| panic!("{name} waited for the lock"))
						.unwrap();
				let ToolOutcome::Returned(result) = outcome else {
					panic!("{name} does not wait");
				};
				assert_eq!(result.status(), status, "{name}: {result:?}");
			}
		})
		.await;
		rival.rollback().await.unwrap();

		test_root(async |outside| {
			let (by, of_author) = (Principal::Run(judge), Principal::Run(author));
			let missing = store
				.artifact(outside, ws, by, unnamed.reference())
				.await
				.map(drop);
			assert!(matches!(missing, Err(Error::NotFound(_))), "{missing:?}");

			let collection = |name: &str| {
				CollectionCreateInput {
					name: name.into(),
					retention_days: None,
				}
				.prepare(ws)
				.unwrap()
			};
			store
				.create(outside, of_author, &collection("samples"))
				.await
				.unwrap();
			let query: RecordQueryInput =
				serde_json::from_value(json!({"collection": "samples"})).unwrap();
			assert_eq!(
				store.query(outside, ws, by, &query).await.unwrap(),
				json!([])
			);
			let refused = store.create(outside, by, &collection("verdicts")).await;
			assert!(is_no_participant(&refused), "{refused:?}");
			let key = DataKey {
				workspace_id: ws,
				agent_id: "beta",
				plugin_id: plugin.id,
			};
			assert!(PluginRepository::data(&store, of_author, key).await.is_ok());
			let refused = PluginRepository::data(&store, by, key).await.map(drop);
			assert!(is_no_participant(&refused), "{refused:?}");
			let script = ScriptCall {
				workspace_id: ws,
				caller: ScriptCaller::Run(judge),
				script_tool_id: Uuid::new_v4(),
				idempotency_key: "judge".into(),
				input: json!({}),
			};
			let refused = store.version(&script).await.map(drop);
			assert!(is_no_participant(&refused), "{refused:?}");

			let caller = Actor {
				person,
				subject: String::new(),
				email: None,
				run: Some(judge),
				script: None,
			};
			for (method, is_open) in [("GET", true), ("POST", false)] {
				let request = Request {
					method: method.into(),
					path: String::new(),
					body: json!({"slug": "verdicts", "label": "Verdicts"})
						.to_string()
						.into(),
					headers: Default::default(),
					query: Default::default(),
				};
				let path = ["collections"];
				let reply =
					crate::registry::handle(&store, outside, &caller, ws, &path, &request).await;
				assert_eq!(reply.is_ok(), is_open, "{method}");
			}
		})
		.await;
	}
}
