//! PostgreSQL implementations of execution ports share the HTTP/worker Store.
use aidash_application::{Result, ports::ExecutionRecoveryStore};
use aidash_domain::{Run, semantic::Failure};
use async_trait::async_trait;
use uuid::Uuid;

pub struct RecoveryRepository {
	pub store: crate::store::Store,
}
#[async_trait]
impl ExecutionRecoveryStore for RecoveryRepository {
	async fn connection_wait_policy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Option<aidash_application::connection_wait::Policy>> {
		let Some(owner) = crate::apps::identity::repositories::oauth_connections::owner_of_run(
			outside,
			&self.store,
			run,
		)
		.await?
		else {
			return Ok(None);
		};
		let snapshot = crate::apps::identity::services::core::Authorization {
			pool: self.store.pool.clone(),
		}
		.snapshot(outside, &owner.tenant)
		.await?;
		let scope = aidash_application::tenancy::TenancyScope::tenant(&owner.tenant)?;
		let mut tx = self
			.store
			.control_pool
			.begin(&scope)
			.await?
			.into_executor()
			.await?;
		let covering = crate::apps::identity::repositories::approval_preferences::covering(
			tx.as_mut(),
			&snapshot.bundle,
			self.store.deployment.as_str(),
			Some(&owner.subject),
			&run.metadata(),
		)
		.await?;
		tx.commit().await.map_err(crate::Error::from)?;
		Ok(
			covering.map(|covering| aidash_application::connection_wait::Policy {
				answer_deadline_seconds: covering.answer_deadline_seconds,
				human_wait_seconds: self.store.capabilities.0.mcp.human_wait_seconds,
			}),
		)
	}
	async fn work_queue_item(&self, run: &Run) -> Result<bool> {
		let pool = self.store.pool.clone();
		let run_id = run.id;
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &worker::claimed(), async |tx| {
					work_queue_signals::run_is_queue_item(tx.as_mut(), run_id).await
				})
				.await
			})
		})
		.await
		.map_err(|error| aidash_application::Error::Internal(error.to_string()))?
		.value
		.map_err(Into::into)
	}
	async fn connection_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		prompt: &str,
		key: &str,
	) -> Result<aidash_domain::HumanRequest> {
		let Some(owner) = crate::apps::identity::repositories::oauth_connections::owner_of_run(
			outside,
			&self.store,
			run,
		)
		.await?
		else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		};
		self.store
			.human_request(
				&aidash_application::tenancy::TenancyScope::tenant(&owner.tenant)?,
				run,
				aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND,
				prompt,
				key,
			)
			.await
			.map_err(Into::into)
	}
	async fn leased_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
	) -> Result<Option<Run>> {
		// Losing the lease while a step fails belongs to its new owner.
		let id = match aidash_application::ports::execution::worker::WorkerLeases::current_id(
			&worker::Leases {
				store: self.store.clone(),
			},
			outside,
			token,
		)
		.await
		{
			Ok(id) => id,
			Err(_) => return Ok(None),
		};
		self.store
			.run(outside, &worker::claimed(), id)
			.await
			.map(Some)
			.map_err(Into::into)
	}
	async fn save(
		&self,
		run: &Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()> {
		self.store
			.save_run(&worker::claimed(), run, token, event)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn release_lease(&self, run: &Run, token: Uuid) -> Result<()> {
		self.store
			.release_lease(&worker::claimed(), run.id, token)
			.await
			.map_err(Into::into)
	}
	async fn pause(
		&self,
		run: &Run,
		token: Uuid,
		reason: &str,
		event: aidash_application::recovery::Pause,
		refusal: Option<&aidash_domain::tool::AuthorityRefusal>,
	) -> Result<()> {
		self.store
			.pause_for_execution(run, token, reason, event, refusal)
			.await
			.map_err(Into::into)
	}
	async fn pause_semantic(&self, run: &Run, token: Uuid, reason: Failure) -> Result<()> {
		self.store
			.pause_for_semantic_execution(run, token, reason)
			.await
			.map_err(Into::into)
	}
	async fn pause_context(
		&self,
		run: &Run,
		token: Uuid,
		reason: aidash_domain::context::recovery::Failure,
	) -> Result<()> {
		self.store
			.pause_for_context_execution(run, token, reason)
			.await
			.map_err(Into::into)
	}
}

pub(crate) mod agent;
pub(crate) mod bindings;
pub(crate) mod cache;
pub(crate) mod cache_report;
pub(crate) mod context_journal;
pub mod decisions;
pub(crate) mod external_agent_history;
pub(crate) mod external_agent_profiles;
pub(crate) mod inference;
pub(crate) mod model_calls;

pub(crate) mod events;

pub(crate) mod journal_query;
pub mod tools;

pub(crate) mod deliverables;
pub mod store;

pub(crate) mod capabilities;

pub(crate) mod withdrawal;

pub(crate) mod operations;
pub(crate) mod outages;

pub(crate) mod outbound;

pub(crate) mod capability_records;
pub(crate) mod references;

pub(crate) mod approvals;
pub(crate) mod completion_reviews;

pub(crate) mod blob_fencing;
pub(crate) mod placement;
pub(crate) mod reclamation;
pub(crate) mod task_pods;
pub(crate) mod work_queue_signals;

pub(crate) mod capability_areas;
pub(crate) mod sessions;

pub(crate) mod files;
pub(crate) mod stored_files;

pub(crate) mod capacity_limits;
pub(crate) mod goal_evidence;

pub(crate) mod configuration;

pub(crate) mod skills;

pub(crate) mod thread_lifecycle;

pub(crate) mod transfer;

pub mod capability_objects;
pub(crate) mod capability_projection;
pub(crate) mod core_records;

pub(crate) mod worker;

pub(crate) mod egress;
mod egress_credentials;
pub(crate) mod live_previews;
pub(crate) mod previews;

pub(crate) mod interventions;
pub(crate) mod node_cancellations;
pub(crate) mod run_stops;
pub(crate) mod settle;
pub mod settlement;

pub(crate) mod mcp_connections;
pub(crate) mod provider_container;
pub(crate) mod subnodes;

/// Scope egress persistence adapter, composed with live Scratch Space authority.
pub mod scope_egress;
pub(crate) mod wait_events;
