//! Space-locked database context with Runner-free dependencies (#1735).
//!
//! Only [`Locked`] acquires the Scratch Space advisory lock. It holds no
//! `Store` and no Runner client, so functions that take `&mut Locked<'_>`
//! cannot reach the Runner while holding the lock.
use crate::{Error, Result, database::native::Transaction};
use aidash_application::ports::blob_store::BlobStore;
use aidash_domain::{nodes::DeploymentId, scratch::execution_pod::PodCapacityPolicy};
use reinhardt::db::backends::TransactionExecutor;
use std::sync::Arc;
use uuid::Uuid;

enum Tx<'s> {
	Owned(Transaction),
	Borrowed(&'s mut Transaction),
}

/// A database transaction that holds the Scratch Space advisory lock together
/// with only Runner-free dependencies.
pub(crate) struct Locked<'s> {
	tx: Tx<'s>,
	blobs: Option<Arc<dyn BlobStore>>,
	deployment: Option<DeploymentId>,
	storage_profile: Option<super::storage::Profile>,
	capacity_policy: Option<PodCapacityPolicy>,
	prepared: Option<super::inherit::Prepared>,
}

impl<'s> Locked<'s> {
	/// Acquire the Scratch Space lock on an owned transaction.
	pub(crate) async fn space(
		mut tx: Transaction,
		tenant: &str,
		space: Uuid,
	) -> Result<Locked<'static>> {
		Self::slot_in(&mut *tx, tenant, space).await?;
		Ok(Locked {
			tx: Tx::Owned(tx),
			blobs: None,
			deployment: None,
			storage_profile: None,
			capacity_policy: None,
			prepared: None,
		})
	}

	/// Acquire the Scratch Space lock on a caller-owned transaction.
	pub(crate) async fn borrow(tx: &'s mut Transaction, tenant: &str, space: Uuid) -> Result<Self> {
		Self::slot_in(tx, tenant, space).await?;
		Ok(Self {
			tx: Tx::Borrowed(tx),
			blobs: None,
			deployment: None,
			storage_profile: None,
			capacity_policy: None,
			prepared: None,
		})
	}

	/// Look up `thread`'s Scratch Space and acquire its lock on a caller-owned transaction.
	pub(crate) async fn thread_space_in(
		tx: &'s mut Transaction,
		thread: Uuid,
	) -> Result<(Self, String, Uuid)> {
		let (tenant, space) = Self::thread_in(tx, thread).await?;
		Ok((
			Self {
				tx: Tx::Borrowed(tx),
				blobs: None,
				deployment: None,
				storage_profile: None,
				capacity_policy: None,
				prepared: None,
			},
			tenant,
			space,
		))
	}

	/// Acquire the PV storage pool lock after the Scratch Space lock.
	pub(crate) async fn storage_pool(tx: &mut dyn TransactionExecutor, pool: &str) -> Result<()> {
		Self::slot_in(tx, &format!("storage-pool:{pool}"), Uuid::nil()).await
	}

	pub(crate) fn with_blobs(mut self, blobs: Arc<dyn BlobStore>) -> Self {
		self.blobs = Some(blobs);
		self
	}

	pub(crate) fn with_deployment(mut self, deployment: DeploymentId) -> Self {
		self.deployment = Some(deployment);
		self
	}

	pub(super) fn with_storage(
		mut self,
		profile: Option<super::storage::Profile>,
		policy: Option<PodCapacityPolicy>,
	) -> Self {
		self.storage_profile = profile;
		self.capacity_policy = policy;
		self
	}

	/// The inherited tree the transaction's owner prepared outside it.
	pub(super) fn with_prepared(mut self, prepared: Option<super::inherit::Prepared>) -> Self {
		self.prepared = prepared;
		self
	}

	pub(super) fn prepared(&self) -> Option<&super::inherit::Prepared> {
		self.prepared.as_ref()
	}

	pub(crate) fn tx(&mut self) -> &mut Transaction {
		match &mut self.tx {
			Tx::Owned(tx) => tx,
			Tx::Borrowed(tx) => tx,
		}
	}

	pub(crate) fn blob_arc(&self) -> Result<Arc<dyn BlobStore>> {
		self.blobs
			.clone()
			.ok_or_else(|| Error::Conflict("blob store unavailable under Space lock".into()))
	}

	pub(crate) fn deployment(&self) -> Option<&DeploymentId> {
		self.deployment.as_ref()
	}

	pub(super) fn storage_profile(&self) -> Option<super::storage::Profile> {
		self.storage_profile
	}

	pub(crate) fn capacity_policy(&self) -> Option<&PodCapacityPolicy> {
		self.capacity_policy.as_ref()
	}

	/// Commit the owned transaction, releasing the Space lock.
	pub(crate) async fn commit(self) -> Result<()> {
		match self.tx {
			Tx::Owned(tx) => {
				tx.commit().await?;
				Ok(())
			}
			Tx::Borrowed(_) => Err(Error::Invalid(
				"cannot commit a caller-owned Locked transaction".into(),
			)),
		}
	}

	/// Journal effects may only borrow the executor. They must share the
	/// Space lock and the transaction that recorded the Task transition.
	pub(super) async fn slot_in(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		space: Uuid,
	) -> Result<()> {
		use reinhardt::query::{
			Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
		};
		if crate::database::sweep::active() {
			return Self::try_slot_in(tx, tenant, space)
				.await?
				.then_some(())
				.ok_or(Error::SweepBusy("Space capacity ledger"));
		}
		crate::database::native::query(
			&Query::select()
				.expr(SimpleExpr::CustomWithExpr(
					// lock-wait: foreground edits serialize a complete Space change until commit.
					"pg_advisory_xact_lock(hashtextextended(?, 0))".into(),
					vec![Expr::value(format!("task-pods:{tenant}:{space}")).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		Ok(())
	}

	pub(super) async fn try_slot_in(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		space: Uuid,
	) -> Result<bool> {
		use reinhardt::query::{
			Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
		};
		crate::database::native::query_scalar::<bool>(
			&Query::select()
				.expr(SimpleExpr::CustomWithExpr(
					"pg_try_advisory_xact_lock(hashtextextended(?, 0))".into(),
					vec![Expr::value(format!("task-pods:{tenant}:{space}")).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
	}

	pub(super) async fn thread_in(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
	) -> Result<(String, Uuid)> {
		use reinhardt::query::{
			Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let location = crate::database::native::query(
			&Query::select()
				.columns(["tenant", "scratch_space_id"])
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *tx)
		.await?;
		let tenant: String = location.try_get("tenant")?;
		let space: Uuid = location.try_get("scratch_space_id")?;
		super::locks::space(tx, &tenant, space).await?;
		Ok((tenant, space))
	}
}
