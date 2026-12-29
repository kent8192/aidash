//! Drive-specific passages. The manifest and current authority own visibility.
use super::repository as db;
use crate::apps::execution::{
	capabilities::services::extraction::StagedText, repositories::stored_files::StoredBlob,
};
use crate::apps::knowledge::repositories::paid;
use aidash_domain::drive::refusal::DriveReason;
pub(super) mod consent;
mod staging;
use crate::{
	Error, Result,
	apps::identity::repositories::embedding_settings,
	database::leased_settlement::{
		self, AttemptState, CommitOutcome, ReconciliationOutcome, SettlementDeadline,
		SettlementError,
	},
	store::Store,
};
use aidash_application::{
	embedding::{EmbeddingRef, tenant_embedding},
	ports::{EmbeddingProvider, semantic::embedding::EmbeddingDispatch},
	provider_access::MaintenancePurpose,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::semantic::{EmbeddingConfig, EmbeddingInput, EmbeddingInputKind};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoValue, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
pub(super) use staging::retain;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};
use uuid::Uuid;

const CONFIRM_MICROS: u64 = 10_000_000;
/// An image is one embedding input, read whole into server memory to send it;
/// this bounds that memory per image (ADR 0146), and a larger image shows on
/// its Drive file why it is not indexed. Text and documents are read in parts
/// and have no such bound (#1168).
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);

fn embedding_key(reference: &EmbeddingRef) -> String {
	format!("{}@{}", reference.id, reference.version)
}

async fn config(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<(String, EmbeddingConfig)> {
	let reference = tenant_embedding(
		&embedding_settings::EmbeddingSettings(tokio::sync::Mutex::new(tx)),
		tenant,
	)
	.await?;
	config_for_reference(tx, tenant, &reference).await
}

async fn config_for_reference(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	reference: &EmbeddingRef,
) -> Result<(String, EmbeddingConfig)> {
	Ok((
		embedding_key(reference),
		embedding_settings::embedding_config(tx, tenant, reference).await?,
	))
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[schemars(rename = "DriveIndexConfirmation")]
pub struct Request {
	pub id: Uuid,
	pub version: i64,
	pub estimated_micros: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "DriveIndexProgress")]
pub struct Progress {
	pub version: i64,
	pub prepared: i64,
	pub total: i64,
}

#[derive(Debug, Deserialize)]
struct Pending {
	requester: String,
	id: Uuid,
	tenant: String,
	drive_id: Uuid,
	version: i64,
	state: IndexState,
	attempts: i64,
}

/// One Drive file's index state under the Tenant's current embedding model:
/// `indexed`, `waiting` or `not_indexed`, with the reason (#1168).
#[derive(Debug, Serialize, JsonSchema)]
#[schemars(rename = "DriveFileIndexState")]
pub struct FileIndexState {
	pub path: String,
	pub state: FileState,
	pub reason: Option<String>,
}

/// The index states of these files; none while the Tenant has no embedding model.
pub(super) async fn file_states(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	drive: Uuid,
	files: &[aidash_domain::drive::File],
) -> Result<Vec<FileIndexState>> {
	if files.is_empty() {
		return Ok(Vec::new());
	}
	let Ok((key, _)) = config(tx, tenant).await else {
		return Ok(Vec::new());
	};
	#[derive(Deserialize)]
	struct Row {
		digest: String,
		embedding_key: String,
		state: FileState,
		reason: Option<String>,
	}
	let query = db::select("drive_index_files", tenant)
		.and_where(db::col("digest").is_in(files.iter().map(|file| file.digest.as_str())))
		.to_owned();
	let rows: BTreeMap<_, _> = db::rows::<Row>(tx, &query)
		.await?
		.into_iter()
		.map(|row| ((row.digest.clone(), row.embedding_key.clone()), row))
		.collect();
	let mut query = db::select("drive_entries", tenant);
	query
		.and_where(db::col("drive_id").eq(Expr::value(drive)))
		.and_where(db::col("path").is_in(files.iter().map(|file| file.path.as_str())))
		.and_where(db::col("indexed").eq(true))
		.and_where(db::col("removed_in_version").is_null())
		.and_where(Expr::exists(ready_publication(tenant)));
	let visible: BTreeSet<_> = db::rows::<db::Entry>(tx, &query)
		.await?
		.into_iter()
		.map(|entry| (entry.file.path, entry.file.added_in_version))
		.collect();
	let mut states = Vec::new();
	for file in files {
		if visible.contains(&(file.path.clone(), file.added_in_version))
			&& let Some(row) = rows
				.get(&(file.digest.clone(), staging::cache_key(&key, file)))
				.or_else(|| rows.get(&(file.digest.clone(), key.clone())))
		{
			states.push(FileIndexState {
				path: file.path.clone(),
				state: row.state,
				reason: row.reason.clone(),
			});
		}
	}
	// Runner waits belong to the exact publication, never to another
	// request for the same bytes. Only include already visible paths.
	let requests = db::select("drive_index_requests", tenant)
		.and_where(db::col("drive_id").eq(Expr::value(drive)))
		.and_where(db::col("state").is_in(["pending", "confirmed"]))
		.and_where(db::col("version").is_in(files.iter().map(|file| file.added_in_version)))
		.to_owned();
	for request in db::rows::<Pending>(tx, &requests).await? {
		states.extend(staging::waits(tx, &request, &key, files).await?);
	}
	Ok(states)
}

pub(super) async fn confirmations(
	tx: &mut dyn TransactionExecutor,
	drive: Uuid,
	grant: &db::Grant,
) -> Result<Vec<Request>> {
	let mut query = db::select("drive_index_requests", &grant.tenant);
	query
		.and_where(db::col("drive_id").eq(Expr::value(drive)))
		.and_where(db::col("requester").eq(Expr::value(&grant.person)))
		.and_where(db::col("state").is_in(["awaiting_confirmation", "failed"]));
	db::rows(tx, &query).await
}

pub(super) async fn confirm(
	tx: &mut dyn TransactionExecutor,
	drive: Uuid,
	grant: &db::Grant,
	id: Uuid,
) -> Result<()> {
	let query = db::select("drive_index_requests", &grant.tenant)
		.and_where(db::col("drive_id").eq(Expr::value(drive)))
		.and_where(db::col("requester").eq(Expr::value(&grant.person)))
		.and_where(db::col("id").eq(Expr::value(id)))
		.and_where(db::col("state").is_in(["awaiting_confirmation", "failed"]))
		.to_owned();
	let request = crate::database::lock_order::queries::query_optional_model::<Pending>(
		tx,
		crate::database::lock_order::LockResource::DriveIndexRequests,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await?
	.ok_or_else(|| Error::NotFound("index confirmation not found".into()))?;
	let next = request.state.transition(IndexEvent::Confirm)?;
	db::update(
		tx,
		"drive_index_requests",
		&grant.tenant,
		id,
		[
			("state", Expr::value(next.as_str()).into()),
			("attempts", Expr::value(0_i64).into()),
			("retry_at", Expr::null().into()),
		],
	)
	.await
}

pub(super) async fn tick(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	let queue = Query::select()
		.expr(Expr::cust("*"))
		.from(Alias::new("drive_index_requests"))
		.and_where(db::col("state").is_in(["pending", "confirmed"]))
		// The queue spans Tenants. Requests are served in creation order (time-ordered ids), and
		// one that fails waits out its own backoff, so a Tenant without an embedding model cannot
		// hold back another Tenant's requests.
		.and_where(db::due())
		.order_by(Alias::new("id"), Order::Asc)
		.limit(16)
		.to_owned();
	let requests = store
		.pool
		.atomic_with(outside, &MAINTENANCE, async |tx| {
			db::rows::<Pending>(tx, &queue).await
		})
		.await?;
	// Let a second request make progress during a slow provider call on its
	// own isolated task so concurrent items never share an OutsideTx root.
	let _ = crate::database::provider_io::map_isolated_roots(requests, 2, |request| {
		let store = store.clone();
		move |outside| {
			Box::pin(async move {
				if let Err(error) = process(&store, outside, &request).await {
					tracing::warn!(request = %request.id, %error, "Drive indexing attempt failed");
					if let Err(error) = defer(outside, &store, &request).await {
						tracing::warn!(request = %request.id, %error, "Drive indexing retry not recorded");
					}
				}
			})
		}
	})
	.await;
	rebuild_pending(outside, store).await
}

async fn defer(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	request: &Pending,
) -> Result<()> {
	let scope = TenancyScope::tenant(&request.tenant)?;
	store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			// A paid dispatch awaiting consent must remain visible to the
			// requester, even when the last automatic attempt lost its reply.
			if !lock_request_in(tx, request).await?
				|| staging::owned(tx, request).await?
				|| paid::blocked(tx, &request.tenant, paid::Build::Drive(request.id)).await?
			{
				return Ok(());
			}
			if request
				.state
				.transition(IndexEvent::Failure(request.attempts))?
				== IndexState::Failed
			{
				return db::update(
					tx,
					"drive_index_requests",
					&request.tenant,
					request.id,
					[
						("state", Expr::value(IndexState::Failed.as_str()).into()),
						(
							"attempts",
							Expr::value(request.attempts.saturating_add(1)).into(),
						),
						("retry_at", Expr::null().into()),
					],
				)
				.await;
			}
			db::defer(
				tx,
				"drive_index_requests",
				&request.tenant,
				request.id,
				request.attempts,
			)
			.await
		})
		.await
}

/// Lock the request and the Tenant's active embedding generation for one
/// scoped step. Returns `None` when another worker settled the request
/// meanwhile.
async fn with_request_lock<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	pending: &Pending,
	// Not `&mut dyn TransactionExecutor`: a closure over that higher-ranked
	// trait object cannot be shown `Send`.
	work: impl for<'t> AsyncFnOnce(&'t mut crate::database::native::Transaction) -> Result<T>,
) -> Result<Option<T>> {
	let tenant = &pending.tenant;
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			if lock_request_in(tx.as_mut(), pending).await? {
				work(tx).await.map(Some)
			} else {
				Ok(None)
			}
		})
		.await
}

async fn lock_request_in(tx: &mut dyn TransactionExecutor, pending: &Pending) -> Result<bool> {
	lock_request_in_inner(tx, None, "drive_index_request", pending).await
}

async fn lock_request_in_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	stage: &'static str,
	pending: &Pending,
) -> Result<bool> {
	lock_request_in_inner(tx, Some(deadline), stage, pending).await
}

async fn lock_request_in_inner(
	tx: &mut dyn TransactionExecutor,
	deadline: Option<&SettlementDeadline>,
	stage: &'static str,
	pending: &Pending,
) -> Result<bool> {
	let tenant = &pending.tenant;
	// Serialize the active generation with Tenant embedding promotion.
	let tenant_fence = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("tenants"))
		.and_where(db::col("name").eq(Expr::value(tenant)))
		.to_owned();
	let tenant_guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, &mut *tx).await?),
		None => None,
	};
	let tenant_held = crate::database::lock_order::query_optional(
		&mut *tx,
		crate::database::lock_order::LockResource::Tenants,
		vec![crate::database::lock_order::LockKey::Text(
			tenant.to_owned(),
		)],
		crate::database::lock_order::LockMode::Share,
		None,
		tenant_fence,
		None,
	)
	.await;
	match tenant_guard {
		Some(guard) => {
			guard.settle(&mut *tx, tenant_held).await?;
		}
		None => {
			tenant_held?;
		}
	}
	let request = db::select("drive_index_requests", tenant)
		.and_where(db::col("id").eq(Expr::value(pending.id)))
		.and_where(db::col("version").eq(pending.version))
		.and_where(db::col("drive_id").eq(Expr::value(pending.drive_id)))
		.and_where(db::col("requester").eq(Expr::value(&pending.requester)))
		.and_where(db::col("state").eq(Expr::value(pending.state.as_str())))
		.and_where(db::col("attempts").eq(pending.attempts))
		.to_owned();
	let request_guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, &mut *tx).await?),
		None => None,
	};
	let request_held = crate::database::lock_order::query_optional(
		&mut *tx,
		crate::database::lock_order::LockResource::DriveIndexRequests,
		vec![crate::database::lock_order::LockKey::Uuid(pending.id)],
		crate::database::lock_order::LockMode::Update,
		None,
		request,
		None,
	)
	.await;
	let row = match request_guard {
		Some(guard) => guard.settle(&mut *tx, request_held).await?,
		None => request_held?,
	};
	Ok(row.is_some())
}

async fn process(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	pending: &Pending,
) -> Result<()> {
	let Some(held) = consent::with_requester(outside, store, pending, async |access, _node| {
		paid::blocked(
			access.tx.as_mut(),
			&pending.tenant,
			paid::Build::Drive(pending.id),
		)
		.await
	})
	.await?
	else {
		return Ok(());
	};
	if held {
		// Check authority periodically even while held, without taking a queue
		// slot from independent requests or preparing any document.
		with_request_lock(outside, store, pending, async |tx| {
			if paid::blocked(tx.as_mut(), &pending.tenant, paid::Build::Drive(pending.id)).await? {
				db::update(
					tx.as_mut(),
					"drive_index_requests",
					&pending.tenant,
					pending.id,
					[(
						"retry_at",
						Expr::value(chrono::Utc::now() + chrono::Duration::seconds(30)).into(),
					)],
				)
				.await?;
			}
			Ok(())
		})
		.await?;
		return Ok(());
	}
	let tenant = &pending.tenant;
	let claimed = with_request_lock(outside, store, pending, async |tx| {
		let work = IndexWork::Personal(pending);
		if paid::blocked(tx.as_mut(), tenant, work.build()).await? {
			return Ok(None);
		}
		let settings = embedding_settings::read(tx.as_mut(), tenant).await?;
		let (key, embedding) = config_for_reference(tx.as_mut(), tenant, &settings.active).await?;
		let plan = staging::claim(tx.as_mut(), tenant, work, key, settings.revision).await?;
		Ok(plan.map(|plan| (embedding, plan)))
	})
	.await?
	.flatten();
	if let Some((embedding, plan)) = claimed {
		run_plan(
			store,
			outside,
			tenant,
			IndexWork::Personal(pending),
			&embedding,
			plan,
		)
		.await?;
	}
	Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostPlanRelease {
	ReleaseClean,
	ReconcileNeverDispatched,
	RetainPaidPartial { state: AttemptState },
	ReleasePreservingPaidLedger,
}

fn is_commit_failure(error: &Error) -> bool {
	error.is_database()
		|| !matches!(
			leased_settlement::classify_commit_outcome(error),
			CommitOutcome::Failed
		)
}

fn classify_post_plan_release(
	result: &Result<()>,
	dispatched: bool,
	has_durable_paid_work: bool,
) -> PostPlanRelease {
	match result {
		Ok(()) => PostPlanRelease::ReleaseClean,
		Err(error) if is_commit_failure(error) && (dispatched || has_durable_paid_work) => {
			let state = match leased_settlement::classify_commit_outcome(error) {
				CommitOutcome::UnknownLostReply | CommitOutcome::RollbackUnconfirmed => {
					AttemptState::DispatchedOutcomeUnknown
				}
				CommitOutcome::ConfirmedRollback | CommitOutcome::Failed => {
					AttemptState::ResponseObtainedReceiptPending
				}
			};
			PostPlanRelease::RetainPaidPartial { state }
		}
		Err(_) if !dispatched && !has_durable_paid_work => {
			PostPlanRelease::ReconcileNeverDispatched
		}
		Err(_) => PostPlanRelease::ReleasePreservingPaidLedger,
	}
}

async fn has_durable_paid_work_fail_closed(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	claim: &staging::Claim,
	work_build: paid::Build,
) -> bool {
	let Ok(scope) = TenancyScope::tenant(tenant) else {
		return true;
	};
	let build_id = claim.id;
	match leased_settlement::settle!(
		"drive_index_check_paid",
		staging::SETTLE_POLICY,
		|_deadline| {
			let scope = scope.clone();
			let outside = &mut *outside;
			async move {
				store
					.pool
					.atomic_with(outside, &scope, async |tx| {
						staging::has_paid_or_partial_work(tx, tenant, build_id, work_build).await
					})
					.await
			}
		},
	) {
		Ok(has_paid) => has_paid,
		Err(error) => {
			// Fail closed: never release a lease if the paid/partial ledger
			// could not be verified.
			tracing::warn!(
				build = %build_id,
				%error,
				"could not verify Drive index paid ledger; retaining lease"
			);
			true
		}
	}
}

fn report_unexecuted_release(claim: &staging::Claim, outcome: &Result<ReconciliationOutcome>) {
	match outcome {
		Ok(
			ReconciliationOutcome::Released { .. } | ReconciliationOutcome::AlreadyReleased { .. },
		) => {}
		Ok(outcome) => {
			tracing::warn!(
				build = %claim.id,
				?outcome,
				"Drive index unexecuted lease release retained or deferred"
			);
		}
		Err(error) => {
			tracing::warn!(
				build = %claim.id,
				%error,
				"Drive index unexecuted lease release failed"
			);
		}
	}
}

async fn run_plan(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	work: IndexWork<'_>,
	embedding: &EmbeddingConfig,
	plan: staging::Plan,
) -> Result<()> {
	let staging::Plan { claim, missing } = plan;
	// A book can spend minutes on a Runner. Renew independently without
	// holding a transaction open or cancelling a provider already in flight.
	let dispatched = Arc::new(AtomicBool::new(false));
	let renewal_store = store.clone();
	let renewal_tenant = tenant.to_owned();
	let renewal_claim = claim.clone();
	let mut renewal = aidash_application::TaskGroup::<()>::new();
	renewal.spawn_root(outside, move |child| {
		Box::pin(async move {
			loop {
				tokio::time::sleep(std::time::Duration::from_secs(30)).await;
				if let Err(error) = renewal_claim
					.renew(child, &renewal_store, &renewal_tenant)
					.await
				{
					tracing::warn!(%error, "Drive index lease renewal failed");
				}
			}
		})
	});
	let result = async {
		let prepared = prepare_all(store, outside, tenant, &claim, missing, embedding).await?;
		if let IndexWork::Personal(request) = work
			&& !confirmed(store, outside, request, &claim, &prepared).await?
		{
			return Ok(());
		}
		populate(
			store,
			outside,
			tenant,
			&claim,
			embedding,
			&prepared,
			work,
			&dispatched,
		)
		.await?;
		if let IndexWork::Personal(request) = work {
			publish(store, outside, request, &claim).await?;
		}
		Ok(())
	}
	.await;
	// The release writes the row a renewal may still hold.
	renewal.abort_and_join().await;
	let dispatched = dispatched.load(Ordering::Acquire);
	let has_durable_paid_work = match &result {
		Ok(()) => false,
		Err(_) if !dispatched => {
			has_durable_paid_work_fail_closed(outside, store, tenant, &claim, work.build()).await
		}
		Err(_) => false,
	};
	match classify_post_plan_release(&result, dispatched, has_durable_paid_work) {
		PostPlanRelease::ReleaseClean | PostPlanRelease::ReleasePreservingPaidLedger => {
			let released = claim.release(outside, store, tenant).await;
			result.and(released)
		}

		PostPlanRelease::ReconcileNeverDispatched => {
			let build = work.build();
			let state = AttemptState::ReservedNeverDispatched;
			let outcome = claim
				.reconcile_release(outside, store, tenant, build, state)
				.await;
			if matches!(
				outcome,
				Ok(ReconciliationOutcome::DeferredForNextSweep { .. })
			) {
				// A busy build row must not keep this worker from other builds.
				let (store, tenant, claim) = (store.clone(), tenant.to_owned(), claim.clone());
				tokio::spawn(async move {
					let outcome =
						leased_settlement::reconcile_until_expiry(staging::LEASE_TIME, || {
							crate::database::run_owner(crate::database::run_root(async |outside| {
								claim
									.reconcile_release(outside, &store, &tenant, build, state)
									.await
							}))
						})
						.await;
					report_unexecuted_release(&claim, &outcome);
				});
			} else {
				report_unexecuted_release(&claim, &outcome);
			}
			result
		}
		PostPlanRelease::RetainPaidPartial { state } => {
			let outcome = claim
				.reconcile_release(outside, store, tenant, work.build(), state)
				.await;
			tracing::warn!(
				build = %claim.id,
				state = state.as_str(),
				reconciliation = ?outcome,
				"retaining Drive index lease after staging/publication commit failure with paid/partial ledger"
			);
			result
		}
	}
}

async fn current_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	stage: &'static str,
	request: &Pending,
	claim: &staging::Claim,
) -> Result<bool> {
	let tenant = &request.tenant;
	if !lock_request_in_with_deadline(tx, deadline, stage, request).await? {
		return Ok(false);
	}
	let settings = embedding_settings::read(tx, tenant).await?;
	Ok(settings.revision == claim.revision
		&& embedding_key(&settings.active) == claim.target
		&& !paid::blocked(tx, tenant, paid::Build::Drive(request.id)).await?)
}

/// Stream the actual extracted inputs for the estimate outside the lock.
async fn confirmed(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	request: &Pending,
	claim: &staging::Claim,
	prepared: &[Prepared],
) -> Result<bool> {
	let tenant = &request.tenant;
	let estimate = if request.state == IndexState::Pending {
		estimate_indexing(store, outside, tenant, prepared).await?
	} else {
		0
	};
	let scope = TenancyScope::tenant(tenant)?;
	leased_settlement::settle!("drive_index_confirm", staging::SETTLE_POLICY, |deadline| {
		let scope = scope.clone();
		let outside = &mut *outside;
		async move {
			store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					if !current_with_deadline(tx, &deadline, "drive_index_confirm", request, claim)
						.await?
					{
						return Ok(false);
					}
					claim
						.lock_with_deadline(tx, &deadline, "drive_index_confirm", tenant)
						.await?;
					if estimate <= CONFIRM_MICROS {
						return Ok(true);
					}
					db::update(
						tx,
						"drive_index_requests",
						tenant,
						request.id,
						[
							(
								"state",
								Expr::value(
									request
										.state
										.transition(IndexEvent::EstimateTooHigh)?
										.as_str(),
								)
								.into(),
							),
							(
								"estimated_micros",
								Expr::value(i64::try_from(estimate).unwrap_or(i64::MAX)).into(),
							),
						],
					)
					.await?;
					Ok(false)
				})
				.await
		}
	})
	.map_err(SettlementError::into_error)
}

// Producer checks can reach peers. Only take business locks after they
// finish, then verify that the checked Node still owns the same Drive.
async fn lock_drive(tx: &mut dyn TransactionExecutor, request: &Pending, node: &str) -> Result<()> {
	lock_drive_inner(tx, None, request, node).await
}

async fn lock_drive_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	request: &Pending,
	node: &str,
) -> Result<()> {
	lock_drive_inner(tx, Some(deadline), request, node).await
}

async fn lock_drive_inner(
	tx: &mut dyn TransactionExecutor,
	deadline: Option<&SettlementDeadline>,
	request: &Pending,
	node: &str,
) -> Result<()> {
	let tenant = &request.tenant;
	let drive = db::select("drives", tenant)
		.and_where(db::col("id").eq(Expr::value(request.drive_id)))
		.and_where(db::col("node").eq(Expr::value(node)))
		.to_owned();
	let guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock("drive_index_publish", &mut *tx).await?),
		None => None,
	};
	let held = crate::database::lock_order::query_optional(
		&mut *tx,
		crate::database::lock_order::LockResource::Drives,
		vec![crate::database::lock_order::LockKey::Uuid(request.drive_id)],
		crate::database::lock_order::LockMode::Share,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		drive,
		None,
	)
	.await;
	let row = match guard {
		Some(guard) => guard.settle(&mut *tx, held).await?,
		None => held?,
	};
	if row.is_none() {
		return Err(Error::Conflict("Drive moved during indexing".into()));
	}
	Ok(())
}

async fn publish(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	request: &Pending,
	claim: &staging::Claim,
) -> Result<()> {
	// Checking the requester can reach another Node. Its time does not count
	// against the short budget of the database work that follows.
	leased_settlement::settle_prepared!("drive_index_publish", staging::SETTLE_POLICY, |clock| {
		consent::with_requester(outside, store, request, async |access, node| {
			let deadline = clock.start();
			let tenant = &request.tenant;
			let tx = access.tx.as_mut();
			if !current_with_deadline(tx, &deadline, "drive_index_publish", request, claim).await? {
				return Ok(());
			}
			if claim.owner.node.as_ref() != Some(&node) {
				return Err(Error::Conflict("Drive moved before publication".into()));
			}
			lock_drive_with_deadline(tx, &deadline, request, &node).await?;
			staging::publish_with_deadline(tx, &deadline, request, claim).await?;
			db::update(
				tx,
				"drive_index_requests",
				tenant,
				request.id,
				[
					(
						"state",
						Expr::value(request.state.transition(IndexEvent::Publish)?.as_str()).into(),
					),
					("attempts", Expr::value(0_i64).into()),
					("retry_at", Expr::null().into()),
				],
			)
			.await
		})
	})
	.map(|_published| ())
	.map_err(SettlementError::into_error)
}

async fn estimate_indexing(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	prepared: &[Prepared],
) -> Result<u64> {
	let mut tokens = 0_u64;
	for item in prepared {
		match &item.body {
			Body::Image(bytes) => {
				let input = EmbeddingInput::Image {
					media_type: &item.entry.file.media_type,
					bytes,
				};
				tokens = tokens.saturating_add(input.reservation_amount()? as u64);
			}
			Body::Text(source) => {
				let mut counter = Passages::counting();
				stream(store, outside, tenant, source, &mut counter).await?;
				tokens = tokens.saturating_add(counter.tokens);
			}
			Body::Skip(_) => {}
		}
	}
	let rate = aidash_domain::memory::Rate {
		input_per_million: 1_000_000,
		output_per_million: 0,
	};
	Ok(rate.charge(tokens, 0)?)
}

#[derive(Clone, Copy)]
enum IndexWork<'a> {
	Personal(&'a Pending),
	Switch(i64),
}

impl IndexWork<'_> {
	fn build(self) -> paid::Build {
		match self {
			Self::Personal(request) => paid::Build::Drive(request.id),
			Self::Switch(revision) => paid::Build::Switch(revision),
		}
	}
}

#[allow(clippy::too_many_arguments)]
async fn populate(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	claim: &staging::Claim,
	embedding: &EmbeddingConfig,
	prepared: &[Prepared],
	work: IndexWork<'_>,
	dispatched: &Arc<AtomicBool>,
) -> Result<()> {
	let transport = crate::bootstrap::admitted_semantic_transport(
		store,
		None,
		tenant.to_owned(),
		Some(MaintenancePurpose::MemoryIndexing),
	);
	for item in prepared {
		let file = &item.entry.file;
		let mut operation = Embedding {
			store,
			work,
			transport: &transport,
			config: embedding,
			tenant,
			entry: &item.entry,
			input: item.input,
			claim,
			dispatched,
		};
		let mut parts = staging::Parts::default();
		match &item.body {
			Body::Skip(reason) => parts.finish(outside, &operation, Some(reason)).await?,
			Body::Image(bytes) => {
				let input = EmbeddingInput::Image {
					media_type: &file.media_type,
					bytes,
				};
				let vector = operation.vector(outside, 0, &file.digest, input).await?;
				parts.push(outside, &operation, None, vector).await?;
				parts.finish(outside, &operation, None).await?;
			}
			Body::Text(source) => {
				let mut embedder = Passages {
					embedding: Some(operation),
					..Passages::counting()
				};
				stream(store, outside, tenant, source, &mut embedder).await?;
				if let Some(op) = embedder.embedding {
					embedder.parts.finish(outside, &op, None).await?;
				}
			}
		}
	}
	Ok(())
}

fn ready_publication(tenant: &str) -> reinhardt::query::SelectStatement {
	let entry = |name: &str| Expr::col((Alias::new("drive_entries"), Alias::new(name)));
	Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("drive_index_requests"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("drive_id").eq(entry("drive_id")))
		.and_where(db::col("version").eq(entry("added_in_version")))
		.and_where(db::col("state").eq(Expr::value("ready")))
		.to_owned()
}

/// A read-only preflight. Activation must repeat it under the Tenant fence.
pub(crate) async fn reembedding_ready(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	pending: &EmbeddingRef,
) -> Result<bool> {
	let revision = embedding_settings::read(tx, tenant).await?.revision;
	staging::switch(tx, tenant, pending, revision, false).await
}

/// Called inside the same transaction as the Thread and settings switch,
/// after locking the Tenant. A false result requires the caller to yield.
pub(crate) async fn publish_reembedding(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	pending: &EmbeddingRef,
	revision: i64,
) -> Result<bool> {
	staging::switch(tx, tenant, pending, revision, true).await
}

async fn rebuild_pending(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	#[derive(Deserialize)]
	struct Generation {
		revision: i64,
		tenant: String,
		pending: EmbeddingRef,
	}
	let query = Query::select()
		.columns(["tenant", "pending", "revision"].map(Alias::new))
		.from(Alias::new("tenant_embedding_settings"))
		.and_where(db::col("pending").is_not_null())
		.to_owned();
	let generations = store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			db::rows::<Generation>(tx.as_mut(), &query).await
		})
		.await?;
	let _ = crate::database::provider_io::map_isolated_roots(generations, 2, |generation| {
		let store = store.clone();
		move |outside| {
			Box::pin(async move {
				if let Err(error) = rebuild_generation(
					&store,
					outside,
					&generation.tenant,
					&generation.pending,
					generation.revision,
				)
				.await
				{
					tracing::warn!(tenant = %generation.tenant, %error, "Drive re-embedding will retry");
				}
			})
		}
	})
	.await;
	Ok(())
}

/// Run `work` while the Tenant's settings row is locked and `reference` is
/// still the pending generation; returns `None` once another generation
/// replaced it.
async fn with_pending_lock<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	reference: &EmbeddingRef,
	revision: i64,
	work: impl for<'t> AsyncFnOnce(&'t mut crate::database::native::Transaction) -> Result<T>,
) -> Result<Option<T>> {
	store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			embedding_settings::lock_tenant(
				tx.as_mut(),
				tenant,
				crate::database::lock_order::LockMode::KeyShare,
			)
			.await?;
			let settings = db::select("tenant_embedding_settings", tenant)
				.and_where(db::col("revision").eq(revision))
				.to_owned();
			#[derive(Deserialize)]
			struct PendingSetting {
				pending: Option<EmbeddingRef>,
			}
			let current =
				crate::database::lock_order::queries::query_optional_model::<PendingSetting>(
					tx.as_mut(),
					crate::database::lock_order::LockResource::TenantEmbeddingSettings,
					vec![crate::database::lock_order::LockKey::Text(
						tenant.to_owned(),
					)],
					crate::database::lock_order::LockMode::Update,
					None,
					settings,
				)
				.await?
				.and_then(|row| row.pending);
			if current.as_ref() != Some(reference)
				|| paid::blocked(tx.as_mut(), tenant, paid::Build::Switch(revision)).await?
			{
				return Ok(None);
			}
			work(tx).await.map(Some)
		})
		.await
}

async fn rebuild_generation(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	reference: &EmbeddingRef,
	revision: i64,
) -> Result<()> {
	let work = IndexWork::Switch(revision);
	let claimed = with_pending_lock(outside, store, tenant, reference, revision, async |tx| {
		let (key, embedding) = config_for_reference(tx.as_mut(), tenant, reference).await?;
		let plan = staging::claim(tx.as_mut(), tenant, work, key, revision).await?;
		Ok(plan.map(|plan| (embedding, plan)))
	})
	.await?
	.flatten();
	if let Some((embedding, mut plan)) = claimed {
		plan.missing.truncate(16);
		run_plan(store, outside, tenant, work, &embedding, plan).await?;
	}
	Ok(())
}

#[derive(Deserialize)]
struct Passage {
	start_line: Option<i64>,
	end_line: Option<i64>,
	body: Option<String>,
	vector: Vec<f32>,
}

async fn passages(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	digest: &str,
	key: &str,
) -> Result<Vec<Passage>> {
	let query = db::select("drive_passages", tenant)
		.and_where(db::col("digest").eq(Expr::value(digest)))
		.and_where(db::col("embedding_key").eq(Expr::value(key)))
		.order_by(Alias::new("ordinal"), Order::Asc)
		.to_owned();
	db::rows(tx, &query).await
}

/// What indexing does with one entry's content.
enum Body {
	/// Text read in parts, never whole.
	Text(TextSource),
	Image(Vec<u8>),
	/// Not indexed; the reason is shown on the Drive file.
	Skip(String),
}

enum TextSource {
	/// A Drive text file in the Tenant's blob store.
	Blob { digest: String, size: u64 },
	/// Verified text downloaded before the indexing transaction.
	// Boxed: the staged buffer is much larger than a Blob reference.
	Staged(Box<tokio::sync::Mutex<StagedText>>),
}

struct Prepared {
	input: Uuid,
	entry: db::Entry,
	body: Body,
}

struct Embedding<'a> {
	store: &'a Store,
	work: IndexWork<'a>,
	claim: &'a staging::Claim,
	input: Uuid,
	transport: &'a crate::apps::knowledge::repositories::postgres_vector::Transport,
	config: &'a EmbeddingConfig,
	tenant: &'a str,
	entry: &'a db::Entry,
	dispatched: &'a Arc<AtomicBool>,
}

/// Notes that a send was admitted. A refused admission sent nothing, so its
/// build can be released at once.
struct AdmittedSend {
	dispatch: paid::Dispatch,
	admitted: Arc<AtomicBool>,
	/// Whether this send is the first of its build that was admitted.
	first: AtomicBool,
}

#[async_trait::async_trait]
impl EmbeddingDispatch for AdmittedSend {
	async fn begin(
		&self,
		outside: Option<&mut aidash_application::OutsideTx>,
	) -> aidash_application::Result<()> {
		self.dispatch.begin(outside).await?;
		let earlier = self.admitted.swap(true, Ordering::AcqRel);
		self.first.store(!earlier, Ordering::Release);
		Ok(())
	}

	async fn withdraw(
		&self,
		outside: Option<&mut aidash_application::OutsideTx>,
	) -> aidash_application::Result<()> {
		self.dispatch.withdraw(outside).await?;
		if self.first.swap(false, Ordering::AcqRel) {
			self.admitted.store(false, Ordering::Release);
		}
		Ok(())
	}

	async fn received(
		&self,
		outside: Option<&mut aidash_application::OutsideTx>,
		vector: &[f32],
	) -> aidash_application::Result<()> {
		self.dispatch.received(outside, vector).await
	}
}

impl Embedding<'_> {
	async fn vector(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		ordinal: i64,
		digest: &str,
		input: EmbeddingInput<'_>,
	) -> Result<Vec<f32>> {
		let portion = paid::Portion::drive(
			&self.claim.target,
			self.entry.id,
			&self.entry.file,
			ordinal,
			digest,
			self.claim.owner.clone(),
		);
		let expected_node = self.claim.owner.node.as_deref();
		let config = self.config;
		let work = self.work;
		let store = self.store;
		let dispatched = self.dispatched;
		let mut transport = self.transport.clone();
		let vector = paid::run(
			outside,
			store,
			self.tenant,
			work.build(),
			portion,
			async move |outside, paid::Attempt(dispatch)| {
				let dispatch = AdmittedSend {
					dispatch,
					admitted: dispatched.clone(),
					first: AtomicBool::new(false),
				};
				if let IndexWork::Personal(request) = work {
					// Check consent before preparing the request so a revoked
					// requester never leaves an uncertain paid attempt or
					// performs unnecessary provider metadata calls.
					let Some(()) =
						consent::with_requester(outside, store, request, async |_access, node| {
							if Some(node.as_str()) != expected_node {
								return Err(Error::Conflict("Drive moved before dispatch".into()));
							}
							Ok(())
						})
						.await?
					else {
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						));
					};
					let prepared = transport
						.embedding
						.prepare_embed(outside, config, input)
						.await?;
					// Commit the paid dispatch row before opening the policy
					// lease so this task never holds two transactions.
					dispatch.begin(Some(&mut *outside)).await?;
					let mut sending = false;
					let mut vector = None;
					let ended =
						consent::with_requester(outside, store, request, async |access, node| {
							if Some(node.as_str()) != expected_node {
								return Err(Error::Conflict("Drive moved before dispatch".into()));
							}
							// The policy lease stays open for this single send via the
							// narrow ADR 0224 exception token (#1908), which cannot
							// issue `OutsideTx` or cover a second send.
							sending = true;
							let reply =
								crate::database::provider_io::with_drive_personal_index_send(
									access,
									async |token| {
										prepared.send_once_for_drive_index(token, None).await
									},
								)
								.await?;
							vector = Some(reply.vector);
							Ok(())
						})
						.await;
					if !sending && let Err(error) = dispatch.withdraw(Some(&mut *outside)).await {
						// The attempt stays uncertain, and a person decides.
						tracing::warn!(%error, "an unsent Drive embedding stays charged");
					}
					// Keep a paid vector even if the lease could not end.
					if let Some(vector) = &vector {
						dispatch.received(Some(&mut *outside), vector).await?;
					}
					ended?;
					vector.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))
				} else {
					transport.embedding.dispatch = Some(Arc::new(dispatch));
					transport
						.embed(outside, config, input)
						.await
						.map(|reply| reply.vector)
				}
			},
		)
		.await?;
		dispatched.store(true, Ordering::Release);
		Ok(vector)
	}
}

/// Turns text arriving in parts into passages: counts their tokens, or embeds
/// and records each one as it completes.
struct Passages<'a> {
	parts: staging::Parts,
	stream: Option<aidash_application::drive::PassageStream>,
	embedding: Option<Embedding<'a>>,
	tokens: u64,
	ordinal: i64,
}

impl Passages<'_> {
	fn counting() -> Self {
		Self {
			stream: Some(aidash_application::drive::PassageStream::new()),
			parts: staging::Parts::default(),
			embedding: None,
			tokens: 0,
			ordinal: 0,
		}
	}

	async fn take(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		passages: Vec<aidash_application::drive::OwnedPassage>,
	) -> Result<()> {
		for passage in passages {
			if passage.text.trim().is_empty() {
				continue;
			}
			let input = EmbeddingInput::Text(&passage.text);
			match &mut self.embedding {
				None => {
					self.tokens = self
						.tokens
						.saturating_add(input.reservation_amount()? as u64);
				}
				Some(embedding) => {
					let input_digest =
						aidash_domain::semantic::indexing::content_digest(&passage.text);
					let vector = embedding
						.vector(outside, self.ordinal, &input_digest, input)
						.await?;
					self.parts
						.push(outside, embedding, Some(&passage), vector)
						.await?;
				}
			}
			self.ordinal += 1;
		}
		Ok(())
	}

	async fn push(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		part: &[u8],
	) -> Result<()> {
		let passages = self
			.stream
			.as_mut()
			.ok_or_else(|| Error::Conflict("passages already finished".into()))?
			.push(part);
		self.take(outside, passages).await
	}

	async fn close(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		let passages = self
			.stream
			.take()
			.map(|stream| stream.finish())
			.unwrap_or_default();
		self.take(outside, passages).await
	}
}

/// Stream `source` into `passages` in parts.
async fn stream(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	source: &TextSource,
	passages: &mut Passages<'_>,
) -> Result<()> {
	use crate::apps::execution::capabilities::services::extraction;
	match source {
		TextSource::Staged(text) => {
			use aidash_application::capabilities::extraction::OriginalSource as _;
			let mut text = text.lock().await;
			let mut offset = 0;
			loop {
				let part = text.read_part(outside, offset).await?;
				if part.is_empty() {
					break;
				}
				offset += part.len() as u64;
				passages.push(outside, &part).await?;
			}
			passages.close(outside).await
		}
		TextSource::Blob { digest, size } => {
			use aidash_application::capabilities::extraction::OriginalSource as _;
			let mut source = extraction::BlobSource::new(store, tenant, digest, *size);
			let mut offset = 0;
			while offset < *size {
				let part = source.read_part(outside, offset).await?;
				if part.is_empty() {
					return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				offset += part.len() as u64;
				passages.push(outside, &part).await?;
			}
			passages.close(outside).await
		}
	}
}

fn supported(media: &str, file: &str) -> bool {
	media.starts_with("text/")
		|| media.starts_with("image/")
		|| media == "application/pdf"
		|| matches!(
			file.rsplit('.').next(),
			Some(
				"json"
					| "rs" | "py" | "ts"
					| "tsx" | "js" | "jsx"
					| "toml" | "yaml"
					| "yml" | "sh" | "sql"
					| "xml" | "docx"
					| "xlsx" | "pptx"
			)
		)
}

/// What indexing does with each entry, found with no transaction open
/// (#1168). A batch with documents first checks that an admitted Runner can
/// take them; if not, each document shows that it waits for a Runner and why,
/// and the batch fails and is retried, so nothing is recorded as indexed
/// without its text.
async fn prepare_all(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	claim: &staging::Claim,
	missing: Vec<staging::File>,
	embedding: &EmbeddingConfig,
) -> Result<Vec<Prepared>> {
	let documents: Vec<_> = missing
		.iter()
		.filter(|entry| document(&entry.entry.file.media_type, &entry.entry.file.path))
		.collect();
	if !documents.is_empty()
		&& let Err(error) =
			crate::apps::execution::capabilities::services::extraction::ready(store, outside).await
	{
		let reason = format!("waiting for a Runner to extract it: {error}");
		staging::waiting(outside, store, tenant, claim, &documents, &reason).await?;
		return Err(error);
	}
	let mut prepared = Vec::with_capacity(missing.len());
	for file in missing {
		match prepare(store, outside, tenant, &file.entry, embedding).await {
			Ok(body) => prepared.push(Prepared {
				input: file.id,
				entry: file.entry,
				body,
			}),
			Err(error) => {
				if let Some(reason) = waiting(&error) {
					staging::waiting(outside, store, tenant, claim, &[&file], &reason).await?;
				}
				return Err(error);
			}
		}
	}
	Ok(prepared)
}

/// A refusal that clears up on its own, such as a full Runner volume; the file
/// shows it and the batch retries.
fn waiting(error: &Error) -> Option<String> {
	let clears_up = |reason: &str| reason.starts_with("RUNTIME_UNAVAILABLE");
	match error {
		Error::Conflict(reason) | Error::Internal(reason) | Error::Unavailable(reason)
			if clears_up(reason) =>
		{
			Some(format!("waiting for a Runner to extract it: {reason}"))
		}
		Error::Upstream(failure) if clears_up(&failure.to_string()) => {
			Some(format!("waiting for a Runner to extract it: {failure}"))
		}
		Error::Runner(refusal)
			if refusal.code
				== aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode::RunnerDiskFull =>
		{
			Some(format!("waiting for a Runner to extract it: {refusal}"))
		}
		_ => None,
	}
}

/// Whether the Runner extractor reads this file (#1168 decision 7): PDF and
/// Office documents, which the server never parses itself.
fn document(media: &str, file: &str) -> bool {
	media == "application/pdf" || matches!(file.rsplit('.').next(), Some("docx" | "xlsx" | "pptx"))
}

async fn prepare(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	entry: &db::Entry,
	config: &EmbeddingConfig,
) -> Result<Body> {
	let file = &entry.file;
	if !supported(&file.media_type, &file.path) {
		return Ok(Body::Skip("this type of file is not indexed".into()));
	}
	if document(&file.media_type, &file.path) {
		use crate::apps::execution::capabilities::services::extraction;
		let mut source = extraction::BlobSource::new(store, tenant, &file.digest, file.size as u64);
		let held = extraction::extract_held(store, outside, tenant, &mut source).await?;
		let state = held.extracted.summary.state.clone();
		let result = async {
			if held.text_bytes().is_none() {
				return Ok(Body::Skip(format!(
					"its text could not be extracted: {state}"
				)));
			}
			let mut text = StagedText::new()?;
			extraction::stream_text(store, outside, tenant, &held, &mut text).await?;
			Ok(Body::Text(TextSource::Staged(Box::new(
				tokio::sync::Mutex::new(text),
			))))
		}
		.await;
		extraction::release(store, outside, tenant, &held).await;
		return result;
	}
	if file.media_type.starts_with("image/") {
		if !config.inputs.contains(&EmbeddingInputKind::Image) {
			return Ok(Body::Skip(
				"the Tenant's embedding model does not take images".into(),
			));
		}
		// An image is one embedding input, read whole to send it.
		if file.size as u64 > MAX_IMAGE_BYTES {
			return Ok(Body::Skip(format!(
				"an image over {MAX_IMAGE_BYTES} bytes is not indexed: it is sent to the embedding model whole"
			)));
		}
		let size =
			u64::try_from(file.size).map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let bytes = StoredBlob::new(tenant, &file.digest, size)
			.read(store, outside, 0..size)
			.await?
			.ok_or_else(|| Error::NotFound("Drive content missing".into()))?;
		return Ok(Body::Image(bytes));
	}
	// Only UTF-8 text is embedded; another encoding would turn into
	// replacement characters, so its file says it is not indexed instead.
	if !utf8_text(store, outside, tenant, file).await? {
		return Ok(Body::Skip(
			"it is not UTF-8 text, so its passages could not be read".into(),
		));
	}
	Ok(Body::Text(TextSource::Blob {
		digest: file.digest.clone(),
		size: file.size as u64,
	}))
}

/// Whether a Drive text file is UTF-8 without NUL, read in parts.
async fn utf8_text(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	file: &aidash_domain::drive::File,
) -> Result<bool> {
	use aidash_application::capabilities::extraction::OriginalSource as _;
	use aidash_domain::capabilities::references::lifecycle::{Readability, ReadabilityCheck};
	let mut source = crate::apps::execution::capabilities::services::extraction::BlobSource::new(
		store,
		tenant,
		&file.digest,
		file.size as u64,
	);
	let mut check = ReadabilityCheck::default();
	let mut offset = 0;
	while offset < file.size as u64 {
		let part = source.read_part(outside, offset).await?;
		if part.is_empty() {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		offset += part.len() as u64;
		if check.feed(&part).is_some() {
			break;
		}
	}
	Ok(check.finish() == Readability::Text)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Search {
	pub query: String,
	pub node: Option<String>,
	pub limit: Option<usize>,
}

#[derive(Serialize)]
struct Hit {
	#[serde(skip)]
	entry: Uuid,
	node: String,
	path: String,
	version: i64,
	digest: String,
	start_line: Option<i64>,
	end_line: Option<i64>,
	text: Option<String>,
	score: f32,
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum SearchPlan {
	Ready(serde_json::Value),
	Embed {
		query: String,
		node: Option<String>,
		limit: usize,
		key: String,
		embedding: EmbeddingConfig,
		call: Box<dyn aidash_application::ports::semantic::embedding::PendingEmbedding>,
	},
}

fn search_query(
	store: &Store,
	tenant: &str,
	node: Option<&str>,
) -> Result<reinhardt::query::SelectStatement> {
	let mut query = db::select("drives", tenant);
	if let Some(node) = node {
		let node = store.deployment.parse_tool_node(node)?;
		query.and_where(db::col("node").eq(Expr::value(node.into_string())));
	}
	Ok(query)
}

/// Phase 1 (Read): validate query, check embedding config/allowance, and
/// prepare the query embedding without leaving the transaction open across I/O.
pub(crate) async fn prepare_search(
	store: &Store,
	access: &mut crate::authorization::access::Access,
	run: &aidash_domain::Run,
	input: Search,
) -> Result<SearchPlan> {
	use crate::apps::identity::repositories::provider_credentials::pinned_credential_id;

	let limit = input.limit.unwrap_or(20);
	if input.query.len() > 4096 || input.query.trim().is_empty() || !(1..=100).contains(&limit) {
		return Err(super::tools::because(DriveReason::SemanticSearchLimit));
	}
	let tenant = access.identity.tenant.clone();
	let query = search_query(store, &tenant, input.node.as_deref())?;
	let (key, embedding) = match config(access.tx.as_mut(), &tenant).await {
		Ok(found) => found,
		Err(Error::NotFound(_)) => {
			let hits = ranked_hits(access, &query, &input.query, None, limit).await?;
			db::record_reads(access, run, hits.iter().map(|hit| hit.entry)).await?;
			return Ok(SearchPlan::Ready(serde_json::json!({
				"matches": hits,
				"semantic": unavailable("embedding_not_configured"),
			})));
		}
		Err(error) => return Err(error),
	};
	// Embedding reserves a generated Agent's call allowance before provider I/O.
	if let Some(provider) = &embedding.provider_credential
		&& pinned_credential_id(
			access.tx.as_mut(),
			&access.identity.tenant,
			run.id,
			provider,
		)
		.await?
		.is_none()
	{
		let hits = ranked_hits(access, &query, &input.query, None, limit).await?;
		db::record_reads(access, run, hits.iter().map(|hit| hit.entry)).await?;
		return Ok(SearchPlan::Ready(serde_json::json!({
			"matches": hits,
			"semantic": unavailable("embedding_provider_unbound"),
		})));
	}
	let mut lease = crate::semantic::service::Lease::Inherited(access);
	let call = crate::semantic::service::prepare_embedding(
		store,
		&mut lease,
		run.thread_id,
		&embedding,
		&input.query,
		aidash_domain::generation::embedding::Origin::Query(Some(run.id)),
	)
	.await?;
	Ok(SearchPlan::Embed {
		query: input.query,
		node: input.node,
		limit,
		key,
		embedding,
		call: Box::new(call),
	})
}

/// Phase 3 (Write/Verify): re-check the Tenant's embedding config in a fresh
/// transaction after the query embedding call completed outside any transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finish_search(
	store: &Store,
	access: &mut crate::authorization::access::Access,
	run: &aidash_domain::Run,
	node: Option<&str>,
	query_text: &str,
	limit: usize,
	key: &str,
	embedding: &EmbeddingConfig,
	vector: Result<Vec<f32>>,
) -> Result<serde_json::Value> {
	let tenant = access.identity.tenant.clone();
	match config(access.tx.as_mut(), &tenant).await {
		Ok((now, current)) if now == key && current == *embedding => {}
		Ok(_) | Err(Error::NotFound(_)) => {
			return Err(super::tools::because(DriveReason::EmbeddingChanged));
		}
		Err(error) => return Err(error),
	}
	let (vector, semantic) = match vector {
		Ok(vector) => (
			Some((key.to_owned(), vector)),
			serde_json::json!({"state": "available"}),
		),
		Err(Error::ProviderUnbound { .. }) => (None, unavailable("embedding_provider_unbound")),
		Err(error) => return Err(error),
	};
	let query = search_query(store, &tenant, node)?;
	let hits = ranked_hits(access, &query, query_text, vector, limit).await?;
	db::record_reads(access, run, hits.iter().map(|hit| hit.entry)).await?;
	Ok(serde_json::json!({"matches": hits, "semantic": semantic}))
}

async fn ranked_hits(
	access: &mut crate::authorization::access::Access,
	query: &reinhardt::query::SelectStatement,
	text: &str,
	embedding: Option<(String, Vec<f32>)>,
	limit: usize,
) -> Result<Vec<Hit>> {
	let tenant = access.identity.tenant.clone();
	// Fetch current heads after provider I/O. An earlier head may now
	// describe a deleted file or a Drive that moved or closed.
	let drives = db::rows::<db::Drive>(access.tx.as_mut(), query).await?;
	let query_lower = text.to_lowercase();
	let mut hits = Vec::new();
	let heads: BTreeMap<_, _> = drives
		.iter()
		.map(|d| (d.node.clone(), (d.id, d.closed)))
		.collect();
	for drive in drives {
		let node = aidash_domain::nodes::NodeName::parse(&drive.node)?;
		let grant = match db::grant(access, &node).await {
			Ok(grant) if grant.authority().reads(drive.closed, "") => grant,
			Ok(_) | Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => {
				continue;
			}
			Err(error) => return Err(error),
		};
		let mut query = db::snapshot(&drive, &tenant, drive.head)?;
		db::readable(&mut query, &grant);
		query
			.and_where(db::col("removed_in_version").is_null())
			.and_where(db::col("indexed").eq(true))
			.and_where(Expr::exists(ready_publication(&tenant)));

		let mut readable = std::collections::BTreeMap::new();
		for entry in db::rows::<db::Entry>(access.tx.as_mut(), &query).await? {
			let file = entry.file;
			let version = file.added_in_version;
			if let std::collections::btree_map::Entry::Vacant(slot) = readable.entry(version) {
				slot.insert(db::producer_readable(access, &tenant, drive.id, version).await?);
			}
			if !readable[&version] {
				continue;
			}
			let hit = |score, start_line, end_line, text| Hit {
				entry: entry.id,
				node: drive.node.clone(),
				path: file.path.clone(),
				version: file.added_in_version,
				digest: file.digest.clone(),
				score,
				start_line,
				end_line,
				text,
			};
			let name_match = file.path.to_lowercase().contains(&query_lower);
			if name_match {
				hits.push(hit(1.0, None, None, None));
			}
			if let Some((key, vector)) = &embedding {
				let exact = staging::cache_key(key, &file);
				let mut matches =
					passages(access.tx.as_mut(), &tenant, &file.digest, &exact).await?;
				if matches.is_empty() && &exact != key {
					// Published before the media-specific cache key existed.
					matches = passages(access.tx.as_mut(), &tenant, &file.digest, key).await?;
				}
				for passage in matches {
					if let Some(score) =
						cosine(vector, &passage.vector).filter(|score| *score > 0.0)
					{
						hits.push(hit(
							score,
							passage.start_line,
							passage.end_line,
							passage.body,
						));
					}
				}
			}
		}
	}
	hits.sort_by(|left, right| {
		right
			.score
			.total_cmp(&left.score)
			.then_with(|| left.path.cmp(&right.path))
	});
	hits.truncate(limit);
	recheck_hits(access.tx.as_mut(), &tenant, &heads, &mut hits).await?;
	Ok(hits)
}

// Close the window between candidate selection and recording the Run's
// reads. Neither the provider nor producer authority lookups run under
// these locks. A concurrent mutation makes the search yield.
async fn recheck_hits(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	heads: &BTreeMap<String, (Uuid, bool)>,
	hits: &mut Vec<Hit>,
) -> Result<()> {
	if hits.is_empty() {
		return Ok(());
	}
	let drives = db::select("drives", tenant)
		.and_where(db::col("node").is_in(hits.iter().map(|hit| hit.node.as_str())))
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	let current: BTreeSet<_> = crate::database::lock_order::queries::query_all_models::<db::Drive>(
		tx,
		crate::database::lock_order::LockResource::Drives,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Share,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		drives,
		Some("id"),
	)
	.await?
	.into_iter()
	.filter(|drive| heads.get(&drive.node) == Some(&(drive.id, drive.closed)))
	.map(|drive| drive.node)
	.collect();
	let entry_ids = crate::database::lock_order::SortedIds::new(hits.iter().map(|hit| hit.entry));
	let query = db::select("drive_entries", tenant)
		.and_where(db::col("id").is_in(entry_ids.iter().copied().map(Expr::value)))
		.and_where(db::col("removed_in_version").is_null())
		.and_where(db::col("indexed").eq(true))
		.and_where(Expr::exists(ready_publication(tenant)))
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	let live: BTreeSet<_> = crate::database::lock_order::queries::query_all_models::<db::Entry>(
		tx,
		crate::database::lock_order::LockResource::DriveEntries,
		entry_ids
			.iter()
			.copied()
			.map(crate::database::lock_order::LockKey::Uuid)
			.collect(),
		crate::database::lock_order::LockMode::Share,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query,
		Some("id"),
	)
	.await?
	.into_iter()
	.map(|e| e.id)
	.collect();
	hits.retain(|hit| current.contains(&hit.node) && live.contains(&hit.entry));
	Ok(())
}

fn unavailable(reason: &str) -> serde_json::Value {
	serde_json::json!({"state": "unavailable", "reason": reason})
}

fn cosine(left: &[f32], right: &[f32]) -> Option<f32> {
	if left.len() != right.len() || left.is_empty() {
		return None;
	}
	let (dot, l2, r2) = left
		.iter()
		.zip(right)
		.fold((0.0, 0.0, 0.0), |(dot, l2, r2), (l, r)| {
			(dot + l * r, l2 + l * l, r2 + r * r)
		});
	let score: f32 = dot / (l2 * r2).sqrt();
	score.is_finite().then_some(score)
}

/// Read a bounded textual publication after the caller resolved the exact
/// manifest entry. The Drive and Runner adapters verify the bytes in transit.
pub(crate) async fn memory_text(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	file: &aidash_domain::drive::File,
	limit: usize,
) -> Result<Option<String>> {
	use crate::apps::execution::capabilities::services::extraction;
	use aidash_application::capabilities::extraction::Collected;

	if !supported(&file.media_type, &file.path) || file.media_type.starts_with("image/") {
		return Ok(None);
	}
	let too_large = || Error::Invalid("memory Drive source exceeds its byte bound".into());
	let size = u64::try_from(file.size).map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let bytes = if document(&file.media_type, &file.path) {
		let mut source = extraction::BlobSource::new(store, tenant, &file.digest, size);
		let held = extraction::extract_held(store, outside, tenant, &mut source).await?;
		let result = async {
			let Some(size) = held.text_bytes() else {
				return Ok(None);
			};
			if size > limit as u64 {
				return Err(too_large());
			}
			let mut collected = Collected::default();
			extraction::stream_text(store, outside, tenant, &held, &mut collected).await?;
			Ok(Some(collected.bytes))
		}
		.await;
		extraction::release(store, outside, tenant, &held).await;
		let Some(bytes) = result? else {
			return Ok(None);
		};
		bytes
	} else {
		if size > limit as u64 {
			return Err(too_large());
		}
		let bytes = StoredBlob::new(tenant, &file.digest, size)
			.read(store, outside, 0..size)
			.await?
			.ok_or_else(|| Error::Conflict("memory Drive bytes were removed".into()))?;
		if bytes.len() as u64 != size
			|| aidash_domain::semantic::indexing::content_digest_bytes(&bytes) != file.digest
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		bytes
	};
	Ok(String::from_utf8(bytes)
		.ok()
		.filter(|text| !text.contains('\0')))
}

#[cfg(test)]
mod tests;

use aidash_domain::drive::pipeline::{FileState, IndexEvent, IndexState};
