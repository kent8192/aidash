//! Typed query, gateway, advisory-lock and core-table DML entry points for
//! `database::lock_order` (ADR 0256). Every call flows through
//! `poison::Remembering` so rank/mode checks and savepoint marks survive
//! `lend()/restore()` and erased `dyn TransactionExecutor` boundaries.
use super::{
	FreshInsert, LockKey, LockMode, LockResource, NonBlocking, Reply, Request, RequestEntry,
	run_scoped,
};
use crate::database::{Record, gateway_locks, native};
use crate::{Error, Result};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, DeleteStatement, Expr, ExprTrait, InsertStatement, IntoIden, LockBehavior, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, SelectStatement, SimpleExpr,
	UpdateStatement,
};
use uuid::Uuid;

pub(crate) enum GatewayLock {
	Policy(String),
	Credential {
		id: Uuid,
		subject: String,
		parent: bool,
	},
	Registration {
		node: String,
		source: String,
	},
	Mapping(Uuid),
	CredentialMapping(Uuid),
	PeerMapping {
		node: String,
		source: String,
		subject: String,
	},
	CatalogApproval {
		node: String,
		entry: String,
		version: String,
	},
	Definition {
		id: String,
		version: String,
	},
	Definitions(std::collections::BTreeSet<(String, String)>),
	RemoteAdmission {
		run: Uuid,
		source: String,
		task: Uuid,
	},
	ThreadOwner {
		thread: Uuid,
		subject: String,
	},
	DriveVersion {
		drive: Uuid,
		version: i64,
	},
	DriveEntry {
		drive: Uuid,
		version: i64,
		id: Uuid,
		digest: String,
	},
	RetiredForeignDefinition {
		home: String,
		task: Uuid,
		grant: Uuid,
		run: Uuid,
		agent: String,
		version: String,
		intent: serde_json::Value,
		credential: Uuid,
		statuses: Vec<String>,
	},
	Bank(Uuid),
	Participant(Uuid),
	RunBinding(Uuid),
	JournalProof(Uuid),
	RemoteGrant(Uuid),
	Message {
		id: Uuid,
		thread: Uuid,
	},
	HumanResponse {
		id: Uuid,
		thread: Uuid,
	},
	OauthConnection(Uuid),
	ExternalInvocation(String),
	SourceThread(Uuid),
	Requester(Uuid),
	JournalRange {
		run: Uuid,
		from: i64,
		through: i64,
	},
	InvocationStatuses {
		run: Uuid,
		limit: i64,
	},
	NodeName {
		tenant: String,
		node: String,
	},
}

/// A gateway lock and whether its caller may have found the row late.
pub(crate) struct GatewayRequest {
	lock: GatewayLock,
	late: bool,
}

impl From<GatewayLock> for GatewayRequest {
	fn from(lock: GatewayLock) -> Self {
		Self { lock, late: false }
	}
}

impl GatewayLock {
	/// See [`super::late`]: refuse instead of waiting when the row precedes a
	/// lock this transaction holds.
	pub(crate) fn late(self) -> GatewayRequest {
		GatewayRequest {
			lock: self,
			late: true,
		}
	}

	fn entries(&self) -> Vec<RequestEntry> {
		use LockResource::*;
		let entry = |resource, key, mode| RequestEntry {
			resource,
			key,
			mode,
		};
		match self {
			Self::Policy(tenant) => vec![entry(
				AuthorizationBundles,
				LockKey::Text(tenant.clone()),
				LockMode::Share,
			)],
			Self::NodeName { node, .. } => vec![entry(
				NodeNames,
				LockKey::Text(node.clone()),
				LockMode::KeyShare,
			)],
			Self::Credential { id, .. } => vec![entry(
				AuthorizationCredentials,
				LockKey::Uuid(*id),
				LockMode::Share,
			)],
			Self::Registration { node, source } => vec![entry(
				NodeRegistrations,
				LockKey::Text(format!("{node}:{source}")),
				LockMode::Share,
			)],
			Self::Mapping(id) => vec![entry(
				DashboardMappings,
				LockKey::Uuid(*id),
				LockMode::Share,
			)],
			Self::CredentialMapping(credential) => vec![entry(
				DashboardMappings,
				LockKey::Uuid(*credential),
				LockMode::Share,
			)],
			Self::PeerMapping {
				node,
				source,
				subject,
			} => vec![entry(
				AuthorizationPeerMappings,
				LockKey::Text(format!("{node}:{source}:{subject}")),
				LockMode::Share,
			)],
			Self::CatalogApproval {
				node,
				entry: item,
				version,
			} => vec![entry(
				AuthorizationCatalog,
				LockKey::Text(format!("{node}:{item}@{version}")),
				LockMode::Share,
			)],
			Self::Definition { id, version } => vec![entry(
				Registry,
				LockKey::Text(format!("{id}@{version}")),
				LockMode::Share,
			)],
			Self::Definitions(keys) => {
				let mut entries: Vec<_> = keys
					.iter()
					.map(|(id, version)| {
						entry(
							Registry,
							LockKey::Text(format!("{id}@{version}")),
							LockMode::Share,
						)
					})
					.collect();
				entries.sort_unstable_by(|a, b| a.key.cmp(&b.key));
				entries
			}
			Self::RemoteAdmission { run, .. } => vec![entry(
				AuthorizationRemoteAdmissions,
				LockKey::Uuid(*run),
				LockMode::Share,
			)],
			Self::ThreadOwner { thread, .. } => vec![entry(
				AuthorizationThreads,
				LockKey::Uuid(*thread),
				LockMode::Share,
			)],
			Self::DriveVersion { drive, version } => vec![entry(
				DriveVersions,
				LockKey::Range(*drive, *version, *version),
				LockMode::KeyShare,
			)],
			Self::DriveEntry { id, .. } => {
				vec![entry(DriveEntries, LockKey::Uuid(*id), LockMode::Share)]
			}
			Self::RetiredForeignDefinition {
				agent,
				version,
				run,
				..
			} => vec![
				entry(
					AuthorizationCatalog,
					LockKey::Text(format!("{agent}@{version}")),
					LockMode::Share,
				),
				entry(
					Registry,
					LockKey::Text(format!("{agent}@{version}")),
					LockMode::Share,
				),
				entry(GenerationRequests, LockKey::Uuid(*run), LockMode::Share),
			],
			Self::Bank(id) => vec![entry(MemoryBanks, LockKey::Uuid(*id), LockMode::Share)],
			Self::Participant(id) => vec![entry(
				MemoryParticipants,
				LockKey::Uuid(*id),
				LockMode::Share,
			)],
			Self::RunBinding(id) => vec![entry(
				MemoryRunBindings,
				LockKey::Uuid(*id),
				LockMode::Share,
			)],
			Self::JournalProof(id) => vec![entry(
				MemoryJournalProofs,
				LockKey::Uuid(*id),
				LockMode::Share,
			)],
			Self::RemoteGrant(id) => vec![entry(
				AuthorizationRemoteGrants,
				LockKey::Uuid(*id),
				LockMode::Share,
			)],
			Self::Message { id, .. } => vec![entry(Messages, LockKey::Uuid(*id), LockMode::Share)],
			Self::HumanResponse { id, .. } => {
				vec![entry(HumanRequests, LockKey::Uuid(*id), LockMode::Share)]
			}
			Self::OauthConnection(id) => {
				vec![entry(OauthConnections, LockKey::Uuid(*id), LockMode::Share)]
			}
			Self::ExternalInvocation(key) => {
				vec![entry(
					Invocations,
					LockKey::Text(key.clone()),
					LockMode::Share,
				)]
			}
			Self::SourceThread(id) => vec![entry(Threads, LockKey::Uuid(*id), LockMode::Share)],
			Self::Requester(id) => vec![
				entry(Threads, LockKey::Uuid(*id), LockMode::Share),
				entry(AuthorizationThreads, LockKey::Uuid(*id), LockMode::Share),
			],
			Self::JournalRange { run, from, through } => vec![entry(
				RunContextEvents,
				LockKey::Range(*run, *from, *through),
				LockMode::Share,
			)],
			Self::InvocationStatuses { run, .. } => {
				vec![entry(Invocations, LockKey::Uuid(*run), LockMode::Share)]
			}
		}
	}

	/// Match a recorded SQL statement against the same function name used
	/// to build the production request.
	#[cfg(test)]
	pub(crate) fn appears_in(&self, statement: &str) -> bool {
		let (call, _) = self.sql_call();
		let (name, _) = call.split_once('(').expect("gateway function call");
		statement.contains(name)
	}

	fn sql_call(&self) -> (&'static str, Vec<SimpleExpr>) {
		match self {
			Self::Policy(_) => ("public.aidash_lock_policy()", vec![]),
			Self::Credential {
				id,
				subject,
				parent,
			} => (
				"public.aidash_lock_credential(?, ?, ?)",
				vec![
					Expr::value(*id).into(),
					Expr::value(subject.as_str()).into(),
					Expr::value(*parent).into(),
				],
			),
			Self::Registration { node, source } => (
				"public.aidash_lock_registration(?, ?)",
				vec![
					Expr::value(node.as_str()).into(),
					Expr::value(source.as_str()).into(),
				],
			),
			Self::Mapping(id) => (
				"public.aidash_lock_mapping(?)",
				vec![Expr::value(*id).into()],
			),
			Self::CredentialMapping(credential) => (
				"public.aidash_lock_credential_mapping(?)",
				vec![Expr::value(*credential).into()],
			),
			Self::PeerMapping {
				node,
				source,
				subject,
			} => (
				"public.aidash_lock_peer_mapping(?, ?, ?)",
				vec![
					Expr::value(node.as_str()).into(),
					Expr::value(source.as_str()).into(),
					Expr::value(subject.as_str()).into(),
				],
			),
			Self::CatalogApproval {
				node,
				entry,
				version,
			} => (
				"public.aidash_lock_catalog_approval(?, ?, ?)",
				vec![
					Expr::value(node.as_str()).into(),
					Expr::value(entry.as_str()).into(),
					Expr::value(version.as_str()).into(),
				],
			),
			Self::Definition { id, version } => (
				"public.aidash_lock_definition(?, ?)",
				vec![
					Expr::value(id.as_str()).into(),
					Expr::value(version.as_str()).into(),
				],
			),
			Self::Definitions(keys) => (
				"public.aidash_lock_definitions(?)",
				vec![Expr::value(serde_json::json!(keys)).into()],
			),
			Self::RemoteAdmission { run, source, task } => (
				"public.aidash_lock_remote_admission(?, ?, ?)",
				vec![
					Expr::value(*run).into(),
					Expr::value(source.as_str()).into(),
					Expr::value(*task).into(),
				],
			),
			Self::ThreadOwner { thread, subject } => (
				"public.aidash_lock_thread_owner(?, ?)",
				vec![
					Expr::value(*thread).into(),
					Expr::value(subject.as_str()).into(),
				],
			),
			Self::DriveVersion { drive, version } => (
				"public.aidash_lock_drive_version(?, ?)",
				vec![Expr::value(*drive).into(), Expr::value(*version).into()],
			),
			Self::DriveEntry {
				drive,
				version,
				id,
				digest,
			} => (
				"public.aidash_lock_drive_entry(?, ?, ?, ?)",
				vec![
					Expr::value(*drive).into(),
					Expr::value(*version).into(),
					Expr::value(*id).into(),
					Expr::value(digest.as_str()).into(),
				],
			),
			Self::RetiredForeignDefinition {
				home,
				task,
				grant,
				run,
				agent,
				version,
				intent,
				credential,
				statuses,
			} => (
				"public.aidash_lock_retired_foreign_definition(?, ?, ?, ?, ?, ?, ?, ?, ?)",
				vec![
					Expr::value(home.as_str()).into(),
					Expr::value(*task).into(),
					Expr::value(*grant).into(),
					Expr::value(*run).into(),
					Expr::value(agent.as_str()).into(),
					Expr::value(version.as_str()).into(),
					Expr::value(intent.clone()).into(),
					Expr::value(*credential).into(),
					crate::database::text_array(statuses.iter().map(String::as_str)),
				],
			),
			Self::Bank(id) => ("public.aidash_lock_bank(?)", vec![Expr::value(*id).into()]),
			Self::Participant(id) => (
				"public.aidash_lock_participant(?)",
				vec![Expr::value(*id).into()],
			),
			Self::RunBinding(id) => (
				"public.aidash_lock_run_binding(?)",
				vec![Expr::value(*id).into()],
			),
			Self::JournalProof(id) => (
				"public.aidash_lock_journal_proof(?)",
				vec![Expr::value(*id).into()],
			),
			Self::RemoteGrant(id) => (
				"public.aidash_lock_remote_grant(?)",
				vec![Expr::value(*id).into()],
			),
			Self::Message { id, thread } => (
				"public.aidash_lock_message(?, ?)",
				vec![Expr::value(*id).into(), Expr::value(*thread).into()],
			),
			Self::HumanResponse { id, thread } => (
				"public.aidash_lock_human_response(?, ?)",
				vec![Expr::value(*id).into(), Expr::value(*thread).into()],
			),
			Self::OauthConnection(id) => (
				"public.aidash_lock_oauth_connection(?)",
				vec![Expr::value(*id).into()],
			),
			Self::ExternalInvocation(key) => (
				"public.aidash_lock_external_invocation(?)",
				vec![Expr::value(key.as_str()).into()],
			),
			Self::SourceThread(id) => (
				"public.aidash_lock_source_thread(?)",
				vec![Expr::value(*id).into()],
			),
			Self::Requester(id) => (
				"public.aidash_lock_requester(?)",
				vec![Expr::value(*id).into()],
			),
			Self::JournalRange { run, from, through } => (
				"public.aidash_lock_journal_range(?, ?, ?)",
				vec![
					Expr::value(*run).into(),
					Expr::value(*from).into(),
					Expr::value(*through).into(),
				],
			),
			Self::InvocationStatuses { run, limit } => (
				"public.aidash_lock_invocation_statuses(?, ?)",
				vec![Expr::value(*run).into(), Expr::value(*limit).into()],
			),
			Self::NodeName { tenant, node } => (
				"public.aidash_lock_node_name(?, ?)",
				vec![
					Expr::value(tenant.as_str()).into(),
					Expr::value(node.as_str()).into(),
				],
			),
		}
	}
}

fn make_request(
	entries: Vec<RequestEntry>,
	blocking: bool,
	record_column: Option<(LockResource, LockMode, &'static str)>,
	record_true_only: bool,
	record_if_affected: bool,
) -> (Request, Reply) {
	make_request_fresh(
		entries,
		blocking,
		record_column,
		record_true_only,
		record_if_affected,
		None,
	)
}

fn make_request_fresh(
	entries: Vec<RequestEntry>,
	blocking: bool,
	record_column: Option<(LockResource, LockMode, &'static str)>,
	record_true_only: bool,
	record_if_affected: bool,
	fresh_insert: Option<FreshInsert>,
) -> (Request, Reply) {
	let reply = Reply::default();
	let request = Request {
		entries,
		blocking,
		proof_column: None,
		returned_keys: record_column
			.map(|(resource, mode, column)| super::ReturnedKeys::Uuids(resource, mode, column)),
		record_true_only,
		record_if_affected,
		fresh_insert,
		reply: reply.clone(),
	};
	(request, reply)
}

fn apply_lock(
	query: &mut SelectStatement,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	lock_tables: Option<&[&str]>,
) {
	query.lock(mode.sql());
	if let Some(tables) = lock_tables {
		query.lock_tables(tables.iter().copied().map(Alias::new));
	}
	if let Some(wait) = behavior {
		query.lock_behavior(match wait {
			NonBlocking::Nowait => LockBehavior::Nowait,
			NonBlocking::SkipLocked => LockBehavior::SkipLocked,
		});
	}
}

fn entry_vec(resource: LockResource, keys: Vec<LockKey>, mode: LockMode) -> Vec<RequestEntry> {
	keys.into_iter()
		.map(|key| RequestEntry {
			resource,
			key,
			mode,
		})
		.collect()
}

/// Run a boolean `public.aidash_lock_*` gateway check inside the rank tracker
/// with a blocking row lock.
pub(crate) async fn gateway_found(
	tx: &mut dyn TransactionExecutor,
	lock: GatewayLock,
) -> Result<bool> {
	found(tx, lock, true).await
}

/// Run a boolean `public.aidash_lock_*` gateway check inside the rank tracker,
/// for a row its caller may have found late. The SQL gateway functions in
/// 0285_gateway_row_locks.sql take blocking row locks.
pub(crate) async fn gateway_found_late(
	tx: &mut dyn TransactionExecutor,
	lock: GatewayLock,
) -> Result<bool> {
	let entries = lock.entries().into_iter();
	let behavior = super::late_entries(
		tx,
		entries.map(|entry| (entry.resource, entry.key)).collect(),
	)
	.await?;
	found_as(tx, lock, behavior).await
}

fn late_behavior(tx: &mut native::Transaction, entries: &[RequestEntry]) -> Option<NonBlocking> {
	tx.lock_tracker()
		.history
		.late(entries.iter().map(|entry| (entry.resource, &entry.key)))
}

/// The gateway functions take no `NOWAIT`. One millisecond is far below
/// `deadlock_timeout`, so a refused call cannot take part in a wait cycle, and
/// PostgreSQL reports it as `55P03` like `NOWAIT` does. A refusal rolls back,
/// which also restores the setting.
async fn found_as(
	tx: &mut dyn TransactionExecutor,
	lock: GatewayLock,
	behavior: Option<NonBlocking>,
) -> Result<bool> {
	found(tx, lock, behavior.is_none()).await
}

/// `held`, a call of a gateway function, with waiting refused only while it
/// runs. One statement does what [`refuse_waits`], the call and
/// [`restore_waits`] do in four: a worker step takes over 150 of these locks.
/// PostgreSQL finishes a subquery with an `OFFSET` before the one around it,
/// and a `CASE` evaluates its condition first, so the order is fixed.
fn without_waiting(held: SimpleExpr) -> SelectStatement {
	let setting = |value: SimpleExpr| {
		SimpleExpr::FunctionCall(
			"set_config".into_iden(),
			vec![
				Expr::value("lock_timeout").into(),
				value,
				Expr::value(true).into(),
			],
		)
	};
	let before = Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(
				"current_setting".into_iden(),
				vec![Expr::value("lock_timeout").into()],
			),
			Alias::new("previous"),
		)
		.offset(0)
		.to_owned();
	let locked = Query::select()
		.column(Alias::new("previous"))
		.expr_as(
			Expr::case()
				.when(setting(Expr::value("1ms").into()).is_not_null(), held)
				.else_result(Expr::value(false)),
			Alias::new("locked_ok"),
		)
		.from_subquery(before, Alias::new("before"))
		.offset(0)
		.to_owned();
	Query::select()
		.column(Alias::new("locked_ok"))
		.expr_as(
			setting(Expr::col(Alias::new("previous")).into()),
			Alias::new("restored"),
		)
		.from_subquery(locked, Alias::new("held"))
		.to_owned()
}

async fn refuse_waits(tx: &mut dyn TransactionExecutor) -> Result<String> {
	use crate::database::authority_change::{current_setting, set_local};
	let previous = current_setting(tx, "lock_timeout").await?;
	set_local(tx, "lock_timeout", "1ms".into()).await?;
	Ok(previous)
}

async fn restore_waits(tx: &mut dyn TransactionExecutor, previous: String) -> Result<()> {
	crate::database::authority_change::set_local(tx, "lock_timeout", previous).await
}

async fn found(
	tx: &mut dyn TransactionExecutor,
	lock: GatewayLock,
	blocking: bool,
) -> Result<bool> {
	let (function, args) = lock.sql_call();
	let held = SimpleExpr::CustomWithExpr(function.into(), args);
	let sql = if blocking {
		Query::select()
			.expr_as(held, Alias::new("locked_ok"))
			.to_owned()
	} else {
		without_waiting(held)
	}
	.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(lock.entries(), blocking, None, true, false);
	super::require_tracker(tx).await?;
	let result = super::REQUEST
		.scope(
			std::cell::RefCell::new(Some(request)),
			tx.fetch_one(&sql, vec![]),
		)
		.await;
	let receipt = std::sync::Arc::into_inner(reply).and_then(|cell| cell.into_inner());
	if matches!(receipt, Some(Err(_))) {
		return Err(Error::LockOrderViolation);
	}
	let row = result?;
	receipt.ok_or(Error::LockOrderViolation)??;
	row.get::<bool>("locked_ok")
		.map_err(|error| Error::Framework(error.into()))
}

/// Attach a row lock directly in Deployment scope, or invoke the corresponding
/// Tenant-scoped `public.aidash_lock_*` gateway function, recording the exact
/// target resources and modes with `Remembering`.
pub(crate) async fn gateway_select(
	tx: &mut native::Transaction,
	mut query: SelectStatement,
	lock: impl Into<GatewayRequest>,
) -> Result<Vec<native::Row>> {
	let GatewayRequest { lock, late } = lock.into();
	let entries = lock.entries();
	let behavior = if late {
		late_behavior(tx, &entries)
	} else {
		None
	};
	if gateway_locks::deployment(tx) {
		let mode = entries.first().map_or(LockMode::Share, |entry| entry.mode);
		apply_lock(&mut query, mode, behavior, None);
		let sql = query.to_string(PostgresQueryBuilder);
		let (request, reply) = make_request(entries, behavior.is_none(), None, false, false);
		let (rows, receipt) =
			run_scoped_native(request, reply, native::query(&sql).fetch_all(&mut **tx)).await?;
		receipt.ok_or(Error::LockOrderViolation)?;
		return Ok(rows);
	}
	if !found_as(tx.as_mut(), lock, behavior).await? {
		return Ok(Vec::new());
	}
	let sql = query.to_string(PostgresQueryBuilder);
	native::query(&sql).fetch_all(&mut **tx).await
}

pub(crate) async fn gateway_select_optional(
	tx: &mut native::Transaction,
	query: SelectStatement,
	lock: impl Into<GatewayRequest>,
) -> Result<Option<native::Row>> {
	Ok(gateway_select(tx, query, lock).await?.into_iter().next())
}

/// Invoke a set-returning `public.aidash_lock_*` gateway function (or its
/// equivalent Deployment-scope locked `SELECT`) under the rank tracker.
pub(crate) async fn gateway_rows(
	tx: &mut native::Transaction,
	direct: SelectStatement,
	lock: impl Into<GatewayRequest>,
	scalar_column: Option<&'static str>,
) -> Result<Vec<native::Row>> {
	let GatewayRequest { lock, late } = lock.into();
	let entries = lock.entries();
	let behavior = if late {
		late_behavior(tx, &entries)
	} else {
		None
	};
	let mut previous = None;
	let sql = if gateway_locks::deployment(tx) {
		let mut query = direct;
		let mode = entries.first().map_or(LockMode::Share, |entry| entry.mode);
		apply_lock(&mut query, mode, behavior, None);
		query.to_string(PostgresQueryBuilder)
	} else {
		if behavior.is_some() {
			previous = Some(refuse_waits(tx.as_mut()).await?);
		}
		let (function, args) = lock.sql_call();
		gateway_locks::locked_rows(function, args, scalar_column)
	};
	let (mut request, reply) = make_request(entries, behavior.is_none(), None, false, false);
	if matches!(lock, GatewayLock::Definitions(_)) {
		request.returned_keys = Some(super::ReturnedKeys::Definitions);
	}
	let (rows, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_all(&mut **tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	if let Some(previous) = previous {
		restore_waits(tx.as_mut(), previous).await?;
	}
	Ok(rows)
}

async fn run_scoped_native<T, F>(
	request: Request,
	reply: Reply,
	fut: F,
) -> Result<(T, Option<super::Receipt>)>
where
	F: std::future::Future<Output = Result<T>>,
{
	let result = super::REQUEST
		.scope(std::cell::RefCell::new(Some(request)), fut)
		.await;
	let receipt = std::sync::Arc::into_inner(reply).and_then(|cell| cell.into_inner());
	if matches!(receipt, Some(Err(_))) {
		return Err(Error::LockOrderViolation);
	}
	let value = result?;
	let receipt = receipt.transpose()?;
	Ok((value, receipt))
}

/// Execute a transaction-scoped advisory lock (`pg_advisory_xact_lock*` or
/// `pg_try_advisory_xact_lock*`) tracked under its registered logical resource.
pub(crate) async fn advisory(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	expr: SimpleExpr,
	try_lock: bool,
) -> Result<bool> {
	advisory_mode(tx, resource, key, LockMode::Update, expr, try_lock).await
}

async fn advisory_mode(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	expr: SimpleExpr,
	try_lock: bool,
) -> Result<bool> {
	advisory_as(tx, resource, key, mode, expr, try_lock, !try_lock).await
}

async fn advisory_as(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	expr: SimpleExpr,
	try_lock: bool,
	blocking: bool,
) -> Result<bool> {
	let sql = Query::select()
		.expr_as(expr, Alias::new("locked_ok"))
		.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		vec![RequestEntry {
			resource,
			key,
			mode,
		}],
		blocking,
		None,
		try_lock,
		false,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) = run_scoped(request, reply, tx.fetch_one(&sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	if try_lock {
		row.get::<bool>("locked_ok")
			.map_err(|error| Error::Framework(error.into()))
	} else {
		Ok(true)
	}
}

/// Acquire a blocking transaction-scoped advisory lock tracked under `resource`.
pub async fn advisory_xact(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	use reinhardt::query::IntoIden;
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Update,
		SimpleExpr::FunctionCall("pg_advisory_xact_lock".into_iden(), args),
		false,
	)
	.await?;
	Ok(())
}

/// Acquire a blocking shared transaction-scoped advisory lock tracked under `resource`.
pub async fn advisory_xact_shared(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	use reinhardt::query::IntoIden;
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Share,
		SimpleExpr::FunctionCall("pg_advisory_xact_lock_shared".into_iden(), args),
		false,
	)
	.await?;
	Ok(())
}

/// [`advisory_xact`] for a key its caller may have found late: a request that
/// precedes a held lock is refused with `55P03` instead of waiting.
pub(crate) async fn advisory_xact_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	advisory_late(tx, resource, key, LockMode::Update, args).await
}

/// [`advisory_xact_shared`] in the manner of [`advisory_xact_late`].
pub(crate) async fn advisory_xact_shared_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	advisory_late(tx, resource, key, LockMode::Share, args).await
}

async fn advisory_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	use reinhardt::query::IntoIden;
	let function = match mode {
		LockMode::Share => "pg_advisory_xact_lock_shared",
		_ => "pg_advisory_xact_lock",
	};
	let behavior = super::late_in(tx, resource, std::slice::from_ref(&key)).await?;
	let previous = match behavior {
		Some(_) => Some(refuse_waits(tx).await?),
		None => None,
	};
	advisory_as(
		tx,
		resource,
		key,
		mode,
		SimpleExpr::FunctionCall(function.into_iden(), args),
		false,
		behavior.is_none(),
	)
	.await?;
	if let Some(previous) = previous {
		restore_waits(tx, previous).await?;
	}
	Ok(())
}

/// Try to acquire a nonblocking transaction-scoped advisory lock tracked under `resource`.
pub async fn try_advisory_xact(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<bool> {
	use reinhardt::query::IntoIden;
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Update,
		SimpleExpr::FunctionCall("pg_try_advisory_xact_lock".into_iden(), args),
		true,
	)
	.await
}

/// Try to acquire a nonblocking shared transaction-scoped advisory lock tracked under `resource`.
pub async fn try_advisory_xact_shared(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<bool> {
	use reinhardt::query::IntoIden;
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Share,
		SimpleExpr::FunctionCall("pg_try_advisory_xact_lock_shared".into_iden(), args),
		true,
	)
	.await
}

/// Execute a locked `SELECT ... FOR <mode> [NOWAIT|SKIP LOCKED]` returning all rows.
#[allow(clippy::too_many_arguments)]
pub async fn query_all(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
	lock_tables: Option<&[&str]>,
	record_column: Option<&'static str>,
) -> Result<Vec<native::Row>> {
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, lock_tables);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		record_column.map(|col| (resource, mode, col)),
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (rows, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_all(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(rows)
}

/// Execute a locked `SELECT ...` with multiple registered resource entries
/// (for joined lock queries such as `retention::sweep` discovery).
pub(crate) async fn query_all_multi(
	tx: &mut dyn TransactionExecutor,
	entries: Vec<(LockResource, LockKey, LockMode)>,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
	lock_tables: Option<&[&str]>,
) -> Result<Vec<native::Row>> {
	let blocking = behavior.is_none();
	let mode = entries
		.first()
		.map_or(LockMode::Share, |(_, _, mode)| *mode);
	apply_lock(&mut query, mode, behavior, lock_tables);
	let sql = query.to_string(PostgresQueryBuilder);
	let request_entries = entries
		.into_iter()
		.map(|(resource, key, mode)| RequestEntry {
			resource,
			key,
			mode,
		})
		.collect();
	let (request, reply) = make_request(request_entries, blocking, None, false, false);
	super::require_tracker(tx).await?;
	let (rows, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_all(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(rows)
}

/// Attach a row lock directly to a CTE subquery (which will be embedded in a
/// larger statement executed through [`query_cte_all`]).
pub(crate) fn lock_cte(cte: &mut SelectStatement, mode: LockMode) {
	apply_lock(cte, mode, None, None);
}

/// Execute a statement that already carries one or more locked CTEs built with
/// [`lock_cte`], recording every entry with `Remembering` in strict rank order.
pub(crate) async fn query_cte_all(
	tx: &mut dyn TransactionExecutor,
	entries: Vec<(LockResource, LockKey, LockMode)>,
	sql: &str,
	values: reinhardt::query::Values,
) -> Result<Vec<reinhardt::db::backends::Row>> {
	let request_entries = entries
		.into_iter()
		.map(|(resource, key, mode)| RequestEntry {
			resource,
			key,
			mode,
		})
		.collect();
	let (request, reply) = make_request(request_entries, true, None, false, false);
	super::require_tracker(tx).await?;
	let (rows, receipt) = run_scoped(
		request,
		reply,
		tx.fetch_all(sql, reinhardt::db::orm::execution::convert_values(values)),
	)
	.await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(rows)
}

/// Execute a locked `SELECT ...` returning at most one row.
pub async fn query_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
	lock_tables: Option<&[&str]>,
) -> Result<Option<native::Row>> {
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, lock_tables);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Execute a locked `SELECT ...` returning exactly one row.
pub async fn query_one(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<native::Row> {
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_one(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Execute a locked `SELECT` returning an optional scalar.
pub async fn scalar_optional<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<Option<T>>
where
	T: serde::de::DeserializeOwned + Send + 'static,
{
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (value, receipt) = run_scoped_native(
		request,
		reply,
		native::query_scalar(&sql).scalar_optional(tx),
	)
	.await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(value)
}

/// Execute a locked `SELECT` returning one scalar.
pub async fn scalar_one<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<T>
where
	T: serde::de::DeserializeOwned + Send + 'static,
{
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (value, receipt) =
		run_scoped_native(request, reply, native::query_scalar(&sql).scalar_one(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(value)
}

/// Execute a locked `SELECT` returning all scalars.
pub async fn scalar_all<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<Vec<T>>
where
	T: serde::de::DeserializeOwned + Send + 'static,
{
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (values, receipt) =
		run_scoped_native(request, reply, native::query_scalar(&sql).scalar_all(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(values)
}

/// Execute a locked `SELECT` returning UUIDs from `column` and recording every
/// locked row in `Tracker::history.held`.
pub(crate) async fn locked_ids(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	column: &'static str,
) -> Result<Vec<Uuid>> {
	let rows = query_all(
		tx,
		resource,
		keys,
		mode,
		behavior,
		query,
		None,
		Some(column),
	)
	.await?;
	rows.into_iter()
		.map(|row| row.try_get::<Uuid>(column))
		.collect()
}

/// Execute `public.aidash_lock_event_keys(tenant, node, thread)` as a
/// late non-blocking (`FOR KEY SHARE NOWAIT`) guard over `tenants`,
/// `node_names`, and `threads`.
pub(crate) async fn lock_event_keys(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: Option<&str>,
	thread: Option<Uuid>,
) -> Result<()> {
	let mut entries = vec![RequestEntry {
		resource: LockResource::Tenants,
		key: LockKey::Text(tenant.to_owned()),
		mode: LockMode::KeyShare,
	}];
	if let Some(node) = node {
		entries.push(RequestEntry {
			resource: LockResource::NodeNames,
			key: LockKey::Text(node.to_owned()),
			mode: LockMode::KeyShare,
		});
	}
	if let Some(thread) = thread {
		entries.push(RequestEntry {
			resource: LockResource::Threads,
			key: LockKey::Uuid(thread),
			mode: LockMode::KeyShare,
		});
	}
	let sql = Query::select()
		.expr(SimpleExpr::CustomWithExpr(
			"public.aidash_lock_event_keys(?, ?, ?)".into(),
			vec![
				Expr::value(tenant.to_owned()).into(),
				Expr::value(node.map(str::to_owned)).into(),
				Expr::value(thread).into(),
			],
		))
		.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(entries, false, None, false, false);
	super::require_tracker(tx).await?;
	let (_, receipt) = run_scoped(request, reply, tx.execute(&sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(())
}

/// Execute a locked `SELECT` decoding all rows by their column names.
pub(crate) async fn query_all_as<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	record_column: Option<&'static str>,
) -> Result<Vec<T>>
where
	T: native::Named,
{
	let rows = query_all(
		tx,
		resource,
		keys,
		mode,
		behavior,
		query,
		None,
		record_column,
	)
	.await?;
	rows.iter().map(|row| T::decode(row, &[])).collect()
}

/// Execute a locked `SELECT` decoding all rows as a Reinhardt ORM model via `QueryRow`.
pub(crate) async fn query_all_models<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	record_column: Option<&'static str>,
) -> Result<Vec<T>>
where
	T: serde::de::DeserializeOwned,
{
	let rows = query_all(
		tx,
		resource,
		keys,
		mode,
		behavior,
		query,
		None,
		record_column,
	)
	.await?;
	rows.into_iter().map(native::Row::into_model).collect()
}

/// Execute a locked `SELECT` decoding at most one row as a Reinhardt ORM model via `QueryRow`.
pub(crate) async fn query_optional_model<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Option<T>>
where
	T: serde::de::DeserializeOwned,
{
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.map(native::Row::into_model).transpose()
}

/// Execute a locked `SELECT` decoding at most one row by its column names.
pub(crate) async fn query_optional_as<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Option<T>>
where
	T: native::Named,
{
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.as_ref().map(|row| T::decode(row, &[])).transpose()
}

/// Execute a locked `SELECT` decoding at most one row with explicit column names.
pub(crate) async fn query_optional_columns<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	columns: &[&str],
) -> Result<Option<T>>
where
	T: native::Decode,
{
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.as_ref().map(|row| T::decode(row, columns)).transpose()
}

/// Execute a locked `SELECT` decoding one row with explicit column names.
pub(crate) async fn query_one_columns<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	columns: &[&str],
) -> Result<T>
where
	T: native::Decode,
{
	let row = query_one(tx, resource, keys, mode, behavior, query).await?;
	T::decode(&row, columns)
}

/// Execute a locked `SELECT` decoding one row by its column names.
pub(crate) async fn query_one_as<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<T>
where
	T: native::Named,
{
	let row = query_one(tx, resource, keys, mode, behavior, query).await?;
	T::decode(&row, &[])
}

/// Execute a locked `SELECT` decoding all rows as a domain `Record`.
pub(crate) async fn query_all_record<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Vec<T>> {
	let rows = query_all(tx, resource, keys, mode, behavior, query, None, None).await?;
	rows.iter().map(T::decode).collect()
}

/// Execute a locked `SELECT` decoding at most one domain `Record`.
pub(crate) async fn query_optional_record<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Option<T>> {
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.as_ref().map(T::decode).transpose()
}

/// Execute a locked `SELECT` decoding one domain `Record`.
pub(crate) async fn query_one_record<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<T> {
	let row = query_one(tx, resource, keys, mode, behavior, query).await?;
	T::decode(&row)
}

/// Execute a guarded `UPDATE`/`DELETE`/`INSERT` on a core table tracked by
/// `Remembering`.
pub(crate) async fn execute_dml(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	sql: &str,
	record_if_affected: bool,
) -> Result<u64> {
	execute_dml_as(tx, resource, keys, mode, sql, record_if_affected, true).await
}

async fn execute_dml_as(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	sql: &str,
	record_if_affected: bool,
	blocking: bool,
) -> Result<u64> {
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		record_if_affected,
	);
	super::require_tracker(tx).await?;
	let (result, receipt) = run_scoped(request, reply, tx.execute(sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(result.rows_affected)
}

/// Execute a tracked `INSERT` for a brand-new row (no `ON CONFLICT DO UPDATE`).
/// Callers must already hold the owning parent boundary lock (e.g. `Threads`).
pub(crate) async fn execute_new_row(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	insert: &InsertStatement,
) -> Result<u64> {
	let sql = insert.to_string(PostgresQueryBuilder);
	execute_dml(tx, resource, vec![key], LockMode::Update, &sql, true).await
}

/// Execute a guarded `UPDATE` on a core table.
pub(crate) async fn execute_update(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	update: &UpdateStatement,
	record_if_affected: bool,
) -> Result<u64> {
	let sql = update.to_string(PostgresQueryBuilder);
	execute_dml(
		tx,
		resource,
		keys,
		LockMode::Update,
		&sql,
		record_if_affected,
	)
	.await
}

/// Execute a guarded `DELETE` on a core table.
pub(crate) async fn execute_delete(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	delete: &DeleteStatement,
	record_if_affected: bool,
) -> Result<u64> {
	let sql = delete.to_string(PostgresQueryBuilder);
	execute_dml(
		tx,
		resource,
		keys,
		LockMode::Update,
		&sql,
		record_if_affected,
	)
	.await
}

fn table_name(resource: LockResource) -> Result<&'static str> {
	let name = resource.name();
	if name.starts_with('@') {
		return Err(Error::LockOrderViolation);
	}
	Ok(name)
}

/// [`execute_insert_for_mode`] for a row its caller may have found late. An
/// upsert takes no `NOWAIT`, so a request that precedes a held lock gets the
/// 1 ms limit of the gateway calls and is refused with `55P03`.
pub(crate) async fn execute_insert_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let behavior = super::late_in(tx, resource, std::slice::from_ref(&key)).await?;
	let previous = match behavior {
		Some(_) => Some(refuse_waits(tx).await?),
		None => None,
	};
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let affected = execute_dml_as(
		tx,
		resource,
		vec![key],
		mode,
		&sql,
		true,
		behavior.is_none(),
	)
	.await?;
	if let Some(previous) = previous {
		restore_waits(tx, previous).await?;
	}
	Ok(affected)
}

/// Build and execute a tracked `INSERT` with an explicit PostgreSQL lock mode
/// whose target table is fixed to `resource`.
pub async fn execute_insert_for_mode(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	record_if_affected: bool,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	execute_dml(tx, resource, keys, mode, &sql, record_if_affected).await
}

/// Build and execute a tracked `INSERT ... RETURNING` returning at most one row.
pub(crate) async fn execute_insert_returning_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	fresh_insert: Option<FreshInsert>,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<Option<native::Row>> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request_fresh(
		entry_vec(resource, keys, mode),
		true,
		None,
		false,
		true,
		fresh_insert,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Build and execute a tracked `INSERT ... RETURNING` for a fresh uncommitted row.
pub(crate) async fn execute_fresh_row_returning_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	parent: Option<(LockResource, LockKey)>,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<Option<native::Row>> {
	let fresh = match parent {
		None => FreshInsert::Root,
		Some((parent_res, parent_key)) => FreshInsert::ChildOf(parent_res, parent_key),
	};
	execute_insert_returning_optional(
		tx,
		resource,
		vec![key],
		LockMode::Update,
		Some(fresh),
		build,
	)
	.await
}

/// Build and execute a tracked `INSERT` for a fresh uncommitted row (either a
/// root table with a fresh UUID key, or a child row whose immutable parent was
/// inserted in this same transaction). A secondary unique index of a root table
/// is allowed only when no other transaction can insert the same value: it is
/// new as well, or a lock already held protects it.
pub async fn execute_fresh_row(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	parent: Option<(LockResource, LockKey)>,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let fresh = match parent {
		None => FreshInsert::Root,
		Some((parent_res, parent_key)) => FreshInsert::ChildOf(parent_res, parent_key),
	};
	let (request, reply) = make_request_fresh(
		entry_vec(resource, vec![key], LockMode::Update),
		true,
		None,
		false,
		true,
		Some(fresh),
	);
	super::require_tracker(tx).await?;
	let (result, receipt) = run_scoped(request, reply, tx.execute(&sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(result.rows_affected)
}

/// Build and execute a rank-checked `INSERT` (e.g. `ON CONFLICT DO NOTHING`)
/// that records `(resource, key)` in `Tracker::created` when a new row is
/// actually inserted.
pub(crate) async fn execute_checked_insert_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	execute_checked_insert_as(tx, resource, key, FreshInsert::Checked, build).await
}

/// [`execute_checked_insert_for`] for a row that only another child of `parent`
/// could conflict with. It is never late when this transaction created the
/// parent: nobody else can name an uncommitted parent, so no conflicting child
/// is in progress and the insert has nothing to wait for.
pub(crate) async fn execute_checked_child_insert_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	parent: (LockResource, LockKey),
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let fresh = FreshInsert::ChildOf(parent.0, parent.1);
	execute_checked_insert_as(tx, resource, key, fresh, build).await
}

async fn execute_checked_insert_as(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	fresh: FreshInsert,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request_fresh(
		entry_vec(resource, vec![key], LockMode::Update),
		true,
		None,
		false,
		true,
		Some(fresh),
	);
	super::require_tracker(tx).await?;
	let (result, receipt) = run_scoped(request, reply, tx.execute(&sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(result.rows_affected)
}

/// Build and execute a tracked `UPDATE` with an explicit PostgreSQL lock mode
/// whose target table is fixed to `resource`.
pub async fn execute_update_for_mode(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	record_if_affected: bool,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<u64> {
	let mut update = Query::update();
	update.table(Alias::new(table_name(resource)?));
	build(&mut update);
	let sql = update.to_string(PostgresQueryBuilder);
	execute_dml(tx, resource, keys, mode, &sql, record_if_affected).await
}

/// Build and execute a tracked `UPDATE` whose target table is fixed to `resource`.
pub async fn execute_update_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	record_if_affected: bool,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<u64> {
	execute_update_for_mode(
		tx,
		resource,
		keys,
		LockMode::Update,
		record_if_affected,
		build,
	)
	.await
}

/// Build and execute a tracked `UPDATE ... RETURNING` returning at most one row.
pub(crate) async fn execute_update_returning_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<Option<native::Row>> {
	let mut update = Query::update();
	update.table(Alias::new(table_name(resource)?));
	build(&mut update);
	let sql = update.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(entry_vec(resource, keys, mode), true, None, false, true);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Build and execute a tracked `UPDATE ... RETURNING` returning all rows.
pub(crate) async fn execute_update_returning_all(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<Vec<native::Row>> {
	let mut update = Query::update();
	update.table(Alias::new(table_name(resource)?));
	build(&mut update);
	let sql = update.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(entry_vec(resource, keys, mode), true, None, false, true);
	super::require_tracker(tx).await?;
	let (rows, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_all(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(rows)
}

/// Update one row its caller names by ID and decode what `RETURNING` gives.
///
/// The statement changes no key column, so it takes the lock of `FOR NO KEY
/// UPDATE`. A row this transaction holds in a stronger mode keeps that mode. A
/// row found late cannot ask an `UPDATE` for `NOWAIT`, so it gets the 1 ms limit
/// of the gateway calls and is refused with `55P03`.
pub(crate) async fn execute_row_update<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	id: uuid::Uuid,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<Option<T>> {
	let mut update = Query::update();
	build(&mut update);
	execute_built_row_update(tx, resource, id, &mut update).await
}

/// [`execute_row_update`] for a statement that its caller has built and that
/// does not name the table: `resource` does.
pub(crate) async fn execute_built_row_update<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	id: uuid::Uuid,
	update: &mut UpdateStatement,
) -> Result<Option<T>> {
	let sql = update
		.table(Alias::new(table_name(resource)?))
		.returning_all()
		.to_string(PostgresQueryBuilder);
	let keys = vec![LockKey::Uuid(id)];
	let behavior = super::late_in(tx, resource, &keys).await?;
	let previous = match behavior {
		Some(_) => Some(refuse_waits(tx).await?),
		None => None,
	};
	let (request, reply) = make_request(
		entry_vec(resource, keys, LockMode::NoKeyUpdate),
		behavior.is_none(),
		None,
		false,
		true,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(&mut *tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	if let Some(previous) = previous {
		restore_waits(tx, previous).await?;
	}
	row.as_ref().map(T::decode).transpose()
}

/// Update every row that `matching` selects, in ascending order of its UUID.
///
/// An `UPDATE` locks the rows its plan happens to reach first, so this locks
/// them with an ordered read and then changes exactly the rows it holds
/// (ADR 0256 section 1.7).
pub(crate) async fn execute_ordered_update(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	mode: LockMode,
	matching: impl FnOnce(&mut SelectStatement),
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<u64> {
	let changed = execute_ordered_update_ids(tx, resource, mode, matching, build).await?;
	Ok(changed.len() as u64)
}

/// [`execute_ordered_update`] that names the rows it changed.
pub(crate) async fn execute_ordered_update_ids(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	mode: LockMode,
	matching: impl FnOnce(&mut SelectStatement),
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<Vec<Uuid>> {
	let mut rows = Query::select();
	rows.column(Alias::new("id"))
		.from(Alias::new(table_name(resource)?));
	matching(&mut rows);
	rows.order_by(Alias::new("id"), Order::Asc);
	let behavior = super::late_in(tx, resource, &[LockKey::All]).await?;
	let ids = locked_ids(tx, resource, vec![LockKey::All], mode, behavior, rows, "id").await?;
	if ids.is_empty() {
		return Ok(ids);
	}
	execute_update_for_mode(
		tx,
		resource,
		ids.iter().copied().map(LockKey::Uuid).collect(),
		mode,
		true,
		|update| {
			build(update);
			update.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)));
		},
	)
	.await?;
	Ok(ids)
}

/// Unbounded DML on a table that its caller knows only by name, as the purges
/// do. The name picks the resource, so the statement is tracked like any other;
/// a table outside [`LockResource`] is refused. It takes every row it matches.
pub(crate) async fn execute_table_dml(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	sql: &str,
	values: reinhardt::query::Values,
) -> Result<u64> {
	let (resource, key) = LockResource::whole_table(table).ok_or_else(|| {
		Error::Conflict(format!(
			"table {table} is missing from database::lock_order::LockResource"
		))
	})?;
	let behavior = super::late_in(tx, resource, std::slice::from_ref(&key)).await?;
	let previous = match behavior {
		Some(_) => Some(refuse_waits(tx).await?),
		None => None,
	};
	let affected = execute_dml_unlimited(
		tx,
		resource,
		vec![key],
		LockMode::Update,
		sql,
		values,
		true,
		behavior.is_none(),
	)
	.await?;
	if let Some(previous) = previous {
		restore_waits(tx, previous).await?;
	}
	Ok(affected)
}

/// Execute an unbounded tracked DML statement (for batch purge paths until #744).
#[allow(clippy::too_many_arguments)] // The request, the statement and how it waits.
async fn execute_dml_unlimited(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	sql: &str,
	values: reinhardt::query::Values,
	record_if_affected: bool,
	blocking: bool,
) -> Result<u64> {
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		record_if_affected,
	);
	super::require_tracker(tx).await?;
	let (result, receipt) = run_scoped(
		request,
		reply,
		crate::database::limits::execute_unlimited(
			tx,
			sql,
			reinhardt::db::orm::execution::convert_values(values),
		),
	)
	.await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(result.rows_affected)
}

/// Build and execute a tracked `DELETE` whose target table is fixed to `resource`.
pub async fn execute_delete_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	record_if_affected: bool,
	build: impl FnOnce(&mut DeleteStatement),
) -> Result<u64> {
	let mut delete = Query::delete();
	delete.from_table(Alias::new(table_name(resource)?));
	build(&mut delete);
	execute_delete(tx, resource, keys, &delete, record_if_affected).await
}
