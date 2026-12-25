//! Native records and authority adapters for transaction management use cases.
use super::coordination::plumbing;
use crate::apps::federation::transactions::models::{AtomicParticipant, coordinator_records};
use crate::{Error, federation::Federation};
use aidash_application::{
	Result, ports::transactions::management::ManagementRepository, transactions::authority::control,
};
use aidash_domain::{
	identity::execution::ExecutionPrincipal,
	transactions::{
		Manifest,
		authority::{Origin, Status},
		coordination::{LocalStatus, Vote},
		management::History,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) struct Repository {
	pub runtime: Federation,
}

#[async_trait]
impl ManagementRepository for Repository {
	async fn submit_subject(
		&self,
		identity: &ExecutionPrincipal,
		manifest: &Manifest,
	) -> Result<Status> {
		let repository = Arc::new(crate::bootstrap::transaction_authority_repository(
			&self.runtime,
		));
		control::submit(repository, identity, manifest).await
	}
	async fn candidates(
		&self,
		outside: &mut aidash_application::OutsideTx,
		identity: &ExecutionPrincipal,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<Status>> {
		plumbing(outside, &self.runtime, async |tx| {
			coordinator_records::visible_candidates(tx, identity, cursor).await
		})
		.await
		.map(|rows| rows.into_iter().map(Into::into).collect())
		.map_err(Into::into)
	}
	async fn require_owner(
		&self,
		outside: &mut aidash_application::OutsideTx,
		identity: &ExecutionPrincipal,
		id: Uuid,
	) -> Result<()> {
		control::require_owner(
			outside,
			&crate::bootstrap::transaction_authority_repository(&self.runtime),
			identity,
			id,
		)
		.await
		.map(|_: Origin| ())
	}
	async fn authorize(
		&self,
		outside: &mut aidash_application::OutsideTx,
		identity: &ExecutionPrincipal,
		state: &Status,
		action: &str,
	) -> Result<()> {
		control::manage(
			outside,
			Arc::new(crate::bootstrap::transaction_authority_repository(
				&self.runtime,
			)),
			identity,
			state,
			action,
		)
		.await
		.map_err(|error| {
			// The former HTTP adapter suppressed native External errors on list
			// disclosure. Preserve that category without erasing database identity.
			Error::from(error).into()
		})
	}
	async fn status(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Status> {
		crate::bootstrap::transaction_coordinator(&self.runtime)
			.status(outside, id)
			.await
	}
	async fn history(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<(Vec<Vote>, Vec<History>)> {
		Ok(plumbing(outside, &self.runtime, async |db| {
			let votes = coordinator_records::votes(db, id)
				.await?
				.into_iter()
				.map(Into::into)
				.collect();
			let history = coordinator_records::audit(db, id)
				.await?
				.into_iter()
				.map(Into::into)
				.collect();
			Ok((votes, history))
		})
		.await?)
	}
	async fn participants(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<LocalStatus>> {
		plumbing(outside, &self.runtime, async |tx| {
			AtomicParticipant::page(tx).await
		})
		.await
		.map(|rows| rows.into_iter().map(Into::into).collect())
		.map_err(Into::into)
	}
}
