//! Management use cases.
use crate::{
	Error, Result,
	apps::workspaces::serializers::tasks::PageQuery,
	apps::workspaces::serializers::tasks::TaskPage,
	authorization::{identity::Actor, interaction},
	domain::*,
	federation::Federation,
};
use http::HeaderMap;
use reinhardt::injectable;
use uuid::Uuid;

use crate::apps::workspaces::serializers::management::AbandonInput;
use crate::apps::workspaces::serializers::management::TitleInput;
use crate::apps::workspaces::serializers::management::{
	CorrectionInput, PilotDecisionInput, SendHoldLifted, ThreadInput,
};

use crate::apps::identity::services::http_auth::scoped;

#[derive(Clone)]
pub struct CollaborationManagement {
	runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> CollaborationManagement {
	CollaborationManagement { runtime }
}
impl CollaborationManagement {
	pub(crate) async fn task_list(&self, actor: Actor, page: PageQuery) -> Result<TaskPage> {
		let f = self.runtime.clone();
		// Tasks are Tenant content: an administrator lists none (#484).
		let Some(scope) = scoped(&f, actor) else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| scope.task_page(outside, page.offset).await,
		))
		.await
	}
	/// Open a Thread and its Root Task from a request to a Node or a
	/// Conductor, with Playbooks when supplied.
	pub(crate) async fn thread_create(
		&self,
		actor: Actor,
		input: ThreadInput,
	) -> Result<aidash_domain::threads::ThreadOpened> {
		crate::http::validate(&input)?;
		let f = self.runtime.clone();
		if input.target.is_none()
			&& input.target_kind.is_none()
			&& let Some(request) = &input.request
		{
			let Actor::Subject(identity) = actor else {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			};
			// The Conductor drafts the Goal with the requester (#1271 decision 15).
			if input.goal.is_some() {
				return Err(Error::Invalid(
					"Start a conducted Thread with the request, Node, optional Task Model and optional Scratch Space."
						.into(),
				));
			}
			let title = if input.title.is_empty() {
				request
					.lines()
					.next()
					.unwrap_or(request)
					.chars()
					.take(100)
					.collect()
			} else {
				input.title
			};
			let playbooks = if input.playbooks.is_empty() {
				interaction::StartPlaybooks::Design
			} else {
				interaction::StartPlaybooks::Chosen {
					items: &input.playbooks,
					use_: input.playbook_use,
					standing_duties: input.standing_duties,
				}
			};
			return crate::database::provider_io::run_owner(
				crate::database::provider_io::run_root(async |outside| {
					interaction::conducted(
						outside,
						&f,
						&identity,
						interaction::ConductedStart {
							title: &title,
							request,
							node: input.node.as_ref(),
							task_model: input.task_model,
							playbooks,
							scratch_space_id: input.scratch_space_id,
							correction: None,
							share_intended: input.share_intended,
							completion_review: input.completion_review,
						},
					)
					.await
				}),
			)
			.await;
		}
		if !input.playbooks.is_empty() || !input.standing_duties.is_empty() {
			return Err(Error::Invalid(
				"A Playbook requires a conducted request.".into(),
			));
		}
		if input.title.is_empty() {
			return Err(Error::Invalid("Thread title is required".into()));
		}
		match (&input.target, &input.target_kind) {
			(Some(target), Some(target_kind)) => {
				let request = input.request.as_deref().ok_or_else(|| {
					Error::Invalid("a request to a Node needs its request text".into())
				})?;
				let Actor::Subject(identity) = actor else {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ActorNotAllowed,
					));
				};
				Ok(
					crate::database::provider_io::run_owner(
						crate::database::provider_io::run_root(async |outside| {
							interaction::conversation(
								outside,
								&f,
								&identity,
								aidash_application::threads::ConversationRequest {
									task_model: input.task_model,
									title: &input.title,
									request,
									goal: input.goal.as_deref(),
									target,
									target_kind: target_kind.as_str(),
									node: input.node.as_ref(),
									scratch_space_id: input.scratch_space_id,
									share_intended: input.share_intended,
									completion_review: input.completion_review,
								},
							)
							.await
						}),
					)
					.await?
					.into(),
				)
			}
			(None, None) => Err(Error::Invalid(
				"A Thread starts from a request, a Playbook or a Node.".into(),
			)),
			_ => Err(Error::Invalid(
				"target and target_kind are given together".into(),
			)),
		}
	}
	pub(crate) async fn save_topology(
		&self,
		actor: Actor,
		id: Uuid,
		headers: HeaderMap,
		input: super::super::serializers::management::SaveTopology,
	) -> Result<crate::apps::registry::serializers::contracts::RegistryCreateResult> {
		let team = self
			.topology(actor.clone(), id)
			.await?
			.topology
			.ok_or_else(|| Error::Conflict("The Thread has no Topology yet.".into()))?;
		if team.revision != input.revision {
			return Err(Error::Conflict(
				"Read the current Topology before saving.".into(),
			));
		}
		let playbook = aidash_domain::playbook::draft_team(&team.document, &input.description);
		let Actor::Subject(identity) = &actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let violations = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				crate::authorization::access::Access::scoped(
					outside,
					&self.runtime.store,
					identity,
					async |access| {
						access.require_thread(id, "thread.read").await?;
						crate::authorization::execution::conductor::plan::authoring::check_copy(
							access,
							id,
							&playbook,
							&input.name,
						)
						.await
					},
				)
				.await
			}),
		)
		.await?;
		if !violations.is_empty() {
			return Err(Error::InvalidDocument(violations));
		}
		let entry = serde_json::from_value(serde_json::json!({
			"id":"","version":"1.0.0","kind":aidash_domain::playbook::KIND,
			"name":{"en":input.name}, "description":{"en":input.description},
			"config":playbook
		}))?;
		crate::apps::registry::services::management::RegistryManagement {
			runtime: self.runtime.clone(),
		}
		.registry_create(actor, headers, entry)
		.await
	}

	pub(crate) async fn save_playbook_draft(
		&self,
		actor: Actor,
		id: Uuid,
		headers: HeaderMap,
		input: super::super::serializers::management::SaveTopology,
	) -> Result<reinhardt::Response> {
		let Actor::Subject(identity) = &actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let key = match headers.get("idempotency-key") {
			None => Uuid::new_v4(),
			Some(value) => value
				.to_str()
				.ok()
				.and_then(|value| value.parse().ok())
				.ok_or_else(|| Error::Invalid("Idempotency-Key must be a UUID.".into()))?,
		};
		let f = &self.runtime;
		let pending = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				crate::authorization::access::Access::scoped(
					outside,
					&f.store,
					identity,
					async |access| {
						crate::authorization::execution::conductor::plan::authoring::request(
							access,
							f,
							id,
							input.revision,
							&input.name,
							key,
						)
						.await
					},
				)
				.await
			}),
		)
		.await?;
		if pending {
			f.notify.notify_waiters();
			return Ok(
				reinhardt::Response::new(reinhardt::StatusCode::ACCEPTED).with_json(
					&super::super::serializers::management::DraftPending { pending: true },
				)?,
			);
		}
		Ok(reinhardt::Response::ok()
			.with_json(&self.save_topology(actor, id, headers, input).await?)?)
	}
	pub(crate) async fn topology(
		&self,
		actor: Actor,
		id: Uuid,
	) -> Result<crate::apps::workspaces::repositories::topology::CardTopology> {
		let scope = scoped(&self.runtime, actor).ok_or_else(|| Error::NotFound("Thread".into()))?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| scope.topology(outside, id).await,
		))
		.await
	}
	/// Correct a result of the closed Thread `id` in a new conducted Thread.
	pub(crate) async fn thread_correct(
		&self,
		actor: Actor,
		id: Uuid,
		input: CorrectionInput,
	) -> Result<aidash_domain::threads::ThreadOpened> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		};
		let request = aidash_domain::deliverable::ClosedRootCorrectionRequest {
			root_thread_id: id,
			completion_message_id: input.completion_message_id,
			deliverable_ids: input.deliverable_ids,
			drive_versions: input.drive_versions,
			reason: input.reason,
		};
		request.validate()?;
		let title: String = match input.title.as_deref().map(str::trim) {
			Some(title) if !title.is_empty() => title.to_owned(),
			_ => request
				.reason
				.trim()
				.lines()
				.next()
				.unwrap_or_default()
				.chars()
				.take(100)
				.collect(),
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				interaction::conducted(
					outside,
					&self.runtime,
					&identity,
					interaction::ConductedStart {
						title: &title,
						request: &request.reason,
						node: input.node.as_ref(),
						task_model: input.task_model,
						playbooks: interaction::StartPlaybooks::Design,
						scratch_space_id: None,
						correction: Some(&request),
						share_intended: false,
						completion_review: None,
					},
				)
				.await
			},
		))
		.await
	}
	pub(crate) async fn thread_get(
		&self,
		actor: Actor,
		id: Uuid,
		events_before: Option<i64>,
	) -> Result<crate::apps::workspaces::repositories::topology::ThreadDetail> {
		let f = self.runtime.clone();
		let Some(scope) = scoped(&f, actor) else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| scope.card_detail(outside, id, events_before).await,
		))
		.await
	}
	pub(crate) async fn thread_update(
		&self,
		actor: Actor,
		id: Uuid,
		input: TitleInput,
	) -> Result<Thread> {
		let f = self.runtime.clone();
		let Some(scope) = scoped(&f, actor) else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scope
					.update_with_options(
						outside,
						id,
						input.revision,
						&input.title,
						input.completion_review,
					)
					.await
			},
		))
		.await
	}
	pub(crate) async fn task_create(
		&self,
		actor: Actor,
		id: Uuid,
		headers: HeaderMap,
		input: NewTask,
	) -> Result<Task> {
		// Direct Threads can still start a cited extraction from completed Run
		// history. The repository checks the source and enforces the sole Root
		// Task of a conducted Thread.
		if input.parent_id.is_none()
			&& aidash_domain::deliverable::ExternalAgentFindingsRequest::from_requirements(
				&input.requirements,
			)?
			.is_none()
		{
			return Err(Error::Invalid(
				"A top-level Thread starts from a request, not from a Root Task.".into(),
			));
		}
		let f = self.runtime.clone();
		let Some(scope) = scoped(&f, actor) else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scope
					.create_task(
						outside,
						id,
						&input,
						headers.get("idempotency-key").and_then(|h| h.to_str().ok()),
					)
					.await
			},
		))
		.await
	}
	pub(crate) async fn task_abandon(
		&self,
		actor: Actor,
		id: Uuid,
		input: AbandonInput,
	) -> Result<Task> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				interaction::abandon(outside, &f, &identity, id, input.revision, &input.reason)
					.await
			},
		))
		.await
	}
}

impl CollaborationManagement {
	pub(crate) async fn task_goal(
		&self,
		actor: Actor,
		id: Uuid,
		change: Option<crate::apps::workspaces::repositories::goals::Change>,
	) -> Result<crate::apps::workspaces::repositories::goals::Detail> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				interaction::task_goal(outside, &self.runtime, &identity, id, change).await
			},
		))
		.await
	}

	pub(crate) async fn task_call_acknowledge(
		&self,
		actor: Actor,
		id: Uuid,
		call: Uuid,
		input: crate::apps::workspaces::repositories::goals::Acknowledge,
	) -> Result<crate::apps::workspaces::repositories::goals::Detail> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				interaction::acknowledge_call(outside, &self.runtime, &identity, id, call, input)
					.await
			},
		))
		.await
	}
}

impl CollaborationManagement {
	pub(crate) async fn lift_send_hold(
		&self,
		actor: Actor,
		thread: Uuid,
		hold: u64,
	) -> Result<SendHoldLifted> {
		use crate::apps::execution::models::subnode_journal::batch;
		use crate::apps::workspaces::repositories::{conducted, topology};
		use crate::authorization::{access::Access, execution::conductor::journal};
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				batch::retry!(outside; async {
					Access::scoped(outside, &self.runtime.store, &identity, async |access| {
						batch::begin(&mut **access.tx).await?;
						let result = async {
							topology::require_hold_person(access).await?;
							conducted::hold(&mut access.tx, thread).await?;
							let resource = access.thread(thread).await?;
							access.context = resource.attributes.clone();
							access.require(&resource, "thread.read").await?;
							let task = conducted::latest_root(access, thread)
								.await?
								.ok_or(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
							let resource = access.task_resource(&task).await?;
							access.require(&resource, "task.read").await?;
							access.require(&resource, "task.abandon").await?;
							journal::lift_send_hold(access, thread, hold).await?;
							Ok(SendHoldLifted { lifted: true })
						}
						.await;
						batch::finish(&mut **access.tx, result).await
					})
					.await
				})
				.await
			},
		))
		.await
	}
}

impl CollaborationManagement {
	pub(crate) async fn completion_reviews(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
	) -> Result<Vec<aidash_domain::threads::kanban::PendingCompletionReview>> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::authorization::access::Access::scoped(
			outside,
			&self.runtime.store,
			&identity,
			async |access| {
				access.lists = true;
				super::super::repositories::outcome::pending(access).await
			},
		)
		.await
	}

	pub(crate) async fn kanban(
		&self,
		actor: Actor,
		node: String,
		cursors: aidash_domain::threads::kanban::Cursors,
	) -> Result<aidash_domain::threads::kanban::Board> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::authorization::access::Access::scoped(
					outside,
					&self.runtime.store,
					&identity,
					async |access| {
						access.lists = true;
						crate::apps::workspaces::repositories::kanban::board(
							access,
							aidash_domain::nodes::NodeName::parse(&node)?,
							&cursors,
						)
						.await
					},
				)
				.await
			},
		))
		.await
	}
	pub(crate) async fn set_thread_visibility(
		&self,
		actor: Actor,
		node: String,
		input: super::super::serializers::management::ThreadVisibility,
	) -> Result<super::super::serializers::management::ThreadVisibility> {
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::authorization::access::Access::scoped(
					outside,
					&self.runtime.store,
					&identity,
					async |access| {
						let name = aidash_domain::nodes::NodeName::parse(&node)?;
						let resource = access.node_resource(&name).await?;
						access.require(&resource, "node.administer").await?;
						let sql = Query::update()
							.table(Alias::new("nodes"))
							.value(Alias::new("threads_node_readable"), input.node_readable)
							.and_where(Expr::col("tenant").eq(identity.tenant.as_str()))
							.and_where(Expr::col("name").eq(node))
							.to_string(PostgresQueryBuilder);
						crate::database::native::query(&sql)
							.execute(&mut **access.tx)
							.await?;
						Ok(input)
					},
				)
				.await
			},
		))
		.await
	}
}

impl CollaborationManagement {
	pub(crate) async fn topology_request(
		&self,
		actor: Actor,
		id: Uuid,
		headers: HeaderMap,
		input: super::super::repositories::topology_requests::EditRequest,
	) -> Result<super::super::repositories::topology_requests::PostedRequest> {
		let key = match headers.get("idempotency-key") {
			None => Uuid::new_v4(),
			Some(value) => value
				.to_str()
				.ok()
				.and_then(|s| s.parse().ok())
				.ok_or_else(|| Error::Invalid("Idempotency-Key must be a UUID.".into()))?,
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				super::super::repositories::topology_requests::post(
					outside,
					&self.runtime,
					actor,
					id,
					key,
					input,
				)
				.await
			},
		))
		.await
	}
	/// A person sets, replaces or clears the protective concurrency ceiling of
	/// a Work Queue (ADR 0193). The Conductor never chooses it, a Topology
	/// replacement never overwrites it, and the edit applies from the next
	/// dispatch slot without cancelling running items.
	pub(crate) async fn queue_limit(
		&self,
		actor: Actor,
		id: Uuid,
		queue: String,
		input: super::super::serializers::management::QueueLimitInput,
	) -> Result<crate::apps::workspaces::repositories::queue_limits::Applied> {
		use crate::apps::identity::services::person;
		use crate::apps::workspaces::repositories::queue_limits;
		use crate::authorization::execution::conductor::{self, teams};
		use aidash_domain::topology::work_queue::QueueLimit;

		let limit = match input.max_concurrency {
			None => {
				if input.why_limit.is_some() {
					return Err(Error::Invalid(
						"Omit why_limit when no limit is set.".into(),
					));
				}
				None
			}
			Some(max_concurrency) => {
				let limit = QueueLimit {
					max_concurrency,
					why_limit: input.why_limit.unwrap_or_default(),
				};
				limit.validate().map_err(Error::Invalid)?;
				Some(limit)
			}
		};
		let f = self.runtime.clone();
		use crate::apps::execution::models::subnode_journal::batch;
		let operation_key = format!("person-limit:{}", Uuid::new_v4());
		let applied = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				batch::retry!(outside; async {
					crate::apps::workspaces::access::Lease::scoped(
						outside,
						&f.store,
						actor.clone(),
						id,
						"message.create",
						async |lease| {
							batch::begin(&mut **lease.access_mut().tx).await?;
							let result = async {
								person::require_person(lease.access_mut()).await?;
								teams::require_open_root(lease.access_mut(), id).await?;
								let Some(mut saved) = conductor::saved(lease.access_mut(), id)
									.await?
									.filter(|saved| {
										saved
											.document
											.load_balancing
											.iter()
											.any(|entry| entry.queue == queue)
									})
								else {
									return Err(Error::NotFound("queue unavailable".into()));
								};
								let tenant = lease.access_mut().identity.tenant.clone();
								let by = lease.sender();
								let applied = queue_limits::write(
									lease.tx(),
									&tenant,
									id,
									&queue,
									limit.as_ref(),
									input.expected_revision,
									&by,
								)
								.await?;
								saved
									.change(
										&mut **lease.access_mut().tx,
										aidash_domain::topology::journal::Change::LimitChanged {
											queue: queue.clone(),
											limit: limit.as_ref().map(|l| l.max_concurrency),
										},
										operation_key.clone(),
									)
									.await?;
								Ok(applied)
							}
							.await;
							batch::finish(&mut **lease.access_mut().tx, result).await
						},
					)
					.await
				})
				.await
			}),
		)
		.await?;
		f.notify.notify_waiters();
		Ok(applied)
	}
	/// A person resumes a Work Queue's Breaker Hold (#1849), including one the
	/// Conductor may no longer resume. The failed items are retried first.
	pub(crate) async fn queue_resume(
		&self,
		actor: Actor,
		id: Uuid,
		queue: String,
	) -> Result<aidash_domain::topology::work_queue::WorkQueueSummary> {
		self.queue_breaker(actor, id, queue, BreakerAction::Resume)
			.await
	}

	/// A person takes an exit of a Work Queue's Pilot Gate (ADR 0253).
	pub(crate) async fn queue_pilot(
		&self,
		actor: Actor,
		id: Uuid,
		queue: String,
		input: PilotDecisionInput,
	) -> Result<aidash_domain::topology::work_queue::WorkQueueSummary> {
		use crate::authorization::execution::conductor::work_queues::pilot;

		let decision = pilot::Decision::parse(&input.decision, &input.reason)?;
		let summary = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				pilot::decide_as_person(
					outside,
					&self.runtime,
					actor,
					id,
					&queue,
					input.epoch,
					&decision,
				)
				.await
			}),
		)
		.await?;
		self.runtime.notify.notify_waiters();
		Ok(summary)
	}

	/// A person closes a Work Queue, typically one in a Breaker Hold: its
	/// failures become final and its waves report (#1849).
	pub(crate) async fn queue_close(
		&self,
		actor: Actor,
		id: Uuid,
		queue: String,
	) -> Result<aidash_domain::topology::work_queue::WorkQueueSummary> {
		self.queue_breaker(actor, id, queue, BreakerAction::Close)
			.await
	}

	async fn queue_breaker(
		&self,
		actor: Actor,
		id: Uuid,
		queue: String,
		action: BreakerAction,
	) -> Result<aidash_domain::topology::work_queue::WorkQueueSummary> {
		use crate::apps::execution::models::subnode_journal::batch;
		use crate::apps::identity::services::person;
		use crate::authorization::execution::conductor::{self, teams, work_queues};

		let f = self.runtime.clone();
		let operation_key = format!("person-breaker:{}", Uuid::new_v4());
		let summary = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				batch::retry!(outside; async {
				crate::apps::workspaces::access::Lease::scoped(
					outside,
					&f.store,
					actor.clone(),
					id,
					"message.create",
					async |lease| {
				batch::begin(&mut **lease.access_mut().tx).await?;
				let result = async {
					let access = lease.access_mut();
					person::require_person(access).await?;
					teams::require_open_root(access, id).await?;
					let Some(mut saved) = conductor::saved(access, id)
						.await?
						.filter(|saved| saved.runtime.queues.contains_key(&queue))
					else {
						return Err(Error::NotFound("queue unavailable".into()));
					};
					let mut summary = match action {
						BreakerAction::Resume => {
							let by = aidash_domain::topology::journal::LiftBy::Person {
								subject: access.identity.subject.clone(),
							};
							work_queues::resume_breaker(
								&mut **access.tx,
								&mut saved,
								&queue,
								by,
								operation_key.clone(),
							)
							.await?
						}
						BreakerAction::Close => {
							work_queues::close_queue(
								&f.store,
								access.tx.native_mut(),
								id,
								&mut saved,
								&queue,
								"Closed by a person.",
								operation_key.clone(),
							)
							.await?
						}
					};
					super::super::repositories::topology_history::filter_current_queues_for_card(
						access,
						id,
						std::slice::from_mut(&mut summary),
					)
					.await?;
					Ok(summary)
				}
				.await;
				batch::finish(&mut **lease.access_mut().tx, result).await
					},
				)
				.await
				})
				.await
			}),
		)
		.await?;
		f.notify.notify_waiters();
		Ok(summary)
	}
	pub(crate) async fn topology_history(
		&self,
		actor: Actor,
		id: Uuid,
		input: super::super::repositories::topology_history::HistoryQuery,
	) -> Result<super::super::repositories::topology_history::HistoryPage> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::NotFound("Thread".into()));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::authorization::access::Access::scoped(
					outside,
					&self.runtime.store,
					&identity,
					async |access| {
						super::super::repositories::topology_history::history(access, id, input)
							.await
					},
				)
				.await
			},
		))
		.await
	}
}

#[derive(Clone, Copy)]
enum BreakerAction {
	Resume,
	Close,
}
