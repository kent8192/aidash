//! Serialize the last check with a decision, cancellation, replacement or receipt.
use super::*;

/// Only receipt writers can queue. They hold no build or source row. Other
/// contenders yield and re-read, including a collision of two hash keys.
pub(super) async fn lock_portion(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	key: &str,
	receipt: bool,
) -> Result<()> {
	let args = vec![SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(format!("{tenant}/{key}")).into(),
			Expr::value(1_267_001_i64).into(),
		],
	)];
	let acquired = if receipt {
		crate::database::lock_order::advisory_xact(
			tx,
			crate::database::lock_order::LockResource::AdvisoryPaidAdmission,
			crate::database::lock_order::LockKey::Text(format!("{tenant}/{key}")),
			args,
		)
		.await?;
		true
	} else {
		crate::database::lock_order::try_advisory_xact(
			tx,
			crate::database::lock_order::LockResource::AdvisoryPaidAdmission,
			crate::database::lock_order::LockKey::Text(format!("{tenant}/{key}")),
			args,
		)
		.await?
	};
	if !receipt && !acquired {
		return Err(changed());
	}
	Ok(())
}

async fn required(
	tx: &mut dyn TransactionExecutor,
	resource: crate::database::lock_order::LockResource,
	key: crate::database::lock_order::LockKey,
	mode: crate::database::lock_order::LockMode,
	query: &mut SelectStatement,
) -> Result<native::Row> {
	crate::database::lock_order::query_optional(
		tx,
		resource,
		vec![key],
		mode,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query.to_owned(),
		None,
	)
	.await?
	.ok_or_else(changed)
}

/// Match the same tenant -> request lock order as promotion. In particular a
/// captured model name is not proof that a cancelled switch still exists.
async fn fence(
	tx: &mut dyn TransactionExecutor,
	send: &DispatchAttempt,
) -> Result<budgets::Charge> {
	use crate::database::lock_order::{LockKey, LockMode, LockResource};
	let tenant = send.tenant.as_str();
	let portion = &send.portion;
	required(
		tx,
		LockResource::Tenants,
		LockKey::Text(tenant.to_owned()),
		LockMode::KeyShare,
		Query::select()
			.column(Alias::new("name"))
			.from(Alias::new("tenants"))
			.and_where(Expr::col("name").eq(tenant)),
	)
	.await?;
	let settings = embedding_settings::read(tx, tenant).await?;
	let request = match send.build {
		Build::Drive(id) => {
			if format!("{}@{}", settings.active.id, settings.active.version) != portion.target {
				return Err(changed());
			}
			Some(
				required(
					tx,
					LockResource::DriveIndexRequests,
					LockKey::Uuid(id),
					LockMode::Update,
					Query::select()
						.columns(["drive_id", "requester"].map(Alias::new))
						.from(Alias::new("drive_index_requests"))
						.and_where(Expr::col("tenant").eq(tenant))
						.and_where(Expr::col("version").eq(portion.revision))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.and_where(Expr::col("state").is_in(["pending", "confirmed"])),
				)
				.await?,
			)
		}
		Build::Switch(revision) => {
			let target = settings.pending.ok_or_else(changed)?;
			if format!("{}@{}", target.id, target.version) != portion.target {
				return Err(changed());
			}
			required(
				tx,
				LockResource::TenantEmbeddingSettings,
				LockKey::Text(tenant.to_owned()),
				LockMode::Update,
				Query::select()
					.column(Alias::new("tenant"))
					.from(Alias::new("tenant_embedding_settings"))
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("revision").eq(revision))
					.and_where(Expr::col("pending").is_not_null()),
			)
			.await?;
			None
		}
	};
	if blocked(tx, tenant, send.build).await? {
		return Err(changed());
	}
	if let Some(input) = &portion.thread {
		let (claim, authority) = input.owner.as_ref().ok_or_else(changed)?;
		if claim.tenant != tenant || send.build != Build::Switch(claim.revision) {
			return Err(changed());
		}
		claim.require(tx, false).await?;
		let thread = input.id;
		required(
			tx,
			LockResource::Threads,
			LockKey::Uuid(thread),
			LockMode::Share,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.and_where(Expr::col("deleted_at").is_null()),
		)
		.await?;
		required(
			tx,
			LockResource::SemanticIndexes,
			LockKey::Uuid(thread),
			LockMode::Share,
			Query::select()
				.column(Alias::new("thread_id"))
				.from(Alias::new("semantic_indexes"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("revision").eq(input.index_revision)),
		)
		.await?;
		required(
			tx,
			LockResource::SemanticEntries,
			LockKey::Uuid(portion.id),
			LockMode::Share,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("id").eq(Expr::value(portion.id)))
				.and_where(Expr::col("revision").eq(portion.revision))
				.and_where(Expr::col("point_id").eq(Expr::value(input.point)))
				.and_where(Expr::col("index_revision").eq(input.index_revision))
				.and_where(Expr::col("authority").eq(Expr::value(authority.clone())))
				.and_where(Expr::col("state").eq("READY"))
				.and_where(Expr::col("deleted").eq(false)),
		)
		.await?;
		return budgets::thread_charge(tx, tenant, thread).await;
	}
	// The physical portion deliberately excludes worker identity. Only a
	// new dispatch requires a current owner and a pinned, unfinished input.
	let owner = portion.owner.as_ref().ok_or_else(changed)?;
	let mut build = Query::select();
	build
		.column(Alias::new("id"))
		.from(Alias::new("drive_index_builds"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("target").eq(portion.target.as_str()))
		.and_where(Expr::col("owner").eq(Expr::value(owner.token)))
		.and_where(Expr::col("revision").eq(settings.revision))
		.and_where(Expr::col("lease_until").gt(Expr::cust("clock_timestamp()")));
	match send.build {
		Build::Drive(id) => {
			build.and_where(Expr::col("request_id").eq(Expr::value(id)));
		}
		Build::Switch(_) => {
			build.and_where(Expr::col("request_id").is_null());
		}
	}
	let id: Uuid = required(
		tx,
		LockResource::DriveIndexBuilds,
		LockKey::All,
		LockMode::Share,
		&mut build,
	)
	.await?
	.try_get("id")?;
	required(
		tx,
		LockResource::DriveIndexInputs,
		LockKey::Pair(id, portion.id),
		LockMode::Share,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("drive_index_inputs"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("build_id").eq(Expr::value(id)))
			.and_where(Expr::col("entry_id").eq(Expr::value(portion.id)))
			.and_where(Expr::col("version").eq(portion.revision))
			.and_where(Expr::col("digest").eq(portion.digest.as_str()))
			.and_where(Expr::col("passage_count").is_null()),
	)
	.await?;
	let entry = required(
		tx,
		LockResource::DriveEntries,
		LockKey::Uuid(portion.id),
		LockMode::Share,
		Query::select()
			.column(Alias::new("drive_id"))
			.from(Alias::new("drive_entries"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(portion.id)))
			.and_where(Expr::col("added_in_version").eq(portion.revision))
			.and_where(Expr::col("digest").eq(portion.digest.as_str()))
			.and_where(Expr::col("removed_in_version").is_null())
			.and_where(Expr::col("indexed").eq(true)),
	)
	.await?;
	let drive: Uuid = entry.try_get("drive_id")?;
	let personal = request.is_some();
	let root_subject = if let Some(request) = request {
		if request.try_get::<Uuid>("drive_id")? != drive {
			return Err(changed());
		}
		request.try_get("requester")?
	} else {
		required(
			tx,
			LockResource::DriveIndexRequests,
			LockKey::Pair(drive, Uuid::from_u128(portion.revision as u128)),
			LockMode::Share,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("drive_index_requests"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("drive_id").eq(Expr::value(drive)))
				.and_where(Expr::col("version").eq(portion.revision))
				.and_where(Expr::col("state").eq("ready")),
		)
		.await?;
		String::new()
	};
	let node = required(
		tx,
		LockResource::Drives,
		LockKey::Uuid(drive),
		LockMode::Share,
		Query::select()
			.column(Alias::new("node"))
			.from(Alias::new("drives"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(drive))),
	)
	.await?;
	let node: String = node.try_get("node")?;
	if personal && owner.node.as_ref() != Some(&node) {
		return Err(changed());
	}
	Ok(budgets::Charge {
		tenant: tenant.into(),
		node,
		root_subject,
		duty: Uuid::nil(),
	})
}

async fn insert(
	tx: &mut dyn TransactionExecutor,
	send: &DispatchAttempt,
	origin: Uuid,
	approval: Option<Uuid>,
) -> Result<()> {
	let portion = &send.portion;
	let physical = origin == send.id;
	let clock = Query::select()
		.expr(Expr::cust("clock_timestamp()"))
		.to_string(PostgresQueryBuilder);
	let started_at: chrono::DateTime<Utc> =
		native::query_scalar(&clock).scalar_one(&mut *tx).await?;
	let record = EmbeddingAttempt::build()
		.id(send.id)
		.tenant(send.tenant.clone())
		.build_key(send.build.key())
		.portion(portion.key.clone())
		.source(portion.source.to_owned())
		.source_id(portion.id)
		.source_revision(portion.revision)
		.digest(portion.digest.clone())
		.ordinal(portion.ordinal)
		.target(portion.target.clone())
		.origin(origin)
		.head(physical)
		.approval(approval)
		.state(EmbeddingState::dispatched(physical).into())
		.started_at(started_at)
		.decision(None)
		.decided_by(None)
		.decided_at(None)
		.vector(None)
		.finish();
	EmbeddingAttempt::objects()
		.insert_with_executor(tx, &record)
		.await
		.map_err(FrameworkError::from)?;
	Ok(())
}

/// What an admission changed, so that [`withdraw`] can undo it.
#[derive(Clone)]
pub(super) struct Admitted {
	charge: budgets::Charge,
	at: chrono::DateTime<Utc>,
	/// The attempt this one replaced as the portion's latest.
	replaced: Option<Uuid>,
	approval: Option<Uuid>,
}

/// Nothing was sent: remove the attempt and give back its charge, its approval
/// and the place of the attempt before it. Fails if the attempt was reported
/// or decided in the meantime, and it then stays an uncertain one.
pub(super) async fn withdraw(
	tx: &mut dyn TransactionExecutor,
	send: &DispatchAttempt,
	admitted: &Admitted,
) -> Result<()> {
	let tenant = send.tenant.as_str();
	let key = send.portion.key.as_str();
	lock_portion(tx, tenant, key, true).await?;
	let removed = Query::delete()
		.from_table(Alias::new(TABLE))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").eq(Expr::value(send.id)))
		.and_where(Expr::col("state").eq("sending"))
		.to_string(PostgresQueryBuilder);
	if native::query(&removed)
		.execute(&mut *tx)
		.await?
		.rows_affected()
		!= 1
	{
		return Err(changed());
	}
	// Another build may already ask whether to repeat this attempt.
	let prompts = Query::update()
		.table(Alias::new(TABLE))
		.value_expr(Alias::new("state"), Expr::value("reconciled"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("portion").eq(key))
		.and_where(Expr::col("origin").eq(Expr::value(send.id)))
		.and_where(Expr::col("state").is_in(["uncertain", "approved"]))
		.to_string(PostgresQueryBuilder);
	native::query(&prompts).execute(&mut *tx).await?;
	for (id, column, value) in [
		(admitted.replaced, "head", Expr::value(true)),
		(admitted.approval, "state", Expr::value("approved")),
	] {
		let Some(id) = id else { continue };
		let restored = Query::update()
			.table(Alias::new(TABLE))
			.value_expr(Alias::new(column), value)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder);
		native::query(&restored).execute(&mut *tx).await?;
	}
	budgets::withdraw_charge(tx, &admitted.charge, admitted.at).await
}

/// No admission commits a new prompt without dispatch. An approval is spent
/// in the same transaction that creates its one successor, before HTTP I/O.
pub(super) async fn admit(
	tx: &mut dyn TransactionExecutor,
	send: &DispatchAttempt,
) -> Result<Option<Admitted>> {
	let tenant = send.tenant.as_str();
	let portion = &send.portion;
	let charge = fence(tx, send).await?;
	lock_portion(tx, tenant, &portion.key, false).await?;
	if saved(tx, tenant, &portion.key).await?.is_some() {
		return Ok(None);
	}
	let sql = attempts(tenant)
		.columns(["id", "state"].map(Alias::new))
		.expr_as(decidable(), Alias::new("decidable"))
		.and_where(Expr::col("portion").eq(portion.key.as_str()))
		.and_where(Expr::col("head").eq(true))
		.to_string(PostgresQueryBuilder);
	let mut approval = None;
	let mut replaced = None;
	if let Some(row) = native::query(&sql).fetch_optional(&mut *tx).await? {
		let head: Uuid = row.try_get("id")?;
		let state: EmbeddingState = row.try_get("state")?;
		if state == EmbeddingState::Sending && !row.try_get::<bool>("decidable")? {
			return Ok(None);
		}
		if state.needs_consent() {
			let sql = attempts(tenant)
				.column(Alias::new("id"))
				.and_where(Expr::col("build").eq(Expr::value(send.build.key())))
				.and_where(Expr::col("origin").eq(Expr::value(head)))
				.and_where(Expr::col("state").eq("approved"))
				.and_where(Expr::col("source_id").eq(Expr::value(portion.id)))
				.and_where(Expr::col("source_revision").eq(portion.revision))
				.to_string(PostgresQueryBuilder);
			let Some(id) = native::query_scalar::<Uuid>(&sql)
				.scalar_optional(&mut *tx)
				.await?
			else {
				// This build has no consent for the current physical attempt.
				// Never disclose the prior build, requester, source or decision.
				insert(tx, send, head, None).await?;
				return Ok(None);
			};
			let sql = Query::update()
				.table(Alias::new(TABLE))
				.value_expr(
					Alias::new("state"),
					Expr::value(EmbeddingState::Consumed.as_str()),
				)
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("state").eq("approved"))
				.to_string(PostgresQueryBuilder);
			if native::query(&sql).execute(&mut *tx).await?.rows_affected() != 1 {
				return Err(changed());
			}
			approval = Some(id);
		}
		let sql = Query::update()
			.table(Alias::new(TABLE))
			.value_expr(Alias::new("head"), Expr::value(false))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(head)))
			.to_string(PostgresQueryBuilder);
		native::query(&sql).execute(&mut *tx).await?;
		replaced = Some(head);
	}
	let now = Utc::now();
	let (gate, _) = budgets::gate_for(tx, &charge, now).await?;
	budgets::admit(gate)?;
	insert(tx, send, send.id, approval).await?;
	// Charge once here, including for Memory Units and lost replies.
	budgets::record_charge(tx, &charge, None, now).await?;
	// Budget writes may have waited. The settings lock excludes a new
	// owner, but time can still invalidate this one. Roll back the charge,
	// dispatch and approval consumption together if the lease ran out.
	if let Some(input) = &portion.thread {
		let (claim, _) = input.owner.as_ref().ok_or_else(changed)?;
		claim.require(tx, false).await?;
	}
	Ok(Some(Admitted {
		charge,
		at: now,
		replaced,
		approval,
	}))
}

use aidash_domain::semantic::embedding_attempt::EmbeddingState;
