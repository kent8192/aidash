//! The extractions of Reference Documents sent as uploads (#1168 decisions 7
//! and 16): reads for delivery and file reads, the rows a registration
//! writes, and the work the extraction worker claims and settles.
use super::{AgentKnowledgeExtraction, AgentKnowledgeText};
use crate::apps::registry::serializers::contracts::Entry;
use crate::database::{
	leased_settlement::{
		self, AttemptFence, PreDispatchProof, ReleaseApplyOutcome, RetentionReason,
		RevocationDecision, SettlementDeadline,
	},
	lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
};
use crate::{Error, Result};
use aidash_domain::registry::{
	DocumentOriginal,
	knowledge::{
		NewExtraction,
		extraction::{DocumentExtraction, ExtractionDetails, ExtractionState, Unsettled},
	},
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, OrmExecutor, QueryRow};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SelectStatement,
	SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// The Tenant of the transaction's scope; empty outside a Tenant scope.
const SCOPE_TENANT: &str = "current_setting('aidash.tenant', true)";

fn table() -> Alias {
	Alias::new(AgentKnowledgeExtraction::table_name())
}

fn of_entry(query: &mut SelectStatement, tenant: SimpleExpr, entry: &Entry) {
	query
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)));
}

fn selected() -> SelectStatement {
	Query::select()
		.columns(
			[
				"document_index",
				"state",
				"reason",
				"details",
				"text_size",
				"text_sha256",
				"waits",
				"retry_at",
			]
			.map(Alias::new),
		)
		.from(table())
		.order_by(Alias::new("document_index"), reinhardt::query::Order::Asc)
		.to_owned()
}

fn parse(row: &Value) -> Result<(usize, DocumentExtraction)> {
	let invalid = || Error::Invalid("invalid Reference Document extraction".into());
	let index = row["document_index"]
		.as_u64()
		.and_then(|index| usize::try_from(index).ok())
		.ok_or_else(invalid)?;
	let state = row["state"]
		.as_str()
		.and_then(ExtractionState::parse)
		.ok_or_else(invalid)?;
	let details: ExtractionDetails =
		serde_json::from_value(row["details"].clone()).map_err(|_| invalid())?;
	Ok((
		index,
		DocumentExtraction {
			state,
			reason: row["reason"].as_str().map(str::to_owned),
			details,
			text_size: row["text_size"].as_u64(),
			text_digest: row["text_sha256"].as_str().map(str::to_owned),
			waits: row["waits"]
				.as_u64()
				.and_then(|waits| u32::try_from(waits).ok())
				.unwrap_or_default(),
			retry_at: serde_json::from_value(row["retry_at"].clone()).map_err(|_| invalid())?,
		},
	))
}

/// The extractions of `entry`'s documents in `tenant`, by document index.
pub(crate) async fn read<E: OrmExecutor>(
	db: &mut E,
	tenant: &str,
	entry: &Entry,
) -> Result<Vec<(usize, DocumentExtraction)>> {
	let mut query = selected();
	of_entry(&mut query, Expr::value(tenant).into(), entry);
	let (sql, values) = query.build(PostgresQueryBuilder);
	db.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| parse(&QueryRow::from_backend_row(row).data))
		.collect()
}

/// [`read`] on a native transaction, in the Tenant of its scope.
pub(crate) async fn read_in(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
) -> Result<Vec<(usize, DocumentExtraction)>> {
	let mut query = selected();
	of_entry(&mut query, Expr::cust(SCOPE_TENANT).into(), entry);
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| parse(&QueryRow::from_backend_row(row).data))
		.collect()
}

/// Which of `entry`'s documents keep its Runs from starting, in the Tenant of
/// the transaction's scope: still extracting or cancelled (#1168).
pub(crate) async fn unsettled_in(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
) -> Result<Unsettled> {
	let mut unsettled = Unsettled::default();
	for (_, extraction) in read_in(tx, entry).await? {
		match extraction.state {
			ExtractionState::Extracting => unsettled.extracting += 1,
			ExtractionState::Cancelled => unsettled.cancelled += 1,
			ExtractionState::Ready | ExtractionState::Failed => {}
		}
	}
	Ok(unsettled)
}

/// Record the extractions a registration starts, in the Tenant of the
/// transaction's scope, each with the object keeping its original.
pub(crate) async fn insert(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	extractions: Vec<(NewExtraction, Uuid)>,
) -> Result<()> {
	let tenant = super::transaction_records::scope_tenant(tx).await?;
	for (extraction, object) in extractions {
		insert_row(tx, &tenant, entry, &extraction, object, chrono::Utc::now()).await?;
	}
	Ok(())
}

async fn insert_row(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	entry: &Entry,
	extraction: &NewExtraction,
	object: Uuid,
	now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
	let invalid = || Error::Invalid("invalid Reference Document extraction".into());
	let index = i32::try_from(extraction.document_index).map_err(|_| invalid())?;
	let size = i64::try_from(extraction.original.size).map_err(|_| invalid())?;
	let (sql, values) = Query::insert()
		.into_table(table())
		.columns(
			[
				"tenant",
				"agent_id",
				"agent_version",
				"document_index",
				"object_id",
				"original_sha256",
				"original_size",
				"media_type",
				"state",
				"details",
				"waits",
				"updated_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			reinhardt::query::IntoValue::into_value(tenant.to_owned()),
			reinhardt::query::IntoValue::into_value(entry.id.clone()),
			reinhardt::query::IntoValue::into_value(entry.version.clone()),
			reinhardt::query::IntoValue::into_value(index),
			reinhardt::query::IntoValue::into_value(object),
			reinhardt::query::IntoValue::into_value(extraction.original.digest.clone()),
			reinhardt::query::IntoValue::into_value(size),
			reinhardt::query::IntoValue::into_value(extraction.media_type.clone()),
			reinhardt::query::IntoValue::into_value(extraction.state.as_str().to_owned()),
			reinhardt::query::IntoValue::into_value(json!({})),
			reinhardt::query::IntoValue::into_value(0_i32),
			reinhardt::query::IntoValue::into_value(now),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// One extraction a worker holds.
#[derive(Debug, Clone)]
pub struct Claimed {
	pub(crate) tenant: String,
	pub(crate) agent_id: String,
	pub(crate) agent_version: String,
	pub(crate) document_index: i32,
	pub(crate) original: DocumentOriginal,
	pub(crate) media_type: String,
	/// How many times in a row it waited before this attempt.
	pub(crate) waits: u32,
	pub(crate) claimed_until: chrono::DateTime<chrono::Utc>,
	/// Ends asked for by renewals that were not confirmed. A lost COMMIT reply
	/// may have made any of them the row's current claim.
	pub(crate) renewals: Vec<chrono::DateTime<chrono::Utc>>,
}

impl Claimed {
	/// Note the end the next renewal asks for, before it is sent.
	pub(crate) fn ask(&mut self, lease: chrono::Duration) -> chrono::DateTime<chrono::Utc> {
		let last = self
			.renewals
			.iter()
			.fold(self.claimed_until, |last, until| last.max(*until));
		let until = (pg_now() + lease).max(last + chrono::Duration::microseconds(1));
		self.renewals.push(until);
		until
	}

	/// The renewal to `until` is known to be committed.
	pub(crate) fn renewed(&mut self, until: chrono::DateTime<chrono::Utc>) {
		self.claimed_until = until;
		self.renewals.clear();
	}
}

/// Normalize wall-clock timestamps to PostgreSQL `timestamptz` microsecond
/// precision so in-memory claim tokens match round-tripped database values.
fn pg_now() -> chrono::DateTime<chrono::Utc> {
	let now = chrono::Utc::now();
	chrono::DateTime::from_timestamp_micros(now.timestamp_micros()).unwrap_or(now)
}

fn row_lock_key(claimed: &Claimed) -> LockKey {
	LockKey::Text(format!(
		"{}:{}:{}:{}",
		claimed.tenant, claimed.agent_id, claimed.agent_version, claimed.document_index
	))
}

/// Generation-fenced identity for one claimed extraction lease token.
pub(crate) fn attempt_fence(claimed: &Claimed) -> AttemptFence {
	let subject_id = Uuid::new_v5(
		&Uuid::NAMESPACE_OID,
		format!(
			"refdoc:{}:{}:{}:{}",
			claimed.tenant, claimed.agent_id, claimed.agent_version, claimed.document_index
		)
		.as_bytes(),
	);
	let attempt_key = format!(
		"refdoc:{}:{}:{}:w{}",
		claimed.agent_id, claimed.agent_version, claimed.document_index, claimed.waits
	);
	let generation = u64::try_from(claimed.claimed_until.timestamp_micros().max(0)).unwrap_or(0);
	AttemptFence::new(&claimed.tenant, subject_id, attempt_key, generation)
}

pub(crate) fn revocation_key(claimed: &Claimed) -> String {
	format!(
		"refdoc:{}:{}:{}:w{}:g{}",
		claimed.agent_id,
		claimed.agent_version,
		claimed.document_index,
		claimed.waits,
		claimed.claimed_until.timestamp_micros()
	)
}

fn lock_query(claimed: &Claimed, only_held: bool) -> SelectStatement {
	let mut query = Query::select();
	query
		.columns(["state", "claimed_until"].map(Alias::new))
		.from(table())
		.and_where(Expr::col("tenant").eq(Expr::value(&claimed.tenant)))
		.and_where(Expr::col("agent_id").eq(Expr::value(&claimed.agent_id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&claimed.agent_version)))
		.and_where(Expr::col("document_index").eq(Expr::value(claimed.document_index)));
	if only_held {
		query
			.and_where(Expr::col("state").eq(ExtractionState::Extracting.as_str()))
			.and_where(ours(claimed));
	}
	query
}

/// The row still waits for this worker's result: it holds the claim, or its
/// claim lapsed and nobody has taken the extraction again. The original of a
/// version never changes, so the result is as good as a repeated extraction's.
fn ours(claimed: &Claimed) -> SimpleExpr {
	let held = claimed
		.renewals
		.iter()
		.chain([&claimed.claimed_until])
		.fold(Expr::col("claimed_until").is_null(), |held, until| {
			held.or(Expr::col("claimed_until").eq(Expr::value(*until)))
		});
	held.and(Expr::col("original_sha256").eq(claimed.original.digest.as_str()))
}

/// The row holds exactly this claim.
fn exactly(claimed: &Claimed) -> SimpleExpr {
	Expr::col("claimed_until").eq(Expr::value(claimed.claimed_until))
}

async fn lock_row(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	stage: &'static str,
	claimed: &Claimed,
	only_held: bool,
) -> Result<Option<crate::database::native::Row>> {
	let guard = deadline.begin_lock(stage, &mut *tx).await?;
	let held = lock_order::query_optional(
		&mut *tx,
		LockResource::AgentKnowledgeExtractions,
		vec![row_lock_key(claimed)],
		LockMode::Update,
		None,
		lock_query(claimed, only_held),
		None,
	)
	.await;
	guard.settle(&mut *tx, held).await
}

fn decode_claimed_until(value: &Value) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
	if value.is_null() {
		return Ok(None);
	}
	serde_json::from_value(value.clone())
		.map(Some)
		.map_err(|_| Error::Invalid("invalid Reference Document extraction".into()))
}

/// Take the next extraction no worker holds, across Tenants, for `lease`,
/// bounding the row-lock wait to `deadline`. After [`Next::Lapsed`] the caller
/// commits and asks again: a backlog of lapsed claims never shares, or rolls
/// back with, one transaction.
/// The caller's transaction is in a Deployment scope.
///
/// An extraction whose last claim lapsed was not settled by the worker that
/// held it: the worker stopped, or could neither store a result nor say why.
/// It is counted as a wait and tried again after the next backoff, not at
/// once, so a document that makes its worker fail is not extracted again and
/// again without pause.
pub(crate) async fn claim_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	lease: chrono::Duration,
) -> Result<Next> {
	let now = pg_now();
	let selection = Query::select()
		.columns(
			[
				"tenant",
				"agent_id",
				"agent_version",
				"document_index",
				"original_sha256",
				"original_size",
				"media_type",
				"waits",
				"claimed_until",
			]
			.map(Alias::new),
		)
		.from(table())
		.and_where(Expr::col("state").eq(ExtractionState::Extracting.as_str()))
		.and_where(
			Expr::col("claimed_until")
				.is_null()
				.or(Expr::col("claimed_until").lt(Expr::value(now))),
		)
		.and_where(
			Expr::col("retry_at")
				.is_null()
				.or(Expr::col("retry_at").lte(Expr::value(now))),
		)
		.order_by(Alias::new("updated_at"), reinhardt::query::Order::Asc)
		.limit(1)
		.to_owned();
	let guard = deadline
		.begin_lock("refdoc_extract_claim", &mut *tx)
		.await?;
	let candidate = lock_order::query_optional(
		&mut *tx,
		LockResource::AgentKnowledgeExtractions,
		vec![LockKey::All],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		selection,
		None,
	)
	.await;
	let Some(row) = guard.settle(&mut *tx, candidate).await? else {
		return Ok(Next::None);
	};
	let row = QueryRow::from_backend_row(row.into_inner()).data;
	let lapsed = !row["claimed_until"].is_null();
	let invalid = || Error::Invalid("invalid Reference Document extraction".into());
	let claimed = Claimed {
		tenant: row["tenant"].as_str().ok_or_else(invalid)?.to_owned(),
		agent_id: row["agent_id"].as_str().ok_or_else(invalid)?.to_owned(),
		agent_version: row["agent_version"]
			.as_str()
			.ok_or_else(invalid)?
			.to_owned(),
		document_index: row["document_index"]
			.as_i64()
			.and_then(|index| i32::try_from(index).ok())
			.ok_or_else(invalid)?,
		original: DocumentOriginal {
			digest: row["original_sha256"]
				.as_str()
				.ok_or_else(invalid)?
				.to_owned(),
			size: row["original_size"].as_u64().ok_or_else(invalid)?,
		},
		media_type: row["media_type"].as_str().ok_or_else(invalid)?.to_owned(),
		waits: row["waits"]
			.as_u64()
			.and_then(|waits| u32::try_from(waits).ok())
			.ok_or_else(invalid)?,
		claimed_until: now + lease,
		renewals: Vec::new(),
	};
	if lapsed {
		lapse(tx, &claimed, now).await?;
		return Ok(Next::Lapsed);
	}
	let mut update = Query::update();
	update.table(table()).value(
		Alias::new("claimed_until"),
		Expr::value(claimed.claimed_until),
	);
	held(&mut update, &claimed, None);
	let (sql, values) = update.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(Next::Claimed(claimed))
}

pub(crate) enum Next {
	Claimed(Claimed),
	/// A lapsed claim was counted as a wait; look again.
	Lapsed,
	None,
}

/// Count a lapsed claim as a wait: release it and try again after the next
/// backoff, as [`unfinished`] does for a wait the worker reported.
async fn lapse(
	tx: &mut dyn TransactionExecutor,
	claimed: &Claimed,
	now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
	use aidash_domain::registry::knowledge::extraction::retry_delay_seconds;
	let delay = i64::try_from(retry_delay_seconds(claimed.waits)).unwrap_or(i64::MAX);
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("reason"), Expr::value("worker_lost".to_owned()))
		.value(
			Alias::new("claimed_until"),
			Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
		)
		.value(
			Alias::new("retry_at"),
			Expr::value(now + chrono::Duration::seconds(delay)),
		)
		.value(
			Alias::new("waits"),
			Expr::value(i32::try_from(claimed.waits.saturating_add(1)).unwrap_or(i32::MAX)),
		)
		.value(Alias::new("updated_at"), Expr::value(now));
	held(&mut update, claimed, None);
	let (sql, values) = update.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Restrict `update` to the claimed row while it is still `extracting`, and,
/// with `claim`, still in that state ([`ours`] or [`exactly`]).
fn held(
	update: &mut reinhardt::query::UpdateStatement,
	claimed: &Claimed,
	claim: Option<SimpleExpr>,
) {
	update
		.and_where(Expr::col("tenant").eq(Expr::value(&claimed.tenant)))
		.and_where(Expr::col("agent_id").eq(Expr::value(&claimed.agent_id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&claimed.agent_version)))
		.and_where(Expr::col("document_index").eq(Expr::value(claimed.document_index)))
		.and_where(Expr::col("state").eq(ExtractionState::Extracting.as_str()));
	if let Some(claim) = claim {
		update.and_where(claim);
	}
}

/// Extend the claim to `until`, which [`Claimed::ask`] noted, bounding lock wait
/// to `deadline`. Returns it only if the row was still this worker's; callers
/// must confirm it with [`Claimed::renewed`] only after commit.
pub(crate) async fn renew_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	claimed: &Claimed,
	until: chrono::DateTime<chrono::Utc>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
	if lock_row(tx, deadline, "refdoc_extract_renew", claimed, true)
		.await?
		.is_none()
	{
		return Ok(None);
	}
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("claimed_until"), Expr::value(until));
	held(&mut update, claimed, Some(ours(claimed)));
	let (sql, values) = update.build(PostgresQueryBuilder);
	let renewed = tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1;
	Ok(renewed.then_some(until))
}

/// Store the extracted text and mark the extraction ready, if the claim still
/// holds. Acquires `agent_knowledge_extractions` (rank 1440) before inserting
/// `agent_knowledge_texts` (rank 1460) under `deadline`.
/// The caller's transaction is in the extraction's Tenant scope.
pub(crate) async fn ready_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	claimed: &Claimed,
	size: i64,
	sha256: &str,
	bytes: &[u8],
	details: &ExtractionDetails,
) -> Result<bool> {
	if lock_row(tx, deadline, "refdoc_extract_ready", claimed, true)
		.await?
		.is_none()
	{
		return Ok(false);
	}
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("state"), ExtractionState::Ready.as_str())
		.value(Alias::new("reason"), Expr::value(Option::<String>::None))
		.value(
			Alias::new("details"),
			Expr::value(serde_json::to_value(details)?),
		)
		.value(Alias::new("text_size"), Expr::value(size))
		.value(Alias::new("text_sha256"), Expr::value(sha256.to_owned()))
		.value(Alias::new("waits"), Expr::value(0_i32))
		.value(
			Alias::new("retry_at"),
			Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
		)
		.value(
			Alias::new("claimed_until"),
			Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
		)
		.value(Alias::new("updated_at"), Expr::value(pg_now()));
	held(&mut update, claimed, Some(ours(claimed)));
	let (sql, values) = update.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Ok(false);
	}
	let (sql, values) = Query::insert()
		.into_table(Alias::new(AgentKnowledgeText::table_name()))
		.columns(
			[
				"tenant",
				"agent_id",
				"agent_version",
				"document_index",
				"size",
				"sha256",
				"bytes",
			]
			.map(Alias::new),
		)
		.values_panic([
			reinhardt::query::IntoValue::into_value(claimed.tenant.clone()),
			reinhardt::query::IntoValue::into_value(claimed.agent_id.clone()),
			reinhardt::query::IntoValue::into_value(claimed.agent_version.clone()),
			reinhardt::query::IntoValue::into_value(claimed.document_index),
			reinhardt::query::IntoValue::into_value(size),
			reinhardt::query::IntoValue::into_value(sha256.to_owned()),
			reinhardt::query::IntoValue::into_value(bytes.to_vec()),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(true)
}

/// Mark the extraction failed with the document's own reason, or leave it
/// `extracting` with the reason it waits and try it again after the next
/// wait: 60 s, doubling with each wait in a row, at most an hour (#1168). An
/// extraction is never given up; the person who registered the version may
/// cancel it or have it tried at once.
pub(crate) async fn unfinished_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	claimed: &Claimed,
	reason: &str,
	waits: bool,
) -> Result<bool> {
	use aidash_domain::registry::knowledge::extraction::retry_delay_seconds;
	if lock_row(tx, deadline, "refdoc_extract_unfinished", claimed, true)
		.await?
		.is_none()
	{
		return Ok(false);
	}
	let now = pg_now();
	let none = Option::<chrono::DateTime<chrono::Utc>>::None;
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("reason"), Expr::value(reason.to_owned()))
		.value(Alias::new("claimed_until"), Expr::value(none))
		.value(Alias::new("updated_at"), Expr::value(now));
	if waits {
		let delay = i64::try_from(retry_delay_seconds(claimed.waits)).unwrap_or(i64::MAX);
		update
			.value(
				Alias::new("retry_at"),
				Expr::value(now + chrono::Duration::seconds(delay)),
			)
			.value(
				Alias::new("waits"),
				Expr::value(i32::try_from(claimed.waits.saturating_add(1)).unwrap_or(i32::MAX)),
			);
	} else {
		update
			// A claim that lapsed before this was saved counted a wait.
			.value(
				Alias::new("waits"),
				Expr::value(i32::try_from(claimed.waits).unwrap_or(i32::MAX)),
			)
			.value(Alias::new("state"), ExtractionState::Failed.as_str())
			.value(Alias::new("retry_at"), Expr::value(none));
	}
	held(&mut update, claimed, Some(ours(claimed)));
	let (sql, values) = update.build(PostgresQueryBuilder);
	Ok(tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1)
}

/// Atomically revoke a proven-never-dispatched extraction claim without
/// consuming `waits` or touching any newer claim token.
pub(crate) async fn revoke_never_dispatched(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	claimed: &Claimed,
) -> Result<RevocationDecision> {
	let Some(row) = lock_row(tx, deadline, "refdoc_extract_revoke", claimed, false).await? else {
		return Ok(RevocationDecision::Retain(RetentionReason::AlreadySettled));
	};
	let data = QueryRow::from_backend_row(row.into_inner()).data;
	if data["state"].as_str() != Some(ExtractionState::Extracting.as_str()) {
		return Ok(RevocationDecision::Retain(RetentionReason::AlreadySettled));
	}
	let Some(current_until) = decode_claimed_until(&data["claimed_until"])? else {
		return Ok(RevocationDecision::AlreadyRevokedNeverDispatched);
	};
	if current_until.timestamp_micros() != claimed.claimed_until.timestamp_micros() {
		return Ok(RevocationDecision::Retain(RetentionReason::FenceMismatch));
	}
	let none = Option::<chrono::DateTime<chrono::Utc>>::None;
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("claimed_until"), Expr::value(none))
		.value(Alias::new("updated_at"), Expr::value(pg_now()));
	held(&mut update, claimed, Some(exactly(claimed)));
	let (sql, values) = update.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1
	{
		Ok(RevocationDecision::RevokedNeverDispatched)
	} else {
		Ok(RevocationDecision::Retain(RetentionReason::FenceMismatch))
	}
}

/// Apply a generation-fenced release using a [`PreDispatchProof`], preserving
/// any newer claim token and never consuming business `waits`.
pub(crate) async fn release_fenced(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	claimed: &Claimed,
	proof: &PreDispatchProof,
) -> Result<ReleaseApplyOutcome> {
	if let Err(reason) = leased_settlement::verify_fence(proof, &attempt_fence(claimed)) {
		return Ok(ReleaseApplyOutcome::Retained(reason));
	}
	let Some(row) = lock_row(tx, deadline, "refdoc_extract_release", claimed, false).await? else {
		return Ok(ReleaseApplyOutcome::Retained(
			RetentionReason::AlreadySettled,
		));
	};
	let data = QueryRow::from_backend_row(row.into_inner()).data;
	if data["state"].as_str() != Some(ExtractionState::Extracting.as_str()) {
		return Ok(ReleaseApplyOutcome::Retained(
			RetentionReason::AlreadySettled,
		));
	}
	let Some(current_until) = decode_claimed_until(&data["claimed_until"])? else {
		return Ok(ReleaseApplyOutcome::AlreadyReleased);
	};
	if current_until.timestamp_micros() != claimed.claimed_until.timestamp_micros() {
		return Ok(ReleaseApplyOutcome::Retained(
			RetentionReason::FenceMismatch,
		));
	}
	let none = Option::<chrono::DateTime<chrono::Utc>>::None;
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("claimed_until"), Expr::value(none))
		.value(Alias::new("updated_at"), Expr::value(pg_now()));
	held(&mut update, claimed, Some(exactly(claimed)));
	let (sql, values) = update.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1
	{
		Ok(ReleaseApplyOutcome::Released)
	} else {
		Ok(ReleaseApplyOutcome::Retained(
			RetentionReason::FenceMismatch,
		))
	}
}

/// Stop a waiting extraction of `entry`'s document `index`, in the Tenant of
/// the transaction's scope: it becomes `cancelled` and Runs of the version
/// are refused until it is retried. A worker running it keeps no result, as
/// its completion needs the row still `extracting`. `false` if the document
/// is not `extracting`.
pub(crate) async fn cancel(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	index: usize,
) -> Result<bool> {
	let none = Option::<chrono::DateTime<chrono::Utc>>::None;
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("state"), ExtractionState::Cancelled.as_str())
		.value(Alias::new("claimed_until"), Expr::value(none))
		.value(Alias::new("retry_at"), Expr::value(none))
		.value(Alias::new("updated_at"), Expr::value(chrono::Utc::now()))
		.and_where(Expr::col("state").eq(ExtractionState::Extracting.as_str()));
	of_document(&mut update, entry, index)?;
	let (sql, values) = update.build(PostgresQueryBuilder);
	Ok(tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1)
}

/// Have a waiting or cancelled extraction of `entry`'s document `index` tried
/// at once, with its waits counted again from the first. One a worker is
/// running keeps that claim. `false` if the document is neither.
pub(crate) async fn retry_now(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	index: usize,
) -> Result<bool> {
	let mut update = Query::update();
	update
		.table(table())
		.value(Alias::new("state"), ExtractionState::Extracting.as_str())
		.value(
			Alias::new("retry_at"),
			Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
		)
		.value(Alias::new("waits"), Expr::value(0_i32))
		.value(Alias::new("updated_at"), Expr::value(chrono::Utc::now()))
		.and_where(Expr::col("state").is_in([
			ExtractionState::Extracting.as_str(),
			ExtractionState::Cancelled.as_str(),
		]));
	of_document(&mut update, entry, index)?;
	let (sql, values) = update.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Ok(false);
	}
	// A claim that lapsed is let go here, so the next worker runs it at once
	// rather than counting the lapse as a wait.
	let mut release = Query::update();
	release
		.table(table())
		.value(
			Alias::new("claimed_until"),
			Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
		)
		.and_where(Expr::col("claimed_until").lt(Expr::value(chrono::Utc::now())));
	of_document(&mut release, entry, index)?;
	let (sql, values) = release.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(true)
}

fn of_document(
	update: &mut reinhardt::query::UpdateStatement,
	entry: &Entry,
	index: usize,
) -> Result<()> {
	let index = i32::try_from(index)
		.map_err(|_| Error::NotFound("Reference Document unavailable".into()))?;
	update
		.and_where(Expr::col("tenant").eq(Expr::cust(SCOPE_TENANT)))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
		.and_where(Expr::col("document_index").eq(Expr::value(index)));
	Ok(())
}

/// Copy `original`'s extractions and stored texts to the installed `copy` in
/// the same Tenant, each with an object of its own for the same original, so
/// reclaiming one version's objects never takes another's (#1168). The
/// caller's transaction is in that Tenant's scope.
pub(crate) async fn copy(
	tx: &mut crate::database::native::Transaction,
	store: &crate::store::Store,
	original: &Entry,
	copy: &Entry,
) -> Result<()> {
	#[derive(serde::Deserialize)]
	struct Row {
		document_index: i32,
		original_sha256: String,
		original_size: i64,
		media_type: String,
		state: String,
		reason: Option<String>,
		details: Value,
		text_size: Option<i64>,
		text_sha256: Option<String>,
		waits: i32,
		retry_at: Option<chrono::DateTime<chrono::Utc>>,
	}
	let tenant = super::transaction_records::scope_tenant(&mut **tx).await?;
	let mut query = Query::select()
		.columns(
			[
				"document_index",
				"original_sha256",
				"original_size",
				"media_type",
				"state",
				"reason",
				"details",
				"text_size",
				"text_sha256",
				"waits",
				"retry_at",
			]
			.map(Alias::new),
		)
		.from(table())
		.to_owned();
	of_entry(&mut query, Expr::cust(SCOPE_TENANT).into(), original);
	let (sql, values) = query.build(PostgresQueryBuilder);
	let rows = tx
		.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| serde_json::from_value::<Row>(QueryRow::from_backend_row(row).data))
		.collect::<std::result::Result<Vec<_>, _>>()?;
	let now = chrono::Utc::now();
	for row in rows {
		let size = u64::try_from(row.original_size)
			.map_err(|_| Error::Invalid("invalid Reference Document extraction".into()))?;
		// The same original in the same Tenant: a new object row names the
		// stored bytes again, counted once as the Tenant's storage dedupes them.
		let object = store
			.capabilities
			.adopt_blob(
				&mut **tx,
				&tenant,
				"reference_document",
				&row.original_sha256,
				size,
			)
			.await?;
		let state = ExtractionState::parse(&row.state)
			.ok_or_else(|| Error::Invalid("invalid Reference Document extraction".into()))?;
		// Only the person who registered the original may cancel or retry
		// it, so a copy's unsettled extraction starts afresh: its own worker
		// tries it at once.
		let (state, waits, retry_at) = match state {
			ExtractionState::Extracting | ExtractionState::Cancelled => {
				(ExtractionState::Extracting, 0, None)
			}
			settled => (settled, row.waits, row.retry_at),
		};
		let (sql, values) = Query::insert()
			.into_table(table())
			.columns(
				[
					"tenant",
					"agent_id",
					"agent_version",
					"document_index",
					"object_id",
					"original_sha256",
					"original_size",
					"media_type",
					"state",
					"reason",
					"details",
					"text_size",
					"text_sha256",
					"waits",
					"retry_at",
					"updated_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				reinhardt::query::IntoValue::into_value(tenant.clone()),
				reinhardt::query::IntoValue::into_value(copy.id.clone()),
				reinhardt::query::IntoValue::into_value(copy.version.clone()),
				reinhardt::query::IntoValue::into_value(row.document_index),
				reinhardt::query::IntoValue::into_value(object),
				reinhardt::query::IntoValue::into_value(row.original_sha256),
				reinhardt::query::IntoValue::into_value(row.original_size),
				reinhardt::query::IntoValue::into_value(row.media_type),
				reinhardt::query::IntoValue::into_value(state.as_str().to_owned()),
				reinhardt::query::IntoValue::into_value(row.reason),
				reinhardt::query::IntoValue::into_value(row.details),
				reinhardt::query::IntoValue::into_value(row.text_size),
				reinhardt::query::IntoValue::into_value(row.text_sha256),
				reinhardt::query::IntoValue::into_value(waits),
				reinhardt::query::IntoValue::into_value(retry_at),
				reinhardt::query::IntoValue::into_value(now),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

/// A `reference_document` object no extraction names any more, because the
/// Agent version that kept it was purged; object reclamation removes it.
pub(crate) fn unnamed_reference_document() -> SimpleExpr {
	Expr::not_exists(
		Query::select()
			.expr(Expr::value(1_i32))
			.from_as(table(), Alias::new("e"))
			.and_where(
				SimpleExpr::from(Expr::col((Alias::new("e"), Alias::new("tenant")))).eq(Expr::col(
					(Alias::new("core_objects"), Alias::new("tenant")),
				)),
			)
			.and_where(
				SimpleExpr::from(Expr::col((Alias::new("e"), Alias::new("object_id"))))
					.eq(Expr::col((Alias::new("core_objects"), Alias::new("id")))),
			)
			.to_owned(),
	)
	.into()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_stored_extraction_reads_back_with_its_details() {
		let row = json!({"document_index": 2, "state": "ready", "reason": null,
			"details": {"pages": 3, "skipped_pages": [2]}, "text_size": 9,
			"text_sha256": "a".repeat(64)});
		let (index, extraction) = parse(&row).unwrap();
		assert_eq!(index, 2);
		assert_eq!(extraction.state, ExtractionState::Ready);
		assert_eq!(extraction.details.pages, Some(3));
		assert_eq!(extraction.details.skipped_pages, [2]);
		assert_eq!(extraction.text_size, Some(9));
		assert!(parse(&json!({"document_index": 0, "state": "pending", "details": {}})).is_err());
	}
}
