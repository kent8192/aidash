//! Agent reuse, authorization narrowing and generation reservation use one scope.
use crate::{
	Error, Result,
	ports::generation::assignment::{
		Creation, GenerationAssignmentScope, GenerationAssignments, GenerationCreationScope,
	},
	registry::DefinitionValidation,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	Task, TaskStatus,
	approval_rules::{
		APPROVAL_ADVANCE, ApprovalKind, MODE_RESOURCE, RefusedBy, Resolution, Standing,
		TenantStance, resolve,
	},
	federation::Delegation,
	generation::{
		intent::Intent,
		policy::Policy,
		requests::{Assignment, resource_attributes},
	},
	policy::{Resource, SubjectKind},
	qualified_agent,
	registry::{EntityRef, Entry, Search},
};
use serde_json::json;
use uuid::Uuid;

/// Validate the request before attempting a model selection or assignment.
pub fn validate_reason(reason: &str) -> Result<()> {
	aidash_domain::nonempty(reason, "generation reason")?;
	if reason.len() > 4096 {
		return Err(Error::Invalid(
			"generation reason exceeds 4096 bytes".into(),
		));
	}
	Ok(())
}

pub async fn assign(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationAssignments,
	task_id: Uuid,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
) -> Result<Assignment> {
	let assignment =
		crate::ports::generation::assignment::in_scope(repository, outside, move |scope, _| {
			Box::pin(async move { assign_in(scope, task_id, policy_id, reason, validation).await })
		})
		.await?;
	repository.notify();
	Ok(assignment)
}
async fn require(
	scope: &mut dyn GenerationAssignmentScope,
	resource: &Resource,
	action: &str,
) -> Result<()> {
	if scope.decide(resource, action).await? {
		Ok(())
	} else {
		// A refused read hides the resource, so it reads like an absent one.
		Err(Error::ForbiddenBecause(if action.ends_with(".read") {
			ForbiddenReason::NotVisible
		} else {
			ForbiddenReason::PolicyDenied
		}))
	}
}
struct CandidateSubjects<'a> {
	scope: &'a mut dyn GenerationAssignmentScope,
	original: Vec<String>,
}
impl Drop for CandidateSubjects<'_> {
	fn drop(&mut self) {
		self.scope
			.replace_subjects(std::mem::take(&mut self.original));
	}
}
async fn candidate_allowed(
	scope: &mut dyn GenerationAssignmentScope,
	subject: String,
	thread: &Resource,
	entry: &Entry,
	task: &Resource,
) -> Result<bool> {
	let original = scope.subjects().to_vec();
	let mut narrowed = original.clone();
	narrowed.push(subject);
	scope.replace_subjects(narrowed);
	// The borrowed worker scope must restore its original chain on error and
	// cancellation as well as success. Durable decisions remain in its audit.
	let guard = CandidateSubjects { scope, original };
	let catalog=guard.scope.resource(&entry.kind,&entry.id,json!({"version":entry.version,"capabilities":entry.capabilities,"tags":entry.tags,"languages":entry.languages,"config":entry.config}));
	Ok(guard.scope.decide(thread, "thread.read").await?
		&& guard.scope.decide(&catalog, "agent.execute").await?
		&& guard.scope.decide(task, "task.read").await?
		&& guard.scope.decide(task, "task.execute").await?)
}
pub async fn assign_in(
	scope: &mut dyn GenerationAssignmentScope,
	task_id: Uuid,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
) -> Result<Assignment> {
	assign_in_restricted(scope, task_id, policy_id, reason, validation, None).await
}

/// A Subnode may reuse only its current members and may not generate agents.
pub async fn assign_in_restricted(
	scope: &mut dyn GenerationAssignmentScope,
	task_id: Uuid,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
	members: Option<&[EntityRef]>,
) -> Result<Assignment> {
	assign_in_drafted(scope, task_id, policy_id, reason, validation, members, None).await
}

/// Options constraining agent reuse and generation for a caller.
#[derive(Default)]
pub struct AssignmentOptions<'a> {
	pub members: Option<&'a [EntityRef]>,
	pub draft: Option<&'a aidash_domain::generation::policy::Draft>,
	/// Set when a Script tool or an app asks (#1657 d19).
	pub script: Option<ScriptCaller<'a>>,
}

/// A Script tool's request names a policy and a draft, so it gets an Agent made
/// from them and never another Agent of the Catalog that would fit the Task.
/// A policy that needs a person's approval refuses it.
#[derive(Clone, Copy, Default)]
pub struct ScriptCaller<'a> {
	/// The Agent an earlier call of the same Task got for the same draft.
	pub reuse: Option<&'a EntityRef>,
	/// The generation depth of the Agents the script works under. The Task is
	/// the person's own, so its subject chain does not name them.
	pub depth_above: i32,
}

/// Enforce #1657 d19: a Script tool caller may only invoke a Generation Policy
/// that does not require human approval.
pub fn require_policy_no_approval(policy: &Policy) -> Result<()> {
	if policy.spec.approval_required {
		return Err(Error::Refused(
			"generation policy requires human approval and cannot be called from a Script tool"
				.into(),
		));
	}
	Ok(())
}

/// [`assign_in_restricted`] with what an Agent wrote for a free-form generated
/// agent (#1012, ADR 0143). A draft needs a policy in free-form mode.
pub async fn assign_in_drafted(
	scope: &mut dyn GenerationAssignmentScope,
	task_id: Uuid,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
	members: Option<&[EntityRef]>,
	draft: Option<&aidash_domain::generation::policy::Draft>,
) -> Result<Assignment> {
	assign_in_drafted_with_options(
		scope,
		task_id,
		policy_id,
		reason,
		validation,
		AssignmentOptions {
			members,
			draft,
			script: None,
		},
	)
	.await
}

/// [`assign_in_drafted`] with explicit caller options.
pub async fn assign_in_drafted_with_options(
	scope: &mut dyn GenerationAssignmentScope,
	task_id: Uuid,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
	options: AssignmentOptions<'_>,
) -> Result<Assignment> {
	let AssignmentOptions {
		members,
		draft,
		script,
	} = options;
	validate_reason(reason)?;
	let task = scope.task(task_id).await?;
	assign_locked_with_options(
		scope,
		task,
		policy_id,
		reason,
		validation,
		AssignmentOptions {
			members,
			draft,
			script,
		},
	)
	.await
}

/// Continue in the same assignment scope after selecting a model under the
/// Task lock. Do not reacquire the earlier admission locks.
pub async fn assign_locked(
	scope: &mut dyn GenerationAssignmentScope,
	task: Task,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
	members: Option<&[EntityRef]>,
	draft: Option<&aidash_domain::generation::policy::Draft>,
) -> Result<Assignment> {
	assign_locked_with_options(
		scope,
		task,
		policy_id,
		reason,
		validation,
		AssignmentOptions {
			members,
			draft,
			script: None,
		},
	)
	.await
}

/// [`assign_locked`] with explicit caller options.
pub async fn assign_locked_with_options(
	scope: &mut dyn GenerationAssignmentScope,
	task: Task,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
	options: AssignmentOptions<'_>,
) -> Result<Assignment> {
	let AssignmentOptions {
		members,
		draft,
		script,
	} = options;
	validate_reason(reason)?;
	let task_id = task.id;
	let thread = scope.thread(task.thread_id).await?;
	scope.context(thread.attributes.clone());
	if !scope.inherit_task_origin(task_id).await?
		&& (task.created_by != scope.subject() || scope.subjects().len() > 1)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	require(scope, &thread, "thread.read").await?;
	let task_resource = scope.task_resource(&task).await?;
	require(scope, &task_resource, "task.read").await?;
	require(scope, &task_resource, "task.delegate").await?;
	let resource = scope.resource("generation_policy", policy_id, json!({}));
	require(scope, &resource, "generation.request").await?;
	require(scope, &resource, "generation.read").await?;
	// The policy must exist even when no Agent is generated. The Task's lock
	// serializes retries; the exclusive policy lock waits until one is.
	let policy = scope.read_policy(policy_id).await?;
	if script.is_some() {
		require_policy_no_approval(&policy)?;
	}
	if let Some(existing) = scope.existing(task_id).await? {
		if existing.tenant != scope.tenant()
			|| existing.root_subject != scope.subject()
			|| existing.policy_id != policy_id
			|| existing.reason != reason
			|| existing.subject_chain != scope.subjects()
		{
			return Err(Error::Conflict(
				"task already has a different generation request".into(),
			));
		}
		if !scope.visible(&existing).await? {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		return Ok(Assignment::Generated {
			generation: Box::new(existing),
		});
	}
	if task.status != TaskStatus::Open {
		if let Some((id, version, chain)) = scope.existing_run(task_id).await? {
			if members.is_some_and(|members| {
				!members
					.iter()
					.any(|member| member.id == id && member.version == version)
			}) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			let node = scope.thread_node(task.thread_id).await?;
			let mut expected = scope.subjects().to_vec();
			expected.push(qualified_agent(&node, &id, &version));
			if chain == expected {
				scope.replace_subjects(chain);
				scope
					.catalog_entry(
						&EntityRef {
							id: id.clone(),
							version: version.clone(),
						},
						"agent.execute",
					)
					.await?;
				return Ok(Assignment::Existing {
					delegation: Delegation {
						task_id,
						node_id: node.to_string(),
						agent_id: id,
						agent_version: version,
					},
				});
			}
		}
		return Err(Error::Conflict("task is already assigned".into()));
	}
	let mut search: Search = aidash_domain::deliverable::search_requirements(&task.requirements)?;
	search.kind = Some("agent".into());
	let node = scope.thread_node(task.thread_id).await?;
	for entry in scope.catalog(&search).await? {
		if members.is_some_and(|members| {
			!members
				.iter()
				.any(|member| member.id == entry.id && member.version == entry.version)
		}) {
			continue;
		}
		if script.is_some_and(|script| {
			script
				.reuse
				.is_none_or(|agent| agent.id != entry.id || agent.version != entry.version)
		}) {
			continue;
		}
		let subject = qualified_agent(&node, &entry.id, &entry.version);
		// A generated agent is reused only in chains of the person whose chain
		// generated it; anyone else needs a person's Catalog Approval (#1012).
		// It is never handed a Task by its own chain: an agent asking for a
		// specialist does not get itself or a generated ancestor back, so a
		// nested request still generates one level deeper (`max_depth`).
		let generated = scope.generated(&entry).await?;
		if generated && (!scope.reusable(&entry).await? || scope.subjects().contains(&subject)) {
			continue;
		}
		if scope
			.bundle()
			.subjects
			.get(&subject)
			.is_none_or(|s| !s.enabled || s.kind != SubjectKind::Agent)
		{
			continue;
		}
		if candidate_allowed(scope, subject, &thread, &entry, &task_resource).await? {
			let delegation = scope
				.delegate(
					task_id,
					&EntityRef {
						id: entry.id.clone(),
						version: entry.version.clone(),
					},
				)
				.await?;
			if generated && !scope.hold_reusable(&entry).await? {
				return Err(Error::Conflict(
					"the generated agent was retired; assign the task again".into(),
				));
			}
			return Ok(Assignment::Existing { delegation });
		}
	}
	// A Subnode generates only once the generated agent is checked against the
	// Subnode's allowance and joins it as a member; until then its Tasks go to
	// existing members only, so the allowance cannot be escaped.
	if members.is_some() {
		return Err(Error::ToolRefused(
			aidash_domain::coordination::task::TaskRefusal::NoMemberMatches.refused(),
		));
	}
	// The exclusive policy lock serializes quota reservations.
	let policy = scope.policy(policy_id).await?;
	create_for(
		scope, &task, policy, reason, None, validation, draft, script,
	)
	.await
}
/// A `task_assign` that a Run started by a Remote Grant forwards to its Home (ADR 0139).
/// The assignee is only an Agent of the Home Node that holds the Thread, existing or
/// generated there: the catalog is this Deployment's and the delegation is local, and the
/// result is checked once more so a Node the Home does not hold the Thread on can never be
/// returned. It never selects a member filter, because a remote Run has no Subnode.
pub async fn assign_in_home(
	scope: &mut dyn GenerationAssignmentScope,
	task_id: Uuid,
	policy_id: &str,
	reason: &str,
	validation: &DefinitionValidation,
) -> Result<Assignment> {
	let assignment =
		assign_in_restricted(scope, task_id, policy_id, reason, validation, None).await?;
	if let Assignment::Existing { delegation } = &assignment {
		let thread = scope.task(task_id).await?.thread_id;
		let home = scope.thread_node(thread).await?;
		if !aidash_domain::nodes::names_home(&delegation.node_id, &home.to_string()) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
	}
	Ok(assignment)
}
/// What the person the chain starts at decided in advance about a generation
/// request that needs an approver (ADR 0076). Only a refusal is acted on: an
/// advance approval never stands in for the person's Catalog Approval of the
/// generated definition (ADR 0143).
async fn advise(
	scope: &mut dyn GenerationCreationScope,
	task: &Task,
	policy: &Policy,
	definition: &Entry,
	id: Uuid,
) -> Result<Resolution> {
	let Some(settings) = scope.approval_settings().await? else {
		return Ok(Resolution::Ask);
	};
	let request = id.to_string();
	let attributes = resource_attributes(&policy.id, scope.subject(), task.id);
	let catalog = format!(
		"{}/{}@{}",
		definition.kind, definition.id, definition.version
	);
	let approver = scope
		.root_allows(
			"generation",
			&request,
			attributes.clone(),
			"generation.approve",
		)
		.await?
		&& scope
			.root_allows(
				"registry",
				&catalog,
				crate::authorization::catalog::attributes(definition),
				"catalog.approve",
			)
			.await?;
	let advance = scope
		.root_allows("generation", &request, attributes, APPROVAL_ADVANCE)
		.await?;
	let mode = match settings.mode.policy_requirement() {
		None => true,
		Some((action, mode)) => {
			scope
				.root_allows(MODE_RESOURCE, mode, json!({}), action)
				.await?
		}
	};
	let ceiling = settings.ceiling(Standing {
		approver,
		advance,
		mode,
	});
	Ok(resolve(
		TenantStance::NeedsApproval,
		Some(&settings),
		ceiling,
		ApprovalKind::Generation,
		&policy.id,
		false,
	))
}
/// A generation request creates no record when a rule or mode refuses it:
/// there is nothing to approve and no quota to reserve.
fn refusal(by: RefusedBy) -> Error {
	tracing::info!(refused_by = %by.data(), "generation request refused in advance");
	Error::ForbiddenBecause(ForbiddenReason::PolicyDenied)
}
pub async fn create_in(
	scope: &mut dyn GenerationCreationScope,
	task: &Task,
	policy: Policy,
	reason: &str,
	foreign: Option<&Intent>,
	validation: &DefinitionValidation,
) -> Result<Assignment> {
	create_in_drafted(scope, task, policy, reason, foreign, validation, None).await
}

/// The largest instructions a draft may carry, as for a Skill body.
const MAX_DRAFT_INSTRUCTIONS_BYTES: usize = 65_536;

/// The template with what the draft names: instructions, name, model and the
/// tool and Skill bindings. Every pick must be one the policy's free-form mode
/// allows; whether each is Catalog-approved is checked with the rest of the
/// definition's closure.
async fn drafted(
	scope: &mut dyn GenerationCreationScope,
	policy: &Policy,
	draft: &aidash_domain::generation::policy::Draft,
) -> Result<Entry> {
	let free =
		policy.spec.free_form.as_ref().ok_or_else(|| {
			Error::Invalid("this generation policy does not accept a draft".into())
		})?;
	aidash_domain::nonempty(&draft.instructions, "draft instructions")?;
	if draft.instructions.len() > MAX_DRAFT_INSTRUCTIONS_BYTES || draft.instructions.contains('\0')
	{
		return Err(Error::Invalid(
			"draft instructions are at most 65536 bytes without NUL".into(),
		));
	}
	let mut template = policy.spec.template.clone();
	template.config["instructions"] = json!(draft.instructions);
	if let Some(name) = draft
		.name
		.as_deref()
		.map(str::trim)
		.filter(|name| !name.is_empty())
	{
		template.name = [("en".to_owned(), name.to_owned())].into();
	}
	if let Some(model) = &draft.model {
		if !free.allows(model) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		template.config["model"] = json!({"id": model.id, "version": model.version});
	}
	if !draft.components.is_empty() {
		let mut bindings = vec![];
		for component in &draft.components {
			if !free.allows(component) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
			let entry = scope.catalog_entry(component, "registry.read").await?;
			if !matches!(entry.kind.as_str(), "tool" | "skill") {
				return Err(Error::Invalid(format!(
					"{}@{} is not a tool or Skill",
					component.id, component.version
				)));
			}
			bindings.push(json!({
				"kind": entry.kind,
				"target": {
					"registry_deployment": scope.node_id(),
					"id": component.id,
					"version": component.version,
				},
				"narrow": {},
			}));
		}
		template.config["bindings"] = json!(bindings);
	}
	Ok(template)
}

pub async fn create_in_drafted(
	scope: &mut dyn GenerationCreationScope,
	task: &Task,
	policy: Policy,
	reason: &str,
	foreign: Option<&Intent>,
	validation: &DefinitionValidation,
	draft: Option<&aidash_domain::generation::policy::Draft>,
) -> Result<Assignment> {
	create_for(
		scope, task, policy, reason, foreign, validation, draft, None,
	)
	.await
}

#[allow(clippy::too_many_arguments)]
pub async fn create_for(
	scope: &mut dyn GenerationCreationScope,
	task: &Task,
	policy: Policy,
	reason: &str,
	foreign: Option<&Intent>,
	validation: &DefinitionValidation,
	draft: Option<&aidash_domain::generation::policy::Draft>,
	script: Option<ScriptCaller<'_>>,
) -> Result<Assignment> {
	let mut policy = policy;
	aidash_domain::registry::bindings::repin_exposure_tools(
		scope.node_id(),
		&mut policy.spec.template.config,
	);
	if script.is_some() {
		require_policy_no_approval(&policy)?;
	}
	let search: Search = aidash_domain::deliverable::search_requirements(&task.requirements)?;
	if !policy.spec.enabled {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	let _config = super::policy::validate(validation, &policy.spec, scope.bundle())?;
	let template = match draft {
		Some(draft) => drafted(scope, &policy, draft).await?,
		None => policy.spec.template.clone(),
	};

	let snapshot = scope.bindings(&template).await?;
	super::policy::validate_template_snapshot(&snapshot)?;
	for (reference, action) in snapshot
		.definitions
		.iter()
		.filter(|d| d.identity != snapshot.agent)
		.map(|d| {
			(
				d.identity.local(),
				crate::registry::bindings::component_action(&d.definition.kind),
			)
		})
		.chain(
			policy
				.spec
				.embedding
				.iter()
				.map(|c| (c.provider.clone(), "embedding.invoke")),
		) {
		scope.catalog_entry(&reference, "registry.read").await?;
		scope.catalog_entry(&reference, action).await?;
	}
	let previous_depth = scope.previous_depth().await?;
	let depth = previous_depth
		.unwrap_or(0)
		.max(foreign.map_or(0, |intent| {
			intent.lineage.iter().map(|a| a.depth).max().unwrap_or(0)
		}))
		.max(script.map_or(0, |script| script.depth_above))
		+ 1;
	let active = scope.active(&policy.id).await?;
	let allowances = policy.reservation(active, depth)?;
	let id = scope.request_id();
	let mut definition = template;
	definition.id = format!("generated-{}", id.simple());
	definition.binding_normalization = None;
	definition.omit_explicit_prompt_cache();
	if !definition.tags.iter().any(|t| t == "generated") {
		definition.tags.push("generated".into());
	}
	definition.normalize_agent(scope.node_id())?;
	validation.validate_in(&definition, true)?;
	if !search.matches(&definition) {
		return Err(Error::Invalid(
			"generation template does not satisfy task requirements".into(),
		));
	}
	// A request that arrived through Federation is never covered by anyone's rules.
	let resolution = if policy.spec.approval_required && foreign.is_none() {
		advise(scope, task, &policy, &definition, id).await?
	} else {
		Resolution::Ask
	};
	// A person's own deny rule still refuses, but neither an Approval Mode
	// (Bypass included) nor an allow rule approves a generated definition: its
	// Catalog Approval is a Tenant approval that a person makes, never the
	// chain (#1012, ADR 0143). Only the policy's no-approval mark, set by a
	// person holding `generation.manage`, skips it.
	let given: Option<_> = match resolution {
		Resolution::Refuse(by) => return Err(refusal(by)),
		Resolution::Approve(_) | Resolution::Ask | Resolution::Judge | Resolution::Proceed => None,
	};
	let status = if !policy.spec.approval_required || given.is_some() {
		GenerationStatus::Queued
	} else {
		GenerationStatus::PendingApproval
	};
	let lifetime_seconds = foreign.map_or(policy.spec.limits.lifetime(), |intent| {
		(intent.expires_at - scope.now())
			.num_seconds()
			.min(policy.spec.limits.lifetime())
	}) as f64;
	let generated = scope
		.insert(&Creation {
			id,
			task,
			policy: &policy,
			definition: &definition,
			status,
			given_by: given,
			reason,
			depth,
			lifetime_seconds,
			foreign_intent: foreign.map(serde_json::to_value).transpose()?,
		})
		.await?;
	scope.allocate(&policy, &allowances).await?;
	scope.budget(id, &allowances).await?;
	match given {
		// The request is recorded as asked, then as approved by the person whose
		// rule or mode gave the approval.
		Some(by) => {
			scope
				.history(id, GenerationStatus::PendingApproval, reason)
				.await?;
			scope
				.history(id, status, &format!("approved in advance through {by}"))
				.await?;
		}
		None => scope.history(id, status, reason).await?,
	}
	if foreign.is_none() {
		scope
			.event(
				task.thread_id,
				"generation.requested",
				json!({"id":id,"task_id":task.id,"policy_id":policy.id,"status":status}),
			)
			.await?;
	}
	if !scope.visible(&generated).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	Ok(Assignment::Generated {
		generation: Box::new(generated),
	})
}
#[cfg(test)]
mod tests;
