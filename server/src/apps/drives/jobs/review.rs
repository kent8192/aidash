//! ADR 0271. The original publisher stages and pins the immutable proposal.
//! Approval commits it under fresh Run authority in the Fold transaction.
use super::*;
use crate::{
	apps::{
		execution::{models::CompletionReviewRecord, repositories::completion_reviews},
		identity::repositories::execution::Grant,
		workspaces::repositories::{fold_policy, outcome},
	},
	authorization::identity::OriginChecks,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native::Transaction,
	},
};
use aidash_domain::{
	ForbiddenReason,
	deliverable::DriveVersionRef,
	threads::kanban::{CardOutcomeSummary, PriorDriveVersionRef},
};

pub(super) const HELD: &str = "awaiting_review";
pub(crate) const PUBLICATION_CHANGED: &str = "Drive publication changed during Completion Review";

fn changed() -> Error {
	Error::Conflict(PUBLICATION_CHANGED.into())
}

pub(super) async fn enabled(access: &mut Access, run: &Run) -> Result<bool> {
	if !run.metadata().is_local(&access.node_id) {
		return Ok(false);
	}
	Ok(fold_policy::resolve(access.tx.native_mut(), run).await?.0)
}

/// Never expose the internal prepared merge or previous file digests as a
/// tool receipt. The Agent may finish without polling for human approval.
pub(super) fn receipt(job: &Job) -> Value {
	json!({"job_id":job.id, "status":HELD, "detail":"Staged for Completion Review. Finish the Task to request approval."})
}

pub(super) async fn hold(
	access: &mut Access,
	store: &Store,
	owner: &Claim<'_>,
	prepared: Option<&reconcile::Prepared>,
) -> Result<Value> {
	let job = owner.job;
	owner
		.finish(
			access.tx.as_mut(),
			PublicationState::AwaitingReview,
			&serde_json::to_value(prepared)?,
			false,
		)
		.await?;
	reconcile::expire_job_staging_in(
		store,
		access.tx.native_mut(),
		&job.tenant,
		job.id,
		owner.owner_token(),
	)
	.await?;
	Ok(receipt(job))
}

async fn has_state(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	state: crate::apps::drives::models::PublicationState,
) -> Result<bool> {
	use crate::apps::drives::models::DriveJobsRow;
	use reinhardt::db::orm::Model;
	Ok(!DriveJobsRow::objects()
		.filter(DriveJobsRow::field_tenant().eq(tenant.to_owned()))
		.filter(DriveJobsRow::field_run_id().eq(run))
		.filter(DriveJobsRow::field_state().eq(state))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.is_empty())
}

pub(crate) async fn has_held(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<bool> {
	has_state(
		tx,
		tenant,
		run,
		crate::apps::drives::models::PublicationState::AwaitingReview,
	)
	.await
}

/// A review may only open once every transfer selected by the Run has
/// finished staging. In particular a live Task Pod must not be stopped yet.
pub(crate) async fn ready(tx: &mut dyn TransactionExecutor, tenant: &str, run: Uuid) -> Result<()> {
	if !has_state(
		tx,
		tenant,
		run,
		crate::apps::drives::models::PublicationState::Pending,
	)
	.await?
	{
		Ok(())
	} else {
		Err(Error::TransactionPending)
	}
}

async fn proposals(tx: &mut dyn TransactionExecutor, tenant: &str, run: Uuid) -> Result<Vec<Job>> {
	let query = db::select("drive_jobs", tenant)
		.and_where(db::col("run_id").eq(Expr::value(run)))
		.and_where(db::col("state").eq(HELD))
		.order_by("created_at", Order::Asc)
		.order_by("id", Order::Asc)
		.to_owned();
	db::rows(tx, &query).await
}

/// Each proposal is immutable while held. The review binds the exact set so
/// a late staging worker cannot silently add a file after the human decision.
pub(crate) async fn proposal_ids(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<Vec<Uuid>> {
	ready(tx, tenant, run).await?;
	Ok(proposals(tx, tenant, run)
		.await?
		.into_iter()
		.map(|job| job.id)
		.collect())
}

fn reviewed_ids(review: &CompletionReviewRecord) -> Result<Vec<Uuid>> {
	let Some(ids) = review
		.outcome_snapshot
		.as_ref()
		.and_then(|s| s.0.get("drive_proposals"))
	else {
		return Ok(Vec::new());
	};
	Ok(serde_json::from_value(ids.clone())?)
}

/// Jobs are ordered by submission, independent of transfer completion.
/// A retry may replace only part of a batch. Keep every independent output
/// and its original read dependencies. Exchange archives are mandatory.
fn latest_paths(jobs: &mut [Job]) {
	let mut seen = BTreeMap::<Uuid, BTreeSet<String>>::new();
	for job in jobs
		.iter_mut()
		.rev()
		.filter(|job| job.plan.exchange.is_none())
	{
		let newer = seen.entry(job.drive_id).or_default();
		job.plan
			.changes
			.retain(|change| !newer.contains(change.path()));
		let paths: BTreeSet<_> = job.plan.changes.iter().map(Change::path).collect();
		newer.extend(paths.iter().copied().map(str::to_owned));
		job.plan
			.csv_keys
			.retain(|path, _| paths.contains(path.as_str()));
	}
}

/// A held job cannot be taken over by the regular queue. Lock its state
/// before replacing the saved proposal with a public terminal receipt.
pub(super) async fn require_owner(
	tx: &mut dyn TransactionExecutor,
	job: &Job,
	owner: Option<&Claim<'_>>,
) -> Result<()> {
	if let Some(claim) = owner {
		return claim.require(tx).await;
	}
	// orm-query-exception: lock_order requires a SelectStatement for FOR UPDATE NOWAIT.
	let query = Query::select()
		.column("id")
		.from("drive_jobs")
		.and_where(db::col("id").eq(Expr::value(job.id)))
		.and_where(db::col("tenant").eq(job.tenant.as_str()))
		.and_where(db::col("state").eq(HELD))
		.to_owned();
	lock_order::query_optional(
		tx,
		LockResource::DriveJobs,
		vec![LockKey::Uuid(job.id)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		query,
		None,
	)
	.await?
	.ok_or_else(changed)?;
	Ok(())
}

async fn close(
	tx: &mut dyn TransactionExecutor,
	job: &Job,
	state: PublicationState,
	receipt: Value,
) -> Result<()> {
	db::update(
		tx,
		"drive_jobs",
		&job.tenant,
		job.id,
		[
			("state", Expr::value(state.as_str()).into()),
			("result", Expr::value(receipt.to_string()).into()),
		],
	)
	.await?;
	db::delete(
		tx,
		"drive_job_blobs",
		&job.tenant,
		db::col("job_id").eq(Expr::value(job.id)),
	)
	.await
}

async fn supersede(tx: &mut dyn TransactionExecutor, job: &Job) -> Result<()> {
	require_owner(tx, job, None).await?;
	close(
		tx,
		job,
		PublicationState::Superseded,
		json!({"status":"superseded","job_id":job.id}),
	)
	.await?;
	Ok(())
}

/// Only supersede this Run's uncommitted proposals. An exchange archive
/// names immutable attachments required at every subsequent completion.
pub(crate) async fn withdraw(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<()> {
	for job in proposals(tx, tenant, run).await? {
		if job.plan.exchange.is_none() {
			supersede(tx, &job).await?;
		}
	}
	Ok(())
}

/// Check the publisher's sign-in online before [`publish`] locks its saved
/// authority, which never asks from its transaction. A Run without a grant is
/// left for [`publish`] to refuse.
pub(crate) async fn preflight(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &aidash_application::tenancy::TenancyScope,
	run: Uuid,
) -> Result<Option<std::sync::Arc<OriginChecks>>> {
	let common = store.pool.dashboard_policy();
	if common.is_none_or(|policy| policy.authority.is_none()) {
		return Ok(None);
	}
	let grant = store
		.pool
		.scoped_with(outside, scope, async |tx| {
			Grant::lookup(&mut **tx, run).await
		})
		.await?;
	match grant {
		Some(grant) => {
			OriginChecks::for_run_with(outside, &store.pool, &grant.identity(), run).await
		}
		None => Ok(None),
	}
}

pub(crate) async fn publish(
	tx: &mut Transaction,
	store: &Store,
	run_id: Uuid,
	review_id: Uuid,
) -> Result<Vec<DriveVersionRef>> {
	let run = RunInput::read_run(&mut **tx, run_id).await?;
	let review = completion_reviews::lookup(tx, &run, review_id).await?;
	if review.status != "approved" {
		return Err(changed());
	}
	ready(&mut **tx, &review.tenant, run_id).await?;
	let mut jobs = proposals(&mut **tx, &review.tenant, run_id).await?;
	if jobs.iter().map(|job| job.id).ne(reviewed_ids(&review)?) {
		return Err(changed());
	}
	if jobs.is_empty() {
		return Ok(Vec::new());
	}
	latest_paths(&mut jobs);
	let grant = Grant::lookup(&mut **tx, run_id)
		.await?
		.ok_or_else(changed)?;
	let identity = grant.identity();
	if identity.tenant != review.tenant {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let snapshot = identity.lock_saved(tx).await?;
	let mut access = Access::borrow(tx, store.deployment.as_str(), None, &identity, snapshot);
	let result = async {
		crate::marketplace::lock_catalog(&mut access.tx, false).await?;
		crate::apps::execution::repositories::node_cancellations::require_run_open(
			access.tx.as_mut(),
			run_id,
		)
		.await?;
		let initial = grant.into();
		aidash_application::authorization::execution::bind_worker(
			&mut crate::bootstrap::execution_grant_scope(&mut access),
			&run.metadata(),
			&initial,
			false,
		)
		.await?;
		let mut versions = Vec::new();
		for job in jobs {
			if job.task_id != run.task_id || job.author != identity.subject {
				return Err(changed());
			}
			if job.plan.exchange.is_none() && job.plan.changes.is_empty() {
				supersede(access.tx.as_mut(), &job).await?;
				continue;
			}
			let result = if let Some(exchange) = &job.plan.exchange {
				hold_publishing_run(access.tx.as_mut(), &job).await?;
				let node = authorize(&mut access, &run, &job).await?;
				publish_exchange(&mut access, &run, &job, None, exchange, &node).await?
			} else {
				let mut prepared: reconcile::Prepared =
					serde_json::from_str(job.result.as_deref().ok_or_else(changed)?)?;
				prepared.retain_paths(&job.plan.changes);
				publish_changes(&mut access, &run, &job, None, &mut prepared).await?
			};
			let db::Publication::Published { version } = &result else {
				return Err(changed());
			};
			versions.push(DriveVersionRef {
				drive_id: version.drive_id,
				version: version.version,
				paths: version.paths.clone(),
			});
			close(
				access.tx.as_mut(),
				&job,
				PublicationState::Finished,
				serde_json::to_value(result)?,
			)
			.await?;
		}
		Ok(versions)
	}
	.await;
	access.finish_borrow().await?;
	result
}

/// The review snapshot cannot contain unfiltered Drive paths. Read the
/// frozen proposals under the viewer's current Drive and folder grants.
pub(crate) async fn project(
	access: &mut Access,
	review: &CompletionReviewRecord,
	summary: &mut CardOutcomeSummary,
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let ids: BTreeSet<_> = reviewed_ids(review)?.into_iter().collect();
	let mut jobs = proposals(access.tx.as_mut(), &tenant, review.run_id).await?;
	jobs.retain(|job| ids.contains(&job.id));
	latest_paths(&mut jobs);
	for job in jobs {
		let name = &job.plan.node;
		let (drive, grant) = match db::drive(access, &NodeName::parse(name)?, false).await {
			Ok((drive, grant)) if drive.id == job.drive_id => (drive, grant),
			Ok(_) | Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => continue,
			Err(error) => return Err(error),
		};
		let changes: Vec<_> = job
			.plan
			.changes
			.into_iter()
			.filter(|c| grant.authority().reads(drive.closed, c.path()))
			.collect();
		if changes.is_empty() {
			continue;
		}
		let states = db::path_states(access.tx.as_mut(), &drive, &tenant, &changes).await?;
		for change in changes {
			let before = states
				.get(change.path())
				.is_some_and(|state| state.current.is_some());
			outcome::add_delta(
				&mut summary.file_deltas,
				change.path(),
				Some(name),
				before,
				change.digest().is_some(),
			);
		}
		if !summary
			.prior_drive_versions
			.iter()
			.any(|v| v.drive_id == drive.id)
		{
			use crate::apps::drives::models::DriveVersionsRow;
			use reinhardt::db::orm::Model;
			let version_id = DriveVersionsRow::objects()
				.filter(DriveVersionsRow::field_tenant().eq(tenant.as_str()))
				.filter(DriveVersionsRow::field_drive_id().eq(drive.id))
				.filter(DriveVersionsRow::field_version().eq(drive.head))
				.all_with_executor(access.tx.as_mut())
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.map(|version| version.id);
			summary.prior_drive_versions.push(PriorDriveVersionRef {
				drive_id: drive.id,
				drive_name: name.clone(),
				version_id,
				version_number: Some(drive.head),
			});
		}
	}
	Ok(())
}

#[cfg(test)]
#[test]
fn retry_replaces_only_matching_drive_paths() {
	fn job(drive_id: Uuid, paths: &[&str]) -> Job {
		let mut job: Job = serde_json::from_value(json!({
		 "id":Uuid::new_v4(),"tenant":"acme","drive_id":drive_id,
		 "run_id":Uuid::nil(),"task_id":Uuid::nil(),"author":"alice",
		 "plan":{"node":"acme","base":"new","changes":[],"files":[],"requester":"alice"},
		 "state":HELD,"attempts":0
		}))
		.unwrap();
		for path in paths {
			job.plan
				.csv_keys
				.insert((*path).to_owned(), "record".into());
			job.plan.changes.push(Change::Trash {
				path: (*path).to_owned(),
			});
		}
		job
	}
	let a = Uuid::new_v4();
	let b = Uuid::new_v4();
	let mut jobs = [
		job(a, &["x.csv"]),
		job(a, &["x.csv", "y.csv"]),
		job(b, &["x.csv"]),
		job(a, &["x.csv"]),
	];
	latest_paths(&mut jobs);
	let paths = jobs.each_ref().map(|job| {
		job.plan
			.changes
			.iter()
			.map(Change::path)
			.collect::<Vec<_>>()
	});
	assert_eq!(paths, [vec![], vec!["y.csv"], vec!["x.csv"], vec!["x.csv"]]);
	assert_eq!(
		jobs[1]
			.plan
			.csv_keys
			.keys()
			.map(String::as_str)
			.collect::<Vec<_>>(),
		vec!["y.csv"]
	);
}
