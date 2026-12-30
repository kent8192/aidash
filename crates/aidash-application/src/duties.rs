//! Duty use cases (#1011, ADR 0142; from the Schedules of #557, ADR 0134).
//! The scope owns one transaction and acts for one person: a person managing
//! Duties in the dashboard, or the person at the root of an Agent's Run when
//! an Agent calls a Duty tool. A Duty set up here acts as that person, its
//! Requester.
use crate::{Error, Result};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	approval_rules::ApprovalMode,
	duties::{
		self, Actor, BudgetRemoval, Change, Definition, Deleter, Duty, Halt, Patch, Tick,
		templates::{Source, Template},
	},
	nodes::NodeName,
	registry::EntityRef,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// A managed Secret Store writes webhook secrets and delegates verification to
/// the Tenant Secret broker. The application never reads the payload back.
#[async_trait]
pub trait ManagedWebhookSecrets: Send + Sync {
	/// The Secret Store resource that holds one trigger's signing secret.
	fn resource(&self, trigger: Uuid) -> String;
	async fn add_version(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		secret: &secrecy::SecretString,
	) -> Result<String>;
	async fn disable(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
	) -> Result<()>;
	/// Destroys one version for good, whose publication was refused.
	async fn destroy(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
	) -> Result<()>;
	async fn retire_older(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
		previous: Option<&str>,
	) -> Result<()>;
	async fn verify(
		&self,
		tenant: &str,
		trigger: Uuid,
		version: &str,
		body: &[u8],
		signature: Option<&str>,
	) -> Result<bool>;
	async fn delete(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		trigger: Uuid,
	) -> Result<()>;
}

/// Which Duties a list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listing {
	/// Every Duty of one Thread the person can see: the Duty whose own
	/// Thread it is and those registered from it.
	Thread(Uuid),
	/// The person's own Duties, in every Thread, and those waiting for
	/// them to take over as the named successor.
	Mine,
	/// Every Duty of the Tenant, for holders of `duty.administer`.
	Tenant,
	/// The Duties whose Tasks work in a named Scratch Space, of those the
	/// person can see (#1377). The caller checks the person may read the
	/// space.
	ScratchSpace(Uuid),
}

/// Persistence and policy for one person's Duty transaction.
#[async_trait]
pub trait DutyScope: Send {
	/// The person acting.
	fn subject(&self) -> &str;
	/// The credential the person's Duties are admitted with: their
	/// Mapping's own long-lived credential, whichever credential they act
	/// with now, so a Duty outlives an API token and stops only when the
	/// Mapping does (ADR 0134). A subject without a Mapping keeps the
	/// credential it acts with.
	async fn requester_credential(&mut self) -> Result<Uuid>;
	/// The Duty an Agent's tool call with this key already registered.
	async fn created_by(&mut self, run: Uuid, key: &str) -> Result<Option<Duty>>;
	fn now(&self) -> DateTime<Utc>;
	/// Refuses unless the Tenant's policy allows `action` on the Thread.
	async fn require_thread(&mut self, thread: Uuid, action: &str) -> Result<()>;
	/// Whether the person may see the Thread.
	async fn sees_thread(&mut self, thread: Uuid) -> Result<bool>;
	/// Whether the Tenant's policy allows the person `duty.administer`.
	async fn administers(&mut self) -> Result<bool>;
	/// Whether the Tenant's policy lets the person use the mode.
	async fn mode_allowed(&mut self, mode: ApprovalMode) -> Result<bool>;
	/// Refuses an Agent version of the Tenant this person could not start.
	async fn require_playbook(&mut self, reference: &EntityRef) -> Result<()>;
	/// Refuses a Duty that hands its work to the Conductor when neither the
	/// Tenant nor the Duty names a model the Conductor can run on (#1659).
	async fn require_conductor(
		&mut self,
		selection: Option<&aidash_domain::TaskModel>,
	) -> Result<()>;
	async fn require_agent(
		&mut self,
		agent: &EntityRef,
		_selection: Option<&aidash_domain::TaskModel>,
	) -> Result<()>;
	/// The newest version of the Agent the person could start, if newer.
	async fn newer_agent_version(&mut self, agent: &EntityRef) -> Result<Option<String>>;
	/// Whether `subject` names an enabled person of the Tenant.
	async fn is_person(&mut self, subject: &str) -> Result<bool>;
	/// The Cloud Tier's cap on the Tenant's Duties, if any. There is no
	/// other count limit (#1012).
	async fn tier_cap(&mut self) -> Result<Option<u32>>;
	/// The Tenant's Duties. The adapter serializes registrations of one
	/// Tenant so two cannot pass a Tier cap together.
	async fn count(&mut self) -> Result<i64>;
	/// Opens the registration Thread in the default Scratch Space of the
	/// Node hosting `from`. The Requester's first message contains the
	/// Duty's title and mission.
	async fn open_thread(&mut self, from: Uuid, definition: &Definition) -> Result<Uuid>;
	/// Opens it in `node`, for a Duty registered from no Thread, when the
	/// Requester may start a Thread there.
	async fn open_thread_in(&mut self, node: &NodeName, definition: &Definition) -> Result<Uuid>;
	/// Refuses, naming the space and saying why, a Duty whose named Scratch
	/// Space its Requester can no longer use for new Tasks (#1377).
	async fn require_scratch_space(&mut self, duty: &Duty) -> Result<()>;
	/// When the Thread was deleted, or None while it is not. A deleted Thread
	/// keeps its row, so this reads it whoever may see it.
	async fn thread_deleted_at(&mut self, thread: Uuid) -> Result<Option<DateTime<Utc>>>;
	/// Opens a new own Thread for a Duty whose Thread was deleted at
	/// `deleted_at`, in that Thread's Node and the Node's default Scratch Space
	/// where a Duty's Tasks work (ADR 0162), created by the Requester, with the
	/// Duty's title and its mission as the first message plus a line saying
	/// when the previous Thread was deleted. The person must be allowed to open
	/// a Thread there as anyone would: use the Node and the Scratch Space and
	/// create a Thread; taking a Duty over grants none of these. Refuses, saying
	/// why, when that Scratch Space cannot be used (ADR 0145).
	async fn reopen_thread(
		&mut self,
		deleted: Uuid,
		deleted_at: DateTime<Utc>,
		definition: &Definition,
	) -> Result<Uuid>;
	/// Stages a replacement Thread binding for the permission checks in this
	/// transaction. The final save raises the Duty's revision.
	async fn bind_replacement_thread(&mut self, duty: &Duty, deleted: Uuid) -> Result<()>;
	async fn insert(&mut self, duty: &Duty) -> Result<()>;
	/// Loads and locks a Duty for change.
	async fn load_for_update(&mut self, id: Uuid) -> Result<Duty>;
	async fn load(&mut self, id: Uuid) -> Result<Duty>;
	/// Saves a loaded Duty; the adapter raises its revision.
	async fn save(&mut self, duty: &Duty) -> Result<()>;
	async fn delete(&mut self, id: Uuid) -> Result<()>;
	/// Hands a Duty over to its successor in this transaction: the Duty's
	/// own Thread, when it opened one and it is not deleted, becomes theirs,
	/// and the bookings Runs made for its triggers are dropped, so no event
	/// of the Duty wakes a Run acting for the departed Requester.
	async fn hand_over(&mut self, duty: &Duty, successor: &str) -> Result<()>;
	/// Who last set each Budget that targets the Duty (#1012).
	async fn budget_setters(&mut self, duty: Uuid) -> Result<Vec<String>>;
	/// Whether the Tenant's policy allows the person `budget.manage`.
	async fn manages_budgets(&mut self) -> Result<bool>;
	async fn list(&mut self, listing: Listing) -> Result<Vec<Duty>>;
	/// The latest ticks of a Duty, newest first.
	async fn ticks(&mut self, id: Uuid, limit: u32) -> Result<Vec<Tick>>;
}

/// Who registers a Duty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
	/// A person in the dashboard.
	Person,
	/// An Agent, for the person at the root of this Run's chain (#557 decision
	/// 6), in the tool call with this invocation key; a retried call returns
	/// the Duty the first one registered.
	Agent { run_id: Uuid, key: String },
}

/// A Duty with what its page shows beside it.
#[derive(Debug, Clone)]
pub struct Detail {
	pub duty: Duty,
	pub ticks: Vec<Tick>,
	/// A newer version of its Agent the Requester could move it to.
	pub newer_agent_version: Option<String>,
	/// What the person viewing it may do.
	pub may_edit: bool,
	pub may_administer: bool,
}

/// The most ticks a Duty's page shows.
pub const HISTORY_LIMIT: u32 = 50;

/// Checks everything a definition names as the person who will be its
/// Requester: the Thread, the Agent version, Playbook or Conductor, and the mode.
async fn check_definition(
	scope: &mut dyn DutyScope,
	thread: Uuid,
	definition: &Definition,
) -> Result<()> {
	if let Some(selection) = &definition.task_model {
		selection
			.validate()
			.map_err(|e| aidash_domain::TaskModelRefusal::TaskModelUnusable {
				reasons: vec![e.to_string()],
			})?;
	}
	definition.validate(scope.now())?;
	// Every way in (person, Agent tool, template, resume) meets this rule.
	if let Some(reason) = aidash_domain::identity::tenant_administration::duty_agent_refusal(
		"",
		definition.agent.as_ref().map(|a| a.id.as_str()),
	) {
		return Err(Error::Invalid(reason.into()));
	}
	// Its Runs start Tasks here, so the Requester must be able to.
	scope.require_thread(thread, "task.create").await?;
	if let Some(agent) = &definition.agent {
		scope
			.require_agent(agent, definition.task_model.as_ref())
			.await?;
	}
	if let Some(reference) = &definition.playbook {
		scope.require_playbook(reference).await?;
	}
	if definition.conductor {
		scope
			.require_conductor(definition.task_model.as_ref())
			.await?;
	}
	if let Some(mode) = definition.approval_mode
		&& !scope.mode_allowed(mode).await?
	{
		return Err(Error::Invalid(
			"the Tenant's policy does not let you use that Approval Mode".into(),
		));
	}
	Ok(())
}

/// Registers a Duty from `thread` acting as the scope's person. The Duty
/// opens its own Thread beside it (#1008, ADR 0140).
pub async fn register(
	scope: &mut dyn DutyScope,
	thread: Uuid,
	definition: Definition,
	origin: Origin,
) -> Result<Duty> {
	register_with(scope, Place::Beside(thread), definition, origin, None).await
}

/// Registers a Duty in `node` from no Thread, as an app's Duty template does
/// (#1658 decision 31). The same rules hold, checked on the Thread it opens.
pub async fn register_in(
	scope: &mut dyn DutyScope,
	node: &NodeName,
	definition: Definition,
) -> Result<Duty> {
	register_with(scope, Place::In(node), definition, Origin::Person, None).await
}

/// Sets up a Duty from a Marketplace template the person may install
/// (#1011 D4) from `thread`, as a Duty registered there: it opens its own
/// Thread beside it (#1008). The person who installs it is its Requester, as
/// for any Duty they set up, and it is staffed by `agent`, else by the Agent
/// the template suggests or by the Conductor when it says so, with `task_model` when that Agent has no model of
/// its own. Its time trigger is the template's; its other
/// triggers are the person's to create, since only they may hold a webhook
/// secret. The template version is recorded so a later one can be offered as
/// an update.
pub async fn install_template(
	scope: &mut dyn DutyScope,
	thread: Uuid,
	template: &Template,
	agent: Option<EntityRef>,
	task_model: Option<aidash_domain::TaskModel>,
	source: Source,
) -> Result<Duty> {
	template.validate(scope.now())?;
	let agent = agent.or_else(|| template.agent.as_ref().map(|agent| agent.reference()));
	if agent.is_none() && !template.conductor {
		return Err(Error::Invalid(
			"choose the Agent that carries the Duty out".into(),
		));
	}
	register_with(
		scope,
		Place::Beside(thread),
		template.definition(agent, task_model),
		Origin::Person,
		Some(source),
	)
	.await
}

/// Where a new Duty's own Thread opens.
enum Place<'a> {
	/// Beside the Thread it is registered from.
	Beside(Uuid),
	In(&'a NodeName),
}

async fn register_with(
	scope: &mut dyn DutyScope,
	place: Place<'_>,
	definition: Definition,
	origin: Origin,
	template: Option<Source>,
) -> Result<Duty> {
	if let Place::Beside(thread) = place {
		scope.require_thread(thread, "thread.read").await?;
	}
	if let Origin::Agent { run_id, key } = &origin
		&& let Some(existing) = scope.created_by(*run_id, key).await?
	{
		return Ok(existing);
	}
	// Without an origin, its own Thread is what the rules are checked on; a
	// refusal below undoes it with everything else.
	let (thread, opened) = match place {
		Place::Beside(thread) => (thread, None),
		Place::In(node) => {
			let own = scope.open_thread_in(node, &definition).await?;
			(own, Some(own))
		}
	};
	scope.require_thread(thread, duties::CREATE).await?;
	let requester = scope.subject().to_owned();
	// A Duty always acts as one person (ADR 0134): a service or Agent
	// subject cannot be a Requester, however it authenticated.
	if !scope.is_person(&requester).await? {
		return Err(Error::Invalid(
			"a Duty acts as a person, and only a person of the Tenant can register one".into(),
		));
	}
	check_definition(scope, thread, &definition).await?;
	let total = scope.count().await?;
	duties::admit_within_tier(total, scope.tier_cap().await?)?;
	let now = scope.now();
	let own = match opened {
		Some(own) => own,
		None => scope.open_thread(thread, &definition).await?,
	};
	let mut duty = Duty {
		id: Uuid::new_v4(),
		thread_id: own,
		// `thread` is the Duty's own when it was registered from none: an origin
		// marks a Thread the Duty opened, which goes to its successor with it.
		origin_thread_id: Some(thread),
		requester,
		credential_id: scope.requester_credential().await?,
		definition,
		anchor: now,
		next_scheduled_at: None,
		watcher_next_at: None,
		halt: None,
		halted_at: None,
		halt_reason: None,
		successor: None,
		consecutive_failures: 0,
		created_by_run_id: match &origin {
			Origin::Person => None,
			Origin::Agent { run_id, .. } => Some(*run_id),
		},
		creation_key: match origin {
			Origin::Person => None,
			Origin::Agent { key, .. } => Some(key),
		},
		template,
		revision: 0,
		created_at: now,
		updated_at: now,
	};
	duty.restart(now)?;
	scope.insert(&duty).await?;
	Ok(duty)
}

async fn actor(scope: &mut dyn DutyScope) -> Result<(String, bool)> {
	let administers = scope.administers().await?;
	Ok((scope.subject().to_owned(), administers))
}

/// Loads a Duty the person can see, or reports it missing.
async fn visible(scope: &mut dyn DutyScope, id: Uuid, lock: bool) -> Result<Duty> {
	let duty = if lock {
		scope.load_for_update(id).await?
	} else {
		scope.load(id).await?
	};
	if sees(scope, &duty).await? {
		Ok(duty)
	} else {
		Err(Error::NotFound("duty not found".into()))
	}
}

/// Whether the person may see the Duty. The named successor sees the Duty
/// they are asked to take over, even without the Thread, so they can review
/// and take it over.
async fn sees(scope: &mut dyn DutyScope, duty: &Duty) -> Result<bool> {
	Ok(duty.requester == scope.subject()
		|| duty.successor.as_deref() == Some(scope.subject())
		|| scope.sees_thread(duty.thread_id).await?
		|| match duty.origin_thread_id {
			Some(origin) => scope.sees_thread(origin).await?,
			None => false,
		} || scope.administers().await?)
}

async fn permitted(scope: &mut dyn DutyScope, duty: &Duty, change: Change) -> Result<()> {
	let (subject, administers) = actor(scope).await?;
	duties::permit(
		Actor {
			subject: &subject,
			administers,
		},
		duty.standing(),
		change,
	)?;
	Ok(())
}

/// Changes a Duty's settings. Only its Requester may, and only while it
/// holds `duty.create` there.
pub async fn update(scope: &mut dyn DutyScope, id: Uuid, patch: Patch) -> Result<Duty> {
	let mut duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::Edit).await?;
	if patch.is_empty() {
		return Ok(duty);
	}
	change(scope, &mut duty, &patch).await?;
	scope.save(&duty).await?;
	Ok(duty)
}

/// Moves a Duty installed from a template to a later version of it (#1011
/// D4), as its Requester's own edit: the template's mission, procedure and
/// scripts replace the Duty's, and its title, Agent and triggers stay.
/// Nothing moves a Duty to a new version but this.
pub async fn update_from_template(
	scope: &mut dyn DutyScope,
	id: Uuid,
	template: &Template,
	source: Source,
) -> Result<Duty> {
	let mut duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::Edit).await?;
	if !duty
		.template
		.as_ref()
		.is_some_and(|current| current.precedes(&source))
	{
		return Err(Error::Invalid(
			"only a later version of the template the Duty was installed from updates it".into(),
		));
	}
	template.validate(scope.now())?;
	change(scope, &mut duty, &template.update_patch()).await?;
	duty.template = Some(Source {
		install_key: duty
			.template
			.as_ref()
			.and_then(|current| current.install_key),
		..source
	});
	scope.save(&duty).await?;
	Ok(duty)
}

/// A Duty of the person's own, for them to publish as a template (#1011
/// D4). Only its Requester publishes a Duty: its mission and scripts are
/// theirs to share.
pub async fn own(scope: &mut dyn DutyScope, id: Uuid) -> Result<Duty> {
	let duty = visible(scope, id, false).await?;
	if duty.requester != scope.subject() {
		return Err(Error::Invalid(
			"only the Duty's Requester can publish it as a template".into(),
		));
	}
	Ok(duty)
}

/// Applies `patch` to a loaded Duty as its Requester's edit; the caller saves.
async fn change(scope: &mut dyn DutyScope, duty: &mut Duty, patch: &Patch) -> Result<()> {
	let (definition, retimed) = patch.apply(&duty.definition);
	// A new Thread opens with the title and mission as edited.
	replace_deleted_thread(scope, duty, &definition).await?;
	scope.require_thread(duty.thread_id, duties::CREATE).await?;
	check_definition(scope, duty.thread_id, &definition).await?;
	let rewatched = definition.watcher != duty.definition.watcher
		|| definition.watcher_tool != duty.definition.watcher_tool;
	duty.definition = definition;
	let now = scope.now();
	if retimed && duty.halt.is_none() {
		duty.restart(now)?;
	} else if rewatched && duty.halt.is_none() {
		// A changed Watcher runs at the next pass, a removed one never again.
		duty.rewatch(now);
	} else if rewatched {
		duty.watcher_next_at = None;
	}
	duty.updated_at = now;
	Ok(())
}

/// A Duty its Requester may change: for adding or removing its triggers.
pub async fn editable(scope: &mut dyn DutyScope, id: Uuid) -> Result<Duty> {
	let duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::Edit).await?;
	Ok(duty)
}

pub async fn pause(scope: &mut dyn DutyScope, id: Uuid) -> Result<Duty> {
	let mut duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::Pause).await?;
	if duty.halt.is_some() {
		return Ok(duty);
	}
	let now = scope.now();
	duty.stop(Halt::Paused, now);
	duty.updated_at = now;
	scope.save(&duty).await?;
	Ok(duty)
}

/// Opens a new own Thread for a Duty whose Thread was deleted, as its
/// Requester's first edit or resume after the deletion (ADR 0145). The old
/// Thread's memory stays with it. A Duty from before #1008 worked in the
/// Thread it was registered in; that Thread becomes its origin, so the new
/// one is handed over with the Duty like any Duty's own Thread.
async fn replace_deleted_thread(
	scope: &mut dyn DutyScope,
	duty: &mut Duty,
	definition: &Definition,
) -> Result<()> {
	let Some(deleted_at) = scope.thread_deleted_at(duty.thread_id).await? else {
		return Ok(());
	};
	let deleted = duty.thread_id;
	duty.thread_id = scope.reopen_thread(deleted, deleted_at, definition).await?;
	duty.origin_thread_id.get_or_insert(deleted);
	// The replacement must bear the Duty ID when policy checks its Thread.
	scope.bind_replacement_thread(duty, deleted).await
}

/// Takes over a Duty whose Requester left, as its named successor's own
/// action: they become its Requester, and it stays stopped, as paused, until
/// they resume it (ADR 0145). Their rights and what the Duty names are
/// checked when they edit or resume it.
pub async fn take_over(scope: &mut dyn DutyScope, id: Uuid) -> Result<Duty> {
	let mut duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::TakeOver).await?;
	let subject = scope.subject().to_owned();
	if !scope.is_person(&subject).await? {
		return Err(Error::Invalid(
			"a Duty acts as a person, and only a person of the Tenant can take one over".into(),
		));
	}
	scope.hand_over(&duty, &subject).await?;
	let now = scope.now();
	duty.take_over(&subject, now);
	duty.updated_at = now;
	scope.save(&duty).await?;
	Ok(duty)
}

/// Resumes a Duty as its Requester's own action. A named successor takes
/// it over first (ADR 0145). A Duty whose Thread was deleted gets a new one.
pub async fn resume(scope: &mut dyn DutyScope, id: Uuid) -> Result<Duty> {
	let mut duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::Resume).await?;
	let definition = duty.definition.clone();
	replace_deleted_thread(scope, &mut duty, &definition).await?;
	// Resuming is registering again: the person must still be allowed to,
	// within the limits, with what the Duty names.
	scope.require_thread(duty.thread_id, duties::CREATE).await?;
	check_definition(scope, duty.thread_id, &duty.definition).await?;
	// Its named Scratch Space may have been deleted, or the person removed
	// from it, since it stopped; editing it to another space comes first.
	scope.require_scratch_space(&duty).await?;
	let now = scope.now();
	// The person resumes it as their own action, with their Mapping's
	// credential as it stands now (ADR 0134).
	duty.credential_id = scope.requester_credential().await?;
	duty.clear_halt();
	duty.consecutive_failures = 0;
	duty.restart(now)?;
	duty.updated_at = now;
	scope.save(&duty).await?;
	Ok(duty)
}

/// Deletes a Duty, as a person. Its Budgets go with it, so one someone else
/// set needs `budget.manage` (#1012 decision 25).
pub async fn delete(scope: &mut dyn DutyScope, id: Uuid) -> Result<()> {
	delete_as(scope, id, Deleter::Person).await
}

/// `duty_delete` by an Agent: an Agent never removes a Budget, so it only
/// pauses a Duty a Budget targets (#1012 decision 25).
pub async fn delete_by_agent(scope: &mut dyn DutyScope, id: Uuid) -> Result<()> {
	delete_as(scope, id, Deleter::Agent).await
}

async fn delete_as(scope: &mut dyn DutyScope, id: Uuid, deleter: Deleter) -> Result<()> {
	let duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::Delete).await?;
	let setters = scope.budget_setters(id).await?;
	if duties::budget_removal(deleter, scope.subject(), &setters)?
		== BudgetRemoval::NeedsBudgetManage
		&& !scope.manages_budgets().await?
	{
		return Err(Error::Invalid(duties::BUDGET_SET_BY_SOMEONE_ELSE.into()));
	}
	scope.delete(id).await
}

/// Names who may take over a Duty whose Requester left.
pub async fn name_successor(scope: &mut dyn DutyScope, id: Uuid, successor: &str) -> Result<Duty> {
	let mut duty = visible(scope, id, true).await?;
	permitted(scope, &duty, Change::NameSuccessor).await?;
	if !scope.is_person(successor).await? {
		return Err(Error::Invalid(
			"a successor must be a person of the Tenant".into(),
		));
	}
	duty.successor = Some(successor.to_owned());
	duty.updated_at = scope.now();
	scope.save(&duty).await?;
	Ok(duty)
}

pub async fn list(scope: &mut dyn DutyScope, listing: Listing) -> Result<Vec<Duty>> {
	match listing {
		Listing::Thread(thread) => {
			scope.require_thread(thread, "thread.read").await?;
		}
		Listing::Mine => {}
		Listing::Tenant => {
			if !scope.administers().await? {
				return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
			}
		}
		Listing::ScratchSpace(_) => {
			let mut seen = vec![];
			for duty in scope.list(listing).await? {
				if sees(scope, &duty).await? {
					seen.push(duty);
				}
			}
			return Ok(seen);
		}
	}
	scope.list(listing).await
}

pub async fn detail(scope: &mut dyn DutyScope, id: Uuid) -> Result<Detail> {
	let duty = visible(scope, id, false).await?;
	let ticks = scope.ticks(id, HISTORY_LIMIT).await?;
	let newer_agent_version = match &duty.definition.agent {
		Some(agent) => scope.newer_agent_version(agent).await?,
		None => None,
	};
	let (subject, administers) = actor(scope).await?;
	let may_edit = duties::permit(
		Actor {
			subject: &subject,
			administers,
		},
		duty.standing(),
		Change::Edit,
	)
	.is_ok();
	Ok(Detail {
		duty,
		ticks,
		newer_agent_version,
		may_edit,
		may_administer: administers,
	})
}

/// What an Agent sends to the Duty tools. The Duty is set up for the person
/// at the root of the Run's chain, in the Run's Thread.
pub mod tool {
	use aidash_domain::{
		approval_rules::ApprovalMode,
		duties::{ModeChoice, Trigger, TriggerChoice},
		registry::EntityRef,
	};
	use schemars::JsonSchema;
	use serde::Deserialize;
	use uuid::Uuid;

	#[derive(Debug, Clone, Deserialize, JsonSchema)]
	#[serde(deny_unknown_fields)]
	pub struct Create {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub playbook: Option<EntityRef>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub task_model: Option<aidash_domain::TaskModel>,
		/// A short name people see in the Duty list.
		pub title: String,
		/// What the Duty is for, written as a person would ask it; every Task
		/// it starts is asked this.
		pub mission: String,
		/// The checklist the Agent follows on every Task, if any.
		#[serde(default)]
		pub procedure: Option<String>,
		#[serde(default)]
		pub goal: Option<String>,
		/// The Agent version to start; this Run's own Agent when omitted.
		#[serde(default)]
		pub agent: Option<EntityRef>,
		/// When it wakes by the clock:
		/// `{"kind":"cron","expression":"0 9 * * 1-5","time_zone":"Asia/Tokyo"}`
		/// (minute hour day-of-month month day-of-week) or
		/// `{"kind":"interval","every_seconds":3600}`. Omit it for a Duty that
		/// wakes only on its other triggers.
		#[serde(default)]
		pub trigger: Option<Trigger>,
		/// The Approval Mode of its Runs; the person's own default when omitted.
		#[serde(default)]
		pub approval_mode: Option<ApprovalMode>,
		/// How late, in seconds, a tick missed while Aidash was down may still run.
		#[serde(default)]
		pub max_lateness_seconds: Option<i64>,
		/// Failed Tasks in a row after which the Duty pauses itself; 0 never
		/// pauses it. 3 when omitted.
		#[serde(default)]
		pub pause_after_failures: Option<i32>,
	}

	#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
	#[serde(deny_unknown_fields)]
	pub struct List {}

	#[derive(Debug, Clone, Deserialize, JsonSchema)]
	#[serde(deny_unknown_fields)]
	pub struct Update {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub playbook: Option<EntityRef>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		pub task_model: Option<aidash_domain::TaskModel>,
		pub duty_id: Uuid,
		#[serde(default)]
		pub title: Option<String>,
		#[serde(default)]
		pub mission: Option<String>,
		#[serde(default)]
		pub procedure: Option<String>,
		#[serde(default)]
		pub goal: Option<String>,
		#[serde(default)]
		pub agent: Option<EntityRef>,
		/// A new time trigger, or `{"kind":"none"}` to remove it.
		#[serde(default)]
		pub trigger: Option<TriggerChoice>,
		/// `default` returns to the person's own default mode.
		#[serde(default)]
		pub approval_mode: Option<ModeChoice>,
		#[serde(default)]
		pub max_lateness_seconds: Option<i64>,
		#[serde(default)]
		pub pause_after_failures: Option<i32>,
	}

	/// What `duty_delete` does.
	#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
	#[serde(rename_all = "snake_case")]
	pub enum Removal {
		#[default]
		Delete,
		/// Keep the Duty but stop it firing until the person resumes it.
		Pause,
	}

	#[derive(Debug, Clone, Deserialize, JsonSchema)]
	#[serde(deny_unknown_fields)]
	pub struct Delete {
		pub duty_id: Uuid,
		#[serde(default)]
		pub action: Removal,
	}

	/// An event for a Duty on another Node (#1013). Its Requester set up a
	/// `node_event` trigger and gave you the Node and the trigger's id.
	#[derive(Debug, Clone, Deserialize, JsonSchema)]
	#[serde(deny_unknown_fields)]
	pub struct Notify {
		/// The address of the Node the Duty is on, such as
		/// `aidash://deployment/quiet-falcon-4f8k2m1z`.
		pub node_id: String,
		/// The id of the Duty's `node_event` trigger.
		pub trigger_id: Uuid,
		/// The event: JSON of at most 256 KiB. The Duty reads it as data.
		#[serde(default)]
		pub payload: serde_json::Value,
	}

	/// Emit an event on a topic of a Node in this Tenant (#1656, ADR 0214).
	#[derive(Debug, Clone, Deserialize, JsonSchema)]
	#[serde(deny_unknown_fields)]
	pub struct EventEmit {
		/// Topic name on the target Node (1 to 256 bytes).
		pub topic: String,
		/// Target Node name in this Tenant; defaults to the calling Run's Node.
		#[serde(default)]
		pub node: Option<String>,
		/// The event payload: JSON of at most 256 KiB. The receiving Duty reads it as data.
		#[serde(default)]
		pub payload: serde_json::Value,
		/// Correlation / deduplication key for `latest_per_key` or Delayed Event upserts.
		#[serde(default)]
		pub key: Option<String>,
		/// Optional RFC 3339 timestamp to schedule a Delayed Event (#1656).
		#[serde(default)]
		pub deliver_at: Option<chrono::DateTime<chrono::Utc>>,
	}

	/// Cancel a scheduled Delayed Event identified by `(node, topic, key)` (#1656).
	#[derive(Debug, Clone, Deserialize, JsonSchema)]
	#[serde(deny_unknown_fields)]
	pub struct EventCancel {
		pub topic: String,
		#[serde(default)]
		pub node: Option<String>,
		pub key: String,
	}
}

#[cfg(test)]
mod tests;
