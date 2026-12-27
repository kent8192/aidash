//! Native coordinator storage preserves row locks, audits and recovery ownership.
use super::transport;
use crate::apps::federation::transactions::{
	models::coordinator_records,
	serializers::contracts as native,
	services::{authority, fault, participant},
};
use crate::{Error, Result, federation::Federation};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result as ApplicationResult,
	ports::transactions::coordination::{
		CoordinatorRepository, ParticipantTransport, RecoveryBatch, RecoveryScope,
	},
};
use aidash_domain::transactions::{
	CoordinatorTransition,
	authority::{Decision, Status},
	coordination::{LocalStatus, ParticipantOperation, Vote},
	share::Share,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

pub(crate) struct Repository {
	pub runtime: Federation,
}

/// Cross-node transaction records are Deployment-wide.
pub(crate) async fn plumbing<T>(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	work: impl for<'t> AsyncFnOnce(&'t mut reinhardt::db::orm::AtomicTransaction) -> Result<T>,
) -> Result<T> {
	runtime
		.store
		.control_pool
		.atomic_with(outside, &TenancyScope::NoTenant, work)
		.await
}

struct Recovery {
	id: Uuid,
	runtime: Federation,
	release: tokio::sync::oneshot::Sender<()>,
	handle: aidash_application::task_group::IsolatedHandle<ApplicationResult<()>>,
}

#[async_trait]
impl RecoveryScope for Recovery {
	async fn touch(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> ApplicationResult<()> {
		coordinator_records::touch(outside, &self.runtime.store.control_pool, self.id)
			.await
			.map_err(Into::into)
	}

	async fn acknowledge(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		node: &str,
		phase: aidash_domain::transactions::coordination::ParticipantPhase,
	) -> ApplicationResult<()> {
		coordinator_records::acknowledge(
			outside,
			&self.runtime.store.control_pool,
			self.id,
			node,
			phase.into(),
		)
		.await
		.map_err(Into::into)
	}

	async fn record_error(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		error: &str,
	) -> ApplicationResult<()> {
		coordinator_records::record_error(outside, &self.runtime.store.control_pool, self.id, error)
			.await
			.map_err(Into::into)
	}

	async fn release(self: Box<Self>) -> ApplicationResult<()> {
		let Self {
			release, handle, ..
		} = *self;
		let _ = release.send(());
		let outcome = handle.join().await;
		outcome.apply_refusal_note();
		outcome.value
	}
}

struct Batch {
	ids: Vec<Uuid>,
}

impl RecoveryBatch for Batch {
	fn ids(&self) -> &[Uuid] {
		&self.ids
	}
}

#[async_trait]
impl CoordinatorRepository for Repository {
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}

	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}

	async fn status(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> ApplicationResult<Status> {
		plumbing(outside, &self.runtime, async |tx| {
			coordinator_records::status(tx, id).await
		})
		.await
		.map(Into::into)
		.map_err(Into::into)
	}

	async fn votes(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> ApplicationResult<Vec<Vote>> {
		plumbing(outside, &self.runtime, async |tx| {
			coordinator_records::votes(tx, id).await
		})
		.await
		.map(|votes| votes.into_iter().map(Into::into).collect())
		.map_err(Into::into)
	}

	async fn transition(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		change: CoordinatorTransition,
		detail: &str,
	) -> ApplicationResult<()> {
		let point = format!(
			"coordinator.{}",
			change.phase().as_str().to_ascii_lowercase()
		);
		fault::cut(id, &format!("{point}.before")).await?;
		coordinator_records::transition(
			outside,
			&self.runtime.store.control_pool,
			id,
			change.into(),
			detail,
		)
		.await?;
		fault::cut(id, &format!("{point}.after")).await?;
		Ok(())
	}

	async fn acquire_recovery(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> ApplicationResult<Box<dyn RecoveryScope>> {
		// Hold the advisory-lock transaction on its own child task so
		// `Coordinator::advance_locked` runs with no open transaction on `outside`.
		let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel::<Result<()>>();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
		let control_pool = self.runtime.store.control_pool.clone();
		let handle = aidash_application::task_group::spawn_isolated_root(outside, move |child| {
			Box::pin(async move {
				let lease =
					match coordinator_records::recovery_lease(child, &control_pool, id).await {
						Ok(lease) => {
							let _ = acquired_tx.send(Ok(()));
							lease
						}
						Err(error) => {
							let _ = acquired_tx.send(Err(error));
							return Ok(());
						}
					};
				if release_rx.await.is_err() {
					drop(lease);
					return Ok(());
				}
				let committed: ApplicationResult<()> = lease
					.commit()
					.await
					.map_err(Error::from)
					.map_err(Into::into);
				let disposed: ApplicationResult<()> = child
					.require_disposed("releasing the coordinator recovery lease")
					.map_err(|error| aidash_application::Error::Internal(error.to_string()));
				committed.and(disposed)
			})
		});
		match acquired_rx.await {
			Ok(Ok(())) => Ok(Box::new(Recovery {
				id,
				runtime: self.runtime.clone(),
				release: release_tx,
				handle,
			})),
			Ok(Err(error)) => {
				let outcome = handle.join().await;
				outcome.apply_refusal_note();
				Err(error.into())
			}
			Err(_) => {
				let outcome = handle.join().await;
				outcome.apply_refusal_note();
				outcome.value?;
				Err(Error::Internal("recovery lease task ended before acquiring".into()).into())
			}
		}
	}

	async fn recovery_batch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		aborted: bool,
	) -> ApplicationResult<Box<dyn RecoveryBatch>> {
		let ids = plumbing(outside, &self.runtime, async |tx| {
			coordinator_records::recovery_candidates(tx, aborted).await
		})
		.await?;
		Ok(Box::new(Batch { ids }))
	}

	async fn issue_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
		state: &Status,
		node: &str,
	) -> ApplicationResult<()> {
		authority::issue(outside, &self.runtime, state, node)
			.await
			.map_err(Into::into)
	}

	async fn settle_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		node: &str,
		phase: aidash_domain::transactions::coordination::ParticipantPhase,
	) -> ApplicationResult<()> {
		authority::settle(outside, &self.runtime, id, node, phase.as_str())
			.await
			.map_err(Into::into)
	}

	async fn scoped(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> ApplicationResult<bool> {
		authority::scoped(outside, &self.runtime, id)
			.await
			.map_err(Into::into)
	}

	async fn fault(&self, id: Uuid, point: &str) -> ApplicationResult<()> {
		fault::cut(id, point).await.map_err(Into::into)
	}
}

pub(crate) struct Transport {
	pub runtime: Federation,
}

#[async_trait]
impl ParticipantTransport for Transport {
	async fn decision(
		&self,
		outside: &mut aidash_application::OutsideTx,
		share: &Share,
	) -> ApplicationResult<Decision> {
		transport::remote::<native::Decision>(
			&self.runtime,
			transport::as_node(outside, &self.runtime, &share.part.node_id).await?,
			&share.coordinator,
			"GET",
			&format!("/transactions/{}/decision", share.id),
			None::<&()>,
		)
		.await
		.map(Into::into)
	}

	async fn send(
		&self,
		outside: &mut aidash_application::OutsideTx,
		share: &Share,
		node: &str,
		operation: ParticipantOperation,
	) -> ApplicationResult<LocalStatus> {
		let response: ApplicationResult<native::LocalStatus> =
			if aidash_domain::nodes::same_deployment(node, self.runtime.config.deployment.as_str())
			{
				match operation {
					ParticipantOperation::Reserve => {
						participant::reserve(
							outside,
							&self.runtime,
							None,
							&share.coordinator,
							share,
						)
						.await
					}
					ParticipantOperation::Prepare => {
						participant::prepare(
							outside,
							&self.runtime,
							None,
							&share.coordinator,
							share,
						)
						.await
					}
					ParticipantOperation::Finish => {
						participant::finish(outside, &self.runtime, None, &share.coordinator, share)
							.await
					}
				}
				.map_err(Into::into)
			} else {
				transport::remote(
					&self.runtime,
					transport::as_node(outside, &self.runtime, &share.coordinator).await?,
					node,
					"POST",
					&format!("/transactions/{}", operation.as_str()),
					Some(share),
				)
				.await
			};
		response.map(Into::into)
	}
}
