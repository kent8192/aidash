//! A sandbox request pins only authorized inputs and commits its concurrency admission before driving work.
use super::{
	deferred::{self, Deferred},
	execution::{Job, SessionExposure},
	plugins,
};
use crate::{
	Error, Result,
	plugin_tools::{Listings, pin_listed},
	ports::{
		registry::workbench::sandbox::admission::{
			AdmissionRepository, SandboxModels, with_admission,
		},
		tools::PluginSessions,
	},
};
use aidash_domain::{
	agent_plugin::PluginTools,
	harness_contract::{HarnessContract, system_text},
	model::ModelConfig,
	provider::{InputFormat, ModelContext, ModelRequest},
	registry::{
		AgentConfig,
		workbench::{
			profile::RealToolRule,
			sandbox::{self, ProfilePin, TestInput, TestSession},
		},
	},
};
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;
pub struct Admission<'a> {
	pub repository: &'a dyn AdmissionRepository,
	pub models: &'a dyn SandboxModels,
	/// Lists the Agent's remote plugin servers once when a test starts, so their tools can be
	/// offered. Without it those tools are absent and the test says so.
	pub plugin_sessions: Option<Arc<dyn PluginSessions>>,
}
pub struct Admitted {
	pub session: TestSession,
	pub job: Job,
}
enum Phase {
	ListingReservation,
	Complete,
}

pub fn admit<'a>(
	outside: &'a mut crate::OutsideTx,
	admission: &'a Admission<'_>,
	id: Uuid,
	input: TestInput,
) -> futures_util::future::BoxFuture<'a, Result<Admitted>> {
	// Check the transport/admission future's Send bound once at its owner, rather than expanding
	// its two transaction phases through every native HTTP handler's coroutine obligations.
	Box::pin(async move {
		sandbox::validate_request(&input)?;
		let continuation = input.continue_from.is_some();
		let phase = if admission.plugin_sessions.is_some() && !continuation {
			Phase::ListingReservation
		} else {
			Phase::Complete
		};
		// Validate every admission constraint and reserve the Tenant slot before any network I/O.
		let reserved =
			prepare(outside, admission, id, input, &Listings::new(), None, phase).await?;
		let Some(sessions) = admission.plugin_sessions.as_ref().filter(|_| !continuation) else {
			return Ok(reserved);
		};
		let Some(agent) = plugins::remote_plugins(&reserved.job.pinned_draft) else {
			return Ok(reserved);
		};
		let scoped = sessions.for_tenant(&reserved.job.pinned_draft.tenant);
		let listed = plugins::list(outside, scoped.as_ref().unwrap_or(sessions), &agent).await;
		let session_id = reserved.session.id;
		let conversation = reserved.session.conversation.clone();
		let result = prepare(
			outside,
			admission,
			id,
			reserved.job.input,
			&listed,
			Some(&reserved.session),
			Phase::Complete,
		)
		.await;
		if result.is_err() {
			// The second scope has been dropped, so settlement never waits on its own locks.
			admission
				.repository
				.finish(
					outside,
					session_id,
					&sandbox::TestOutcome {
						status: "failed".into(),
						conversation: conversation.unwrap_or_else(|| json!([])),
						tool_calls: json!([]),
						usage: json!({}),
						error: Some("plugin listing admission failed".into()),
					},
				)
				.await?;
		}
		result
	})
}

/// With a reservation, recheck its authority and pinned dependencies, then complete the same slot.
async fn prepare(
	outside: &mut crate::OutsideTx,
	admission: &Admission<'_>,
	id: Uuid,
	input: TestInput,
	listed: &Listings,
	reserved: Option<&TestSession>,
	phase: Phase,
) -> Result<Admitted> {
	with_admission(admission.repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.draft(id, true).await?;
			scope
				.authorize_draft(&draft, "agent_draft.test", true)
				.await?;
			if draft.archived || draft.revision != input.expected_revision {
				return Err(Error::Conflict(
					"draft revision changed or is archived".into(),
				));
			}
			let entry = scope.validate_content(&draft).await?;
			let snapshot = scope.bindings(&draft, &entry).await?.for_workbench_test();
			let config = AgentConfig::from_snapshot(&snapshot)?;
            if !config.skill_roots.is_empty() {
                return Err(Error::Invalid("Mounted Skill Sources require files unavailable in a Workbench test".into()));
            }
			let model = scope.effective(config.required_model()?).await?;
			let model_config: ModelConfig = ModelConfig::from_stored(model.config)?;
			let limits = scope.limits(&draft.tenant).await?;
			super::validate_limits(admission.repository, &limits)?;
			let profile = if input.mode == "real" {
				let id = input.profile_id.as_deref().ok_or_else(|| {
					Error::Invalid("real tests require an administrator-configured profile".into())
				})?;
				let value = scope.profile(&draft.tenant, id).await?;
				if !value.enabled {
					return Err(Error::Conflict("test profile is disabled".into()));
				}
				let rules: Vec<RealToolRule> = serde_json::from_value(value.rules)?;
				if rules.is_empty() {
					return Err(Error::Invalid(
						"real-tool profile has no permitted Tools".into(),
					));
				}
				for rule in &rules {
					if !config.tools.contains(&rule.tool) {
						return Err(Error::Invalid("test profile rule names a tool the draft does not configure".into()));
					}
				}
				Some(ProfilePin {
					id: value.id,
					revision: value.revision,
					tenant: draft.tenant.clone(),
					rules,
				})
			} else {
				None
			};
			let (mut conversation, continued_tools) = if let Some(previous_id) = input.continue_from
			{
				let previous = scope.session(previous_id, false).await?;
				let tools = previous.scenario.get("plugin_tools").cloned();
				let conversation = sandbox::continued_conversation(
					previous,
					&draft,
					&input,
					profile.as_ref().map(|pin| pin.revision),
				)?;
				(conversation, tools)
			} else {
				(Vec::new(), None)
			};
			conversation.push(json!({"role":"user","content":input.message}));
			// A continued session keeps what its first request pinned and never lists again.
			let plugin_tools = match continued_tools {
				Some(saved) => serde_json::from_value(saved)?,
				None if matches!(phase, Phase::ListingReservation)
					&& plugins::remote_plugins(&draft).is_some() =>
				{
					// Listing has not answered yet; do not charge synthetic unavailable warnings.
					PluginTools::default()
				}
				None => pin_listed(&snapshot, listed)?,
			};
			let tool_references = snapshot
				.bindings
				.iter()
				.filter(|b| b.excluded_reason.is_none())
				.filter_map(|b| {
					b.alias
						.as_ref()
						.map(|alias| (alias.clone(), b.identity.local()))
				})
				.collect();
			let mut instructions =system_text(
		HarnessContract::from_omitted(),
				&Default::default(),
				"",
				&[],
				"",
			);
			if input.mode == "real" {
				instructions.push_str("\n\nSandbox: only tools in the selected test connection profile can reach its isolated endpoint. Other tools need an explicit fixture; never claim an unprovided result.\n");
			} else {
				instructions.push_str("\n\nSandbox: all tool calls are simulated from explicit fixtures. Never claim an unprovided tool result.\n");
			}
			if let Some(note) = plugins::note(&plugin_tools) {
				instructions.push_str(&note);
			}
			let discoverable = Deferred::new(&snapshot, Some(&plugin_tools))?;
			let prefix = instructions.clone();
			// A continued session resumes the Exposure set it ended with.
			let state = deferred::replayed(&conversation)?;
			let (text, tool_specs) = discoverable.request(&snapshot, &state)?;
			instructions.push_str(&text);

			let suffix_start = instructions.len();
			instructions.push_str("\nAdditional instructions:\n");
			instructions.push_str(&config.instructions);
			let exposure = SessionExposure {
				prefix,
				suffix: instructions[suffix_start..].to_owned(),
				state,
			};
			let documents: Vec<aidash_domain::registry::ReferenceDocument> =
				serde_json::from_value(draft.documents.clone())?;
			// A test request carries what a Run would: the documents, or their table
			// of contents when they are too large to send whole (#624).
			let visible = crate::registry::personal::render_inline(
				&documents,
				&crate::registry::personal::budget_for_model(&model_config),
			)?;
			let mut data = json!({"test_message":input.message,"private_references":visible,"test_mode":input.mode,"profile_id":input.profile_id});
			if input.continue_from.is_some() {
				data["conversation"] = deferred::model_conversation(&conversation);
			}
			let request = ModelRequest {
				instructions,
				context: ModelContext::native_data(&data),
				tools: tool_specs,

				input_format: InputFormat::for_model(&model_config),
				..Default::default()
			};
			let serialized_bytes = request.model_input_body()?.to_string().len();
			if serialized_bytes > limits.max_input_bytes as usize
			{
				return Err(Error::Invalid(
			"test input exceeds configured input limit".into(),
				));
			}

			let model_provider = admission.models.provider(
				&draft.tenant,
				config.required_model()?,
				model_config,
			)?;
			let fixtures = serde_json::to_value(&input.fixtures)?;
			if fixtures.to_string().len() > 65_536 {
				return Err(Error::Invalid("test fixtures exceed 64 KiB".into()));
			}
			let scenario = json!({"mode":input.mode,"profile_id":input.profile_id,"profile_revision":profile.as_ref().map(|value|value.revision),"continue_from":input.continue_from,"fixtures":fixtures,"binding_snapshot":snapshot,"plugin_tools":plugin_tools});
			// Keep draft, policy, credential, and tenant-concurrency locks until each phase commits.
			let session = if let Some(reserved) = reserved {
				let current = scope.session(reserved.id, true).await?;
				if current.status != "running"
					|| current.draft_id != draft.id
					|| current.tenant != draft.tenant
					|| current.revision != draft.revision
					|| current.scenario["binding_snapshot"] != scenario["binding_snapshot"]
					|| current.scenario["profile_revision"] != scenario["profile_revision"]
				{
					return Err(Error::Conflict(
						"test admission changed during plugin listing".into(),
					));
				}
				scope.complete_listing(reserved.id, scenario).await?
			} else {
				scope
					.admit(&draft, &limits, scenario, json!(conversation))
					.await?
			};
			Ok(Admitted {
				session,
				job: Job {
					input,
					profile,
					tool_references,
					limits,

					// A Workbench test keeps its own step limit; Agents have none (#1009).
					model_provider,
					request,
					initial_conversation: conversation,
					pinned_draft: draft,
					plugin_tools,
					exposure,
				},
			})
		})
	})
	.await
}
#[cfg(test)]
mod tests;
