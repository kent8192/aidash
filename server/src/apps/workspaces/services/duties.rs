//! Duties (#1011, ADR 0142; from the Schedules of #557, ADR 0134):
//! authorized operations for people and Agents, the pass every replica runs
//! for Duties whose time trigger is due, and the notices the bell shows.
use super::access::Lease;
use crate::apps::workspaces::models::Publisher;
use crate::apps::workspaces::repositories::{
	duties::{self as repository, Filter, Stop},
	duty_seats,
	scratch::{NativeScratchServices, ScratchAdapter},
};
use crate::apps::workspaces::serializers::duties::{DetailView, DutyNotice, DutyView, NoticesView};
use crate::{
	Error, Result,
	apps::execution::repositories::store::DutyTaskStart,
	authorization::{
		access::Access,
		identity::{Actor, SubjectIdentity},
	},
	federation::Federation,
	store::Store,
};
use aidash_application::duties::{self as app, DutyScope, Listing, Origin};
use aidash_domain::{
	approval_rules::{ApprovalMode, MODE_RESOURCE},
	duties::{self, Claim, Definition, Duty, Halt, Patch, Tick, TickStatus},
	nodes::NodeName,
	policy::SubjectKind,
	registry::{EntityRef, Search},
	tenancy::TenantName,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

/// The person acting in one Duty transaction.
pub(crate) struct Adapter<'a> {
	pub access: &'a mut Access,
	pub store: &'a Store,
	pub scratch_policy: &'a crate::config::ScratchOperatorPolicy,
	pub now: DateTime<Utc>,
}

fn tenant(access: &Access) -> String {
	access.identity.tenant.clone()
}

/// Where a Thread is, deleted or not: a deleted Thread keeps its row.
struct ThreadPlace {
	node: String,
	scratch_space_id: Uuid,
	deleted_at: Option<DateTime<Utc>>,
}

impl Adapter<'_> {
	async fn thread_place(&mut self, thread: Uuid) -> Result<ThreadPlace> {
		use reinhardt::query::QueryStatementBuilder as _;
		use reinhardt::query::{Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query};
		let tenant = tenant(self.access);
		let (node, scratch_space_id, deleted_at): (String, Uuid, Option<DateTime<Utc>>) =
			crate::database::native::query_as(
				&Query::select()
					.column(Alias::new("node"))
					.column(Alias::new("scratch_space_id"))
					.column(Alias::new("deleted_at"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("id").eq(Expr::value(thread)))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["node", "scratch_space_id", "deleted_at"])
			.fetch_optional(&mut **self.access.tx)
			.await?
			.ok_or_else(|| Error::NotFound("thread".into()))?;
		Ok(ThreadPlace {
			node,
			scratch_space_id,
			deleted_at,
		})
	}

	async fn validate_goal(&mut self, definition: &Definition) -> Result<()> {
		if definition.goal.is_none() {
			return Ok(());
		}
		if let Some(agent) = &definition.agent {
			crate::apps::identity::services::catalog::entry(self.access, agent, "agent.execute")
				.await?;
		}
		aidash_domain::goal::validate_goal(definition.goal.as_deref()).map_err(Into::into)
	}

	/// A Duty's named Scratch Space must be one its Requester may pick for a
	/// new Thread on the Duty's Node, as the Thread start form checks it
	/// (#1274).
	async fn validate_scratch(&mut self, duty: &Duty) -> Result<()> {
		let Some(space) = duty.definition.scratch_space_id else {
			return Ok(());
		};
		let place = self.thread_place(duty.thread_id).await?;
		let node = aidash_domain::nodes::NodeName::parse(&place.node)?;
		let mut services = NativeScratchServices {
			policy: self.scratch_policy,
		};
		let mut scope = ScratchAdapter {
			access: self.access,
			services: &mut services,
			person_override: None,
		};
		aidash_application::scratch::select_for_thread(&mut scope, &node, Some(space), self.now)
			.await?;
		Ok(())
	}

	/// Every Script tool version the Duty newly names must be one its Requester
	/// may call on the Duty's Node (#1657 d3, d10). A later withdrawal of its
	/// approval stops the call, not an edit of the Duty.
	async fn validate_script_tools(
		&mut self,
		duty: &Duty,
		before: Option<&Definition>,
	) -> Result<()> {
		use crate::apps::registry::services::script_calls;
		let named: std::collections::BTreeSet<&str> = before
			.into_iter()
			.flat_map(Definition::script_tools)
			.collect();
		let added: std::collections::BTreeSet<&str> = duty
			.definition
			.script_tools()
			.filter(|tool| !named.contains(tool))
			.collect();
		if added.is_empty() {
			return Ok(());
		}
		let place = self.thread_place(duty.thread_id).await?;
		self.access
			.set_node(aidash_domain::nodes::NodeName::parse(&place.node)?);
		for tool in added {
			script_calls::callable(self.access, &duties::scripts::script_tool(tool)?).await?;
		}
		Ok(())
	}

	/// Opens a Duty's own Thread at `place`, created by the Requester, with
	/// the Duty's title and its mission as the first message, as a person's
	/// request is in a Thread a person opens, followed by `note`.
	async fn open_in(
		&mut self,
		id: Uuid,
		place: &ThreadPlace,
		definition: &Definition,
		note: Option<&str>,
	) -> Result<Uuid> {
		let tenant = tenant(self.access);
		let node = aidash_domain::nodes::NodeName::parse(&place.node)?;
		let requester = self.subject().to_owned();
		let thread = self
			.store
			.create_thread_in(
				&mut self.access.tx,
				crate::apps::execution::repositories::store::ThreadInsert {
					card_thread_id: None,
					id,
					tenant: &tenant,
					node: &node,
					title: definition.title.trim(),
					scratch_space_id: place.scratch_space_id,
					created_by: &requester,
					completion_review: definition.completion_review,
				},
			)
			.await?;
		self.store
			.record_thread_tenant_in(&mut self.access.tx, thread.id, &tenant, &requester)
			.await?;
		let mut first = format!("{}\n\n{}", definition.title.trim(), definition.mission);
		if let Some(note) = note {
			first.push_str("\n\n");
			first.push_str(note);
		}
		crate::apps::workspaces::models::Message::publish_message(
			&mut *self.access.tx,
			crate::apps::workspaces::models::NewMessage {
				thread: thread.id,
				sender: &requester,
				content: &first,
				key: Some(&format!("duty-mission:{}", thread.id)),
				publisher: Publisher::Person,
				cause: None,
			},
			aidash_domain::provenance::Audience::Thread(thread.id),
		)
		.await?;
		Ok(thread.id)
	}
}

#[async_trait::async_trait]
impl DutyScope for Adapter<'_> {
	fn subject(&self) -> &str {
		&self.access.identity.subject
	}
	async fn requester_credential(&mut self) -> aidash_application::Result<Uuid> {
		let (tenant, subject) = (tenant(self.access), self.subject().to_owned());
		Ok(
			repository::mapping_credential(&mut *self.access.tx, &tenant, &subject)
				.await?
				.unwrap_or(self.access.identity.credential_id),
		)
	}
	async fn created_by(
		&mut self,
		run: Uuid,
		key: &str,
	) -> aidash_application::Result<Option<Duty>> {
		let tenant = tenant(self.access);
		Ok(repository::created_by(&mut *self.access.tx, &tenant, run, key).await?)
	}
	fn now(&self) -> DateTime<Utc> {
		self.now
	}
	async fn require_thread(
		&mut self,
		thread: Uuid,
		action: &str,
	) -> aidash_application::Result<()> {
		let resource = self.access.thread(thread).await?;
		self.access.require(&resource, action).await?;
		Ok(())
	}
	async fn sees_thread(&mut self, thread: Uuid) -> aidash_application::Result<bool> {
		let resource = match self.access.thread(thread).await {
			Ok(resource) => resource,
			Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => {
				return Ok(false);
			}
			Err(error) => return Err(error.into()),
		};
		Ok(self.access.decide(&resource, "thread.read").await?)
	}
	async fn administers(&mut self) -> aidash_application::Result<bool> {
		let resource = self
			.access
			.resource("tenant", tenant(self.access), json!({}));
		Ok(self.access.decide(&resource, duties::ADMINISTER).await?)
	}
	async fn mode_allowed(&mut self, mode: ApprovalMode) -> aidash_application::Result<bool> {
		if let Some((action, id)) = mode.policy_requirement() {
			let target = self.access.resource(MODE_RESOURCE, id, json!({}));
			if !self.access.decide(&target, action).await? {
				return Ok(false);
			}
		}
		if mode == ApprovalMode::Bypass {
			let (tenant, subject) = (tenant(self.access), self.subject().to_owned());
			let preference = crate::apps::identity::repositories::approval_preferences::preference(
				&mut *self.access.tx,
				&tenant,
				&subject,
			)
			.await?;
			// As for a Thread's mode: the person accepted the risk of Bypass first.
			return Ok(preference.is_some_and(|row| row.bypass_accepted_at.is_some()));
		}
		Ok(true)
	}
	async fn require_playbook(&mut self, reference: &EntityRef) -> aidash_application::Result<()> {
		let playbook = crate::authorization::execution::conductor::validated_playbook(
			self.access,
			self.store,
			reference,
		)
		.await?;
		// Every Task's team must be one a Duty may start. An Open Seat has no
		// as-written form, so a Playbook with one is refused here.
		let tasks = playbook
			.task_plan()
			.map_err(aidash_application::Error::InvalidDocument)?;
		for document in tasks.tasks.iter().filter_map(|task| task.topology.as_ref()) {
			for participant in &document.participants {
				if let aidash_domain::topology::Participant::Agent { agent, .. }
				| aidash_domain::topology::Participant::ExternalAgent {
					external_agent: agent,
					..
				} = participant && let Some(reason) =
					aidash_domain::identity::tenant_administration::duty_agent_refusal(
						"",
						Some(aidash_domain::marketplace::definitions::reference_parts(agent).0),
					) {
					return Err(aidash_application::Error::Invalid(reason.into()));
				}
			}
		}
		Ok(())
	}
	async fn require_conductor(
		&mut self,
		selection: Option<&aidash_domain::TaskModel>,
	) -> aidash_application::Result<()> {
		conductor_model(self.access, selection).await?;
		Ok(())
	}
	async fn require_agent(
		&mut self,
		agent: &EntityRef,
		selection: Option<&aidash_domain::TaskModel>,
	) -> aidash_application::Result<()> {
		let entry =
			crate::apps::identity::services::catalog::entry(self.access, agent, "agent.execute")
				.await?;
		let caller = self.access.subjects.clone();
		let address = self.access.catalog_address().await?;
		self.access.subjects.push(aidash_domain::qualified_agent(
			&address,
			&agent.id,
			&agent.version,
		));
		let admitted: crate::Result<()> = async {
			use crate::apps::registry::repositories::bindings::{authorized, check_task_model};
			check_task_model(self.store, false, self.access, &entry, selection, &caller).await?;
			if selection.is_some() && entry.config["model"].is_null() {
				authorized(
					selection,
					self.access,
					&entry,
					false,
					self.store.provider_credentials.is_some(),
				)
				.await?;
			}
			Ok(())
		}
		.await;
		self.access.subjects = caller;
		admitted?;
		use reinhardt::query::QueryStatementBuilder as _;
		// A generated agent staffs only the Duties of the person whose chain
		// generated it, while it is live (#1012 decision 49); anyone else
		// needs a person's Catalog Approval of an agent of their own.
		let (tenant, subject) = (tenant(self.access), self.subject().to_owned());
		let refused: bool = crate::database::native::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(EXISTS (SELECT 1 FROM generation_requests WHERE tenant = ? AND agent_id = ? AND agent_version = ?) AND NOT EXISTS (SELECT 1 FROM generation_requests WHERE tenant = ? AND agent_id = ? AND agent_version = ? AND root_subject = ? AND status = 'ACTIVE' AND expires_at > CLOCK_TIMESTAMP() AND foreign_intent IS NULL))".to_owned(),
					vec![
						reinhardt::query::Expr::value(tenant.clone()).into(),
						reinhardt::query::Expr::value(agent.id.clone()).into(),
						reinhardt::query::Expr::value(agent.version.clone()).into(),
						reinhardt::query::Expr::value(tenant).into(),
						reinhardt::query::Expr::value(agent.id.clone()).into(),
						reinhardt::query::Expr::value(agent.version.clone()).into(),
						reinhardt::query::Expr::value(subject).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.scalar_one(&mut **self.access.tx)
		.await?;
		if refused {
			return Err(aidash_application::Error::Invalid(
				"a generated agent works only for the person whose request generated it, while it is live".into(),
			));
		}
		Ok(())
	}
	async fn newer_agent_version(
		&mut self,
		agent: &EntityRef,
	) -> aidash_application::Result<Option<String>> {
		let Ok(current) = semver::Version::parse(&agent.version) else {
			return Ok(None);
		};
		let entries = crate::apps::identity::services::catalog::list_in(
			self.access,
			&Search {
				kind: Some("agent".into()),
				..Search::default()
			},
		)
		.await?;
		Ok(entries
			.into_iter()
			.filter(|entry| entry.id == agent.id)
			.filter_map(|entry| semver::Version::parse(&entry.version).ok())
			.filter(|version| *version > current)
			.max()
			.map(|version| version.to_string()))
	}
	async fn is_person(&mut self, subject: &str) -> aidash_application::Result<bool> {
		Ok(self
			.access
			.snapshot
			.bundle
			.subjects
			.get(subject)
			.is_some_and(|subject| subject.enabled && subject.kind == SubjectKind::User))
	}
	async fn tier_cap(&mut self) -> aidash_application::Result<Option<u32>> {
		let tenant = tenant(self.access);
		Ok(self
			.store
			.schedule_tier
			.duties(&TenantName::new(&tenant)?)
			.await?)
	}
	async fn count(&mut self) -> aidash_application::Result<i64> {
		let tenant = tenant(self.access);
		Ok(repository::count(&mut *self.access.tx, &tenant).await?)
	}
	async fn open_thread(
		&mut self,
		from: Uuid,
		definition: &Definition,
	) -> aidash_application::Result<Uuid> {
		let mut place = self.thread_place(from).await?;
		let tenant = tenant(self.access);
		place.scratch_space_id = crate::apps::workspaces::repositories::scratch::default_space_id(
			&mut **self.access.tx,
			&tenant,
			&place.node,
		)
		.await?;
		Ok(self
			.open_in(Uuid::new_v4(), &place, definition, None)
			.await?)
	}
	async fn open_thread_in(
		&mut self,
		node: &NodeName,
		definition: &Definition,
	) -> aidash_application::Result<Uuid> {
		let tenant = tenant(self.access);
		let default_space = crate::apps::workspaces::repositories::scratch::default_space_id(
			&mut **self.access.tx,
			&tenant,
			node.as_str(),
		)
		.await?;
		// As a Thread a person starts there: they may use the Node and its space.
		let mut services = NativeScratchServices {
			policy: self.scratch_policy,
		};
		let mut scope = ScratchAdapter {
			access: self.access,
			services: &mut services,
			person_override: None,
		};
		let scratch_space_id = aidash_application::scratch::select_for_thread(
			&mut scope,
			node,
			Some(default_space),
			self.now,
		)
		.await?;
		let id = Uuid::new_v4();
		let person = self.subject().to_owned();
		let resource =
			self.access
				.resource("thread", id, json!({"owner": person, "thread_id": id}));
		self.access.require(&resource, "thread.create").await?;
		let place = ThreadPlace {
			node: node.as_str().to_owned(),
			scratch_space_id,
			deleted_at: None,
		};
		Ok(self.open_in(id, &place, definition, None).await?)
	}
	async fn require_scratch_space(&mut self, duty: &Duty) -> aidash_application::Result<()> {
		// The Duty already names this space, so a space that is gone, or that
		// the Requester left, is refused naming it, as its stop did (#1377).
		// A newly chosen space stays a bare refusal, so nobody learns the name
		// of a space they were never allowed to use.
		if let Some(space) = duty.definition.scratch_space_id {
			let tenant = tenant(self.access);
			if let Some(reason) = crate::apps::workspaces::repositories::scratch::read(
				&mut **self.access.tx,
				&tenant,
				space,
			)
			.await?
			.and_then(|space| space.duty_refusal(&duty.requester))
			{
				return Err(aidash_application::Error::Invalid(reason));
			}
		}
		Ok(self.validate_scratch(duty).await?)
	}
	async fn thread_deleted_at(
		&mut self,
		thread: Uuid,
	) -> aidash_application::Result<Option<DateTime<Utc>>> {
		Ok(self.thread_place(thread).await?.deleted_at)
	}
	async fn reopen_thread(
		&mut self,
		deleted: Uuid,
		deleted_at: DateTime<Utc>,
		definition: &Definition,
	) -> aidash_application::Result<Uuid> {
		// Reopen the Duty in the same Node, in its default Scratch Space, where
		// a Duty's Tasks work (ADR 0162).
		let place = self.thread_place(deleted).await?;
		let tenant = tenant(self.access);
		let person = self.subject().to_owned();
		let node = aidash_domain::nodes::NodeName::parse(&place.node)?;
		let default_space = crate::apps::workspaces::repositories::scratch::default_space_id(
			&mut **self.access.tx,
			&tenant,
			&place.node,
		)
		.await?;
		let mut services = NativeScratchServices {
			policy: self.scratch_policy,
		};
		let mut scope = ScratchAdapter {
			access: self.access,
			services: &mut services,
			person_override: None,
		};
		let selection = aidash_application::scratch::select_for_thread(
			&mut scope,
			&node,
			Some(default_space),
			self.now,
		)
		.await;
		let scratch_space_id = match selection {
			Ok(id) => id,
			// Explain why the replacement cannot open, as before the default
			// space replaced the deleted Thread's own one (#991, ADR 0145).
			Err(
				error @ (aidash_application::Error::ForbiddenBecause(_)
				| aidash_application::Error::NotFound(_)),
			) => {
				let space = crate::apps::workspaces::repositories::scratch::read(
					&mut **self.access.tx,
					&tenant,
					default_space,
				)
				.await?;
				let reason = match space {
					None => "the Node's default Scratch Space no longer exists",
					Some(space) if space.state != aidash_domain::scratch::ScratchState::Active => {
						"the Node's default Scratch Space can no longer be used"
					}
					Some(space) if !space.may_use(&person) => {
						"the Duty's new Thread opens in the Node's default Scratch Space, which you \
						 cannot use"
					}
					Some(_) if error.is_forbidden() => {
						"the Node's default Scratch Space cannot be used with the current Node access \
						 or execution policy"
					}
					Some(_) => return Err(error),
				};
				return Err(aidash_application::Error::Invalid(reason.into()));
			}
			Err(error) => return Err(error),
		};
		let place = ThreadPlace {
			scratch_space_id,
			..place
		};
		let note = format!(
			"The Duty's previous Thread was deleted at {}.",
			deleted_at.format("%Y-%m-%d %H:%M UTC")
		);
		let id = Uuid::new_v4();
		let resource =
			self.access
				.resource("thread", id, json!({"owner": person, "thread_id": id}));
		self.access.require(&resource, "thread.create").await?;
		Ok(self.open_in(id, &place, definition, Some(&note)).await?)
	}
	async fn bind_replacement_thread(
		&mut self,
		duty: &Duty,
		deleted: Uuid,
	) -> aidash_application::Result<()> {
		let tenant = tenant(self.access);
		repository::bind_replacement_thread(&mut *self.access.tx, &tenant, duty, deleted).await?;
		self.access.tx.forget_thread_owner(deleted);
		self.access.tx.forget_thread_owner(duty.thread_id);
		Ok(())
	}
	async fn insert(&mut self, duty: &Duty) -> aidash_application::Result<()> {
		self.validate_goal(&duty.definition).await?;
		self.validate_scratch(duty).await?;
		self.validate_script_tools(duty, None).await?;
		let tenant = tenant(self.access);
		repository::insert(&mut *self.access.tx, &tenant, duty).await?;
		// Every script version is kept with its author and time (#1011).
		let author = self.subject().to_owned();
		crate::apps::workspaces::repositories::duty_scripts::save_versions(
			&mut *self.access.tx,
			&tenant,
			None,
			duty,
			(&author, self.now),
		)
		.await?;
		Ok(())
	}
	async fn load_for_update(&mut self, id: Uuid) -> aidash_application::Result<Duty> {
		let tenant = tenant(self.access);
		repository::load(&mut *self.access.tx, &tenant, id, true)
			.await?
			.ok_or_else(|| aidash_application::Error::NotFound("duty not found".into()))
	}
	async fn load(&mut self, id: Uuid) -> aidash_application::Result<Duty> {
		let tenant = tenant(self.access);
		repository::load(&mut *self.access.tx, &tenant, id, false)
			.await?
			.ok_or_else(|| aidash_application::Error::NotFound("duty not found".into()))
	}
	async fn save(&mut self, duty: &Duty) -> aidash_application::Result<()> {
		let tenant = tenant(self.access);
		let before = repository::load(&mut *self.access.tx, &tenant, duty.id, false).await?;
		if before.as_ref().is_none_or(|before| {
			before.definition.goal != duty.definition.goal
				|| before.definition.task_model != duty.definition.task_model
				|| before.definition.agent != duty.definition.agent
		}) {
			self.validate_goal(&duty.definition).await?;
		}
		if before.as_ref().is_none_or(|before| {
			before.definition.scratch_space_id != duty.definition.scratch_space_id
		}) {
			self.validate_scratch(duty).await?;
		}
		self.validate_script_tools(duty, before.as_ref().map(|before| &before.definition))
			.await?;
		repository::save(&mut *self.access.tx, &tenant, duty).await?;
		let author = self.subject().to_owned();
		crate::apps::workspaces::repositories::duty_scripts::save_versions(
			&mut *self.access.tx,
			&tenant,
			before.as_ref().map(|before| &before.definition),
			duty,
			(&author, self.now),
		)
		.await?;
		Ok(())
	}
	async fn delete(&mut self, id: Uuid) -> aidash_application::Result<()> {
		let tenant = tenant(self.access);
		repository::delete(&mut *self.access.tx, &tenant, id).await?;
		Ok(())
	}
	async fn hand_over(&mut self, duty: &Duty, successor: &str) -> aidash_application::Result<()> {
		let tenant = tenant(self.access);
		// Only a Thread the Duty opened is its own to hand over; a Thread it
		// was registered in stays its owner's. A deleted one is replaced on
		// the successor's first edit or resume instead (ADR 0145).
		if duty.origin_thread_id.is_some()
			&& self
				.thread_place(duty.thread_id)
				.await?
				.deleted_at
				.is_none()
		{
			repository::take_over_thread(&mut *self.access.tx, &tenant, duty.thread_id, successor)
				.await?;
			self.access.tx.forget_thread_owner(duty.thread_id);
		}
		crate::apps::workspaces::repositories::duty_events::drop_bookings(
			&mut *self.access.tx,
			&tenant,
			duty.id,
		)
		.await?;
		Ok(())
	}
	async fn budget_setters(&mut self, duty: Uuid) -> aidash_application::Result<Vec<String>> {
		let tenant = tenant(self.access);
		Ok(repository::budget_setters(&mut *self.access.tx, &tenant, duty).await?)
	}
	async fn manages_budgets(&mut self) -> aidash_application::Result<bool> {
		let resource = self
			.access
			.resource("tenant", tenant(self.access), json!({}));
		Ok(self
			.access
			.decide(
				&resource,
				aidash_domain::identity::tenant_administration::BUDGET_MANAGE,
			)
			.await?)
	}
	async fn list(&mut self, listing: Listing) -> aidash_application::Result<Vec<Duty>> {
		let (tenant, subject) = (tenant(self.access), self.subject().to_owned());
		let filter = match listing {
			Listing::Thread(thread) => {
				let resource = self.access.thread(thread).await?;
				Filter::Thread(
					thread,
					serde_json::from_value(resource.attributes["duty_id"].clone())?,
				)
			}
			Listing::Mine => Filter::Mine(&subject),
			Listing::Tenant => Filter::Tenant,
			Listing::ScratchSpace(space) => Filter::ScratchSpace(space),
		};
		Ok(repository::list(&mut *self.access.tx, &tenant, filter).await?)
	}
	async fn ticks(&mut self, id: Uuid, limit: u32) -> aidash_application::Result<Vec<Tick>> {
		let tenant = tenant(self.access);
		Ok(repository::ticks(&mut *self.access.tx, &tenant, id, limit).await?)
	}
}

/// Script versions a Duty's page shows.
const SCRIPT_VERSIONS: u32 = 20;

/// What a person asks of the Duties API.
pub(crate) enum Operation {
	Create(Uuid, Definition),
	List(Listing),
	Read(Uuid),
	Update(Uuid, Patch),
	Pause(Uuid),
	Resume(Uuid),
	Delete(Uuid),
	Successor(Uuid, String),
	TakeOver(Uuid),
	RunNow(Uuid),
	Notices,
}

/// Duties as the viewer sees them, each saying whether its own Thread was
/// deleted (ADR 0145).
async fn views(
	scope: &mut Adapter<'_>,
	duties: Vec<Duty>,
	viewer: &str,
	administers: bool,
) -> Result<Vec<DutyView>> {
	let tenant = tenant(scope.access);
	let threads: Vec<Uuid> = duties.iter().map(|duty| duty.thread_id).collect();
	let ids: Vec<Uuid> = duties.iter().map(|duty| duty.id).collect();
	let deleted = repository::deleted_threads(&mut *scope.access.tx, &tenant, &threads).await?;
	let seats = crate::apps::workspaces::repositories::duty_seats::created_among(
		&mut *scope.access.tx,
		&tenant,
		&ids,
	)
	.await?;
	Ok(duties
		.into_iter()
		.map(|duty| {
			DutyView::new(duty, viewer, administers)
				.with_deleted(&deleted)
				.with_document_seats(&seats)
		})
		.collect())
}

pub(crate) async fn view(
	scope: &mut Adapter<'_>,
	duty: Duty,
	viewer: &str,
	administers: bool,
) -> Result<DutyView> {
	let tenant = tenant(scope.access);
	let deleted =
		repository::deleted_threads(&mut *scope.access.tx, &tenant, &[duty.thread_id]).await?;
	let seats = crate::apps::workspaces::repositories::duty_seats::created_among(
		&mut *scope.access.tx,
		&tenant,
		&[duty.id],
	)
	.await?;
	Ok(DutyView::new(duty, viewer, administers)
		.with_deleted(&deleted)
		.with_document_seats(&seats))
}

async fn one(
	scope: &mut Adapter<'_>,
	duty: Duty,
	viewer: &str,
	administers: bool,
) -> Result<Value> {
	Ok(serde_json::to_value(
		view(scope, duty, viewer, administers).await?,
	)?)
}

/// Runs one person's operation in one transaction.
///
/// One boxed future for every endpoint here, so that each handler does not
/// carry all operations in its own type (#2245).
pub(crate) fn execute(
	f: &Federation,
	actor: Actor,
	op: Operation,
) -> futures_util::future::BoxFuture<'_, Result<Value>> {
	Box::pin(execute_inner(f, actor, op))
}

async fn execute_inner(f: &Federation, actor: Actor, op: Operation) -> Result<Value> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			if let Operation::RunNow(id) = op {
				return run_now(outside, f, &identity, id).await;
			}
			Access::scoped(outside, &f.store, &identity, async |access| {
				let now = Utc::now();
				let mut scope = Adapter {
					access,
					store: &f.store,
					scratch_policy: &f.config.scratch_policy,
					now,
				};
				let mine = scope.subject().to_owned();
				let administers = scope.administers().await?;
				let edited = match &op {
					Operation::Update(id, _)
					| Operation::Successor(id, _)
					| Operation::TakeOver(id) => Some(*id),
					_ => None,
				};
				if let Some(id) = edited {
					let tenant = tenant(scope.access);
					if crate::apps::knowledge::repositories::memory_enrollment::managed_duty(
						&mut *scope.access.tx,
						&tenant,
						id,
					)
					.await?
					{
						app::detail(&mut scope, id).await?;
						return Err(Error::Conflict("Built-in Memory manages this Duty".into()));
					}
				}
				Ok(match op {
					Operation::Create(thread, definition) => {
						let duty =
							app::register(&mut scope, thread, definition, Origin::Person).await?;
						one(&mut scope, duty, &mine, administers).await?
					}
					Operation::List(listing) => {
						let duties = app::list(&mut scope, listing).await?;
						serde_json::to_value(views(&mut scope, duties, &mine, administers).await?)?
					}
					Operation::Read(id) => {
						let detail = app::detail(&mut scope, id).await?;
						let tenant = tenant(scope.access);
						let deleted = repository::deleted_threads(
							&mut *scope.access.tx,
							&tenant,
							&[detail.duty.thread_id],
						)
						.await?;
						let seats =
							crate::apps::workspaces::repositories::duty_seats::created_among(
								&mut *scope.access.tx,
								&tenant,
								&[detail.duty.id],
							)
							.await?;
						let versions =
							crate::apps::workspaces::repositories::duty_scripts::versions(
								&mut *scope.access.tx,
								&tenant,
								detail.duty.id,
								SCRIPT_VERSIONS,
							)
							.await?;
						// A later version of its template is offered, never applied
						// (#1011 D4).
						let template_update = match &detail.duty.template {
							Some(source) => {
								crate::apps::marketplace::services::duty_templates::newer(
									scope.access,
									f.store.deployment.as_str(),
									source,
								)
								.await?
							}
							None => None,
						};
						let waiting =
							crate::apps::workspaces::repositories::duty_events::waiting_stats(
								&mut *scope.access.tx,
								&tenant,
								detail.duty.id,
							)
							.await?;
						let mut shown = DetailView::new(detail, &mine, versions, template_update)
							.with_waiting(waiting);
						shown.duty = shown
							.duty
							.with_deleted(&deleted)
							.with_document_seats(&seats);
						serde_json::to_value(shown)?
					}
					Operation::Update(id, patch) => {
						let duty = app::update(&mut scope, id, patch).await?;
						one(&mut scope, duty, &mine, administers).await?
					}
					Operation::Pause(id) => {
						let duty = app::pause(&mut scope, id).await?;
						one(&mut scope, duty, &mine, administers).await?
					}
					Operation::Resume(id) => {
						let duty = app::resume(&mut scope, id).await?;
						one(&mut scope, duty, &mine, administers).await?
					}
					Operation::Delete(id) => {
						app::delete(&mut scope, id).await?;
						json!({"deleted": id})
					}
					Operation::Successor(id, successor) => {
						let duty = app::name_successor(&mut scope, id, &successor).await?;
						one(&mut scope, duty, &mine, administers).await?
					}
					Operation::TakeOver(id) => {
						let duty = app::take_over(&mut scope, id).await?;
						one(&mut scope, duty, &mine, administers).await?
					}
					Operation::Notices => serde_json::to_value(notices(&mut scope).await?)?,
					Operation::RunNow(_) => unreachable!("handled above"),
				})
			})
			.await
		},
	))
	.await
}

/// The Duties the bell tells this person about (#557 decision 25): their
/// own that stopped without anyone choosing it, those waiting for them as a
/// named successor, and, for holders of `duty.administer`, those waiting
/// for a successor. Also the Tasks their Duties started this week, whose
/// completion the bell shows without a toast (decision 26).
async fn notices(scope: &mut Adapter<'_>) -> Result<NoticesView> {
	let administers = scope.administers().await?;
	let subject = scope.subject().to_owned();
	let tenant = tenant(scope.access);
	let all = if administers {
		repository::list(&mut *scope.access.tx, &tenant, Filter::Tenant).await?
	} else {
		repository::list(&mut *scope.access.tx, &tenant, Filter::Mine(&subject)).await?
	};
	let stopped = all
		.iter()
		.filter(|duty| {
			duty.halt.is_some_and(|halt| {
				halt.notifies()
					&& (duty.requester == subject
						|| duty.successor.as_deref() == Some(subject.as_str())
						|| (administers && halt == Halt::RequesterLeft))
			})
		})
		.map(DutyNotice::of)
		.collect();
	let own: Vec<Uuid> = all
		.iter()
		.filter(|duty| duty.requester == subject)
		.map(|duty| duty.id)
		.collect();
	let scheduled_tasks = repository::recent_tasks(
		&mut *scope.access.tx,
		&tenant,
		&own,
		scope.now - Duration::days(7),
	)
	.await?;
	Ok(NoticesView {
		stopped,
		scheduled_tasks,
	})
}

/// A stable key for a tick, so a retried start reuses its message and Run.
fn tick_key(duty: Uuid, scheduled_at: DateTime<Utc>, part: &str) -> Uuid {
	let digest = crate::registry::digest(&json!(["duty_tick", duty, scheduled_at, part]));
	let mut bytes = [0_u8; 16];
	for (index, byte) in bytes.iter_mut().enumerate() {
		*byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16).unwrap_or_default();
	}
	uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// What a Task a Duty starts works on.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Work<'a> {
	/// The Duty's own work, done by the Agent, Playbook or Conductor it names.
	Target,
	/// Work its Router hands to the Conductor with this Goal (#1659).
	Conductor(&'a str),
	/// One of its scripts, which no model runs.
	Script(aidash_domain::duties::scripts::Role),
}

/// The model the Conductor of a Duty's Thread runs on: the Tenant's choice, else
/// the Duty's.
async fn conductor_model(
	access: &mut Access,
	selection: Option<&aidash_domain::TaskModel>,
) -> Result<aidash_domain::TaskModel> {
	let mut model = crate::apps::identity::repositories::conductor_model::read(
		&mut **access.tx,
		&access.identity.tenant,
	)
	.await?
	.or_else(|| selection.cloned())
	.ok_or(aidash_domain::TaskModelRefusal::TaskModelRequired)?;
	crate::authorization::catalog::pin_task_model(access, &mut model).await?;
	Ok(model)
}

/// The model Script Runner is staffed with, which it never calls: a document has
/// to name one for an Agent that names none.
async fn script_model(
	access: &mut Access,
	selection: Option<&aidash_domain::TaskModel>,
) -> Result<Option<aidash_domain::TaskModel>> {
	match conductor_model(access, selection).await {
		Ok(model) => Ok(Some(model)),
		Err(Error::TaskModel(aidash_domain::TaskModelRefusal::TaskModelRequired)) => Ok(None),
		Err(error) => Err(error),
	}
}

/// Opens one conducted Thread for this invocation and returns its Root Task.
async fn start(
	f: &Federation,
	lease: &mut Lease<'_>,
	duty: &Duty,
	key: (DateTime<Utc>, &str),
) -> Result<Uuid> {
	let description = duty.definition.mission.clone();
	let title = duty.definition.title.clone();
	start_with(f, lease, duty, key, (title, description), Work::Target).await
}

/// [`start`] with the Task title and description an event, a Router or a
/// script writes (#1011).
pub(crate) async fn start_with(
	f: &Federation,
	lease: &mut Lease<'_>,
	duty: &Duty,
	key: (DateTime<Utc>, &str),
	(title, description): (String, String),
	work: Work<'_>,
) -> Result<Uuid> {
	use crate::authorization::{catalog, execution::conductor};
	use aidash_application::threads::mutations;
	use aidash_domain::run_state::WaitingState;
	let duty_tenant = lease.access_mut().identity.tenant.clone();
	if crate::apps::knowledge::repositories::memory_enrollment::managed_duty(
		lease.tx(),
		&duty_tenant,
		duty.id,
	)
	.await?
	{
		return Err(Error::Conflict(
			"Built-in Memory dispatches this Duty".into(),
		));
	}
	if duty_seats::is_over(lease.tx(), &duty_tenant, duty.id).await? {
		return Err(Error::Conflict(
			"the Thread that holds this Duty ended, so the Duty starts nothing more".into(),
		));
	}
	let access = lease.access_mut();
	access.require_thread(duty.thread_id, "thread.read").await?;
	let place = Adapter {
		access,
		store: &f.store,
		scratch_policy: &f.config.scratch_policy,
		now: Utc::now(),
	}
	.thread_place(duty.thread_id)
	.await?;
	if place.deleted_at.is_some() {
		return Err(Error::NotFound("Duty Thread".into()));
	}
	let node = aidash_domain::nodes::NodeName::parse(&place.node)?;
	let mut scope = crate::bootstrap::thread_mutations(access, &f.store);
	scope.scratch_policy = Some(&f.config.scratch_policy);
	// Its Tasks work in the Duty's named space, or where its own Thread
	// works: the Node's default space (#1274).
	scope.requested_scratch = Some(
		duty.definition
			.scratch_space_id
			.unwrap_or(place.scratch_space_id),
	);
	scope.requested_completion_review = duty.definition.completion_review;
	let card = mutations::create(
		&mut scope,
		tick_key(duty.id, key.0, key.1),
		&title,
		Some(&node),
	)
	.await?;
	mutations::message(&mut scope, card.id, &description, Uuid::new_v4()).await?;
	let thread = card.id;
	let definition = &duty.definition;
	// "Run now" is an ordinary Run of the person who clicked it, in their own
	// mode; only a Task the Duty started carries the Duty's. The Duty's mode
	// is its Thread's mode for its Requester, so a Duty set back to the
	// default clears it (#557 decision 4).
	let scheduled = key.1.is_empty();
	if scheduled {
		let mode = definition.approval_mode;
		let access = lease.access_mut();
		let (tenant, subject) = (tenant(access), access.identity.subject.clone());
		crate::apps::identity::repositories::approval_preferences::set_thread_mode(
			&mut *access.tx,
			&tenant,
			&subject,
			thread,
			mode,
		)
		.await?;
	}
	let access = lease.access_mut();
	let script = match work {
		Work::Script(role) => Some(role),
		Work::Target | Work::Conductor(_) => None,
	};
	let goal = match work {
		Work::Conductor(goal) => Some(goal.to_owned()),
		Work::Target if definition.conductor => definition.goal.clone(),
		Work::Target | Work::Script(_) => None,
	};
	if let Some(goal) = goal {
		return hand_to_conductor(
			f,
			access,
			duty,
			&card,
			(title, description, goal),
			scheduled,
		)
		.await;
	}
	let (document, seat_instructions) = match &definition.playbook {
		_ if definition.conductor => {
			// Such a Duty has no Agent of its own to run its scripts.
			let agent = crate::apps::registry::services::script_calls::script_runner();
			let model = script_model(access, definition.task_model.as_ref()).await?;
			(
				Some(
					conductor::agent_document(
						access,
						&agent,
						model.as_ref(),
						"Run the Duty script locally for its Requester.",
					)
					.await?,
				),
				Default::default(),
			)
		}
		Some(reference) if script.is_some() => {
			use aidash_domain::{
				duties::scripts::{Program, Role},
				registry::bindings::builtin_agents,
			};
			conductor::validated_playbook(access, &f.store, reference).await?;
			// A Playbook may have only Node seats. Its Entry Points receive
			// business work only after routing, never the script invocation.
			let program = match script {
				Some(Role::Router) => definition.router_program(),
				Some(Role::Watcher) => definition.watcher_program().map(|(program, _)| program),
				None => None,
			}
			.ok_or_else(|| Error::Invalid("Duty has no such script".into()))?;
			let agent = match program {
				// Its command does not need the Agent's own tools (#1657).
				Program::Tool(_) => crate::apps::registry::services::script_calls::script_runner(),
				Program::Inline(script) => EntityRef {
					id: builtin_agents::IDS
						.into_iter()
						.find(|id| {
							builtin_agents::sandbox_tools(id)
								.iter()
								.any(|(tool, _)| *tool == script.language.operation())
						})
						.ok_or_else(|| {
							Error::Internal("no built-in Agent runs Duty scripts".into())
						})?
						.into(),
					version: builtin_agents::VERSION.into(),
				},
			};
			let model = script_model(access, definition.task_model.as_ref()).await?;
			(
				Some(
					conductor::agent_document(
						access,
						&agent,
						model.as_ref(),
						"Run the Duty script locally for its Requester.",
					)
					.await?,
				),
				Default::default(),
			)
		}
		Some(reference) => {
			let (playbook, _) = conductor::pin(
				access,
				f,
				thread,
				aidash_domain::threads::playbooks::ThreadPlaybooks::as_written(reference.clone()),
			)
			.await?;
			let document = playbook.single_topology();
			let instructions = document
				.as_ref()
				.map(|_| playbook.seat_instructions(&playbook.tasks[0].id))
				.unwrap_or_default();
			(document, instructions)
		}
		None => (
			Some(
				conductor::agent_document(
					access,
					definition
						.agent
						.as_ref()
						.ok_or_else(|| Error::Invalid("Duty has no team".into()))?,
					definition.task_model.as_ref(),
					"This Agent is registered to carry out the Duty.",
				)
				.await?,
			),
			Default::default(),
		),
	};
	let model = match conductor_model(access, definition.task_model.as_ref()).await {
		Err(Error::TaskModel(aidash_domain::TaskModelRefusal::TaskModelRequired)) => {
			let agent = catalog::entry(
				access,
				definition
					.agent
					.as_ref()
					.ok_or(aidash_domain::TaskModelRefusal::TaskModelRequired)?,
				"agent.execute",
			)
			.await?;
			let model = serde_json::from_value::<Option<EntityRef>>(agent.config["model"].clone())?
				.ok_or(aidash_domain::TaskModelRefusal::TaskModelRequired)?;
			let mut model = aidash_domain::TaskModel {
				model,
				reasoning_effort: None,
			};
			catalog::pin_task_model(access, &mut model).await?;
			model
		}
		model => model?,
	};
	let goal = definition.invocation_goal();
	let task = open_root(
		f,
		access,
		duty,
		&card,
		(title, description, goal.clone()),
		model,
		scheduled,
	)
	.await?;
	let mut run =
		crate::apps::execution::capabilities::services::endpoints::run_of_task(access, task.id)
			.await?;
	let handoff = match &document {
		Some(document) => {
			conductor::handoff_document(
				access,
				f,
				&run,
				&task,
				document,
				conductor::Handoff::Duty {
					goal: &goal,
					script,
					seat_instructions,
				},
				&thread.to_string(),
			)
			.await?
		}
		None => conductor::plan::commit_playbook_tasks(access, f, &run, "duty-start").await?,
	};
	if scheduled
		&& document.is_some()
		&& let Some(mode) = definition.approval_mode
	{
		conductor::set_participant_mode(access, thread, mode).await?;
	}
	// A Duty start always hands work off; its Run waits on what it handed.
	use aidash_domain::{TeamWaitCause, ToolContinuation, conductor_wait::AbandoningWait};
	let continuation = aidash_domain::ToolContinuation::decode_wait_receipt(
		aidash_domain::WaitReceipt::ConductorHandoff,
		&handoff,
	)
	.map_err(|error| Error::Invalid(error.to_string()))?;
	let (wait, tasks) = match &continuation {
		ToolContinuation::AwaitTeam(TeamWaitCause::Handoff { tasks, wait_tasks }) => (
			AbandoningWait::TeamWait,
			wait_tasks.as_ref().unwrap_or(tasks).clone(),
		),
		ToolContinuation::AwaitTeam(_) => (AbandoningWait::TeamWait, Vec::new()),
		ToolContinuation::AwaitSingleHandoff { task_id } => {
			(AbandoningWait::HandoffWait, vec![*task_id])
		}
		_ => return Err(Error::Invalid("expected a team or handoff wait".into())),
	};
	// The Card Writer verifies the wait like any other Conductor wait
	// (ADR 0240 §6): the Duty's Run is new, so no other transaction holds it.
	if let Some((denial, _)) = conductor::requests::conductor_wait(
		&f.store,
		&mut **access.tx,
		&run,
		true,
		Some(wait),
		&tasks,
	)
	.await?
	{
		return Err(Error::ConductorWaitDenied(denial));
	}
	continuation.install(&mut run.recovery);
	run.suspend(|resume| WaitingState::TaskWait {
		wake_at: Utc::now() + Duration::hours(1),
		cursor: 0,
		resume,
	})?;
	let pending = run.stored_pending()?;
	let changed = crate::database::lock_order::execute_update_for_mode(
		&mut **access.tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			use reinhardt::query::{Alias, Expr, ExprTrait as _};
			update
				.value(Alias::new("phase"), "WAITING")
				.value(Alias::new("pending"), pending)
				.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.and_where(Expr::col("revision").eq(run.revision));
		},
	)
	.await?;
	if changed != 1 {
		return Err(Error::Conflict("Duty Run changed".into()));
	}
	Ok(task.id)
}

/// Creates the Root Task of a Card a Duty opened and delegates it to the Card's
/// Conductor.
async fn open_root(
	f: &Federation,
	access: &mut Access,
	duty: &Duty,
	card: &aidash_domain::Thread,
	(title, description, goal): (String, String, String),
	model: aidash_domain::TaskModel,
	scheduled: bool,
) -> Result<aidash_domain::Task> {
	use aidash_application::threads::mutations::ConductedAdmission;
	access.require_thread(card.id, "task.create").await?;
	let creator = access.identity.subject.clone();
	let task = f
		.store
		.create_task_with_duty_in(
			&mut access.tx,
			card.id,
			&aidash_domain::NewTask {
				task_model: Some(model),
				title,
				description: format!("{description}\n\nProcedure: {}", duty.definition.procedure),
				goal: Some(goal),
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			&creator,
			None,
			Some(if scheduled {
				DutyTaskStart::Automatic(duty.id)
			} else {
				DutyTaskStart::Manual(duty.id)
			}),
		)
		.await?;
	// Webhook text is event data. Only a person can ask for @Card references.
	crate::bootstrap::thread_mutations(access, &f.store)
		.seal_root(card, "")
		.await?;
	let agent = EntityRef {
		id: aidash_domain::tool::conductor::ID.into(),
		version: aidash_domain::tool::conductor::VERSION.into(),
	};
	crate::authorization::execution::delegate_in(f, access, task.id, &agent).await?;
	Ok(task)
}

/// Hands work to the Conductor with a Goal nobody has to approve (#1659 decision
/// 1). Its Run starts at once and chooses the team, as in a Thread whose person
/// approved the Goal.
async fn hand_to_conductor(
	f: &Federation,
	access: &mut Access,
	duty: &Duty,
	card: &aidash_domain::Thread,
	request: (String, String, String),
	scheduled: bool,
) -> Result<Uuid> {
	let model = conductor_model(access, duty.definition.task_model.as_ref()).await?;
	Ok(open_root(f, access, duty, card, request, model, scheduled)
		.await?
		.id)
}

/// "Run now": an ordinary Run of the Duty as the person who clicked it,
/// recorded in its history (#557 decision 24).
async fn run_now(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
) -> Result<Value> {
	let now = Utc::now();
	let value = Access::scoped(outside, &f.store, identity, async |access| {
		let mut lease = Lease::from_borrowed(access);
		let tenant = identity.tenant.clone();
		let duty = repository::load(lease.tx(), &tenant, id, false)
			.await?
			.ok_or_else(|| Error::NotFound("duty not found".into()))?;
		let resource = lease.access_mut().thread(duty.thread_id).await?;
		if !lease.access_mut().decide(&resource, "thread.read").await? {
			return Err(Error::NotFound("duty not found".into()));
		}
		if let Some(reference) = &duty.definition.playbook {
			use aidash_application::ports::marketplace::{PlaybookRecallScope, RecalledDuty};
			let mut scope = crate::apps::marketplace::services::recalls::RecallScope {
				tx: lease.tx(),
				tenant: Some(&tenant),
			};
			if let Some(recall) = scope.recall_of(reference).await? {
				let reason = recall.refusal(reference);
				if duty.halt != Some(Halt::PlaybookUnusable)
					|| duty.halt_reason.as_deref() != Some(&reason)
				{
					scope
						.notice_recall(
							&RecalledDuty {
								id,
								tenant: tenant.clone(),
								requester: duty.requester.clone(),
								reference: reference.clone(),
							},
							&recall,
						)
						.await?;
				}
				// Commit the halt before returning the refusal. No Task has been created.
				return Ok(Err(Error::Invalid(reason)));
			}
		}
		// The Run is the clicker's, in the Duty's named space: say why they
		// cannot use it rather than refusing bare (#1377).
		if let Some(space) = duty.definition.scratch_space_id
			&& let Some(reason) = crate::apps::workspaces::repositories::scratch::read(
				&mut **lease.tx(),
				&tenant,
				space,
			)
			.await?
			.and_then(|space| match space.duty_refusal(&identity.subject) {
				// A deleted space is named, as the Duty's stop names it to
				// anyone who sees the Duty; membership is not theirs to learn.
				Some(_) if space.state == aidash_domain::scratch::ScratchState::Active => {
					Some("you cannot use the Duty's Scratch Space".to_owned())
				}
				other => other,
			}) {
			return Err(Error::Invalid(reason));
		}
		let task = start(f, &mut lease, &duty, (now, &identity.subject)).await?;
		repository::insert_tick(
			lease.tx(),
			&tenant,
			duty.thread_id,
			&Tick {
				id: Uuid::new_v4(),
				duty_id: duty.id,
				scheduled_at: now,
				recorded_at: now,
				status: TickStatus::Started,
				reason: None,
				task_id: Some(task),
				started_by: Some(identity.subject.clone()),
				conductor: duty.definition.conductor,
			},
		)
		.await?;
		let card = super::super::repositories::goals::task(&mut **lease.tx(), task, false).await?;
		Ok(Ok(json!({"task_id":task,"thread_id":card.thread_id})))
	})
	.await??;
	f.notify.notify_waiters();
	Ok(value)
}

/// What one scheduler pass did, for logs and tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pass {
	pub started: Vec<Uuid>,
	pub skipped: Vec<(Uuid, String)>,
	pub failed: Vec<(Uuid, String)>,
	pub stopped: Vec<(Uuid, Halt)>,
	pub settled: usize,
	/// Router and Watcher Tasks whose outcome the Duty applied (#1011).
	pub scripts_settled: usize,
	/// Watcher Tasks this pass started.
	pub watchers_started: Vec<Uuid>,
}

impl Pass {
	/// Ticks this pass started, skipped, failed or stopped.
	fn handled(&self) -> usize {
		self.started.len() + self.skipped.len() + self.failed.len() + self.stopped.len()
	}
}

/// Due Duties handled per pass; the rest wait for the next one.
const BATCH: usize = 32;

/// One pass of the scheduler on this replica: settle the ticks whose Runs
/// ended, then handle the due Duties no other replica holds. Every replica
/// runs it; `SKIP LOCKED` and the tick key keep a tick to one Task.
pub async fn pass(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<Pass> {
	let mut report = Pass::default();
	if let Some(store) = &f.store.managed_webhook_secrets {
		use crate::apps::workspaces::repositories::duty_events::{
			claim_deletions, finish_deletion,
		};
		for job in claim_deletions(outside, &f.store.pool, now).await? {
			match store.delete(outside, &job.tenant, job.id).await {
				Ok(()) => finish_deletion(outside, &f.store.pool, job).await?,
				Err(error) => {
					tracing::warn!(%error, trigger = %job.id, "retrying webhook key deletion later")
				}
			}
		}
	}
	async {
		for ended in repository::ended(outside, &f.store.pool, 256).await? {
			match settle(outside, f, &ended, now).await {
				Ok(true) => report.settled += 1,
				Ok(false) => {}
				Err(error) => {
					tracing::warn!(%error, tick = %ended.tick, "a Duty tick could not be settled");
					outside.continue_after(error)?;
				}
			}
		}
		// Before anything starts: an ended Thread's Duties start nothing.
		super::duty_seats::settle_all(outside, f, now).await?;
		// What Routers decided and Watchers found (#1011).
		report.scripts_settled = super::duty_scripts::settle_all(outside, f, now).await?;
		if super::duty_events::catch_up_waits(outside, f).await? {
			f.notify.notify_waiters();
		}
		if super::duty_events::deliver_due_delayed(outside, f, now).await? > 0 {
			f.notify.notify_waiters();
		}
		if super::duty_events::deliver_pending(outside, f, now).await? {
			f.notify.notify_waiters();
		}
		forget(outside, f, now).await?;
		// A tick that failed transiently stays due, oldest first. Paging past it
		// tries each due Duty at most once per pass, so a few that keep
		// failing cannot hold back the rest of the Deployment; only ticks that
		// did something count toward the batch.
		let mut handled = 0;
		let mut after = None;
		'pages: loop {
			let page = repository::due(outside, &f.store.pool, now, after, BATCH as u64).await?;
			let last_page = page.len() < BATCH;
			for (tenant, id, fire_at) in page {
				after = Some((fire_at, id));
				let before = report.handled();
				if let Err(error) = fire(outside, f, &tenant, id, now, &mut report).await {
					tracing::warn!(%error, duty = %id, "a due Duty could not be handled");
					outside.continue_after(error)?;
				}
				if report.handled() > before {
					handled += 1;
					if handled >= BATCH {
						break 'pages;
					}
				}
			}
			if last_page {
				break;
			}
		}
		// Watchers run on their own interval, apart from the time trigger.
		report.watchers_started = super::duty_scripts::run_watchers(outside, f, now).await?;
		Ok::<(), Error>(())
	}
	.await?;
	if let Err(error) = dispatch_node_handoffs(outside, f).await {
		tracing::warn!(%error, "Duty Node handoffs could not be loaded");
	}
	if !report.started.is_empty()
		|| !report.watchers_started.is_empty()
		|| report.scripts_settled > 0
	{
		f.notify.notify_waiters();
	}
	Ok(report)
}

/// Dispatch committed Node handoffs created for Duties. The OPEN child, its
/// asking Run and the pinned Task model are the durable retry record.
async fn dispatch_node_handoffs(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let pending = crate::database::native::query(
		&Query::select()
			.columns([
				("child", "id"),
				("child", "tenant"),
				("child", "node_handoff"),
				("child", "parent_id"),
				("child", "task_model"),
			])
			.from_as("tasks", "child")
			.inner_join(
				"tasks",
				Expr::col(("tasks", "id")).equals(("child", "parent_id")),
			)
			.and_where(Expr::col(("tasks", "tenant")).equals(("child", "tenant")))
			.and_where(Expr::col(("tasks", "duty_id")).is_not_null())
			.and_where(Expr::col(("tasks", "status")).is_in(["CLAIMED", "RUNNING"]))
			.and_where(Expr::col(("child", "status")).eq("OPEN"))
			.and_where(Expr::col(("child", "node_handoff")).is_not_null())
			.order_by(("child", "id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(f.store.pool.in_scope_with(outside, &scope))
	.await?;
	let executor = EntityRef {
		id: aidash_domain::tool::conductor::ID.into(),
		version: aidash_domain::tool::conductor::VERSION.into(),
	};
	for row in pending {
		use aidash_domain::federation::execution::node_handoff::NodeHandoff;
		let child: Uuid = row.try_get("id")?;
		let result: Result<()> = async {
			let tenant: String = row.try_get("tenant")?;
			let route: NodeHandoff = serde_json::from_value(row.try_get("node_handoff")?)?;
			let target = route
				.path
				.last()
				.ok_or(Error::Internal(
					"a stored Node handoff route has no target".into(),
				))?
				.to_string();
			let selection: Option<aidash_domain::TaskModel> = row
				.try_get::<Option<Value>>("task_model")?
				.map(serde_json::from_value)
				.transpose()?;
			let executor = route.agent.as_ref().unwrap_or(&executor);
			let run = f
				.store
				.run(outside, &TenancyScope::tenant(&tenant)?, route.asking_run)
				.await?;
			let parent: Uuid = row.try_get("parent_id")?;
			if run.task_id != parent
				|| !run.is_local(f.config.deployment.as_str())
				|| run.phase().is_terminal()
			{
				return Ok(());
			}
			let access =
				crate::authorization::execution::proof_for_run(outside, &f.store, &run.metadata())
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?;
			let identity = access.identity.clone();
			access.finish(Ok(())).await?;
			let repository = crate::apps::identity::repositories::home_execution::Repository {
				runtime: f.clone(),
				actor: Some(Actor::Subject(identity)),
				worker: Some(run.metadata()),
				chain: None,
			};
			aidash_application::authorization::home::delegate_with_model(
				outside,
				&repository,
				child,
				&target,
				executor,
				true,
				selection.as_ref(),
			)
			.await?;
			f.notify.notify_waiters();
			Ok(())
		}
		.await;
		if let Err(error) = result {
			tracing::warn!(%error, task = %child, "a Duty Node handoff could not be dispatched");
		}
	}
	Ok(())
}

/// Rows a Duty keeps only for a while (#1011): webhook deliveries past their
/// retention, and bookings whose Run ended, which no event can reach.
async fn forget(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<()> {
	use crate::apps::workspaces::repositories::duty_events;
	/// Rows of each kind forgotten per pass; the rest wait for the next.
	const FORGET: u64 = 1000;
	let before = now - Duration::days(duty_events::DELIVERY_RETENTION_DAYS);
	if let Err(error) = duty_events::forget_deliveries(outside, &f.store.pool, before, FORGET).await
	{
		tracing::warn!(%error, "old Duty webhook deliveries could not be forgotten");
	}
	if let Err(error) = duty_events::finish_plan_observations(outside, &f.store.pool).await {
		tracing::warn!(%error, "ended Task Plan observations could not be settled");
		outside.continue_after(error)?;
	}
	if let Err(error) = duty_events::forget_ended_bookings(outside, &f.store.pool, FORGET).await {
		tracing::warn!(%error, "bookings of ended Runs could not be dropped");
	}
	Ok(())
}

/// Settles one ended tick and counts a failure toward the Duty's pause.
async fn settle(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	ended: &repository::Ended,
	now: DateTime<Utc>,
) -> Result<bool> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(&ended.tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			// The Duty's row comes before its tick and its events.
			let duty = repository::load(tx, &ended.tenant, ended.duty, true).await?;
			if !repository::settle_tick(tx, &ended.tenant, ended.tick, ended.status, now).await? {
				return Ok(false);
			}
			if ended.status == TickStatus::Failed {
				super::duty_events::mark_task_failed(tx, &ended.tenant, ended.task).await?;
			}
			if duty.is_some() {
				crate::apps::workspaces::repositories::duty_events::requeue_unread(
					tx,
					&ended.tenant,
					ended.task,
				)
				.await?;
			}
			super::duty_events::enqueue_completion(tx, ended, now).await?;
			if ended.manual {
				return Ok(true);
			}
			let Some(mut duty) = duty else {
				return Ok(true);
			};
			if ended.conductor {
				super::duty_events::enqueue_conductor_result(tx, ended, &duty, now).await?;
			}
			let (failures, pause) = duties::after_settled(
				duty.consecutive_failures,
				ended.status,
				duty.definition.pause_after_failures,
			);
			if failures == duty.consecutive_failures && !pause {
				return Ok(true);
			}
			duty.consecutive_failures = failures;
			if pause && duty.halt.is_none() {
				duty.stop(Halt::Failures, now);
			}
			duty.updated_at = now;
			repository::save(tx, &ended.tenant, &duty).await?;
			Ok(true)
		})
		.await
}

/// Why a claimed tick did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Miss {
	/// Recorded as failed; it counts toward the pause.
	Fail(String),
	/// The Duty stops for this reason, and the tick is recorded with this
	/// status: failed when its start was refused, skipped when it never tried.
	Stop(Halt, String, TickStatus),
}

/// Whether a conflict names a refusal by its code, such as
/// `RUNTIME_UNAVAILABLE: <detail>`, rather than a race that
/// the same request can lose once and win next time.
fn refusal_code(message: &str) -> bool {
	let code = message.split(':').next().unwrap_or_default();
	code.len() >= 3
		&& code
			.bytes()
			.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

/// What a start that failed after its claim records. A definite refusal is a
/// failed tick with its reason, never retried silently (#557, carried from
/// #540). A transient error, such as a policy revision that changed under
/// the start, an unavailable peer or a database error, records nothing: the
/// claim rolls back and the next pass tries the same tick again.
fn classify(error: &Error) -> Option<Miss> {
	match error {
		Error::ForbiddenBecause(_)
		| Error::AccountSuspended { .. }
		| Error::NotFound(_)
		| Error::Invalid(_)
		| Error::Unprocessable(_)
		| Error::Refused(_)
		| Error::ToolRefused(_)
		| Error::AuthorityRefused(_)
		| Error::RemoteExecutionRefused(_)
		| Error::ResumeBlocked(_)
		| Error::RunHidden(_)
		| Error::TaskModel(
			aidash_domain::TaskModelRefusal::TaskModelRequired
			| aidash_domain::TaskModelRefusal::TaskModelNotRegistered
			| aidash_domain::TaskModelRefusal::TaskModelNotApproved { .. },
		) => Some(Miss::Fail(recorded_reason(error))),
		Error::Conflict(message) if refusal_code(message) => Some(Miss::Fail(message.clone())),
		_ => None,
	}
}

/// What a Duty records as the reason of a refusal. A typed tool refusal keeps
/// what it quotes, such as why a Topology was not applied. Any other error
/// says no more than the API does, so a hidden reason stays hidden.
pub(super) fn recorded_reason(error: &Error) -> String {
	match error {
		Error::ToolRefused(refusal) => refusal.words(),
		_ => error.to_string(),
	}
}

/// Whether an error that stopped a Duty's start is a definite refusal, which
/// is recorded with its reason and never retried, rather than one that may
/// pass, which records nothing so the start can be tried again.
pub(super) fn refused(error: &Error) -> bool {
	classify(error).is_some()
}

/// A definite refusal of the Duty Requester's credential or access.
pub(super) fn requester_refused(error: &Error) -> bool {
	matches!(
		error,
		Error::Unauthorized
			| Error::CredentialUnauthorized(_)
			| Error::ForbiddenBecause(_)
			| Error::CredentialForbidden(_)
			| Error::AccountSuspended { .. }
	)
}

/// What a claimed tick did in its Requester's transaction.
enum Fired {
	/// Another replica held it, or it was no longer due.
	Nothing,
	Skipped(String),
	Started(Uuid),
}

/// Handles one due Duty as its Requester: claim, then start, skip or stop.
async fn fire(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
	report: &mut Pass,
) -> Result<()> {
	// Read who it acts as, then act as them; the claim below rechecks the row.
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let Some(duty) = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			repository::load(&mut **tx, tenant, id, false).await
		})
		.await?
	else {
		return Ok(());
	};
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: duty.credential_id,
		tenant: tenant.to_owned(),
		subject: duty.requester.clone(),
	};
	let mut authorized = false;
	// The claimed tick and the revision it was judged on.
	let mut claimed: Option<(Claim, i64)> = None;
	// Set when the tick shows the Duty must stop, before the start rolls back.
	let mut stopping: Option<(Halt, String, TickStatus)> = None;
	let result = Access::scoped(outside, &f.store, &identity, async |access| {
		authorized = true;
		let mut lease = Lease::from_borrowed(access);
		let Some(mut duty) = repository::claim(lease.tx(), tenant, id, now).await? else {
			return Ok(Fired::Nothing);
		};
		let Some(due) = duty.next_scheduled_at else {
			return Ok(Fired::Nothing);
		};
		let timing = duty.timing();
		let aligned = timing.scheduled_due(due)?;
		if aligned != due {
			duty.next_scheduled_at = Some(aligned);
			if duty.next_fire_at().is_some_and(|fire_at| fire_at > now) {
				duty.updated_at = now;
				repository::save(lease.tx(), tenant, &duty).await?;
				return Ok(Fired::Nothing);
			}
		}
		let Some(claim) = timing.claim(aligned, now)? else {
			return Ok(Fired::Nothing);
		};
		claimed = Some((claim.clone(), duty.revision));
		if let Some(mark) = claim.skipped_mark() {
			skipped_tick(lease.tx(), tenant, &duty, aligned, &mark, now).await?;
		}
		// While the previous Task is open the tick is skipped: the default
		// a Router may later replace (#1011).
		let skip = if claim.late {
			Some(duties::skip::LATE.to_owned())
		} else if repository::running(lease.tx(), tenant, id).await? {
			Some(duties::skip::OVERLAP.to_owned())
		} else {
			None
		};
		if let Some(reason) = skip {
			advance(lease.tx(), tenant, &duty, &claim, now).await?;
			skipped_tick(lease.tx(), tenant, &duty, claim.scheduled_at, &reason, now).await?;
			return Ok(Fired::Skipped(reason));
		}
		// The Requester must still be able to register it and start Tasks
		// in its Thread; otherwise they lost access there.
		let resource = lease.access_mut().thread(duty.thread_id).await?;
		for action in ["thread.read", "task.create", duties::CREATE] {
			if !lease.access_mut().decide(&resource, action).await? {
				stopping = Some((
					Halt::RequesterLeft,
					format!("the Requester may no longer {action} in this Thread"),
					TickStatus::Failed,
				));
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				));
			}
		}
		// Only a refusal stops the Duty; any other error, such as a
		// database outage, leaves the tick to the next pass.
		match crate::apps::execution::capabilities::services::endpoints::readable_thread(
			lease.access_mut(),
			duty.thread_id,
		)
		.await
		{
			Ok(()) => {}
			Err(error @ (Error::NotFound(_) | Error::ForbiddenBecause(_))) => {
				stopping = Some((
					Halt::ThreadDeleted,
					"the Duty's Thread was deleted".into(),
					TickStatus::Failed,
				));
				return Err(error);
			}
			Err(error) => return Err(error),
		}
		let target = match (&duty.definition.playbook, &duty.definition.agent) {
			(Some(reference), _) => Some((reference, "registry.read", "Playbook")),
			(_, Some(agent)) => Some((agent, "agent.execute", "Agent")),
			// The Conductor is built in; no Tenant withdraws it.
			_ if duty.definition.conductor => None,
			_ => return Err(Error::Invalid("Duty has no team".into())),
		};
		// A recalled Playbook version starts no Duty Task. The tick stops the
		// Duty with the refusal as its reason, so its Requester reads it.
		if let Some(reference) = &duty.definition.playbook {
			let usable = {
				let access = lease.access_mut();
				let mut recalls = crate::apps::marketplace::services::recalls::RecallScope {
					tx: &mut access.tx,
					tenant: Some(access.identity.tenant.as_str()),
				};
				aidash_application::marketplace::playbooks::playbook_usable(&mut recalls, reference)
					.await
					.map_err(Error::from)
			};
			match usable {
				Ok(()) => {}
				Err(error @ Error::Invalid(_)) => {
					stopping = Some((
						Halt::PlaybookUnusable,
						error.to_string(),
						TickStatus::Failed,
					));
					return Err(error);
				}
				Err(error) => return Err(error),
			}
		}
		if let Some((target, action, kind)) = target {
			match crate::authorization::catalog::entry(lease.access_mut(), target, action).await {
				Ok(_) => {}
				Err(error @ (Error::NotFound(_) | Error::ForbiddenBecause(_))) => {
					stopping = Some((
						Halt::AgentVersionUnusable,
						format!(
							"{kind} {}@{} can no longer be started",
							target.id, target.version
						),
						TickStatus::Failed,
					));
					return Err(error);
				}
				Err(error) => return Err(error),
			}
		}
		// Its named Scratch Space must still be one its Requester may use:
		// deleting the space stops the Duty, but a tick that held it then,
		// a removed member and a legacy cleared space are stopped here,
		// naming the space, rather than failing each tick (#1377).
		if let Some(space) = duty.definition.scratch_space_id {
			let access = lease.access_mut();
			let space = crate::apps::workspaces::repositories::scratch::read(
				&mut **access.tx,
				tenant,
				space,
			)
			.await?;
			let reason = match space {
				Some(space) => space.duty_refusal(&duty.requester),
				None => Some("the Duty's Scratch Space no longer exists".to_owned()),
			};
			if let Some(reason) = reason {
				stopping = Some((
					Halt::ScratchSpaceUnusable,
					reason.clone(),
					TickStatus::Failed,
				));
				return Err(Error::Invalid(reason));
			}
		}
		// The usage gate judges the tick as it would a Run started by hand; its
		// refusal is a skip (limit), and any later refusal a failed start.
		if let aidash_application::usage::Verdict::Refuse(refusal) = f
			.store
			.admission
			.admit(tenant, aidash_application::usage::Work::Run)
			.await?
		{
			let reason = format!("{}: {}", duties::skip::LIMIT, refusal.code);
			advance(lease.tx(), tenant, &duty, &claim, now).await?;
			skipped_tick(lease.tx(), tenant, &duty, claim.scheduled_at, &reason, now).await?;
			return Ok(Fired::Skipped(reason));
		}
		if let Some(reason) = budget_skip(&mut lease, tenant, &duty, now).await? {
			advance(lease.tx(), tenant, &duty, &claim, now).await?;
			skipped_tick(lease.tx(), tenant, &duty, claim.scheduled_at, &reason, now).await?;
			return Ok(Fired::Skipped(reason));
		}
		let task = start(f, &mut lease, &duty, (claim.scheduled_at, "")).await?;
		advance(lease.tx(), tenant, &duty, &claim, now).await?;
		repository::insert_tick(
			lease.tx(),
			tenant,
			duty.thread_id,
			&Tick {
				id: Uuid::new_v4(),
				duty_id: duty.id,
				scheduled_at: claim.scheduled_at,
				recorded_at: now,
				status: TickStatus::Started,
				reason: None,
				task_id: Some(task),
				started_by: None,
				conductor: duty.definition.conductor,
			},
		)
		.await?;
		Ok(Fired::Started(task))
	})
	.await;
	let outcome = match result {
		Ok(fired) => {
			match fired {
				Fired::Started(task) => report.started.push(task),
				Fired::Skipped(reason) => report.skipped.push((id, reason)),
				Fired::Nothing => {}
			}
			return Ok(());
		}
		Err(error) if !authorized && requester_refused(&error) => {
			// The Requester left the Tenant or lost the credential it acts with.
			// A refused credential says why since #876; any reason stops it.
			return record_miss(
				outside,
				f,
				tenant,
				(&duty, duty.revision),
				None,
				now,
				Miss::Stop(
					Halt::RequesterLeft,
					"the Requester lost access".into(),
					TickStatus::Failed,
				),
				report,
			)
			.await;
		}
		Err(error) if !authorized => return Err(error),
		Err(error) => error,
	};
	let Some((claim, revision)) = claimed else {
		return Err(outcome);
	};
	let miss = match stopping {
		Some((halt, reason, status)) => Miss::Stop(halt, reason, status),
		None => match classify(&outcome) {
			Some(miss) => miss,
			// Transient: nothing is recorded and the next pass retries.
			None => return Err(outcome),
		},
	};
	record_miss(
		outside,
		f,
		tenant,
		(&duty, revision),
		Some(&claim),
		now,
		miss,
		report,
	)
	.await
}

/// Moves a claimed Duty past the tick it handled.
async fn advance(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	duty: &Duty,
	claim: &Claim,
	now: DateTime<Utc>,
) -> Result<()> {
	let mut next = duty.clone();
	next.next_scheduled_at = claim.next;
	next.updated_at = now;
	repository::save(&mut *tx, tenant, &next).await?;
	Ok(())
}

async fn skipped_tick(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	duty: &Duty,
	scheduled_at: DateTime<Utc>,
	reason: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	repository::insert_tick(
		&mut *tx,
		tenant,
		duty.thread_id,
		&Tick {
			id: Uuid::new_v4(),
			duty_id: duty.id,
			scheduled_at,
			recorded_at: now,
			status: TickStatus::Skipped,
			reason: Some(reason.to_owned()),
			task_id: None,
			started_by: None,
			conductor: false,
		},
	)
	.await
}

/// Records a tick that started nothing, in a transaction of its own after the
/// start rolled back. It is never retried silently: a refused start is a
/// failed or skipped tick with its reason (#557, carried from #540).
#[allow(clippy::too_many_arguments)]
async fn record_miss(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	(read, revision): (&Duty, i64),
	claim: Option<&Claim>,
	now: DateTime<Utc>,
	miss: Miss,
	report: &mut Pass,
) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(mut duty) = repository::load(tx, tenant, read.id, true).await? else {
				return Ok(());
			};
			// Another replica handled this tick meanwhile, or a person changed the
			// Duty after the failed start was judged, such as moving it to a
			// usable Agent version: the outcome no longer applies, and the next
			// pass judges the Duty as it is now.
			if duty.halt.is_some() || duty.revision != revision {
				return Ok(());
			}
			let scheduled_at = claim.map_or(now, |claim| claim.scheduled_at);
			let (status, reason) = match &miss {
				Miss::Fail(reason) => (TickStatus::Failed, reason.clone()),
				Miss::Stop(_, reason, status) => (*status, reason.clone()),
			};
			if let Some(claim) = claim {
				if let (Some(due), Some(mark)) = (duty.next_scheduled_at, claim.skipped_mark()) {
					let aligned = duty.timing().scheduled_due(due)?;
					skipped_tick(tx, tenant, &duty, aligned, &mark, now).await?;
				}
				duty.next_scheduled_at = claim.next;
			}
			match miss {
				Miss::Fail(reason) => {
					let (failures, pause) = duties::after_settled(
						duty.consecutive_failures,
						TickStatus::Failed,
						duty.definition.pause_after_failures,
					);
					duty.consecutive_failures = failures;
					if pause {
						duty.stop(Halt::Failures, now);
						report.stopped.push((duty.id, Halt::Failures));
					}
					report.failed.push((duty.id, reason));
				}
				Miss::Stop(halt, reason, _) => {
					duty.stop_because(halt, Some(reason), now);
					report.stopped.push((duty.id, halt));
				}
			}
			duty.updated_at = now;
			repository::save(tx, tenant, &duty).await?;
			if claim.is_some() {
				repository::insert_tick(
					tx,
					tenant,
					duty.thread_id,
					&Tick {
						id: Uuid::new_v4(),
						duty_id: duty.id,
						scheduled_at,
						recorded_at: now,
						status,
						reason: Some(reason),
						task_id: None,
						started_by: None,
						conductor: false,
					},
				)
				.await?;
			}
			Ok(())
		})
		.await
}

/// Stops the Duties of a person who left the Tenant, in the transaction
/// that disables their Mapping (#557 decision 3).
pub(crate) async fn stop_for_requester(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> Result<usize> {
	Ok(
		repository::stop(tx, tenant, Stop::Requester(subject), Utc::now())
			.await?
			.len(),
	)
}

/// Stops the Duties whose fixed Thread is deleted (#557 decision 21).
pub(crate) async fn stop_for_thread(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	thread: Uuid,
) -> Result<usize> {
	Ok(
		repository::stop(tx, tenant, Stop::Thread(thread), Utc::now())
			.await?
			.len(),
	)
}

/// The Duties whose Tasks work in a named Scratch Space and that the person
/// of `access` may see, by title (#1377).
pub(crate) async fn of_scratch_space(
	access: &mut Access,
	f: &Federation,
	space: Uuid,
	now: DateTime<Utc>,
) -> Result<Vec<Duty>> {
	let mut scope = Adapter {
		access,
		store: &f.store,
		scratch_policy: &f.config.scratch_policy,
		now,
	};
	Ok(app::list(&mut scope, Listing::ScratchSpace(space)).await?)
}

/// Stops the Duties whose Tasks work in a deleted named Scratch Space, with
/// a reason naming it (#1377).
pub(crate) async fn stop_for_scratch_space(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	space: &aidash_domain::scratch::ScratchSpace,
) -> Result<usize> {
	let reason = format!("the Duty's Scratch Space \"{}\" was deleted", space.name);
	Ok(repository::stop(
		tx,
		tenant,
		Stop::ScratchSpace(space.id, &reason),
		Utc::now(),
	)
	.await?
	.len())
}

/// Stops every Duty of a deleted Tenant; a restore leaves them stopped
/// (#557 decision 22).
pub(crate) async fn stop_for_tenant(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
) -> Result<usize> {
	Ok(repository::stop(tx, tenant, Stop::Tenant, Utc::now())
		.await?
		.len())
}

/// The Tenant Configurator names the dedicated Agent instead of defaulting
/// to itself; `check_definition` refuses a Duty naming the Configurator.
fn refuse_configurator_duty(caller: &str, agent: Option<&EntityRef>) -> Result<()> {
	match aidash_domain::identity::tenant_administration::duty_agent_refusal(
		caller,
		agent.map(|agent| agent.id.as_str()),
	) {
		Some(reason) => Err(Error::Invalid(reason.into())),
		None => Ok(()),
	}
}

/// A Duty tool call by an Agent (#557 decisions 5 to 7, #1011). It acts for
/// the person at the root of the Run's chain, with the credential the Run
/// was admitted with, in the Run's Thread. A Run a Duty started may set
/// up Duties too (#1012). Its approval was already decided by that person's
/// Approval Mode and Approval Rules before the call ran.
pub async fn agent_tool(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
	key: &str,
	operation: &str,
	input: Value,
) -> Result<Value> {
	use aidash_application::duties::tool;
	use aidash_application::ports::authorization::ExecutionGrantRepository;
	let store = &f.store;
	let federated = !run.is_local(store.deployment.as_str());
	let grant = if federated {
		None
	} else {
		crate::apps::identity::repositories::execution::Grants { store }
			.grant(outside, run.id)
			.await?
	};
	let person =
		crate::apps::identity::repositories::oauth_connections::owner_of_run(outside, store, run)
			.await?
			.map(|owner| owner.subject);
	let (tenant, credential) = match &grant {
		Some(grant) => (grant.tenant.clone(), grant.credential_id),
		None => (String::new(), Uuid::nil()),
	};
	let requester = duties::agent_requester(duties::Caller {
		root_person: person.as_deref(),
		federated,
	})?
	.to_owned();
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: credential,
		tenant: tenant.clone(),
		subject: requester.clone(),
	};
	Access::scoped(outside, store, &identity, async |access| {
				crate::authorization::execution::recheck_run_tool(access, store, run, operation).await?;
				let run_thread = access.thread(run.thread_id).await?;
				let mut scope = Adapter {
					access,
					store,
					scratch_policy: &f.config.scratch_policy,
					now: Utc::now(),
				};
		let summary = |duty: &Duty| {
			json!({
				"duty_id": duty.id,
				"title": duty.definition.title,
				"status": duty.status(),
				"next_scheduled_at": duty.next_scheduled_at,
				"trigger": duty.definition.trigger,
				"thread_id": duty.thread_id,
				"agent": duty.definition.agent,
				"playbook": duty.definition.playbook,
				"conductor": duty.definition.conductor,
				"acts_as_you": duty.requester == requester,
			})
		};
		// An Agent changes only its person's own Duties (#557 decision 7),
		// and only those of its Run's Thread: registered from it, or owning
		// it (#1008).
		let own = |duty: &Duty| -> Result<()> {
			if duty.requester == requester
				&& (duty.thread_id == run.thread_id
					|| duty.origin_thread_id == Some(run.thread_id)
					|| run_thread.attributes["duty_id"] == json!(duty.id))
			{
				Ok(())
			} else {
				Err(Error::Invalid(
					"an Agent may change only Duties of this Thread that act as the person who started this conversation".into(),
				))
			}
		};
		Ok(match operation {
			"duty_create" => {
				let input: tool::Create =
					serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
				if input.playbook.is_none() {
					refuse_configurator_duty(&run.agent_id, input.agent.as_ref())?;
				}
				let agent = match (input.agent, &input.playbook) {
					(None, None) => Some(EntityRef {
						id: run.agent_id.clone(),
						version: run.agent_version.clone(),
					}),
					(agent, _) => agent,
				};
				let definition = Definition {
					playbook: input.playbook,
					// The dashboard and the API hand a Duty's work to the
					// Conductor; these tools name an Agent or a Playbook.
					conductor: false,
					task_model: input.task_model,
					title: input.title,
					mission: input.mission,
					procedure: input.procedure.unwrap_or_default(),
					goal: input.goal,
					agent,
					trigger: input.trigger,
					approval_mode: input.approval_mode,
					max_lateness_seconds: input
						.max_lateness_seconds
						.unwrap_or(duties::DEFAULT_MAX_LATENESS_SECONDS),
					pause_after_failures: input
						.pause_after_failures
						.unwrap_or(duties::DEFAULT_PAUSE_AFTER_FAILURES),
					// The Duty tools do not carry scripts yet; a person adds
					// them in the Duty's editor (#1011).
					router: None,
					watcher: None,
					router_tool: None,
					watcher_tool: None,
					allowed_script_tools: vec![],
					scratch_space_id: None,
					completion_review: None,
				};
				let duty = app::register(
					&mut scope,
					run.thread_id,
					definition,
					Origin::Agent {
						run_id: run.id,
						key: key.to_owned(),
					},
				)
				.await?;
				summary(&duty)
			}
			"duty_list" => json!({
				"duties": app::list(&mut scope, Listing::Thread(run.thread_id))
					.await?
					.iter()
					.map(summary)
					.collect::<Vec<_>>()
			}),
			"duty_update" => {
				let input: tool::Update =
					serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
				own(&scope.load(input.duty_id).await?)?;
				let patch = Patch {
					playbook: input.playbook,
					conductor: None,
					task_model: input.task_model,
					title: input.title,
					mission: input.mission,
					procedure: input.procedure,
					goal: input.goal,
					agent: input.agent,
					trigger: input.trigger,
					approval_mode: input.approval_mode,
					max_lateness_seconds: input.max_lateness_seconds,
					pause_after_failures: input.pause_after_failures,
					router: None,
					watcher: None,
					router_tool: None,
					watcher_tool: None,
					allowed_script_tools: None,
					scratch_space_id: None,
					completion_review: None,
				};
				summary(&app::update(&mut scope, input.duty_id, patch).await?)
			}
			"duty_delete" => {
				let input: tool::Delete =
					serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
				own(&scope.load(input.duty_id).await?)?;
				match input.action {
					tool::Removal::Delete => {
						app::delete_by_agent(&mut scope, input.duty_id).await?;
						json!({"deleted": input.duty_id})
					}
					tool::Removal::Pause => {
						summary(&app::pause(&mut scope, input.duty_id).await?)
					}
				}
			}
			_ => return Err(Error::Invalid("unknown Duty tool".into())),
		})
	})
	.await
}

/// A Duty starts no new Task while a Budget that covers it is at its Hard
/// Limit (#1012 decision 33); the Task it would start is charged to its
/// Node, its Requester and itself.
pub(crate) async fn budget_skip(
	lease: &mut Lease<'_>,
	tenant: &str,
	duty: &Duty,
	now: DateTime<Utc>,
) -> Result<Option<String>> {
	let node = repository::thread_node(lease.tx(), tenant, duty.thread_id).await?;
	let charge = crate::apps::identity::repositories::budgets::Charge {
		tenant: tenant.to_owned(),
		node,
		root_subject: duty.requester.clone(),
		duty: duty.id,
	};
	let (gate, _) =
		crate::apps::identity::repositories::budgets::gate_for(lease.tx(), &charge, now).await?;
	Ok(match gate {
		aidash_domain::budgets::Gate::Open => None,
		aidash_domain::budgets::Gate::Stop { budget }
		| aidash_domain::budgets::Gate::Sleep { budget, .. } => {
			Some(format!("{}: {budget}", duties::skip::BUDGET))
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case(Error::Conflict("RUNTIME_UNAVAILABLE: no isolated runner configured".into()), true)]
	#[case(
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted),
		true
	)]
	#[case(Error::AccountSuspended { epoch: 1 }, true)]
	#[case(Error::NotFound("agent".into()), true)]
	#[case(Error::Refused("Subnode has ended".into()), true)]
	#[case(
		Error::ToolRefused(
			aidash_domain::coordination::team::TeamToolRefusal::TopologyNotApplied {
				words: "person_unavailable".into(),
			}
			.refused(),
		),
		true
	)]
	#[case(Error::Conflict("authorization revision changed".into()), false)]
	#[case(Error::PolicyBusy { retry_after: 1 }, false)]
	#[case(Error::RateLimited, false)]
	#[case(
		Error::upstream(
			aidash_application::upstream::Service::Federation,
			"call peer",
			"peer unavailable"
		),
		false
	)]
	fn only_a_definite_refusal_burns_a_tick(#[case] error: Error, #[case] recorded: bool) {
		// Act
		let miss = classify(&error);
		// Assert: a transient error records nothing, so the next pass retries.
		assert_eq!(miss.is_some(), recorded, "{error:?}");
		if let Some(Miss::Fail(reason)) = miss {
			assert!(reason.starts_with(&error.to_string()), "{reason}");
			assert_eq!(
				reason.contains("person_unavailable"),
				matches!(error, Error::ToolRefused(_)),
				"{reason}"
			);
		}
	}
}
