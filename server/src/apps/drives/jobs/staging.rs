//! The uploader holds its private object IDs until the transaction that
//! adopts the verified bytes commits. Rebind the worker on that same
//! connection after I/O so no Drive job or manifest lock spans the copy.
use super::*;
use crate::{
	apps::federation::remote::services::wire::Wire, authorization::identity::SubjectIdentity,
	database::native::Transaction,
};
use aidash_application::ports::authorization::ExecutionGrantSession;
use aidash_domain::identity::execution::ExecutionGrant;
use reinhardt::{
	db::orm::execution::convert_values,
	query::{OnConflict, PostgresQueryBuilder, QueryStatementBuilder},
};
use tokio::sync::SemaphorePermit;

pub(super) struct Staging<'a> {
	pub(super) store: &'a Store,
	pub(super) run: &'a Run,
	identity: SubjectIdentity,
	grant: ExecutionGrant,
}

impl<'a> Staging<'a> {
	pub(super) async fn admit(store: &'a Store, run: &'a Run, access: &mut Access) -> Result<Self> {
		let grant = crate::bootstrap::execution_grant_scope(access)
			.required_grant(run.id)
			.await?;
		Ok(Self {
			store,
			run,
			identity: access.identity.clone(),
			grant,
		})
	}

	pub(super) async fn begin(&self) -> Result<(SemaphorePermit<'_>, Transaction)> {
		// Leave capacity for the uploader's independent quota and digest
		// reservations. Use the same issuer policy as the Run's Work pool.
		let slot = self
			.store
			.scratch_upload_slots
			.acquire()
			.await
			.map_err(|error| Error::Internal(error.to_string()))?;
		self.identity.check_binding(&self.store.pool).await?;
		let pool = self
			.store
			.scratch_upload_pool
			.clone()
			.with_dashboard_policy(self.store.pool.dashboard_policy());
		let tx = pool.begin(&self.identity.tenancy()?).await?;
		Ok((slot, tx))
	}

	pub(super) async fn adopt(
		&self,
		mut tx: Transaction,
		owner: &Claim<'_>,
		digests: &[&str],
	) -> Result<()> {
		let snapshot = self.identity.lock_with_mode(&mut tx, false).await?;
		let mut access = Access::from_transaction(
			tx,
			&self.store.pool,
			self.store.deployment.as_str(),
			Some(Wire::of_store(self.store)),
			&self.identity,
			snapshot,
		);
		let result = async {
			aidash_application::authorization::execution::bind_worker(
				&mut crate::bootstrap::execution_grant_scope(&mut access),
				&self.run.metadata(),
				&self.grant,
				false,
			)
			.await?;
			authorize(&mut access, self.run, owner.job).await?;
			owner.lock_staging(access.tx.as_mut(), digests).await?;
			let mut insert = Query::insert();
			insert
				.into_table("drive_job_blobs")
				.columns(["id", "tenant", "job_id", "digest"]);
			for digest in digests {
				insert.values_panic::<_, reinhardt::query::Value>([
					Uuid::new_v4().into(),
					owner.job.tenant.clone().into(),
					owner.job.id.into(),
					(*digest).into(),
				]);
			}
			// A merge can produce a digest already owned by this job.
			insert.on_conflict(
				OnConflict::columns(["job_id", "digest"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			);
			let (sql, values) = insert.build(PostgresQueryBuilder);
			access
				.tx
				.as_mut()
				.execute(&sql, convert_values(values))
				.await?;
			Ok(())
		}
		.await;
		access.finish(result).await
	}
}
