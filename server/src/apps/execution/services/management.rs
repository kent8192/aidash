//! Management use cases.
use crate::apps::workspaces::repositories::media::stored::CheckedMedia;
use crate::{
	Error, Result,
	apps::execution::serializers::runs::{RunDetails, RunDetailsQuery},
	apps::execution::serializers::state::StateResponse,
	apps::federation::remote::serializers::actions::SentResponse,
	apps::identity::serializers::session::AccessProfile,
	authorization::{execution, identity::Actor, interaction},
	domain::*,
	federation::Federation,
};
use aidash_application::tenancy::TenancyScope;
use futures_util::StreamExt;
use http::HeaderMap;
use reinhardt::http::StreamBody;
use reinhardt::injectable;
use reinhardt::query::Expr;
use reinhardt::query::PostgresQueryBuilder;
use reinhardt::query::Query;
use reinhardt::query::QueryStatementBuilder as _;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::apps::execution::serializers::management::ClaimInput;
use crate::apps::execution::serializers::management::ControlInput;
use crate::apps::execution::serializers::management::EventQuery;
use crate::apps::execution::serializers::management::InferenceStreamQuery;
use crate::apps::workspaces::serializers::management::MessageInput;

use crate::apps::identity::services::http_auth::scoped;

/// The one process-wide OpenRouter catalog, read by the model picker and by
/// the Data Protection impact preview (#963).
pub(crate) static OPENROUTER_CATALOG: aidash_application::catalog::CatalogCache =
	aidash_application::catalog::CatalogCache::new();

#[derive(Clone)]
pub struct HarnessManagement {
	runtime: Federation,
	event_streams: crate::sse::Service,
	catalog: std::sync::Arc<dyn aidash_application::ports::ModelCatalog>,
	catalog_fixture: Option<reinhardt::Depends<CatalogForTest>>,
}

/// Per-application model catalog and clock for deterministic HTTP tests.
#[doc(hidden)]
pub struct CatalogForTest {
	source: std::sync::Arc<dyn aidash_application::ports::ModelCatalog>,
	cache: aidash_application::catalog::CatalogCache,
	clock: Box<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>,
}
impl CatalogForTest {
	#[doc(hidden)]
	pub fn new_for_test(
		source: std::sync::Arc<dyn aidash_application::ports::ModelCatalog>,
		clock: impl Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync + 'static,
	) -> Self {
		Self {
			source,
			cache: aidash_application::catalog::CatalogCache::new(),
			clock: Box::new(clock),
		}
	}
}

#[injectable(scope = "request")]
pub async fn provide(
	#[inject] runtime: Federation,
	#[inject] event_streams: reinhardt::Depends<crate::sse::Service>,
	#[inject] catalog_fixture: Option<reinhardt::Depends<CatalogForTest>>,
) -> HarnessManagement {
	HarnessManagement {
		catalog: crate::bootstrap::model_catalog(runtime.client.clone()),
		catalog_fixture,
		runtime,
		event_streams: (*event_streams).clone(),
	}
}
impl HarnessManagement {
	pub(crate) async fn thread_runs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
		q: crate::apps::execution::serializers::management::ThreadRunListQuery,
	) -> Result<aidash_application::authorization::bounded_reads::RunPage> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let cursor = q
			.cursor
			.as_deref()
			.map(Uuid::parse_str)
			.transpose()
			.map_err(|_| Error::Invalid("invalid cursor".into()))?;
		crate::authorization::access::Access::scoped(
			outside,
			&self.runtime.store,
			&identity,
			async |access| {
				// A list: a silent Node leaves its Runs unconfirmed instead of failing it (#770).
				access.lists = true;
				let mut page = aidash_application::authorization::bounded_reads::thread_runs(
					&mut crate::apps::identity::repositories::visibility::bounded_reads::Reads {
						federation: &self.runtime,
						access,
						task_thread: None,
						selected_run: None,
						node: None,
					},
					id,
					q.live,
					cursor,
				)
				.await?;
				crate::apps::execution::repositories::interventions::listed(
					&mut **access.tx,
					&mut page.items,
				)
				.await?;
				Ok(page)
			},
		)
		.await
	}
	pub(crate) async fn task_runs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
		q: crate::apps::execution::serializers::management::RunListQuery,
	) -> Result<aidash_application::authorization::bounded_reads::RunPage> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let cursor = q
			.cursor
			.as_deref()
			.map(Uuid::parse_str)
			.transpose()
			.map_err(|_| Error::Invalid("invalid cursor".into()))?;
		crate::authorization::access::Access::scoped(
			outside,
			&self.runtime.store,
			&identity,
			async |access| {
				access.lists = true;
				let mut page = aidash_application::authorization::bounded_reads::runs(
					&mut crate::apps::identity::repositories::visibility::bounded_reads::Reads {
						federation: &self.runtime,
						access,
						task_thread: None,
						selected_run: None,
						node: None,
					},
					id,
					cursor,
				)
				.await?;
				crate::apps::execution::repositories::interventions::listed(
					&mut **access.tx,
					&mut page.items,
				)
				.await?;
				Ok(page)
			},
		)
		.await
	}
	pub(crate) async fn human_requests(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		q: crate::apps::execution::serializers::management::HumanListQuery,
	) -> Result<aidash_application::authorization::bounded_reads::HumanPage> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let cursor = q
			.cursor
			.as_deref()
			.map(Uuid::parse_str)
			.transpose()
			.map_err(|_| Error::Invalid("invalid cursor".into()))?;
		crate::authorization::access::Access::scoped(
			outside,
			&self.runtime.store,
			&identity,
			async |access| {
				access.lists = true;
				aidash_application::authorization::bounded_reads::humans(
					&mut crate::apps::identity::repositories::visibility::bounded_reads::Reads {
						federation: &self.runtime,
						access,
						task_thread: None,
						selected_run: None,
						node: q.node.as_deref(),
					},
					q.run,
					q.state,
					cursor,
				)
				.await
				.map_err(Into::into)
			},
		)
		.await
	}
	pub(crate) async fn state(
		&self,
		actor: Actor,
		query: crate::apps::execution::serializers::state::StateQuery,
	) -> Result<Response> {
		let f = self.runtime.clone();

		if let Some(scope) = scoped(&f, actor) {
			let deployment =
				crate::apps::federation::peer::services::identity::publication(&f).await?;
			let state = crate::database::provider_io::run_owner(
				crate::database::provider_io::run_root(async |outside| {
					scope
						.state(
							outside,
							deployment,
							&f,
							query.node.as_deref(),
							query.events_before,
						)
						.await
				}),
			)
			.await?;
			return crate::marketplace::state_response(&scope.store, &scope.identity, state).await;
		}
		// A Deployment Administrator holds no Tenant authority (#484, #301): the
		// state carries the access profile and the Deployment identity only.
		let state = StateResponse {
			offering: crate::bootstrap::build::offering().as_str().to_owned(),
			access: AccessProfile::DeploymentAdministrator,
			deployment: crate::apps::federation::peer::services::identity::publication(&f).await?,
			registry: Vec::new(),
			threads: Vec::new(),
			tasks: Vec::new(),
			runs: Vec::new(),
			human_requests: Vec::new(),
			conversations: Vec::new(),
			events: Vec::new(),
			partial: false,
			unconfirmed: Vec::new(),
			next_cursors: Default::default(),
		};
		Ok(Response::ok().with_json(&state)?)
	}
	pub(crate) async fn thread_page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		query: crate::apps::execution::serializers::state::ThreadPageQuery,
	) -> Result<crate::apps::execution::serializers::state::ThreadPage> {
		use aidash_application::ports::authorization::state::ThreadStateScope;
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let cursor = query
			.cursor
			.as_deref()
			.map(Uuid::parse_str)
			.transpose()
			.map_err(|_| Error::Invalid("invalid cursor".into()))?;
		crate::authorization::access::Access::scoped(
			outside,
			&self.runtime.store,
			&identity,
			async |access| {
				let mut scope =
					crate::apps::identity::repositories::visibility::state::StateReads {
						access,
						federation: &self.runtime,
					};
				let ids = scope
					.thread_candidates(query.node.as_deref(), cursor)
					.await?;
				let next_cursor = (ids.len()
					== aidash_application::authorization::bounded_reads::PAGE_SIZE)
					.then(|| ids.last().unwrap().to_string());
				let mut visible = Vec::new();
				for id in ids {
					if scope.allowed(id, "thread.read").await? {
						visible.push(id);
					}
				}
				Ok(crate::apps::execution::serializers::state::ThreadPage {
					items: scope.thread_rows(&visible).await?,
					next_cursor,
				})
			},
		)
		.await
	}
	/// The OpenRouter catalog for model definitions, which any member may
	/// read, from one process-wide copy (#362).
	pub(crate) async fn openrouter_models(
		&self,
	) -> Result<aidash_domain::catalog::CatalogSnapshot> {
		if let Some(fixture) = &self.catalog_fixture {
			return Ok(fixture
				.cache
				.get(fixture.source.as_ref(), &fixture.clock)
				.await?);
		}
		Ok(OPENROUTER_CATALOG
			.get(self.catalog.as_ref(), chrono::Utc::now)
			.await?)
	}
	pub(crate) async fn task_claim(
		&self,
		actor: Actor,
		id: Uuid,
		input: ClaimInput,
	) -> Result<Task> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		execution::claim(&f, &identity, id, input.revision, &input.agent).await
	}
	pub(crate) async fn run_get(
		&self,
		actor: Actor,
		id: Uuid,
		page: RunDetailsQuery,
	) -> Result<RunDetails> {
		let f = self.runtime.clone();
		// Run details are Tenant content: an administrator reads none (#484).
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		execution::details_page(&f, &identity, id, page.into_page()?).await
	}
	pub(crate) async fn run_subnodes(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
	) -> Result<Vec<crate::apps::execution::serializers::subnodes::SubnodeView>> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::apps::identity::services::execution::subnodes::list(
			outside,
			&self.runtime,
			&identity,
			id,
		)
		.await
	}
	pub(crate) async fn dissolve_subnode(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
	) -> Result<crate::apps::execution::serializers::subnodes::Dissolved> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::apps::identity::services::execution::subnodes::dissolve(
			outside,
			&self.runtime,
			&identity,
			id,
		)
		.await
	}
	pub(crate) async fn run_control(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
		input: ControlInput,
	) -> Result<execution::management::RunManagement> {
		use execution::management::{self, ManagementAction, RunManagementInput};
		let f = self.runtime.clone();
		// A Deployment Administrator controls a Run only through a Safety Stop
		// (`/management`, ADR 0101): no resume, and no content returned.
		// The refusal comes before any mutation or serialization.
		let Actor::Subject(identity) = &actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		// Stopping never depends on what the Run has read, and there is one
		// check for it. Resuming depends on what the Run has read and waits
		// behind an Authority Change before its Visibility Epoch begins (ADR 0121).
		let action = match input.action {
			crate::domain::RunControlAction::Resume => {
				if let Some(pause_id) = input.manual_recompaction {
					return Ok(execution::recompact(&f, identity, id, pause_id)
						.await?
						.into());
				}
				return Ok(execution::resume(&f, identity, id).await?.into());
			}
			crate::domain::RunControlAction::Pause => {
				if input.manual_recompaction.is_some() {
					return Err(Error::Invalid(
						"manual_recompaction is only valid with action \"resume\"".into(),
					));
				}
				ManagementAction::Pause
			}
			crate::domain::RunControlAction::Cancel => {
				if input.manual_recompaction.is_some() {
					return Err(Error::Invalid(
						"manual_recompaction is only valid with action \"resume\"".into(),
					));
				}
				ManagementAction::Cancel
			}
		};
		management::control(outside, f, actor, id, RunManagementInput { action }).await
	}
	/// The caller's Runs that an Account suspension paused. A Deployment
	/// Administrator has no Runs of its own and is refused, as on resume.
	pub(crate) async fn suspended_runs(
		&self,
		actor: Actor,
	) -> Result<crate::apps::execution::serializers::management::SuspendedRuns> {
		let Actor::Subject(identity) = &actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		Ok(
			crate::apps::execution::serializers::management::SuspendedRuns {
				runs: execution::suspension_paused(&self.runtime, identity).await?,
			},
		)
	}
	/// Resumes each of the caller's Runs that an Account suspension paused,
	/// one at a time through the manual resume and all of its checks, and
	/// reports each Run (#876 decision 17). A Deployment Administrator has no
	/// Runs of its own and is refused, as on `/control`.
	pub(crate) async fn resume_suspended(
		&self,
		actor: Actor,
	) -> Result<crate::apps::execution::serializers::management::SuspendedRunsResume> {
		use crate::apps::execution::serializers::management::{
			SuspendedRunResume, SuspendedRunsResume,
		};
		let Actor::Subject(identity) = &actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let f = &self.runtime;
		let mut runs = Vec::new();
		for id in execution::suspension_paused(f, identity).await? {
			runs.push(match execution::resume(f, identity, id).await {
				Ok(_) => SuspendedRunResume::resumed(id),
				// An Atomic Transaction committed mid-request: the whole request
				// is answered 503 and sent again, rather than reporting the rest
				// as refused (ADR 0153). Resuming a resumed Run is a no-op.
				Err(Error::StaleInference) => return Err(Error::StaleInference),
				Err(error) => SuspendedRunResume::refused(id, error),
			});
		}
		Ok(SuspendedRunsResume { runs })
	}
	/// Declining answers as `/control` does. A Deployment Administrator never declines.
	pub(crate) async fn run_decline_call(
		&self,
		actor: Actor,
		id: Uuid,
		input: crate::apps::execution::serializers::management::DeclineCallInput,
	) -> Result<execution::management::RunManagement> {
		let Actor::Subject(identity) = &actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		Ok(
			execution::decline_call(&self.runtime, identity, id, &input.call, input.rest_of_run)
				.await?
				.into(),
		)
	}
	pub(crate) async fn run_message(
		&self,
		actor: Actor,
		id: Uuid,
		input: MessageInput,
	) -> Result<SentResponse> {
		let f = self.runtime.clone();
		if !input.attachment_ids.is_empty() {
			return self.run_media_message(actor, id, input).await;
		}

		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				interaction::message_keyed(
					outside,
					&f,
					&identity,
					id,
					&input.content,
					input.idempotency_key,
				)
				.await
			},
		))
		.await?;
		Ok(SentResponse { sent: true })
	}
	pub(crate) async fn decide_completion_review(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
		input: aidash_domain::threads::kanban::CompletionReviewDecisionRequest,
	) -> Result<aidash_domain::threads::kanban::CardCompletionReview> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let decision = crate::authorization::access::Access::scoped(
			outside,
			&self.runtime.store,
			&identity,
			async |access| {
				crate::apps::execution::repositories::completion_reviews::decide(access, id, &input)
					.await
			},
		)
		.await?;
		self.runtime.notify.notify_waiters();
		Ok(decision)
	}

	pub(crate) async fn human_answer(
		&self,
		actor: Actor,
		id: Uuid,
		response: Value,
	) -> Result<HumanRequest> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| interaction::answer(outside, &f, &identity, id, response).await,
		))
		.await
	}
	pub(crate) async fn setting_answer(
		&self,
		actor: Actor,
		id: Uuid,
		input: aidash_domain::setting_requests::Answer,
	) -> Result<HumanRequest> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				interaction::setting_answer(outside, &self.runtime, &identity, id, input).await
			},
		))
		.await
	}
	pub(crate) async fn events(&self, actor: Actor, q: EventQuery) -> Result<Response> {
		let f = self.runtime.clone();
		// Events are Tenant content: an administrator reads none (#484).
		let Some(scope) = scoped(&f, actor) else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let page = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				scope
					.events_with_cursor(outside, q.after, q.thread_id, 500)
					.await
			},
		))
		.await?;
		let cursor = page.cursor;
		let mut response =
			crate::marketplace::events::response(&scope.store, &scope.identity, page).await?;
		response
			.headers
			.insert("x-aidash-event-cursor", cursor.into());
		Ok(response)
	}

	pub(crate) async fn stream(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		browser: Option<crate::dashboard_auth::BrowserOrigin>,
		headers: HeaderMap,
		q: EventQuery,
		lease: Option<crate::http::SseLeaseHandle>,
	) -> Result<StreamBody> {
		let cursor = headers
			.get("last-event-id")
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.parse().ok())
			.unwrap_or(q.after);
		let stream = self
			.event_streams
			.open(
				outside,
				self.runtime.clone(),
				crate::sse::StreamRequest {
					actor,
					browser,
					headers,
					cursor,
					thread: q.thread_id,
					lease,
				},
			)
			.await?;
		Ok(keepalive(stream))
	}

	/// Display-only Inference Progress of one Run, resumable by `progress_seq`.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub(crate) async fn run_inference_stream(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		browser: Option<crate::dashboard_auth::BrowserOrigin>,
		headers: HeaderMap,
		run: Uuid,
		q: InferenceStreamQuery,
		lease: Option<crate::http::SseLeaseHandle>,
	) -> Result<StreamBody> {
		let cursor = headers
			.get("last-event-id")
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.parse().ok())
			.or(q.after);
		let stream = self
			.event_streams
			.open_run(
				outside,
				self.runtime.clone(),
				crate::sse::RunStreamRequest {
					actor,
					browser,
					headers,
					run,
					cursor,
					lease,
				},
			)
			.await?;
		Ok(keepalive(stream))
	}
	pub(crate) async fn health(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Value> {
		let f = self.runtime.clone();
		crate::database::native::query(
			&Query::select()
				.expr(Expr::cust("1"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?;
		Ok(json!({"status":"ok","deployment":f.config.deployment}))
	}
	pub(crate) async fn run_media_message(
		&self,
		actor: Actor,
		id: Uuid,
		input: MessageInput,
	) -> Result<SentResponse> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = &actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let identity = identity.clone();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				let run = crate::authorization::access::Access::scoped(
					outside,
					&f.store,
					&identity,
					async |access| access.run_for_interaction(id).await,
				)
				.await?;
				let external = input.idempotency_key.unwrap_or_else(Uuid::new_v4);
				let key = interaction::run_message_key(&identity, id, external);
				let f_ref = &f;
				let input_ref = &input;
				let key_ref = &key;
				let run_ref = &run;
				let mut checked = CheckedMedia::default();
				// What the message's media still need of the blob store. The
				// message is then rolled back and sent again.
				let needs = std::sync::Mutex::new(None);
				let needs_ref = &needs;
				loop {
					let checked_ref = &checked;
					let sent = crate::collaboration::access::Lease::scoped_message_create_boxed(
						outside,
						&f.store,
						actor.clone(),
						run.thread_id,
						move |access, _within| {
							Box::pin(async move {
								let visible = access.run_for_interaction(id).await?;
								if visible.thread_id != run_ref.thread_id {
									return Err(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::WrongScope,
									));
								}
								access
									.require(&access.resource("run", id, json!({})), "run.message")
									.await?;
								if !run_ref.is_local(f_ref.config.deployment.as_str()) {
									return Err(Error::Invalid(
										"media run messages require a local run".into(),
									));
								}
								let snapshot =
									visible.context.binding_snapshot.as_ref().ok_or_else(|| {
										Error::Invalid(
											"Run has no admitted Binding snapshot".into(),
										)
									})?;
								f_ref.store.require_run_projection(snapshot)?;
								let sender = access.identity.subject.clone();
								let principal = crate::registry::digest(&json!({
									"tenant": access.identity.tenant,
									"subject": access.identity.subject,
								}));
								let limit =
									f_ref.message_limit_in(&mut **access.tx, run_ref).await?;
								let (existing, record) =
									crate::apps::execution::models::RunInput::admit_media(
										access.tx.as_mut(),
										f_ref.config.deployment.as_str(),
										id,
										&sender,
										&input_ref.content,
										key_ref,
										limit,
									)
									.await?;
								let message = record.message_id.ok_or_else(|| {
									Error::Conflict("media input has no local message".into())
								})?;
								if existing {
									crate::apps::workspaces::models::ChannelAttachment::attach_run_media_in(
									access.tx.as_mut(),
									run_ref.thread_id,
									message,
									&principal,
									&input_ref.attachment_ids,
								)
								.await?;
									return Ok(());
								}
								let snapshot = run_ref.context.binding_snapshot.as_ref().ok_or(
									Error::Internal("a Run has no Binding snapshot".into()),
								)?;
								let agent = crate::registry::AgentConfig::from_snapshot(snapshot)?;
								let reference = agent.required_model()?;
								let model = aidash_application::registry::get_for_run(
									&mut crate::apps::registry::repositories::NativeScope(
										&mut **access.tx,
									),
									run_ref,
									&reference.id,
									&reference.version,
								)
								.await?;
								let model: crate::registry::ModelConfig =
									crate::registry::ModelConfig::from_stored(model.config)?;
								let mut render = None;
								let batch = aidash_application::execution::media::load(
								&mut crate::apps::workspaces::repositories::media::ScopedMedia {
									access,
									store: &f_ref.store,
									pending: Some((
										message,
										input_ref.attachment_ids.clone(),
										principal.clone(),
									)),
									render: &mut render,
								},
								run_ref.thread_id,
								&[(record.seq, message)],
								&model,
							)
							.await;
								if let Some(render) = render {
									*needs_ref.lock().expect("media needs") =
										Some(Needs::Render(render));
									return Err(Error::Conflict("MEDIA_NOT_READY".into()));
								}
								let batch = batch.map_err(|error| match error {
									aidash_application::Error::MediaRouteUnavailable {
										model: _,
										candidates,
									} => Error::Invalid(format!(
										"recipient model {} has no current media route for every selected format: {candidates:?}",
										model.model_id
									)),
									other => other.into(),
								})?;
								let unchecked = checked_ref.unchecked_batch(&batch);
								if !unchecked.is_empty() {
									*needs_ref.lock().expect("media needs") =
										Some(Needs::Check(unchecked));
									return Err(Error::Conflict("MEDIA_NOT_READY".into()));
								}
								crate::apps::workspaces::models::ChannelAttachment::attach_run_media_in(
								access.tx.as_mut(),
								run_ref.thread_id,
								message,
								&principal,
								&input_ref.attachment_ids,
							)
							.await?;
								let parts = batch.parts;
								let request =
									aidash_application::execution::media::admission_request(
										&model,
										json!({"run_message": input_ref.content}),
										parts,
									);
								request.validate()?;
								Ok(())
							})
						},
					)
					.await;
					let needed = needs.lock().expect("media needs").take();
					match needed {
						None => break sent,
						Some(Needs::Render(render)) => {
							let rendered = render.run(&f.store, outside, &identity.tenant).await?;
							crate::authorization::access::Access::scoped(
								outside,
								&f.store,
								&identity,
								async |access| rendered.publish(access).await,
							)
							.await?;
						}
						Some(Needs::Check(handles)) => {
							checked
								.check(&f.store, outside, &identity.tenant, handles)
								.await?;
						}
					}
				}
			},
		))
		.await?;
		f.notify.notify_waiters();
		Ok(SentResponse { sent: true })
	}
}

/// What a Run message's media need of the blob store before it can be sent.
enum Needs {
	Render(crate::apps::workspaces::repositories::media::stored::Render),
	Check(Vec<aidash_domain::media::MediaHandle>),
}

use reinhardt::Response;

/// Frame a connection stream with the 15 s comment keepalive used by every SSE route.
fn keepalive<T: Send + 'static>(mut stream: crate::sse::EventStream<T>) -> StreamBody {
	Box::pin(async_stream::stream! {
		let interval = std::time::Duration::from_secs(15);
		loop {
			match tokio::time::timeout(interval, stream.next()).await {
				Ok(Some(Ok(frame))) => yield Ok(frame.into_bytes()),
				Ok(Some(Err(error))) => match error {},
				Ok(None) => return,
				Err(_) => yield Ok(bytes::Bytes::from_static(b":\n\n")),
			}
		}
	})
}
