//! Scoped conversation admission and human interaction at the local home node.
use super::{access::Access, identity::SubjectIdentity, policy::Resource};
use crate::apps::execution::models::HumanRequest as HumanRequestRecord;
use crate::apps::identity::services::secret_authority::Authority;
use crate::{
	Error, Result, apps::workspaces::serializers::tasks::ConversationResponse, domain::*,
	federation::Federation,
};
use aidash_application::OutsideTx;
use aidash_domain::identity::tenant_administration::SECRET_MANAGE;
use futures_util::future::BoxFuture;
use reinhardt::query::{Alias, Condition, Expr, PostgresQueryBuilder, Query};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use serde_json::{Value, json};
use uuid::Uuid;

impl Access {
	pub(crate) async fn human_visible(&mut self, request: &HumanRequest) -> Result<bool> {
		aidash_application::authorization::visibility::resources::human_visible(
			&mut crate::bootstrap::run_visibility_scope(self),
			request,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn human_reads(&mut self, thread: Uuid, run: Uuid) -> Result<bool> {
		aidash_application::authorization::visibility::resources::human_reads(
			&mut crate::bootstrap::run_visibility_scope(self),
			thread,
			run,
		)
		.await
		.map_err(Into::into)
	}

	/// What the Continuation Check knows of a Run: it exists and this authority
	/// may still reach its Thread. It never looks at what the Run has read; that
	/// is the Read Recheck's job, so its cost does not grow with the reads (ADR 0116).
	pub(crate) async fn run_for_continuation(&mut self, id: Uuid) -> Result<Run> {
		let mut check = self.rechecking(id);
		let run = crate::apps::execution::models::Run::read_in(&mut **check.tx, id, None)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		// A Run this Node executes for another Home has no Thread here: its admission
		// answers for it (#989).
		if crate::apps::federation::peer::repositories::admissions::for_run(check.tx.as_mut(), id)
			.await?
			.is_some()
		{
			return if check.run_visible(&run).await? {
				Ok(run)
			} else {
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))
			};
		}
		let thread = check.thread(run.thread_id).await?;
		check.context = thread.attributes.clone();
		check.require(&thread, "thread.read").await?;
		Ok(run)
	}

	/// [`Self::run_for_continuation`] for a pass over a running command: it also refuses once
	/// the Run may no longer use its Agent or anything its Binding names (the Use Recheck,
	/// #769). Like the Continuation Check, it never looks at what the Run has read.
	pub(crate) async fn run_for_continued_use(&mut self, id: Uuid) -> Result<Run> {
		let run = self.run_for_continuation(id).await?;
		if crate::apps::identity::repositories::execution::guard::use_block(
			self,
			&run.metadata(),
			false,
		)
		.await?
		.is_some()
		{
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(run)
	}

	/// The Read Recheck, in full. Every allow repeats the same question for this
	/// Run, so a repeat adds no Authorization Decision.
	///
	/// A Run this Node executes for another Home has no Thread here, so it is checked through
	/// its admission instead (#904, #989).
	pub(crate) async fn recheck_run_reads(&mut self, id: Uuid) -> Result<Run> {
		// A second explicit recheck must traverse current dependencies even when
		// its caller is still holding the same authority lease.
		self.cached_runs.clear();
		self.cached_humans.clear();
		self.read_verdicts.clear();
		self.read_lookups = Default::default();
		self.remote_read_cache.clear();
		self.read_block = None;
		self.rechecking(id).run_for_reads(id).await
	}

	/// [`Self::run_for_interaction`], except that a Run this Node executes for another Home is
	/// checked through its admission (expiry, Peer Mapping, the chain's read policies and what
	/// the Run has read) instead of through a Thread this Node does not hold.
	pub(crate) async fn run_for_reads(&mut self, id: Uuid) -> Result<Run> {
		aidash_application::authorization::threads::run_for_action(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn run_for_interaction(&mut self, id: Uuid) -> Result<Run> {
		aidash_application::authorization::threads::run_for_interaction(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
		)
		.await
		.map_err(Into::into)
	}

	/// [`Self::run_for_interaction`] for work done on the Run's behalf: its tools, running
	/// commands and operations. It also refuses once the Run may no longer use its Agent or
	/// anything its Binding names (the Use Recheck), which a read of the Run does not.
	///
	/// A Run this Node executes for another Home has no Thread here, so its visibility is
	/// its admission's (#989); see [`aidash_application::authorization::threads::run_for_action`].
	pub(crate) async fn run_for_action(&mut self, id: Uuid) -> Result<Run> {
		let run = self.run_for_reads(id).await?;
		if crate::apps::identity::repositories::execution::guard::action_use_block(self, &run)
			.await?
			.is_some()
		{
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(run)
	}

	pub(crate) async fn conversation_resource(
		&mut self,
		conversation: &Conversation,
	) -> Result<Resource> {
		aidash_application::authorization::visibility::resources::conversation_resource(
			&mut crate::bootstrap::run_visibility_scope(self),
			conversation,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn human_resource(&mut self, request: &HumanRequest) -> Result<Resource> {
		aidash_application::authorization::visibility::resources::human_resource(
			&mut crate::bootstrap::run_visibility_scope(self),
			request,
		)
		.await
		.map_err(Into::into)
	}
}

pub(crate) enum StartPlaybooks<'a> {
	/// The Conductor designs the Task Plan; no Playbook was chosen.
	Design,
	/// The requester chose Playbooks, adapted or as written.
	Chosen {
		items: &'a [aidash_domain::registry::EntityRef],
		use_: aidash_domain::threads::playbooks::PlaybookUse,
		/// Their choice for each standing Duty a Playbook leaves open (#1659).
		standing_duties: aidash_domain::threads::playbooks::StandingDuties,
	},
	/// The Tenant Configurator's fixed team.
	Configurator,
}

/// What a person asks for when a conducted Thread starts.
pub(crate) struct ConductedStart<'a> {
	pub title: &'a str,
	pub request: &'a str,
	pub node: Option<&'a aidash_domain::nodes::NodeName>,
	pub task_model: Option<aidash_domain::TaskModel>,
	pub playbooks: StartPlaybooks<'a>,
	pub scratch_space_id: Option<Uuid>,
	/// The result of a closed Thread this one corrects.
	pub correction: Option<&'a aidash_domain::deliverable::ClosedRootCorrectionRequest>,
	pub share_intended: bool,
	pub completion_review: Option<bool>,
}

/// Start the Conductor and persist the requester, snapshots and Task Model in
/// the same transaction. A refused model cannot leave an empty Card.
pub(crate) async fn conducted(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	start: ConductedStart<'_>,
) -> Result<aidash_domain::threads::ThreadOpened> {
	let ConductedStart {
		title,
		request,
		node,
		task_model: explicit,
		playbooks,
		scratch_space_id,
		correction,
		share_intended,
		completion_review,
	} = start;
	let mut requirements = json!({});
	if let Some(request) = correction {
		requirements[aidash_domain::deliverable::CLOSED_ROOT_CORRECTION] = json!(request);
	}
	if share_intended {
		requirements[aidash_domain::memory::l0::SHARE_INTENDED_REQUIREMENT] = json!(true);
	}
	use aidash_application::registry::system::conductor;
	use aidash_domain::threads::playbooks::{PlaybookUse, ThreadPlaybooks};
	// The choice's shape is checked before anything is written: a Thread runs
	// one Playbook as written or one to three adapted.
	if let StartPlaybooks::Chosen { items, use_, .. } = &playbooks {
		match use_ {
			PlaybookUse::AsWritten if items.len() != 1 => {
				return Err(Error::Invalid(
					"Choose exactly one Playbook to use as written.".into(),
				));
			}
			PlaybookUse::Adapted
				if items.is_empty()
					|| items.len() > aidash_domain::threads::playbooks::MAX_ITEMS =>
			{
				return Err(Error::Invalid(
					"A Thread uses one to three Playbooks.".into(),
				));
			}
			_ => {}
		}
	}
	let response = Access::scoped(outside, &f.store, identity, async |access| {
		if matches!(playbooks, StartPlaybooks::Configurator)
			&& !aidash_domain::identity::tenant_administration::configurator_administrator(
				&access.snapshot.bundle,
				&identity.subject,
				f.config.deployment.as_str(),
			) {
			return Err(Error::Invalid(
				"tenant_configurator_administrator_required".into(),
			));
		}
		let mut selection = match explicit {
			Some(model) => model,
			None => crate::apps::identity::repositories::conductor_model::read(
				&mut **access.tx,
				&identity.tenant,
			)
			.await?
			.ok_or(aidash_domain::TaskModelRefusal::TaskModelRequired)?,
		};
		selection.validate().map_err(|error| {
			aidash_domain::TaskModelRefusal::TaskModelUnusable {
				reasons: vec![error.to_string()],
			}
		})?;
		let mut mutations = crate::bootstrap::thread_mutations(access, &f.store);
		mutations.scratch_policy = Some(&f.config.scratch_policy);
		// A named space passes the same use and same-Node checks as for a
		// direct Thread; without one the Card works in the Node's space.
		mutations.requested_scratch = scratch_space_id;
		mutations.requested_completion_review = completion_review;
		let (thread, task) = aidash_application::threads::mutations::open_conducted(
			&mut mutations,
			title,
			request,
			node,
			requirements,
		)
		.await?;
		access.set_node(thread.node.clone());
		super::catalog::pin_task_model(access, &mut selection).await?;
		match &playbooks {
			StartPlaybooks::Design | StartPlaybooks::Configurator => {}
			StartPlaybooks::Chosen {
				items,
				use_: PlaybookUse::AsWritten,
				standing_duties,
			} => {
				let record =
					ThreadPlaybooks::as_written(items[0].clone()).choosing(standing_duties.clone());
				super::execution::conductor::pin(access, f, thread.id, record).await?;
			}
			StartPlaybooks::Chosen {
				items,
				use_: PlaybookUse::Adapted,
				standing_duties,
			} => {
				super::execution::conductor::choose_playbooks(
					access,
					thread.id,
					&ThreadPlaybooks::adapted(items.to_vec()).choosing(standing_duties.clone()),
				)
				.await?;
			}
		}
		let explicit =
			aidash_application::ports::authorization::commands::effects::TaskModelSelection::Explicit(
				selection,
			);
		super::execution::set_task_model(access, task.id, Some(&explicit)).await?;
		let agent = aidash_domain::registry::EntityRef {
			id: conductor::ID.into(),
			version: conductor::VERSION.into(),
		};
		let delegation = super::execution::delegate_in(f, access, task.id, &agent).await?;
		let task = access.task_read(task.id).await?;
		if matches!(playbooks, StartPlaybooks::Configurator) {
			super::execution::conductor::install_configurator(access, f, &task).await?;
		}
		Ok(aidash_domain::threads::ThreadOpened {
			thread,
			task: Some(task),
			conversation: None,
			delegation: Some(delegation),
		})
	})
	.await?;
	f.notify.notify_waiters();
	Ok(response)
}

pub async fn conversation(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	input: aidash_application::threads::ConversationRequest<'_>,
) -> Result<ConversationResponse> {
	let response = Access::scoped(outside, &f.store, identity, async |access| {
		aidash_application::threads::conversation(
			&mut crate::bootstrap::conversation_scope(f, access),
			input,
		)
		.await
		.map_err(Into::into)
	})
	.await?;
	f.notify.notify_waiters();
	Ok(response)
}

pub async fn message(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	content: &str,
) -> Result<()> {
	message_keyed(outside, f, identity, id, content, None).await
}
pub async fn message_keyed(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	content: &str,
	key: Option<Uuid>,
) -> Result<()> {
	let key = run_message_key(identity, id, key.unwrap_or_else(Uuid::new_v4));
	// Authorize and inspect the idempotency key before peer calls or registry
	// reads. Both operations use the same access transaction and hide foreign IDs.
	let preflight = Access::scoped(outside, &f.store, identity, async |access| {
		crate::apps::workspaces::repositories::conducted::hold_of_run(&mut access.tx, id).await?;
		let run = access.run_for_interaction(id).await?;
		access
			.require(&access.resource("run", id, json!({})), "run.message")
			.await?;
		access
			.require(
				&access.resource("thread", run.thread_id, json!({})),
				"message.create",
			)
			.await?;
		let previous: Option<(String, Option<Uuid>)> = {
			let query_bind_1 = id;
			let query_bind_2 = &key;
			crate::database::native::query_as(
				&Query::select()
					.columns([Alias::new("content"), Alias::new("message_id")])
					.from(Alias::new("run_inputs"))
					.and_where(
						Condition::all()
							.add(
								reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("run_id")))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_1.to_owned()).into()],
									)),
							)
							.add(
								reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
									"idempotency_key",
								)))
								.eq(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								)),
							),
					)
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["content", "message_id"])
			.fetch_optional(&mut **access.tx)
			.await?
		};
		if previous
			.as_ref()
			.is_some_and(|(previous_content, _)| previous_content != content)
		{
			return Err(Error::Conflict("run message idempotency key reused".into()));
		}
		if let Some(Some(message_id)) = previous.as_ref().map(|(_, id)| id) {
			let attached: Option<Uuid> = {
				let query_bind_1 = message_id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("channel_attachments"))
						.and_where(
							Expr::col(Alias::new("message_id"))
								.eq(Expr::value(query_bind_1.to_owned())),
						)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **access.tx)
				.await?
			};
			if attached.is_some() {
				return Err(Error::Conflict(
					"run message idempotency key reused with media".into(),
				));
			}
		}
		Ok((run, previous.map(|(_, message_id)| message_id)))
	})
	.await?;
	let (run, existing_message) = preflight;
	let home = crate::federation::Home::new(f.clone(), run.clone());
	if existing_message.is_some() {
		if let Err(error) = f.deliver_run_messages(outside, &run).await {
			tracing::warn!(run_id=%id, %error, "accepted scoped run message awaits home delivery");
		}
		f.notify.notify_waiters();
		return Ok(());
	}
	let limit = async {
		f.require_terminal_safe_delivery(outside, &run).await?;
		f.run_message_limit(outside, &run).await
	}
	.await?;
	// Fetch only after the authorized preflight. Import and the new admission
	// then commit under the same run lock as the scoped authorization recheck.
	let history = if home.local() {
		Vec::new()
	} else {
		f.historical_run_message_batch(outside, &run).await?
	};
	if !home.local() && !home.reserve_run_message(outside, &key, content).await? {
		return Err(Error::Conflict(
			"remote home cannot reserve run messages during task termination".into(),
		));
	}
	// Keep the reservation leased while the scoped executor transaction runs.
	// The durable input below is required before promoting the home fence.
	let outcome = Access::scoped(outside, &f.store, identity, async |access| {
		crate::apps::workspaces::repositories::conducted::hold_of_run(&mut access.tx, id).await?;
		let current = access.run_for_interaction(id).await?;
		access
			.require(&access.resource("run", id, json!({})), "run.message")
			.await?;
		access
			.require(
				&access.resource("thread", current.thread_id, json!({})),
				"message.create",
			)
			.await?;
		f.store
			.import_remote_run_messages_in(access.tx.as_mut(), id, &history, limit)
			.await?;
		f.store
			.accept_run_message_in(
				access.tx.as_mut(),
				id,
				&identity.subject,
				content,
				&key,
				limit,
			)
			.await
	})
	.await;
	if let Err(error) = outcome {
		if matches!(error, Error::Conflict(_))
			&& f.recover_historical_run_message(outside, &run, &key, content)
				.await?
		{
			// Historical recovery is an accepted input, so keep its home fence.
		} else {
			if !home.local() {
				match f
					.store
					.run_input_sequence(outside, &identity.tenancy()?, id, &key, content)
					.await
				{
					Ok(_) => {
						// The admission may have committed even if its client observed
						// a late database error. Keep the fence and recover its sequence.
						home.commit_run_message(outside, &key, content).await?;
						return Ok(());
					}
					Err(Error::Conflict(_)) => {
						home.release_run_messages(outside, std::slice::from_ref(&key))
							.await?;
					}
					Err(check_error) => return Err(check_error),
				}
			}
			return Err(error);
		}
	}
	// The scoped path commits the executor ledger directly instead of going
	// through Federation::admit_run_message, so promote the home fence before
	// treating later delivery as best effort.
	if !home.local() {
		home.commit_run_message(outside, &key, content).await?;
	}
	if let Err(error) = f.deliver_run_messages(outside, &run).await {
		tracing::warn!(run_id=%id, %error, "accepted scoped run message awaits home delivery");
	}
	f.notify.notify_waiters();
	Ok(())
}

pub(crate) fn run_message_key(identity: &SubjectIdentity, id: Uuid, key: Uuid) -> String {
	format!(
		"subject-human:{}:{}:{id}:{key}",
		identity.tenant, identity.subject
	)
}

pub async fn answer(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	response: Value,
) -> Result<HumanRequest> {
	answer_request(outside, f, identity, id, AnswerInput::Human(response)).await
}

enum AnswerInput {
	Human(Value),
	Setting(aidash_domain::setting_requests::Answer),
}

#[allow(clippy::large_enum_variant)]
enum AnswerPlan {
	Done(HumanRequest),
	CheckHandover {
		run: Run,
		response: Value,
	},
	CheckOAuthClientSecret {
		client: Uuid,
		hosts: Vec<String>,
		value: Option<Value>,
	},
	PutTenantSecret {
		name: String,
		hosts: Vec<String>,
		value: String,
	},
}

pub(crate) async fn setting_answer(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	input: aidash_domain::setting_requests::Answer,
) -> Result<HumanRequest> {
	answer_request(outside, f, identity, id, AnswerInput::Setting(input)).await
}

async fn answer_request(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	input: AnswerInput,
) -> Result<HumanRequest> {
	let mut wakes =
		crate::apps::execution::repositories::external_agent_profiles::CardWakes::default();
	let plan = Access::scoped(outside, &f.store, identity, async |access| {
		let request = HumanRequestRecord::read_in(access.tx.as_mut(), id, false)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		// The key is assigned by the host. Even a delegated subject with
		// human.answer may not extend its own investigation.
		if request.kind == "APPROVAL_REQUIRED" {
			use reinhardt::db::orm::Model as _;
			let record = HumanRequestRecord::objects()
				.filter(HumanRequestRecord::field_id().eq(id))
				.all_with_executor(access.tx.as_mut())
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			if record.request_key.starts_with("judgment:")
				&& record.request_key.contains(":extend:")
			{
				access.require_user()?;
			}
		}
		// Addressed questions are published on the shared Card by its Conductor or a
		// linked member. A reply grants no access to the originating member's Run.
		if let Some(recipient) = HumanRequestRecord::recipient(access.tx.as_mut(), id).await? {
			if recipient != identity.subject
				|| !matches!(
					request.kind.as_str(),
					"QUESTION" | "INFORMATION_REQUEST" | "CONFIRMATION" | "APPROVAL_REQUIRED"
				) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			access
				.require_thread(request.thread_id, "thread.read")
				.await?;
			let resource = access.human_resource(&request).await?;
			access.require(&resource, "human.read").await?;
			access.require(&resource, "human.answer").await?;
			let AnswerInput::Human(response) = input else {
				return Err(Error::Invalid(
					"this request takes a different kind of answer".into(),
				));
			};
			let (answered, woken) = f
				.store
				.answer_in(access.tx.as_mut(), id, response, &identity.subject)
				.await?;
			wakes = woken;
			return Ok(AnswerPlan::Done(answered));
		}
		let run = access.run_for_interaction(request.run_id).await?;
		if request.thread_id != run.thread_id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let resource = access.human_resource(&request).await?;
		access.require(&resource, "human.read").await?;
		access.require(&resource, "human.answer").await?;
		match input {
			AnswerInput::Human(response) => {
				if request.kind == aidash_domain::setting_requests::KIND {
					return Err(Error::Invalid(
						"Use the Setting Request answer endpoint.".into(),
					));
				}
				// A Browser Handover hands the screen to the person at the root of
				// the Run's chain and to nobody else (ADR 0163).
				if request.kind == aidash_domain::browser::HANDOVER_REQUEST_KIND {
					return Ok(AnswerPlan::CheckHandover { run, response });
				}
				let (answered, woken) = f
					.store
					.answer_in(access.tx.as_mut(), id, response, &identity.subject)
					.await?;
				wakes = woken;
				if request.response.is_none() {
					crate::apps::knowledge::services::memory_edit::confirmed(
						&f.store, access, &answered, None,
					)
					.await?;
				}
				Ok(AnswerPlan::Done(answered))
			}
			AnswerInput::Setting(answer) => {
				answer_setting_plan(f, identity, access, &run, request, answer).await
			}
		}
	})
	.await?;
	let response = match plan {
		AnswerPlan::Done(request) => request,
		AnswerPlan::CheckHandover { run, response } => {
			let root = crate::apps::identity::repositories::oauth_connections::owner_of_run(
				outside, &f.store, &run,
			)
			.await?;
			if root.is_none_or(|owner| {
				owner.tenant != identity.tenant || owner.subject != identity.subject
			}) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			Access::scoped(outside, &f.store, identity, async |access| {
				let request = HumanRequestRecord::read_in(access.tx.as_mut(), id, false)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
				if HumanRequestRecord::recipient(access.tx.as_mut(), id)
					.await?
					.is_some() || request.kind != aidash_domain::browser::HANDOVER_REQUEST_KIND
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				let current = access.run_for_interaction(request.run_id).await?;
				if request.thread_id != current.thread_id {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				let resource = access.human_resource(&request).await?;
				access.require(&resource, "human.read").await?;
				access.require(&resource, "human.answer").await?;
				let (answered, woken) = f
					.store
					.answer_in(access.tx.as_mut(), id, response, &identity.subject)
					.await?;
				wakes = woken;
				if request.response.is_none() {
					crate::apps::knowledge::services::memory_edit::confirmed(
						&f.store, access, &answered, None,
					)
					.await?;
				}
				Ok(answered)
			})
			.await?
		}
		AnswerPlan::CheckOAuthClientSecret {
			client,
			hosts,
			value,
		} => {
			use aidash_application::tenant_secrets::Ownership;
			use aidash_domain::identity::tenant_administration::SECRET_USE;
			let service = crate::apps::identity::services::oauth_clients::service(&f.store);
			let row = service
				.get(outside, &identity.tenant, &identity.subject, client)
				.await?;
			let provider = row.provider.as_ref().ok_or_else(|| {
				Error::Invalid("The client needs a registered token endpoint.".into())
			})?;
			let host = reqwest::Url::parse(&provider.token_endpoint)
				.ok()
				.and_then(|u| u.host_str().map(str::to_owned))
				.ok_or_else(|| {
					Error::Internal("the registered token endpoint has no host".into())
				})?;
			if hosts.as_slice() != [host] {
				return Err(Error::Invalid(
					"The form must show the OAuth Client token endpoint host.".into(),
				));
			}
			let (action, owner) = if row.owner.is_some() {
				(SECRET_USE, Ownership::Me)
			} else {
				(SECRET_MANAGE, Ownership::Tenant)
			};
			let secret = Access::scoped(outside, &f.store, identity, async |access| {
				let request = secret_setting_request(
					access,
					f.store.deployment.as_str(),
					id,
					&row.issuer,
					action,
					false,
				)
				.await?;
				if request.response.is_some() {
					return Err(Error::Conflict("Setting Request already answered.".into()));
				}
				let Some(Value::String(secret)) = value else {
					return Err(Error::Invalid("Enter the client secret.".into()));
				};
				Ok(secret)
			})
			.await?;
			let deployment = f.store.deployment.to_string();
			let issuer = row.issuer.clone();
			let check: crate::apps::identity::services::secret_authority::Check =
				std::sync::Arc::new(move |access: &mut Access| -> BoxFuture<'_, Result<()>> {
					let (deployment, issuer) = (deployment.clone(), issuer.clone());
					Box::pin(async move {
						secret_setting_request(access, &deployment, id, &issuer, action, true)
							.await
							.map(drop)
					})
				});
			crate::apps::identity::services::oauth_clients::authorized_service(
				&f.store, identity, check,
			)
			.put_with_setting(
				outside,
				&identity.tenant,
				&identity.subject,
				Some(row.id),
				aidash_application::oauth_clients::Put {
					provider: row.provider,
					owner,
					issuer: row.issuer,
					client_id: row.client_id,
					client_secret: Some(secret.into()),
					expected_revision: row.revision,
				},
				Some(id),
			)
			.await?;
			answered_setting(outside, f, identity, id).await?
		}
		AnswerPlan::PutTenantSecret { name, hosts, value } => {
			let service = f.store.tenant_secrets.as_ref().ok_or_else(|| {
				Error::NotFound("Tenant Secrets are not available on this Deployment".into())
			})?;
			let (deployment, target) = (f.store.deployment.to_string(), name.clone());
			let authority = Authority::new(
				&f.store,
				identity,
				std::sync::Arc::new(move |access: &mut Access| -> BoxFuture<'_, Result<()>> {
					let (deployment, target) = (deployment.clone(), target.clone());
					Box::pin(async move {
						secret_setting_request(
							access,
							&deployment,
							id,
							&target,
							SECRET_MANAGE,
							true,
						)
						.await
						.map(drop)
					})
				}),
			);
			let saved = crate::apps::identity::services::tenant_secrets::authorized_service(
				&f.store, service, &authority,
			)
			.put_setting(
				outside,
				id,
				&identity.tenant,
				&name,
				hosts,
				value.into(),
				&identity.subject,
			)
			.await
			.map_err(crate::Error::from);
			authority.record_refusal(outside, saved).await?;
			// The Secret metadata, answer and wake event committed together.
			answered_setting(outside, f, identity, id).await?
		}
	};
	wakes.deliver();
	if response.kind == aidash_domain::setting_requests::KIND
		&& let Ok(aidash_domain::setting_requests::Form::Secret { name, .. }) =
			serde_json::from_str::<aidash_domain::setting_requests::Form>(&response.prompt)
		&& name == aidash_domain::external_agent::CLAUDE_API_KEY_SECRET
		&& response
			.response
			.as_ref()
			.is_some_and(|value| value.get("outcome").and_then(Value::as_str) == Some("saved"))
		&& let Err(error) =
			crate::apps::execution::repositories::external_agent_profiles::api_key_changed(
				outside,
				&f.store,
				&identity.tenant,
			)
			.await
	{
		// The hold checks its secret again within a minute anyway.
		tracing::warn!(tenant = %identity.tenant, %name, %error, "failed to announce a new External Agent API key");
	}
	f.notify.notify_waiters();
	Ok(response)
}

/// The Setting Request `id`, if the caller may still answer it with the secret
/// `name`: a Tenant Secret, or the issuer of a registered OAuth Client. `again` repeats a check that an
/// earlier transaction already recorded.
async fn secret_setting_request(
	access: &mut Access,
	deployment: &str,
	id: Uuid,
	name: &str,
	action: &str,
	again: bool,
) -> Result<HumanRequest> {
	access.require_user()?;
	let request = HumanRequestRecord::read_in(access.tx.as_mut(), id, false)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if HumanRequestRecord::recipient(access.tx.as_mut(), id)
		.await?
		.is_some()
		|| request.kind != aidash_domain::setting_requests::KIND
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let run = access.run_for_interaction(request.run_id).await?;
	if request.thread_id != run.thread_id
		|| !aidash_domain::setting_requests::is_tenant_configurator(&run.agent_id)
		|| !run.is_local(deployment)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let human = access.human_resource(&request).await?;
	let secret = access.resource("secret", name, json!({"name":name}));
	for (resource, action) in [
		(&human, "human.read"),
		(&human, "human.answer"),
		(&secret, action),
	] {
		if again {
			access.recheck(resource, action).await?;
		} else {
			access.require(resource, action).await?;
		}
	}
	Ok(request)
}

/// The Setting Request that the caller just answered, as far as the caller may
/// still read it.
async fn answered_setting(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
) -> Result<HumanRequest> {
	Access::scoped(outside, &f.store, identity, async |access| {
		let request = HumanRequestRecord::read_in(access.tx.as_mut(), id, false)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		let resource = access.human_resource(&request).await?;
		access.recheck(&resource, "human.read").await?;
		Ok(request)
	})
	.await
}

async fn answer_setting_plan(
	f: &Federation,
	identity: &SubjectIdentity,
	access: &mut Access,
	run: &Run,
	request: HumanRequest,
	answer: aidash_domain::setting_requests::Answer,
) -> Result<AnswerPlan> {
	use aidash_domain::setting_requests::{self, Action, Form};
	access.require_user()?;
	if request.kind != setting_requests::KIND
		|| !setting_requests::is_tenant_configurator(&run.agent_id)
		|| !run.is_local(f.store.deployment.as_str())
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let id = request.id;
	let form: Form = serde_json::from_str(&request.prompt)?;
	let response = form.answer(&answer)?;
	if let Some(existing) = &request.response {
		if existing == &response
			&& request.answered_by.as_deref() == Some(identity.subject.as_str())
		{
			return Ok(AnswerPlan::Done(request));
		}
		return Err(Error::Conflict("Setting Request already answered.".into()));
	}
	if let (
		Form::Secret {
			oauth_client: Some(client),
			hosts,
			..
		},
		Action::Accept,
	) = (&form, answer.action)
	{
		return Ok(AnswerPlan::CheckOAuthClientSecret {
			client: *client,
			hosts: hosts.clone(),
			value: answer.value,
		});
	}
	if let (Form::Secret { name, hosts, .. }, Action::Accept) = (form, answer.action) {
		let secret = access.resource("secret", &name, json!({"name":name}));
		access.require(&secret, SECRET_MANAGE).await?;
		if f.store.tenant_secrets.is_none() {
			return Err(Error::NotFound(
				"Tenant Secrets are not available on this Deployment".into(),
			));
		}
		let Some(Value::String(value)) = answer.value else {
			return Err(Error::Invalid("Enter a secret value.".into()));
		};
		return Ok(AnswerPlan::PutTenantSecret { name, hosts, value });
	}
	HumanRequestRecord::lock_setting(access.tx.as_mut(), id, run.id).await?;
	HumanRequestRecord::record_answer(
		access.tx.as_mut(),
		id,
		response,
		&identity.subject,
		Some(run.thread_id),
	)
	.await
	.map(AnswerPlan::Done)
}

pub async fn abandon(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	revision: i64,
	reason: &str,
) -> Result<Task> {
	let task = Access::scoped(outside, &f.store, identity, async |access| {
		crate::apps::workspaces::repositories::conducted::hold_of_task(&mut access.tx, id).await?;
		let task: Task = {
			let query_bind_1 = id;
			aidash_server::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("tasks"))
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
			.await?
		}
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		let thread = access.thread(task.thread_id).await?;
		access.context = thread.attributes.clone();
		access.require(&thread, "thread.read").await?;
		let resource = access.task_resource(&task).await?;
		access.require(&resource, "task.read").await?;
		access.require(&resource, "task.abandon").await?;
		// The Store never waits for the Task. A person's request does, in its
		// turn, for whoever is writing it.
		crate::apps::workspaces::repositories::goals::locked_task(&mut **access.tx, id).await?;
		f.store
			.abandon_task_in(&mut access.tx, id, revision, reason, &identity.subject)
			.await
	})
	.await?;
	f.notify.notify_waiters();
	Ok(task)
}

use reinhardt::query::ColumnRef;

use reinhardt::query::SimpleExpr;

/// The Run whose failed attempt a resume of `task` continues, with the policy
/// revision under which the Run's own delegation chain held. Judged before the
/// Goal's transaction takes its locks, because the chain is read in a scope of
/// its own. It says nothing to the caller: whoever may not control the Run is
/// refused later whatever this found.
async fn resumable_run(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
) -> Result<Option<(Uuid, Option<i64>)>> {
	use crate::apps::execution::repositories::settlement as settlements;
	let found = f
		.store
		.pool
		.scoped_with(outside, &identity.tenancy()?, async |tx| {
			let settled = settlements::latest_for_task_in(tx.as_mut(), task).await?;
			let Some(aidash_domain::settlement::SettlementOutcome::RunAttempt { run_id, .. }) =
				settled.as_ref().map(|settled| settled.outcome())
			else {
				return Ok(None);
			};
			let run_id = *run_id;
			let local: Option<RunMetadata> = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(tx.as_mut())
			.await?;
			Ok(Some((run_id, local)))
		})
		.await?;
	let Some((run_id, local)) = found else {
		return Ok(None);
	};
	let Some(run) = local else {
		return Ok(Some((run_id, None)));
	};
	let proven = match super::execution::proof_for_run(outside, &f.store, &run).await {
		Ok(Some(proof)) => {
			let revision = proof.snapshot.revision;
			proof.finish(Ok(())).await?;
			Some(revision)
		}
		Ok(None) => None,
		Err(error) => {
			tracing::info!(run = %run_id, %error, "the authority of a Run to resume does not hold");
			None
		}
	};
	Ok(Some((run_id, proven)))
}

pub(crate) async fn task_goal(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	change: Option<crate::apps::workspaces::repositories::goals::Change>,
) -> Result<crate::apps::workspaces::repositories::goals::Detail> {
	use crate::apps::workspaces::repositories::goals;
	use aidash_domain::coordination::{Refusal, task::TaskRefusal};
	use aidash_domain::tool::ReceiptRefusal;
	let resumable = match &change {
		Some(change) if change.resume => resumable_run(outside, f, identity, id).await?,
		_ => None,
	};
	let changed = change.is_some();
	let (detail, resend) = Access::scoped(outside, &f.store, identity, async |access| {
		// A read takes no row lock: a reader the checks below refuse must not
		// hold up the Task's writers.
		if changed {
			crate::apps::workspaces::repositories::conducted::hold_of_task(&mut access.tx, id)
				.await?;
		}
		let task = goals::task(&mut **access.tx, id, changed).await?;
		let thread = access.thread(task.thread_id).await?;
		access.context = thread.attributes.clone();
		access.require(&thread, "thread.read").await?;
		let resource = access.task_resource(&task).await?;
		access.require(&resource, "task.read").await?;
		let Some(update) = change else {
			let mut detail = goals::detail(&mut **access.tx, &task).await?;
			if task.status == aidash_domain::TaskStatus::Failed
				&& let Some(run) = settled_run(access, id).await?
			{
				let run = access.resource("run", run, resource.attributes);
				if access.decide_hint(&run, "run.control").await? {
					detail.stopped = goals::resume::stopped_in(&mut **access.tx, id).await?;
				}
			}
			return Ok((detail, None));
		};
		let authority = match resumable {
			Some((run, proven)) => {
				let resource = access.resource("run", run, resource.attributes.clone());
				access.require(&resource, "run.control").await?;
				let local = goals::locked_execution(&mut **access.tx, run)
					.await?
					.is_some();
				Some(goals::RunAuthority {
					run,
					// Another Node proves the chain of the Run it executes with this
					// Home before it restarts that Run.
					current: !local || proven == Some(access.snapshot.revision),
				})
			}
			None => None,
		};
		let result = crate::apps::identity::services::goal_edits::change_under(
			&mut **access.tx,
			&task,
			&identity.subject,
			update,
			authority,
		)
		.await;
		// A person sees a state conflict. A child Goal edit through task_delegate
		// keeps the typed refusal so the parent Run can continue on either Node.
		match result {
			Err(Error::ToolRefused(reason))
				if matches!(
					reason.as_ref(),
					ReceiptRefusal::Coordination(Refusal::Task(TaskRefusal::RemoteGoalPinned))
				) =>
			{
				Err(Error::Conflict(reason.message()))
			}
			other => other,
		}
	})
	.await?;
	if let Some(resend) = resend {
		send_resume(outside, f, identity, id, resend).await?;
	}
	if changed {
		f.notify.notify_waiters();
	}
	Ok(detail)
}

/// Record that the person checked an outside effect nobody recorded, so the
/// failed Task may go on (#1195, #1621). It takes the same authority as the
/// resume it makes possible.
pub(crate) async fn acknowledge_call(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	call: Uuid,
	input: crate::apps::workspaces::repositories::goals::Acknowledge,
) -> Result<crate::apps::workspaces::repositories::goals::Detail> {
	use crate::apps::workspaces::repositories::goals;
	Access::scoped(outside, &f.store, identity, async |access| {
		crate::apps::workspaces::repositories::conducted::hold_of_task(&mut access.tx, id).await?;
		let task = goals::task(&mut **access.tx, id, true).await?;
		let thread = access.thread(task.thread_id).await?;
		access.context = thread.attributes.clone();
		access.require(&thread, "thread.read").await?;
		let resource = access.task_resource(&task).await?;
		access.require(&resource, "task.read").await?;
		let run = settled_run(access, id)
			.await?
			.ok_or_else(|| Error::Conflict("Task has no settled attempt".into()))?;
		let run = access.resource("run", run, resource.attributes);
		access.require(&run, "run.control").await?;
		goals::resume::acknowledge_in(
			&mut **access.tx,
			&identity.tenant,
			&task,
			&identity.subject,
			call,
			&input,
		)
		.await?;
		let mut detail = goals::detail(&mut **access.tx, &task).await?;
		detail.stopped = goals::resume::stopped_in(&mut **access.tx, id).await?;
		Ok(detail)
	})
	.await
}

/// The Run whose attempt `task` last ended on.
async fn settled_run(access: &mut Access, task: Uuid) -> Result<Option<Uuid>> {
	use aidash_domain::settlement::SettlementOutcome;
	let settled = crate::apps::execution::repositories::settlement::latest_for_task_in(
		&mut **access.tx,
		task,
	)
	.await?;
	Ok(settled.and_then(|settled| match settled.outcome() {
		SettlementOutcome::RunAttempt { run_id, .. } => Some(*run_id),
		_ => None,
	}))
}

/// Tell the executing Node to go on. The Home keeps the resume until then: an
/// answer that got lost is repeated by the next request, and a refusal ends the
/// Task again as it was, because no attempt started.
async fn send_resume(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
	resend: crate::apps::workspaces::repositories::goals::Resend,
) -> Result<()> {
	use aidash_domain::federation::execution::admission::RemoteExecutionControl;
	let resume = resend.resume;
	let sent = aidash_application::authorization::home::control(
		outside,
		&crate::bootstrap::home_execution_repository(
			f,
			super::identity::Actor::Subject(identity.clone()),
		),
		task,
		resend.grant_id,
		RemoteExecutionControl::ResumeSettlement {
			settlement_id: resume.settlement_id,
			operation_id: resume.operation_id,
			acknowledged: resume.acknowledged.clone(),
			goal_rewritten: resume.goal_rewritten,
		},
	)
	.await;
	let Err(error) = sent else {
		return Ok(());
	};
	if error.is_forbidden()
		|| matches!(
			error,
			aidash_application::Error::Conflict(_)
				| aidash_application::Error::Invalid(_)
				| aidash_application::Error::NotFound(_)
		) {
		let mut tx = f
			.store
			.pool
			.begin_with(outside, &identity.tenancy()?)
			.await?;
		crate::apps::workspaces::repositories::goals::resume::withdraw_in(
			tx.as_mut(),
			&identity.tenant,
			task,
			&resume,
		)
		.await?;
		tx.commit().await?;
		f.notify.notify_waiters();
	}
	Err(error.into())
}
