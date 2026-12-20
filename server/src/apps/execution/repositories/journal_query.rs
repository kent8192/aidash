//! Run-owned state for the isolated Journal Query kernel.
use crate::{authorization::access::Access, database::native::Transaction, store::Store};
use aidash_application::{
	Error, Result,
	ports::capabilities::{
		journal_query::{JournalSessions, Session},
		runner::RunnerTransport,
	},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::core_records::{self, Record};

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
const DISCARD_PENDING: &str = "discard_pending";
const DISCARDED: &str = "discarded";

fn record_id(run: Uuid) -> Uuid {
	let digest = Sha256::digest([b"aidash.journal.session/1:".as_slice(), run.as_bytes()].concat());
	let mut bytes = [0; 16];
	bytes.copy_from_slice(&digest[..16]);
	Uuid::from_bytes(bytes)
}

async fn acknowledge_runner(
	transport: &dyn RunnerTransport,
	operation: &str,
	proof: Value,
) -> Result<()> {
	let reply = transport
		.request(
			"POST",
			&format!("/v1/operations/{operation}/ack"),
			Some(&proof),
		)
		.await?;
	if reply["acknowledged"] != true {
		return Err(Error::Conflict("JOURNAL_RECEIPT_UNCONFIRMED".into()));
	}
	Ok(())
}

async fn lock_active(access: &mut Access, run: Uuid) -> Result<()> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, LockType, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	};
	let phase: Option<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("phase"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.and_where(Expr::col("control").eq("ACTIVE"))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	if phase.is_none_or(|phase| matches!(phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED")) {
		return Err(Error::Conflict("RUN_NOT_ACTIVE".into()));
	}
	Ok(())
}

async fn authorized(store: &Store, run: &aidash_domain::Run) -> Result<Access> {
	crate::apps::identity::services::execution::access_for_run(store, &run.metadata(), true)
		.await?
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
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
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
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
	Error::Conflict("JOURNAL_OPERATION_CHANGED".into())
}

async fn receipt_ready(tx: &mut Transaction, record: &Record) -> Result<bool> {
	if record.data["receipt_pending"] != true || record.data["pending"] == true {
		return Ok(false);
	}
	let run: Uuid = serde_json::from_value(record.data["run"].clone())?;
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let key = record.data["key"].as_str().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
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

async fn send_receipt(transport: &dyn RunnerTransport, record: &Record) -> Result<()> {
	let operation = record.data["operation_id"]
		.as_str()
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	let digest = record.data["digest"].as_str().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	acknowledge_runner(transport, operation, json!({"digest":digest})).await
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
	async fn load(&mut self, run: Uuid) -> Result<Option<Session>> {
		if run != self.run {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let Some(id) = self.record.data["session_id"].as_str() else {
			return Ok(None);
		};
		Ok(Some(Session {
			id: Uuid::parse_str(id).map_err(|_| {
				Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified)
			})?,
			fingerprint: self.record.data["fingerprint"]
				.as_str()
				.ok_or(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				))?
				.into(),
		}))
	}
	async fn stop(&mut self, session: Uuid) -> Result<bool> {
		match self.record.state.as_str() {
			DISCARD_PENDING => {
				finish_discard(self.transport, &mut self.record).await?;
				return Ok(true);
			}
			DISCARDED => return Ok(true),
			_ => {}
		}
		stop_session(
			self.transport,
			&self.record,
			session,
			self.record.data["receipt_pending"] == true,
		)
		.await
	}
	async fn save(&mut self, run: Uuid, session: &Session) -> Result<()> {
		if run != self.run {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		self.record.data["session_id"] = json!(session.id);
		self.record.data["fingerprint"] = json!(session.fingerprint);
		self.record.data["runner_instance"] = Value::Null;
		self.record.data["key"] = Value::Null;
		self.record.data["digest"] = Value::Null;
		self.record.data["operation_id"] = Value::Null;
		self.record.data["file_id"] = Value::Null;
		self.record.data["pending"] = json!(false);
		self.record.data["receipt_pending"] = json!(false);
		self.record.data["fresh"] = json!(true);
		self.record.data["discarded_call_result"] = Value::Null;
		self.record.state = "ready".into();
		Ok(())
	}
}

async fn stop_session(
	transport: &dyn RunnerTransport,
	record: &Record,
	session: Uuid,
	acknowledge: bool,
) -> Result<bool> {
	let mut cancelled = None;
	if record.data["pending"] == true {
		let operation = record.data["operation_id"]
			.as_str()
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		let digest = record.data["digest"].as_str().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		let instance = record.data["runner_instance"]
			.as_str()
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		let observed = transport
			.request(
				"POST",
				&format!("/v1/operations/{operation}/cancel"),
				Some(&json!({"digest":digest,"instance":instance})),
			)
			.await?;
		if observed["termination_confirmed"] != true && observed["writer_frozen"] != true {
			return Ok(false);
		}
		cancelled = Some(observed);
	}
	let expected = record.data["runner_instance"]
		.as_str()
		.map(|instance| json!({"instance":instance}));
	let stopped = transport
		.request(
			"POST",
			&format!("/v1/sessions/{session}/stop"),
			expected.as_ref(),
		)
		.await?;
	if stopped["termination_confirmed"] != true {
		return Ok(false);
	}
	if cancelled.is_some() || acknowledge {
		let operation = record.data["operation_id"]
			.as_str()
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		let digest = record.data["digest"].as_str().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		let mut proof = json!({"digest":digest});
		if let Some(output_digest) = cancelled
			.as_ref()
			.and_then(|observed| observed["output_digest"].as_str())
		{
			proof["output_digest"] = json!(output_digest);
		}
		acknowledge_runner(transport, operation, proof).await?;
	}
	Ok(true)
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
		.ok_or_else(|| Error::Invalid("JOURNAL_OUTPUT_LIMIT".into()))
}

fn call_error(code: &str, message: &str) -> Value {
	json!({"error":aidash_domain::capabilities::errors::CapabilityError {
		code: code.into(),
		message: message.into(),
		retryable: false,
		details: None,
	}})
}

pub(crate) async fn execute(
	store: &Store,
	run: &aidash_domain::Run,
	tenancy: &TenancyScope,
	code: &str,
	target_run: Option<Uuid>,
	range: Option<(u64, u64)>,
	key: &str,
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
		return Err(Error::Invalid("JOURNAL_QUERY_UNAVAILABLE".into()));
	}
	let text_limit = text_limit(profile.output_bytes)?;
	let runner_profile = profile.runner.as_ref().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let transport = crate::bootstrap::operation_runner(store)?;
	let health = verified_health(
		&transport,
		&crate::bootstrap::runner_health_profile(store)?,
		true,
	)
	.await?;
	let snapshot =
		JournalSource::snapshot(store, tenancy, run.id, target_run.unwrap_or(run.id), range)
			.await?;
	let export = aidash_domain::context::journal_export::to_jsonl(&snapshot.lines).into_bytes();
	if export.len() as u64 >= profile.working_bytes {
		return Err(Error::Invalid("JOURNAL_EXPORT_LIMIT".into()));
	}
	let mut access = authorized(store, run).await?;
	lock_active(&mut access, run.id).await?;
	let authority = Authority {
		run: run.id,
		credential: access.identity.credential_id,
		subjects: access.subjects.clone(),
		policy_revision: access.snapshot.revision,
		image: runner_profile.image.clone(),
		runner_instance: health["instance"]
			.as_str()
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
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
	let expected = open_record(&mut access, run.id).await?;
	let ready = receipt_ready(access.tx.native_mut(), &expected).await?;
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
			return Ok(call_error(
				"JOURNAL_TERMINATION_UNCONFIRMED",
				"The previous Journal Query kernel is still being stopped. Use another approach for now.",
			));
		}
	}
	if scope.record.data["key"] != key
		&& scope.record.data["pending"] != true
		&& scope.record.data["fresh"] != true
		&& scope.record.state == "ready"
		&& let Some(session) = scope.record.data["session_id"].as_str()
		&& !scope.record.data["operation_id"].is_null()
	{
		let live = transport
			.request("GET", &format!("/v1/sessions/{session}"), None)
			.await?;
		if live["live"] != true {
			scope.record.data["fingerprint"] = json!("interpreter_lost_or_idle");
		}
	}
	let opened = journal_query::open_session(&mut scope, &authority).await?;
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
		return Err(Error::Conflict("JOURNAL_INPUT_CHANGED".into()));
	}
	if !same && scope.record.data["pending"] == true {
		return Err(Error::Conflict("JOURNAL_SESSION_BUSY".into()));
	}
	let acknowledge_previous = !same && scope.record.data["receipt_pending"] == true;
	if acknowledge_previous {
		if !ready {
			return Err(Error::Conflict("JOURNAL_RECEIPT_PENDING".into()));
		}
		send_receipt(&transport, &expected).await?;
		scope.record.data["receipt_pending"] = json!(false);
	}
	let mut access = authorized(store, run).await?;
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
		return Ok(
			json!({"session_reset":true,"session_id":session,"error":{"code":"SESSION_RESET"}}),
		);
	}
	if !same {
		let epoch = scope.record.data["epoch"]
			.as_i64()
			.unwrap_or(0)
			.checked_add(1)
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		scope.record.data["key"] = json!(key);
		scope.record.data["digest"] = json!(digest);
		scope.record.data["operation_id"] = json!(Uuid::new_v4());
		scope.record.data["runner_instance"] = health["instance"].clone();
		scope.record.data["file_id"] = json!(Uuid::new_v4());
		scope.record.data["epoch"] = json!(epoch);
		scope.record.data["pending"] = json!(true);
		core_records::update(&mut access, &mut scope.record).await?;
	}
	let operation: Uuid = serde_json::from_value(scope.record.data["operation_id"].clone())?;
	let file: Uuid = serde_json::from_value(scope.record.data["file_id"].clone())?;
	let epoch = scope.record.data["epoch"].as_i64().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let admitted = scope.record;
	access.finish(Ok(())).await?;
	let cell = Cell {
		operation,
		area: run.id,
		session,
		runner_instance: health["instance"].as_str().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?,
		file,
		epoch,
		key_digest: &digest,
		tenant: &tenant,
		code,
		seconds: profile.operation_seconds,
		export: &export,
	};
	let mut observed = runner::submit(&transport, &cell).await?;
	let deadline = tokio::time::Instant::now()
		+ std::time::Duration::from_secs(profile.maximum_seconds.saturating_add(90));
	while matches!(
		observed["status"].as_str(),
		Some("accepted" | "starting" | "running" | "finishing" | "cancelling")
	) {
		if tokio::time::Instant::now() >= deadline {
			let output = call_error(
				"JOURNAL_OPERATION_PENDING",
				"The Runner did not settle the Journal Query before the wait expired. No cell output is available. The kernel is being stopped.",
			);
			discard_operation(store, run.id, &admitted, Some(&output)).await?;
			return Ok(output);
		}
		tokio::time::sleep(std::time::Duration::from_millis(250)).await;
		observed = transport
			.request("GET", &format!("/v1/operations/{operation}"), None)
			.await?;
	}
	let output = match runner::output(&observed, text_limit) {
		Ok(output) => output,
		Err(error) => {
			if matches!(
				observed["status"].as_str(),
				Some("failed" | "cancelled" | "uncertain")
			) && !reset_failed(store, run, &transport, &admitted).await?
			{
				// The kernel may still run. Fence the operation for
				// reclamation and let the Run continue with a call error.
				let output = call_error(
					"JOURNAL_TERMINATION_UNCONFIRMED",
					"The Journal Query cell did not finish and its kernel is still being stopped. No cell output is available. Use another approach for now.",
				);
				discard_operation(store, run.id, &admitted, Some(&output)).await?;
				return Ok(output);
			}
			return Err(error);
		}
	};
	// Recheck the Journal the cell actually read: the same target Run and
	// authorized range as the snapshot above. A reader that lost the target
	// meanwhile gets nothing built from it either.
	let recheck =
		JournalSource::snapshot(store, tenancy, run.id, target_run.unwrap_or(run.id), range).await;
	let withdrawn = match recheck {
		Ok(current) => (current.generation != snapshot.generation)
			.then(|| Error::Conflict("JOURNAL_GENERATION_CHANGED".into())),
		Err(error @ (Error::Forbidden(_) | Error::AccountSuspended { .. })) => Some(error),
		Err(error) => return Err(error),
	};
	if let Some(withdrawn) = withdrawn {
		if discard_operation(store, run.id, &admitted, None).await? {
			recover(store, &transport, record_id(run.id), run.id, false).await?;
		}
		return Err(withdrawn);
	}
	let mut access = authorized(store, run).await?;
	lock_active(&mut access, run.id).await?;
	let mut record = core_records::get(&mut access, admitted.id, "journal_session").await?;
	if !unchanged(&record, &admitted) || record.state != "ready" {
		return Err(changed());
	}
	record.data["pending"] = json!(false);
	record.data["fresh"] = json!(false);
	record.data["receipt_pending"] = json!(true);
	core_records::update(&mut access, &mut record).await?;
	access.finish(Ok(())).await?;
	Ok(output)
}

async fn lock_record(
	tx: &mut crate::database::native::Transaction,
	id: Uuid,
) -> Result<Option<Record>> {
	use reinhardt::query::{
		Expr, ExprTrait as _, LockType, PostgresQueryBuilder, QueryStatementBuilder as _,
	};
	crate::database::native::query_as(
		&super::sessions::select("core_records")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("kind").eq("journal_session"))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await
	.map_err(Into::into)
}

async fn discard_operation(
	store: &Store,
	run: Uuid,
	expected: &Record,
	call_result: Option<&Value>,
) -> Result<bool> {
	// The original Subject may already be suspended. Invalidate only the
	// matching pending operation, and commit before contacting the Runner.
	let id = record_id(run);
	let mut tx = store.pool.begin(&MAINTENANCE).await?;
	let Some(mut record) = lock_record(&mut tx, id).await? else {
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
	core_records::update_committed(&mut tx, &mut record).await?;
	tx.commit().await?;
	Ok(true)
}

async fn finish_discard(transport: &dyn RunnerTransport, record: &mut Record) -> Result<()> {
	let session = record.data["session_id"]
		.as_str()
		.and_then(|id| Uuid::parse_str(id).ok())
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	record.data["runner_instance"]
		.as_str()
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	if !stop_session(transport, record, session, true).await? {
		return Err(Error::Conflict("JOURNAL_TERMINATION_UNCONFIRMED".into()));
	}
	record.data["pending"] = json!(false);
	record.state = DISCARDED.into();
	Ok(())
}

/// Stop the kernel of a cell the Runner reported as failed, cancelled or
/// uncertain. Returns `false`, without changing the record, when the Runner
/// does not confirm the stop.
async fn reset_failed(
	store: &Store,
	run: &aidash_domain::Run,
	transport: &dyn RunnerTransport,
	admitted: &Record,
) -> Result<bool> {
	let mut access = authorized(store, run).await?;
	let expected = core_records::get(&mut access, admitted.id, "journal_session").await?;
	if !unchanged(&expected, admitted) {
		return Err(changed());
	}
	access.finish(Ok(())).await?;
	let session = serde_json::from_value(expected.data["session_id"].clone())?;
	if !stop_session(
		transport,
		&expected,
		session,
		expected.data["receipt_pending"] == true,
	)
	.await?
	{
		return Ok(false);
	}
	let mut access = authorized(store, run).await?;
	let mut record = core_records::get(&mut access, expected.id, "journal_session").await?;
	if !unchanged(&record, &expected) {
		return Err(changed());
	}
	record.data["pending"] = json!(false);
	record.data["receipt_pending"] = json!(false);
	record.data["fingerprint"] = json!("cell_failed");
	core_records::update(&mut access, &mut record).await?;
	access.finish(Ok(())).await?;
	Ok(true)
}

pub(crate) async fn acknowledge(store: &Store, run: &aidash_domain::Run) -> Result<()> {
	let mut access = authorized(store, run).await?;
	let expected = core_records::get(&mut access, record_id(run.id), "journal_session").await?;
	if expected.data["run"] != json!(run.id) {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let ready = receipt_ready(access.tx.native_mut(), &expected).await?;
	access.finish(Ok(())).await?;
	if !ready {
		return Ok(());
	}
	send_receipt(&crate::bootstrap::operation_runner(store)?, &expected).await?;
	let mut access = authorized(store, run).await?;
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
pub(crate) async fn reap(store: &Store, cursor: &mut Uuid) -> Result<()> {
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
	.fetch_all(store.pool.in_scope(&MAINTENANCE))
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
			.scalar_optional(store.pool.in_scope(&MAINTENANCE))
			.await?;
			let terminal = is_terminal(phase.as_deref());
			if terminal
				|| snapshot.state == DISCARD_PENDING
				|| snapshot.data["receipt_pending"] == true
			{
				recover(store, &transport, snapshot.id, run, terminal).await?;
			}
			Ok(())
		}
		.await;
		if let Err(error) = result {
			tracing::warn!(%error, record = %snapshot.id, "Journal kernel cleanup pending");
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
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, LockType, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	};
	if terminal {
		let phase: Option<String> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("phase"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.lock(LockType::Update)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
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
	transport: &dyn RunnerTransport,
	id: Uuid,
	run: Uuid,
	terminal: bool,
) -> Result<()> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut tx = store.pool.begin(&MAINTENANCE).await?;
	let expected = cleanup_record(&mut tx, id, run, terminal).await?;
	tx.commit().await?;
	let Some(expected) = expected else {
		return Ok(());
	};
	let mut result = expected.clone();
	if expected.state == DISCARD_PENDING {
		finish_discard(transport, &mut result).await?;
	} else if !terminal {
		send_receipt(transport, &expected).await?;
		result.data["receipt_pending"] = json!(false);
	} else if expected.state != DISCARDED {
		if let Some(session) = expected.data["session_id"].as_str() {
			let session = Uuid::parse_str(session).map_err(|_| {
				Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified)
			})?;
			if !stop_session(
				transport,
				&expected,
				session,
				expected.data["operation_id"].is_string(),
			)
			.await?
			{
				return Err(Error::Conflict("JOURNAL_TERMINATION_UNCONFIRMED".into()));
			}
		} else if expected.data["operation_id"].is_string() || expected.data["pending"] == true {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
	}

	let mut tx = store.pool.begin(&MAINTENANCE).await?;
	let Some(current) = cleanup_record(&mut tx, id, run, terminal).await? else {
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
		.execute(&mut *tx)
		.await?;
	} else {
		core_records::update_committed(&mut tx, &mut result).await?;
	}
	tx.commit().await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	struct Transport(Value);
	#[async_trait]
	impl RunnerTransport for Transport {
		async fn request(&self, _: &str, _: &str, _: Option<&Value>) -> Result<Value> {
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
			(Err(Error::Invalid(code)), None) => assert_eq!(code, "JOURNAL_OUTPUT_LIMIT"),
			(other, _) => panic!("unexpected {other:?} for {output_bytes}"),
		}
	}

	#[tokio::test]
	async fn absent_runner_operation_is_not_an_acknowledgement() {
		let proof = json!({"digest":"intent"});
		assert!(
			acknowledge_runner(&Transport(json!({"status":"absent"})), "op", proof.clone())
				.await
				.is_err()
		);
		assert!(
			acknowledge_runner(&Transport(json!({"acknowledged":true})), "op", proof)
				.await
				.is_ok()
		);
	}
}
