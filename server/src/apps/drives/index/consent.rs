//! A publication belongs to the requester even when a different person
//! administers the Drive. Never expose another requester's pending attempts.
use super::*;
use crate::authorization::access::Access;
use aidash_domain::nodes::NodeName;

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "DriveIndexRetry")]
pub struct Prompt {
	pub id: Uuid,
	pub version: i64,
	pub path: Option<String>,
	pub retry: paid::Retry,
}

/// Check the entire selected publication, including private paths and producer
/// dependencies. A silent Node cannot establish that access was withdrawn.
async fn permitted(access: &mut Access, grant: &db::Grant, request: &Pending) -> Result<bool> {
	if !grant.may_request_work || grant.person != request.requester {
		return Ok(false);
	}
	if !grant.administrator {
		// With NODE_USE the only unwritable paths are other people's private
		// folders. Stop at one such path instead of loading the full manifest
		// on every dispatch.
		let own = db::escape_like(&format!("private/{}", grant.person));
		let query = db::select("drive_entries", &grant.tenant)
			.and_where(db::col("drive_id").eq(Expr::value(request.drive_id)))
			.and_where(db::col("added_in_version").eq(request.version))
			.and_where(db::col("indexed").eq(true))
			.and_where(db::col("path").like("private/%"))
			.and_where(db::col("path").not_like(format!("{own}/%")))
			.limit(1)
			.to_owned();
		if !db::rows::<db::Entry>(access.tx.as_mut(), &query)
			.await?
			.is_empty()
		{
			return Ok(false);
		}
	}
	match db::producer_readable(access, &grant.tenant, request.drive_id, request.version).await {
		Ok(visible) => verified(access, visible),
		Err(Error::ForbiddenBecause(_)) => verified(access, false),
		Err(error) => Err(error),
	}
}

pub(super) fn verified(access: &Access, visible: bool) -> Result<bool> {
	if !visible && (access.has_silent_peers() || access.row_silence().is_some()) {
		return Err(Error::Unavailable(
			"Drive source authority could not be confirmed".into(),
		));
	}
	Ok(visible)
}

fn own(drive: Uuid, grant: &db::Grant) -> reinhardt::query::SelectStatement {
	db::select("drive_index_requests", &grant.tenant)
		.and_where(db::col("drive_id").eq(Expr::value(drive)))
		.and_where(db::col("requester").eq(Expr::value(&grant.person)))
		.and_where(db::col("state").is_in(["pending", "confirmed"]))
		.to_owned()
}

pub(crate) async fn status(
	access: &mut Access,
	drive: Uuid,
	grant: &db::Grant,
) -> Result<(Vec<Prompt>, Vec<Progress>)> {
	let mut progress = vec![];
	let mut prompts = vec![];
	let requests = db::rows::<Pending>(access.tx.as_mut(), &own(drive, grant)).await?;
	for request in requests {
		if !permitted(access, grant, &request).await? {
			continue;
		}
		if let Some(item) = staging::progress(access.tx.as_mut(), &request).await? {
			progress.push(item);
		}
		if let Some(retry) = paid::pending(
			access.tx.as_mut(),
			&grant.tenant,
			paid::Build::Drive(request.id),
		)
		.await?
		{
			let mut query = db::select("drive_entries", &grant.tenant);
			query
				.and_where(db::col("drive_id").eq(Expr::value(drive)))
				.and_where(db::col("id").eq(Expr::value(retry.source_id)))
				.and_where(db::col("removed_in_version").is_null())
				.and_where(db::col("indexed").eq(true))
				.and_where(db::col("added_in_version").eq(request.version));
			db::readable(&mut query, grant);
			let path = db::rows::<db::Entry>(access.tx.as_mut(), &query)
				.await?
				.pop()
				.map(|entry| entry.file.path);
			prompts.push(Prompt {
				id: request.id,
				version: request.version,
				path,
				retry,
			});
		}
	}
	Ok((prompts, progress))
}

pub(crate) async fn decide(
	access: &mut Access,
	drive: &db::Drive,
	grant: &db::Grant,
	id: Uuid,
	answer: &paid::Answer,
) -> Result<()> {
	let query = own(drive.id, grant)
		.and_where(db::col("id").eq(Expr::value(id)))
		.to_owned();
	let request = db::rows::<Pending>(access.tx.as_mut(), &query)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("index retry not found".into()))?;
	if !permitted(access, grant, &request).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	let tx = access.tx.as_mut();
	if !lock_request_in(tx, &request).await? {
		return Err(Error::Conflict("Drive index request changed".into()));
	}
	lock_drive(tx, &request, &drive.node).await?;
	paid::decide(
		tx,
		&grant.tenant,
		paid::Build::Drive(id),
		&grant.person,
		answer,
	)
	.await?;
	let state = match answer.decision {
		paid::Decision::Decline => request.state.transition(IndexEvent::Decline)?,
		paid::Decision::Approve => request.state,
	};
	db::update(
		tx,
		"drive_index_requests",
		&grant.tenant,
		id,
		[
			("state", Expr::value(state.as_str()).into()),
			("retry_at", Expr::null().into()),
			("attempts", Expr::value(0_i64).into()),
		],
	)
	.await
}

async fn check(access: &mut Access, request: &Pending) -> Result<Option<String>> {
	let query = db::select("drives", &request.tenant)
		.and_where(db::col("id").eq(Expr::value(request.drive_id)))
		.to_owned();
	let Some(drive) = db::rows::<db::Drive>(access.tx.as_mut(), &query)
		.await?
		.pop()
	else {
		return Ok(None);
	};
	let grant = match db::grant(access, &NodeName::parse(&drive.node)?).await {
		// This lookup is local. A deleted Node cannot grant more work.
		Err(Error::NotFound(_)) => return Ok(None),
		result => result?,
	};
	Ok(permitted(access, &grant, request)
		.await?
		.then_some(drive.node))
}

async fn end(tx: &mut dyn TransactionExecutor, request: &Pending) -> Result<()> {
	let (sql, values) = Query::update()
		.table(Alias::new("drive_index_requests"))
		.value_expr(
			Alias::new("state"),
			Expr::value(request.state.transition(IndexEvent::AccessLost)?.as_str()),
		)
		.and_where(db::col("tenant").eq(Expr::value(&request.tenant)))
		.and_where(db::col("id").eq(Expr::value(request.id)))
		.and_where(db::col("state").eq(Expr::value(request.state.as_str())))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?;
	Ok(())
}

/// Hold the current policy through `work` (including the single #1908
/// provider send). A denied subject cannot open an `Access`, so record that
/// definitive refusal with a separate short write on `outside`.
pub(super) async fn with_requester<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	request: &Pending,
	work: impl for<'a> AsyncFnOnce(&'a mut Access, String) -> Result<T>,
) -> Result<Option<T>> {
	enum Outcome<T> {
		Checked(T),
		Lost,
	}
	let entered = std::sync::atomic::AtomicBool::new(false);
	let outcome = match Access::scoped_subject(
		outside,
		store,
		&request.tenant,
		&request.requester,
		false,
		async |access| {
			entered.store(true, std::sync::atomic::Ordering::Relaxed);
			access.worker();
			access.durable_audit = true;
			match check(access, request).await {
				Ok(Some(node)) => work(access, node).await.map(Outcome::Checked),
				Ok(None) | Err(Error::ForbiddenBecause(_)) => {
					end(access.tx.as_mut(), request).await?;
					Ok(Outcome::Lost)
				}
				Err(error) => Err(error),
			}
		},
	)
	.await
	{
		Ok(outcome) => outcome,
		Err(Error::ForbiddenBecause(_)) if !entered.load(std::sync::atomic::Ordering::Relaxed) => {
			store
				.pool
				.atomic_with(
					outside,
					&TenancyScope::tenant(&request.tenant)?,
					async |tx| end(tx, request).await,
				)
				.await?;
			return Ok(None);
		}
		Err(error) => return Err(error),
	};
	Ok(match outcome {
		Outcome::Checked(value) => Some(value),
		Outcome::Lost => None,
	})
}
