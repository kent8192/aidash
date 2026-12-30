//! Run-owned state for the isolated Journal Query kernel.
use crate::{authorization::access::Access, database::native::Transaction, store::Store};
use aidash_application::capabilities::journal_query::{
	TERMINATION_UNCONFIRMED, runner as isolated,
};
use aidash_application::{
	Error, Result,
	ports::capabilities::{
		journal_query::{JournalSessions, Session},
		runner::RunnerTransport,
	},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::tool::{KnowledgeRefusal, Settlement};
use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::core_records::{self, Record};

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
const DISCARD_PENDING: &str = "discard_pending";
const DISCARDED: &str = "discarded";
/// Matches no authority, so the session it marks is never used again.
const SESSION_REPLACED: &str = "session_replaced";

fn record_id(run: Uuid) -> Uuid {
	let digest = Sha256::digest([b"aidash.journal.session/1:".as_slice(), run.as_bytes()].concat());
	let mut bytes = [0; 16];
	bytes.copy_from_slice(&digest[..16]);
	Uuid::from_bytes(bytes)
}

async fn acknowledge_runner(
	outside: &mut aidash_application::OutsideTx,
	transport: &dyn RunnerTransport,
	sid: Uuid,
	proof: Value,
) -> Result<()> {
	let reply = match transport
		.request(
			outside,
			"POST",
			&format!("{}/{sid}/ack", isolated::SESSIONS),
			Some(&proof),
		)
		.await
	{
		Ok(reply) => reply,
		// A Runner without the session keeps no output that waits for a receipt.
		Err(error) if isolated::lost(&error) => return Ok(()),
		Err(error) => return Err(error),
	};
	if reply["acknowledged"] != true {
		return Err(Error::Conflict("JOURNAL_RECEIPT_UNCONFIRMED".into()));
	}
	Ok(())
}

async fn lock_active(access: &mut Access, run: Uuid) -> Result<()> {
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
	let mut phase_query = Query::select();
	phase_query
		.column(Alias::new("phase"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.and_where(Expr::col("control").eq("ACTIVE"));
	let phase: Option<String> = crate::database::lock_order::scalar_optional(
		access.tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		None,
		phase_query,
	)
	.await?;
	if phase.is_none_or(|phase| matches!(phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED")) {
		return Err(Error::ToolRefused(KnowledgeRefusal::RunNotActive.boxed()));
	}
	// A cached kernel result cannot bypass an already committed tombstone.
	crate::apps::execution::models::context_journal::RunContextJournal::require_events(
		access.tx.as_mut(),
		run,
		crate::database::lock_order::LockMode::KeyShare,
	)
	.await?;
	Ok(())
}

async fn authorized<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &Store,
	run: &aidash_domain::Run,
) -> Result<crate::database::native::Open<'o, Access>> {
	crate::apps::identity::services::execution::required_access_for_run(
		outside,
		store,
		&run.metadata(),
		true,
	)
	.await
	.map_err(Into::into)
}

async fn open_record(access: &mut Access, run: Uuid) -> Result<Record> {
	let id = record_id(run);
	let record = match core_records::get(access, id, "journal_session").await {
		Ok(record) => record,
		Err(crate::Error::NotFound(_)) => {
			core_records::insert(
				access,
				id,
				None,
				"journal_session",
				"initial",
				json!({"run":run,"epoch":0}),
				None,
			)
			.await?
		}
		Err(error) => return Err(error.into()),
	};
	if record.data["run"] != json!(run) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(record)
}

fn unchanged(current: &Record, expected: &Record) -> bool {
	current.id == expected.id
		&& current.tenant == expected.tenant
		&& current.revision == expected.revision
		&& current.state == expected.state
		&& current.data == expected.data
}

fn changed() -> Error {
	Error::ToolRefused(KnowledgeRefusal::JournalOperationChanged.boxed())
}

async fn receipt_ready(tx: &mut Transaction, record: &Record) -> Result<bool> {
	if record.data["receipt_pending"] != true || record.data["pending"] == true {
		return Ok(false);
	}
	let run: Uuid = serde_json::from_value(record.data["run"].clone())?;
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let key = record.data["key"]
		.as_str()
		.ok_or(Error::Internal("a journal record has no key".into()))?;
	let status: Option<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("status"))
			.from(Alias::new("invocations"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(status.as_deref() == Some("COMPLETED"))
}

async fn send_receipt(
	outside: &mut aidash_application::OutsideTx,
	transport: &dyn RunnerTransport,
	record: &Record,
) -> Result<()> {
	let operation = record.data["operation_id"].as_str().ok_or(Error::Internal(
		"a journal record has no operation id".into(),
	))?;
	if record.data["profile"] != "journal_eval" {
		return Err(Error::Internal(
			"a journal record has another runner profile".into(),
		));
	}
	let sid: Uuid = serde_json::from_value(record.data["session_id"].clone())?;
	acknowledge_runner(
		outside,
		transport,
		sid,
		json!({"operation_id":operation,"result_digest":record.data["result_digest"]}),
	)
	.await
}

/// The admission port stages changes on a detached copy. Only a fresh
/// authorization and the original revision can publish the new session.
struct Admission<'a> {
	transport: &'a dyn RunnerTransport,
	run: Uuid,
	record: Record,
}

#[async_trait]
impl JournalSessions for Admission<'_> {
	async fn create(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		instance: &str,
	) -> Result<Uuid> {
		let id = isolated::create(outside, self.transport, run, instance).await?;
		self.record.data["runner_instance"] = json!(instance);
		Ok(id)
	}
	async fn load(&mut self, run: Uuid) -> Result<Option<Session>> {
		if run != self.run {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		// Persisted pre-ADR-0237 legacy sessions lack `"profile": "journal_eval"`;
		// treat them as absent so the caller creates a fresh isolated session.
		if self.record.data["profile"] != "journal_eval" {
			return Ok(None);
		}
		let Some(id) = self.record.data["session_id"].as_str() else {
			return Ok(None);
		};
		Ok(Some(Session {
			id: Uuid::parse_str(id).map_err(|_| {
				Error::Internal("a journal record has an unreadable session id".into())
			})?,
			fingerprint: self.record.data["fingerprint"]
				.as_str()
				.ok_or(Error::Internal(
					"a journal record has no fingerprint".into(),
				))?
				.into(),
		}))
	}
	async fn stop(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		session: Uuid,
	) -> Result<bool> {
		match self.record.state.as_str() {
			DISCARD_PENDING => {
				finish_discard(outside, self.transport, &mut self.record).await?;
				return Ok(true);
			}
			DISCARDED => return Ok(true),
			_ => {}
		}
		stop_session(outside, self.transport, &self.record, session).await
	}
	async fn save(&mut self, run: Uuid, session: &Session) -> Result<()> {
		if run != self.run {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		self.record.data["session_id"] = json!(session.id);
		self.record.data["fingerprint"] = json!(session.fingerprint);
		self.record.data["profile"] = json!("journal_eval");
		self.record.data["key"] = Value::Null;
		self.record.data["digest"] = Value::Null;
		self.record.data["operation_id"] = Value::Null;
		self.record.data["file_id"] = Value::Null;
		self.record.data["pending"] = json!(false);
		self.record.data["receipt_pending"] = json!(false);
		self.record.data["discarded_call_result"] = Value::Null;
		self.record.state = "ready".into();
		Ok(())
	}
}

async fn stop_session(
	outside: &mut aidash_application::OutsideTx,
	transport: &dyn RunnerTransport,
	record: &Record,
	session: Uuid,
) -> Result<bool> {
	// Legacy pre-ADR-0237 sessions have no isolated Runner pod to stop.
	if record.data["profile"] != "journal_eval" {
		return Ok(true);
	}
	isolated::stop(outside, transport, session, &record.data).await
}

/// Bytes of cell text a result may carry within the Deployment's output
/// budget, at most 16 KiB. The Data envelope keeps 2 KiB for itself, and a
/// JSON control character can take six bytes in it; a budget that leaves no
/// text is refused rather than wrapped (#987 removed the dependency check
/// that used to refuse it).
fn text_limit(output_bytes: u64) -> Result<usize> {
	let output_limit = usize::try_from(output_bytes)
		.unwrap_or(usize::MAX)
		.min(16 * 1024);
	output_limit
		.checked_sub(2048)
		.map(|room| room / 6)
		.filter(|limit| *limit > 0)
		.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::JournalOutputLimit.boxed()))
}

fn call_error(refusal: KnowledgeRefusal) -> Value {
	refusal.receipt(Settlement::Failed)
}

/// Run one cell. When the Runner lost the session, a new one takes its place and
/// the call answers `SESSION_RESET`, as for any other lost kernel (#2189).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	run: &aidash_domain::Run,
	tenancy: &TenancyScope,
	code: &str,
	target_run: Option<Uuid>,
	range: Option<(u64, u64)>,
	key: &str,
) -> Result<Value> {
	let mut sent = false;
	let first = Box::pin(attempt(
		store, outside, run, tenancy, code, target_run, range, key, &mut sent,
	))
	.await;
	let ended = match first {
		Err(error) if isolated::lost(&error) => {
			Box::pin(attempt(
				store, outside, run, tenancy, code, target_run, range, key, &mut sent,
			))
			.await
		}
		ended => ended,
	};
	aidash_application::tools::knowledge::settle_cell(sent, ended)
}

#[allow(clippy::too_many_arguments)]
async fn attempt(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	run: &aidash_domain::Run,
	tenancy: &TenancyScope,
	code: &str,
	target_run: Option<Uuid>,
	range: Option<(u64, u64)>,
	key: &str,
	sent: &mut bool,
) -> Result<Value> {
	use aidash_application::{
		capabilities::{
			journal_query::{
				self, OpenSession,
				runner::{self, Cell},
			},
			runner::verified_health,
		},
		ports::{capabilities::journal_query::Authority, journal_export::JournalSource},
	};
	let profile = &store.capabilities.0;
	if !profile.admission
		|| code.is_empty()
		|| code.len() > aidash_domain::capabilities::operations::COMMAND_BYTES
	{
		return Err(Error::ToolRefused(
			KnowledgeRefusal::JournalQueryUnavailable.boxed(),
		));
	}
	let text_limit = text_limit(profile.output_bytes)?;
	let runner_profile = profile.runner.as_ref().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let snapshot = JournalSource::snapshot(
		store,
		outside,
		tenancy,
		run.id,
		target_run.unwrap_or(run.id),
		range,
	)
	.await?;
	let transport = crate::bootstrap::operation_runner(store)?;
	let health = verified_health(
		outside,
		&transport,
		&crate::bootstrap::runner_health_profile(store)?,
		true,
	)
	.await?;
	let export = aidash_domain::context::journal_export::to_jsonl(&snapshot.lines).into_bytes();
	if export.len() as u64 >= profile.working_bytes {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::JournalExportLimit.boxed(),
		));
	}
	let mut access =
		crate::apps::identity::services::execution::journal_query_access(outside, store, run)
			.await?;
	lock_active(&mut access, run.id).await?;
	let authority = Authority {
		run: run.id,
		credential: access.identity.credential_id,
		subjects: access.subjects.clone(),
		policy_revision: access.snapshot.revision,
		image: runner_profile.image.clone(),
		runner_instance: health["instance"]
			.as_str()
			.ok_or(Error::Internal(
				"the Runner health answer names no instance".into(),
			))?
			.into(),
		configuration: aidash_domain::registry::rules::digest(&json!([
			target_run.unwrap_or(run.id),
			health["probe"]["resources"],
			profile.operation_seconds,
			profile.maximum_seconds,
			profile.idle_seconds,
			profile.output_bytes
		])),
		generation: snapshot.generation.clone(),
		range,
	};
	let tenant = access.identity.tenant.clone();
	let mut expected = open_record(&mut access, run.id).await?;
	let ready = receipt_ready(access.tx.native_mut(), &expected).await?;
	if expected.state == "ready"
		&& expected.data["fingerprint"] != journal_query::fingerprint(&authority)
		&& expected.data["fingerprint"] != SESSION_REPLACED
	{
		// The stop below closes this session on the Runner even when its reply
		// is lost. Commit that first, so a later call under the old authority
		// stops it again instead of using a closed session.
		expected.data["fingerprint"] = json!(SESSION_REPLACED);
		core_records::update(&mut access, &mut expected).await?;
	}
	access.finish(Ok(())).await?;
	let mut scope = Admission {
		transport: &transport,
		run: run.id,
		record: expected.clone(),
	};
	if scope.record.data["discarded_call_result"].is_object() {
		if scope.record.data["key"] == key {
			return Ok(scope.record.data["discarded_call_result"].clone());
		}
		if scope.record.state == DISCARD_PENDING {
			return Ok(KnowledgeRefusal::JournalKernelStopping.receipt(Settlement::Rejected));
		}
	}
	if scope.record.data["profile"] != "journal_eval" {
		scope.record.data["fingerprint"] = json!("legacy_session");
	}
	let opened = journal_query::open_session(outside, &mut scope, &authority).await?;
	let session = match opened {
		OpenSession::Ready { session_id } | OpenSession::Reset { session_id } => session_id,
	};
	let digest = aidash_domain::registry::rules::digest(&json!([
		"journal_query/1",
		run.id,
		key,
		code,
		range,
		snapshot.generation,
		format!("{:x}", Sha256::digest(&export))
	]));
	let same = scope.record.data["key"] == key;
	if same && scope.record.data["digest"] != digest {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::JournalInputChanged.boxed(),
		));
	}
	if !same && scope.record.data["pending"] == true {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::JournalSessionBusy.boxed(),
		));
	}
	let acknowledge_previous = !same && scope.record.data["receipt_pending"] == true;
	if acknowledge_previous {
		if !ready {
			return Err(Error::ToolRefused(
				KnowledgeRefusal::JournalReceiptPending.boxed(),
			));
		}
		send_receipt(outside, &transport, &expected).await?;
		scope.record.data["receipt_pending"] = json!(false);
	}
	let mut access =
		crate::apps::identity::services::execution::journal_query_access(outside, store, run)
			.await?;
	lock_active(&mut access, run.id).await?;
	let current = core_records::get(&mut access, expected.id, "journal_session").await?;
	if !unchanged(&current, &expected)
		|| access.identity.tenant != tenant
		|| access.identity.credential_id != authority.credential
		|| access.subjects != authority.subjects
		|| access.snapshot.revision != authority.policy_revision
		|| (acknowledge_previous && !receipt_ready(access.tx.native_mut(), &current).await?)
	{
		return Err(changed());
	}
	if matches!(opened, OpenSession::Reset { .. }) {
		core_records::update(&mut access, &mut scope.record).await?;
		access.finish(Ok(())).await?;
		// The new kernel is kept, so part of the call took effect; its cell was never sent.
		return Ok(KnowledgeRefusal::JournalSessionReset.receipt(Settlement::PartKept));
	}
	if !same {
		let epoch = scope.record.data["epoch"]
			.as_i64()
			.unwrap_or(0)
			.checked_add(1)
			.ok_or(Error::Internal("the journal epoch overflowed".into()))?;
		scope.record.data["key"] = json!(key);
		scope.record.data["digest"] = json!(digest);
		scope.record.data["operation_id"] = json!(Uuid::new_v4());
		scope.record.data["runner_instance"] = health["instance"].clone();
		scope.record.data["epoch"] = json!(epoch);
		scope.record.data["pending"] = json!(true);
		core_records::update(&mut access, &mut scope.record).await?;
	}
	let operation: Uuid = serde_json::from_value(scope.record.data["operation_id"].clone())
		.map_err(|_| Error::Internal("a journal record has an unreadable operation id".into()))?;
	let epoch = scope.record.data["epoch"]
		.as_i64()
		.ok_or(Error::Internal("a journal record has no epoch".into()))?;
	let mut admitted = scope.record;
	access.finish(Ok(())).await?;
	let cell = Cell {
		operation,
		area: run.id,
		session,
		runner_instance: health["instance"].as_str().ok_or(Error::Internal(
			"the Runner health answer names no instance".into(),
		))?,
		epoch,
		tenant: &tenant,
		code,
		seconds: profile.operation_seconds,
		export: &export,
	};
	// Digest the export once; every chunk and poll below reuses the manifest.
	let prepared = cell.prepare();
	// From here the Runner may have run the cell.
	*sent = true;
	let mut observed = match runner::submit(outside, &transport, &prepared).await {
		Ok(observed) => observed,
		Err(error) => {
			return Err(settle_lost(store, outside, run, &transport, &mut admitted, error).await?);
		}
	};
	let deadline = tokio::time::Instant::now()
		+ std::time::Duration::from_secs(profile.maximum_seconds.saturating_add(90));
	while matches!(
		observed["status"].as_str(),
		Some("accepted" | "starting" | "running" | "finishing" | "cancelling")
	) {
		if tokio::time::Instant::now() >= deadline {
			let output = call_error(KnowledgeRefusal::JournalCellPending);
			discard_operation(outside, store, run.id, &admitted, Some(&output)).await?;
			return Ok(output);
		}
		tokio::time::sleep(std::time::Duration::from_millis(250)).await;
		observed = match runner::query(outside, &transport, &prepared, None).await {
			Ok(observed) => observed,
			Err(error) => {
				return Err(
					settle_lost(store, outside, run, &transport, &mut admitted, error).await?,
				);
			}
		};
	}
	let output = match runner::output(&observed, text_limit) {
		Ok(output) => output,
		Err(error) => {
			if matches!(
				observed["status"].as_str(),
				Some("failed" | "cancelled" | "uncertain")
			) && !reset_failed(store, outside, run, &transport, &mut admitted).await?
			{
				// The kernel may still run. Fence the operation for
				// reclamation and let the Run continue with a call error.
				let output = call_error(KnowledgeRefusal::JournalKernelNotStopped);
				discard_operation(outside, store, run.id, &admitted, Some(&output)).await?;
				return Ok(output);
			}
			return Err(error);
		}
	};
	// Recheck the Journal the cell actually read: the same target Run and
	// authorized range as the snapshot above. A reader that lost the target
	// meanwhile gets nothing built from it either.
	let recheck = JournalSource::snapshot(
		store,
		outside,
		tenancy,
		run.id,
		target_run.unwrap_or(run.id),
		range,
	)
	.await;
	let withdrawn = match recheck {
		Ok(current) => (current.generation != snapshot.generation)
			.then(|| Error::ToolRefused(KnowledgeRefusal::JournalGenerationChanged.boxed())),
		Err(
			error @ (Error::ForbiddenBecause(_)
			| Error::JournalExpired
			| Error::AccountSuspended { .. }),
		) => Some(error),
		Err(error) => return Err(error),
	};
	if let Some(withdrawn) = withdrawn {
		if discard_operation(outside, store, run.id, &admitted, None).await? {
			recover(store, outside, &transport, record_id(run.id), run.id, false).await?;
		}
		return Err(withdrawn);
	}
	let mut access = authorized(outside, store, run).await?;
	lock_active(&mut access, run.id).await?;
	let mut record = core_records::get(&mut access, admitted.id, "journal_session").await?;
	if !unchanged(&record, &admitted) || record.state != "ready" {
		return Err(changed());
	}
	record.data["pending"] = json!(false);
	record.data["result_digest"] = observed["result_digest"].clone();
	record.data["receipt_pending"] = json!(true);
	core_records::update(&mut access, &mut record).await?;
	access.finish(Ok(())).await?;
	Ok(output)
}

async fn lock_record(
	tx: &mut crate::database::native::Transaction,
	id: Uuid,
) -> Result<Option<Record>> {
	use reinhardt::query::{Expr, ExprTrait as _};
	let query = super::sessions::select("core_records")
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("kind").eq("journal_session"))
		.to_owned();
	crate::database::lock_order::queries::query_optional_as::<Record>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::CoreRecords,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await
	.map_err(Into::into)
}

async fn discard_operation(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: Uuid,
	expected: &Record,
	call_result: Option<&Value>,
) -> Result<bool> {
	// The original Subject may already be suspended. Invalidate only the
	// matching pending operation, and commit before contacting the Runner.
	let id = record_id(run);
	store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			let Some(mut record) = lock_record(tx, id).await? else {
				return Ok(false);
			};
			if record.data["run"] != json!(run)
				|| !unchanged(&record, expected)
				|| record.data["pending"] != true
				|| record.state != "ready"
			{
				return Ok(false);
			}
			record.state = DISCARD_PENDING.into();
			if let Some(result) = call_result {
				// Preserve the error across worker recovery and keep the operation
				// fenced until reclamation confirms the kernel stopped.
				record.data["fingerprint"] = json!("cell_abandoned");
				record.data["discarded_call_result"] = result.clone();
			} else {
				record.data["fingerprint"] = json!("output_withdrawn");
				record.data["pending"] = json!(false);
			}
			core_records::update_committed(tx, &mut record).await?;
			Ok(true)
		})
		.await
		.map_err(Into::into)
}

async fn finish_discard(
	outside: &mut aidash_application::OutsideTx,
	transport: &dyn RunnerTransport,
	record: &mut Record,
) -> Result<()> {
	let session = record.data["session_id"]
		.as_str()
		.and_then(|id| Uuid::parse_str(id).ok())
		.ok_or(Error::Internal("a journal record has no session id".into()))?;
	record.data["runner_instance"]
		.as_str()
		.ok_or(Error::Internal(
			"a journal record has no runner instance".into(),
		))?;
	if !stop_session(outside, transport, record, session).await? {
		return Err(Error::Conflict(TERMINATION_UNCONFIRMED.into()));
	}
	record.data["pending"] = json!(false);
	record.state = DISCARDED.into();
	Ok(())
}

/// Stop the kernel of a cell the Runner reported as failed, cancelled or
/// uncertain. Returns `false` when the Runner does not confirm the stop; the
/// operation stays pending. The Runner can close the session and its reply still
/// be lost, so the record stops matching any authority before the stop is sent:
/// the next call then stops the session again and starts a new one.
async fn reset_failed(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	run: &aidash_domain::Run,
	transport: &dyn RunnerTransport,
	admitted: &mut Record,
) -> Result<bool> {
	let mut access = authorized(outside, store, run).await?;
	let mut failed = core_records::get(&mut access, admitted.id, "journal_session").await?;
	if !unchanged(&failed, admitted) {
		return Err(changed());
	}
	failed.data["fingerprint"] = json!("cell_failed");
	core_records::update(&mut access, &mut failed).await?;
	access.finish(Ok(())).await?;
	*admitted = failed;
	let session = serde_json::from_value(admitted.data["session_id"].clone())
		.map_err(|_| Error::Internal("a journal record has an unreadable session id".into()))?;
	if !stop_session(outside, transport, admitted, session).await? {
		return Ok(false);
	}
	let mut access = authorized(outside, store, run).await?;
	let mut record = core_records::get(&mut access, admitted.id, "journal_session").await?;
	if !unchanged(&record, admitted) {
		return Err(changed());
	}
	record.data["pending"] = json!(false);
	record.data["receipt_pending"] = json!(false);
	core_records::update(&mut access, &mut record).await?;
	access.finish(Ok(())).await?;
	Ok(true)
}

/// Give back `error`. When it says that the Runner lost the session, first end the
/// cell, so that the next attempt starts a new session.
async fn settle_lost(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	run: &aidash_domain::Run,
	transport: &dyn RunnerTransport,
	admitted: &mut Record,
	error: Error,
) -> Result<Error> {
	if isolated::lost(&error) && !reset_failed(store, outside, run, transport, admitted).await? {
		// The session is closed but its kernel may still run. Without this fence
		// the row would stay pending, and nothing would ever stop the kernel.
		let output = call_error(KnowledgeRefusal::JournalKernelNotStopped);
		discard_operation(outside, store, run.id, admitted, Some(&output)).await?;
	}
	Ok(error)
}

pub(crate) async fn acknowledge(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	run: &aidash_domain::Run,
) -> Result<()> {
	let mut access = authorized(outside, store, run).await?;
	let expected = core_records::get(&mut access, record_id(run.id), "journal_session").await?;
	if expected.data["run"] != json!(run.id) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let ready = receipt_ready(access.tx.native_mut(), &expected).await?;
	access.finish(Ok(())).await?;
	if !ready {
		return Ok(());
	}
	send_receipt(
		outside,
		&crate::bootstrap::operation_runner(store)?,
		&expected,
	)
	.await?;
	let mut access = authorized(outside, store, run).await?;
	let mut record = core_records::get(&mut access, expected.id, "journal_session").await?;
	if unchanged(&record, &expected) && receipt_ready(access.tx.native_mut(), &record).await? {
		record.data["receipt_pending"] = json!(false);
		core_records::update(&mut access, &mut record).await?;
	}
	access.finish(Ok(())).await?;
	Ok(())
}

/// Retry discarded outputs and reclaim terminal Runs without relying on their
/// former Subject's authority.
pub(crate) async fn reap(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	cursor: &mut Uuid,
) -> Result<()> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let rows: Vec<Record> = crate::database::native::query_as(
		&super::sessions::select("core_records")
			.and_where(Expr::col("kind").eq("journal_session"))
			.and_where(Expr::col("id").gt(Expr::value(*cursor)))
			.order_by(Alias::new("id"), Order::Asc)
			.limit(32)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.in_scope_with(outside, &MAINTENANCE))
	.await?;
	if rows.is_empty() {
		*cursor = Uuid::nil();
		return Ok(());
	}
	let transport = crate::bootstrap::operation_runner(store)?;
	for snapshot in rows {
		*cursor = snapshot.id;
		let result: Result<()> = async {
			let run: Uuid = serde_json::from_value(snapshot.data["run"].clone())?;
			let phase: Option<String> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("phase"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(store.pool.in_scope_with(outside, &MAINTENANCE))
			.await?;
			let terminal = is_terminal(phase.as_deref());
			if terminal
				|| snapshot.state == DISCARD_PENDING
				|| snapshot.data["receipt_pending"] == true
			{
				recover(store, outside, &transport, snapshot.id, run, terminal).await?;
			}
			Ok(())
		}
		.await;
		if let Err(error) = result {
			tracing::warn!(%error, record = %snapshot.id, "Journal kernel cleanup pending");
			outside.continue_after(error)?;
		}
	}
	Ok(())
}

fn is_terminal(phase: Option<&str>) -> bool {
	matches!(phase, None | Some("COMPLETED" | "FAILED" | "CANCELLED"))
}

async fn cleanup_record(
	tx: &mut Transaction,
	id: Uuid,
	run: Uuid,
	terminal: bool,
) -> Result<Option<Record>> {
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
	if terminal {
		let mut phase_query = Query::select();
		phase_query
			.column(Alias::new("phase"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)));
		let phase: Option<String> = crate::database::lock_order::scalar_optional(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::Update,
			None,
			phase_query,
		)
		.await?;
		if !is_terminal(phase.as_deref()) {
			return Ok(None);
		}
	}
	let Some(record) = lock_record(tx, id).await? else {
		return Ok(None);
	};
	if record.data["run"] != json!(run) {
		return Ok(None);
	}
	if terminal || record.state == DISCARD_PENDING || receipt_ready(tx, &record).await? {
		return Ok(Some(record));
	}
	Ok(None)
}

async fn recover(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	transport: &dyn RunnerTransport,
	id: Uuid,
	run: Uuid,
	terminal: bool,
) -> Result<()> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let expected = store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			Ok(cleanup_record(tx, id, run, terminal).await?)
		})
		.await?;
	let Some(expected) = expected else {
		return Ok(());
	};
	let mut result = expected.clone();
	if expected.state == DISCARD_PENDING {
		finish_discard(outside, transport, &mut result).await?;
	} else if !terminal {
		send_receipt(outside, transport, &expected).await?;
		result.data["receipt_pending"] = json!(false);
	} else if expected.state != DISCARDED {
		if let Some(session) = expected.data["session_id"].as_str() {
			let session = Uuid::parse_str(session).map_err(|_| {
				Error::Internal("a journal record has an unreadable session id".into())
			})?;
			if !stop_session(outside, transport, &expected, session).await? {
				return Err(Error::Conflict(TERMINATION_UNCONFIRMED.into()));
			}
		} else if expected.data["operation_id"].is_string() || expected.data["pending"] == true {
			return Err(Error::Internal("a journal operation has no session".into()));
		}
	}

	store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			let Some(current) = cleanup_record(tx, id, run, terminal).await? else {
				return Ok(());
			};
			if !unchanged(&current, &expected) {
				return Ok(());
			}
			if terminal {
				crate::database::native::query(
					&Query::delete()
						.from_table(Alias::new("core_records"))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
			} else {
				core_records::update_committed(tx, &mut result).await?;
			}
			Ok(())
		})
		.await
		.map_err(Into::into)
}

#[cfg(test)]
mod tests {
	use super::*;

	struct Transport(Value);
	#[async_trait]
	impl RunnerTransport for Transport {
		async fn request(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			_: &str,
			_: Option<&Value>,
		) -> Result<Value> {
			Ok(self.0.clone())
		}
	}

	#[rstest::rstest]
	#[case::smaller_than_the_envelope(1024, None)]
	#[case::exactly_the_envelope(2048, None)]
	#[case::no_room_for_a_character(2053, None)]
	#[case::one_character(2054, Some(1))]
	#[case::capped_at_16_kib(8 * 1024 * 1024, Some((16 * 1024 - 2048) / 6))]
	fn the_output_budget_leaves_room_for_text_or_is_refused(
		#[case] output_bytes: u64,
		#[case] expected: Option<usize>,
	) {
		match (text_limit(output_bytes), expected) {
			(Ok(limit), Some(expected)) => assert_eq!(limit, expected),
			(Err(Error::ToolRefused(refusal)), None) => {
				assert_eq!(*refusal, *KnowledgeRefusal::JournalOutputLimit.boxed())
			}
			(other, _) => panic!("unexpected {other:?} for {output_bytes}"),
		}
	}

	#[tokio::test]
	async fn absent_runner_operation_is_not_an_acknowledgement() {
		let proof = json!({"operation_id":Uuid::new_v4(),"result_digest":"intent"});
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				assert!(
					acknowledge_runner(
						outside,
						&Transport(json!({"status":"absent"})),
						Uuid::new_v4(),
						proof.clone(),
					)
					.await
					.is_err()
				);
				assert!(
					acknowledge_runner(
						outside,
						&Transport(json!({"acknowledged":true})),
						Uuid::new_v4(),
						proof,
					)
					.await
					.is_ok()
				);
			},
		))
		.await;
	}
}
