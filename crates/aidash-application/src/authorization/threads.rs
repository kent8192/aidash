//! Ownership, disclosure and interaction share the caller's exact authority snapshot.
use crate::{
	Error, Result,
	ports::authorization::threads::{
		RunInteractionScope, ThreadAuthorityScope, ThreadOwner, ThreadResourceScope,
	},
};
use aidash_domain::{
	Run,
	policy::{Decision, Evaluation, Resource},
};
use serde_json::{Value, json};
use uuid::Uuid;
/// An inherited lease reaches its own Thread and, for reading only, the
/// Subnode Threads its Run created (named by the lease context).
pub fn thread_reachable(context: &serde_json::Value, id: Uuid) -> bool {
	let id = json!(id.to_string());
	context["thread_id"] == id || subnode_read_only(context, &id)
}
/// Whether `id` is reachable only through the creator's read exception.
pub fn subnode_read_thread(context: &serde_json::Value, id: Uuid) -> bool {
	let id = json!(id.to_string());
	context["thread_id"] != id && subnode_read_only(context, &id)
}
fn subnode_read_only(context: &serde_json::Value, id: &serde_json::Value) -> bool {
	context["subnode_read_threads"]
		.as_array()
		.is_some_and(|threads| threads.contains(id))
}
/// The trusted attributes of the `thread` resource: `owner`, `thread_id` and,
/// for a Duty's own Thread, `duty_id` (#1008, ADR 0140). Every place that
/// evaluates the `thread` resource builds them here, so a policy condition on
/// any of them answers the same on a read, in a list and for a Node
/// administrator. `duty_id` is absent, not null, on other Threads, so a
/// condition that `/duty_id` exists names exactly the Duty Threads.
pub fn attributes(id: Uuid, owner: &ThreadOwner) -> serde_json::Value {
	let mut attributes = json!({"owner":owner.owner,"thread_id":id});
	if owner.conducted {
		attributes["conducted"] = true.into();
	}
	if let Some(duty) = owner.duty_id {
		attributes["duty_id"] = json!(duty);
	}
	attributes
}
pub async fn resource(scope: &mut dyn ThreadResourceScope, id: Uuid) -> Result<Resource> {
	if scope.inherited() && !thread_reachable(scope.context(), id) && !scope.recheck_reaches(id) {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let lock = !scope.inherited();
	let owner = scope.owner(id, lock).await?.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let mut resource = scope.resource("thread", &id.to_string(), attributes(id, &owner));
	// The lease context fills in attributes a resource lacks. A Run working in a
	// Duty's Thread must not lend that Duty to another Thread it reads (a
	// Subnode's), so a Thread without a Duty never carries one.
	if owner.duty_id.is_none()
		&& let Some(attributes) = resource.attributes.as_object_mut()
	{
		attributes.remove("duty_id");
	}
	Ok(resource)
}
/// Whether a refused `action` on a Thread is asked again as `node.administer`
/// on the Thread's Node: a Node administrator reads every Thread of their Node
/// and its events (#1008, ADR 0140), unless a policy denies them the Thread
/// by name. It is a person's view, so `person` is false for a Run's inherited
/// authority and a worker's execution grant, which stay confined to their own
/// Thread. Every place that decides `thread.read` and `thread.events` (a read,
/// a list, the event stream) asks this one rule.
pub fn node_administrator_reads(action: &str, refused: &Decision, person: bool) -> bool {
	person
		&& !refused.allowed
		&& matches!(action, "thread.read" | "thread.events")
		&& refused.reason != "explicit_deny"
}
/// The `node.administer` question [`node_administrator_reads`] asks of `node`,
/// the Node resource of the Thread.
pub fn node_administer(subject: String, node: Resource, environment: Value) -> Evaluation {
	Evaluation {
		subject,
		action: aidash_domain::identity::tenant_administration::NODE_ADMINISTER.into(),
		resource: node,
		environment,
	}
}

/// A Thread read may be checked for the recorded requester even when a
/// credentialless worker is doing the recall. Use the same policy decision
/// and live Node fallback as a direct Thread read.
#[async_trait::async_trait]
pub trait ThreadReadPolicy: Send {
	fn reader(&self) -> (&str, &str);
	fn read_policy(&self) -> &crate::authorization::Snapshot;
	fn read_environment(&self) -> &Value;
	fn person(&self) -> bool;
	async fn node_for_read(&mut self, id: Uuid) -> Result<Resource>;
}
#[async_trait::async_trait]
impl ThreadReadPolicy for dyn ThreadAuthorityScope + '_ {
	fn reader(&self) -> (&str, &str) {
		self.identity()
	}
	fn read_policy(&self) -> &crate::authorization::Snapshot {
		self.snapshot()
	}
	fn read_environment(&self) -> &Value {
		self.environment()
	}
	fn person(&self) -> bool {
		!self.inherited() && !self.reads_for_run()
	}
	async fn node_for_read(&mut self, id: Uuid) -> Result<Resource> {
		self.thread_node_resource(id).await
	}
}
pub async fn read_decisions<S: ThreadReadPolicy + ?Sized>(
	scope: &mut S,
	id: Uuid,
	action: &str,
	owner: Option<&ThreadOwner>,
) -> Result<(bool, Vec<(Evaluation, Decision)>)> {
	let (tenant, subject) = {
		let (tenant, subject) = scope.reader();
		(tenant.to_owned(), subject.to_owned())
	};
	let input = Evaluation {
		subject: subject.clone(),
		action: action.into(),
		resource: Resource {
			tenant,
			kind: "thread".into(),
			id: id.to_string(),
			attributes: owner
				.map(|owner| attributes(id, owner))
				.unwrap_or_else(|| json!({})),
		},
		environment: scope.read_environment().clone(),
	};
	let mut decision = scope.read_policy().bundle.evaluate(&input);
	decision.revision = scope.read_policy().revision;
	if owner.is_none() {
		decision.allowed = false;
		decision.reason = "resource_unavailable".into();
	}
	let mut allowed = decision.allowed;
	let person = scope.person();
	let member_readable = owner.is_some_and(|row| row.conducted);
	let member_only = member_readable && owner.is_some_and(|row| row.owner != subject);
	let administrator = owner.is_some() && node_administrator_reads(action, &decision, person);
	let mut decisions = vec![(input, decision)];
	if administrator || (allowed && member_only) {
		let node = scope.node_for_read(id).await?;
		let mut input = node_administer(subject, node, scope.read_environment().clone());
		if member_readable {
			input.action = "node.use".into();
		}
		let mut administers = scope.read_policy().bundle.evaluate(&input);
		administers.revision = scope.read_policy().revision;
		allowed = administers.allowed;
		decisions.push((input, administers));
	}
	Ok((allowed, decisions))
}
pub async fn decision(
	scope: &mut dyn ThreadAuthorityScope,
	id: Uuid,
	action: &str,
	owner: Option<&ThreadOwner>,
) -> Result<bool> {
	let (allowed, decisions) = read_decisions(scope, id, action, owner).await?;
	scope.record(&decisions).await?;
	Ok(allowed)
}
pub async fn allowed(scope: &mut dyn ThreadAuthorityScope, id: Uuid, action: &str) -> Result<bool> {
	let owner = scope.locked_owner(id).await?;
	decision(scope, id, action, owner.as_ref()).await
}
pub async fn require(scope: &mut dyn ThreadAuthorityScope, id: Uuid, action: &str) -> Result<()> {
	if allowed(scope, id, action).await? {
		Ok(())
	} else {
		Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
}
pub async fn visible(scope: &mut dyn ThreadAuthorityScope, action: &str) -> Result<Vec<Uuid>> {
	let mut result = vec![];
	for (id, owner) in scope.all_owners().await? {
		if decision(scope, id, action, Some(&owner)).await? {
			result.push(id);
		}
	}
	Ok(result)
}
pub async fn event_threads(
	scope: &mut dyn ThreadAuthorityScope,
	selected: Option<Uuid>,
) -> Result<Vec<Uuid>> {
	let rows = scope.event_owners(selected).await?;
	if rows.is_empty()
		&& let Some(id) = selected
	{
		decision(scope, id, "thread.read", None).await?;
	}
	let mut visible = vec![];
	for (id, owner) in rows {
		if decision(scope, id, "thread.read", Some(&owner)).await?
			&& decision(scope, id, "thread.events", Some(&owner)).await?
		{
			visible.push(id);
		}
	}
	Ok(visible)
}
pub async fn run_for_interaction(scope: &mut dyn RunInteractionScope, id: Uuid) -> Result<Run> {
	let run = scope.run(id).await?.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	interaction_of(scope, run).await
}
/// [`run_for_interaction`] for work done on the Run's behalf. A Run this Node executes for
/// another Home has no Thread here, so its visibility is its admission's: expiry, Peer
/// Mapping, the chain's read policies and then what the Run has read, as a Live preview's
/// recheck asks it (#904, #989). Every other Run goes through its Thread as before.
pub async fn run_for_action(scope: &mut dyn RunInteractionScope, id: Uuid) -> Result<Run> {
	let run = scope.run(id).await?.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	if scope.admitted_here(&(&run).into()).await? {
		if !scope.run_visible(&(&run).into()).await? {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		return Ok(run);
	}
	interaction_of(scope, run).await
}
async fn interaction_of(scope: &mut dyn RunInteractionScope, run: Run) -> Result<Run> {
	let thread = resource(scope, run.thread_id).await?;
	scope.set_context(thread.attributes.clone());
	scope.require(&thread, "thread.read").await?;
	if !scope.run_visible(&(&run).into()).await? {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	Ok(run)
}
#[cfg(test)]
mod tests;
