//! Every inference receives bounded Home memory with exact role and source provenance.
use crate::apps::knowledge::repositories::access::Lease;
use crate::{
	Error, Result,
	domain::{Run, Task},
	registry::AgentConfig,
	store::Store,
};
use aidash_domain::registry::EntityRef;
use aidash_domain::{context::sources::RetrievalKey, memory::Bank, semantic::InputRead};
use serde_json::{Value, json};

/// Every declaration for the same exact bank/provider contributes its cap.
pub(super) fn declare_bank(
	declared: &mut Vec<(Bank, EntityRef, usize)>,
	bank: Bank,
	provider: EntityRef,
	tokens: usize,
) {
	if let Some((_, _, limit)) = declared
		.iter_mut()
		.find(|(other, bound, _)| other == &bank && bound == &provider)
	{
		*limit = (*limit).min(tokens);
	} else {
		declared.push((bank, provider, tokens));
	}
}

/// Leave enough room for the combined envelope and a complete minimal status.
/// Reserve both null placeholders conservatively before ordinary retrieval.
pub(crate) fn thread_budget(budget: usize) -> Result<usize> {
	let framing = serde_json::to_vec(&json!({"thread":null,"memory":{"status":"no_space"}}))?.len();
	Ok(budget.saturating_sub(framing))
}

pub(crate) struct Context {
	value: Option<Value>,
}
impl Context {
	fn status(value: Option<Value>) -> Self {
		Self { value }
	}
}

/// When supplied, the Retrieval Key is the recall operation boundary
/// itself, without step or Run revision, so a re-retrieval under the same key
/// replays the same recall operation and envelope bytes.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn retrieve(
	store: &Store,
	_lease: &mut Lease<'_>,
	run: &Run,
	_task: &Task,
	_inputs: &[(InputRead, String)],
	budget: usize,
	_agent: &AgentConfig,
	_key: Option<&RetrievalKey>,
) -> Result<Context> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::Forbidden);
	}
	// Built-in Memory uses Run-start L0 injection and Memory Lookup; legacy
	// per-step Hindsight recall and non-built-in memory providers were retired
	// in ADR 0217/0218 Stage 4.
	Ok(Context::status(bounded_status("disabled", budget)?))
}

/// Journal once after every Bank and the combined delivery envelope have succeeded.
pub(crate) async fn complete(
	_lease: &mut Lease<'_>,
	_run: &Run,
	semantic: Option<Value>,
	memory: Context,
	budget: usize,
) -> Result<Option<Value>> {
	let output = combine(semantic, memory.value, budget)?;

	Ok(output)
}

/// Preserve existing Thread context and include all wrapper bytes in the cap.
pub(crate) fn combine(
	semantic: Option<Value>,
	memory: Option<Value>,
	budget: usize,
) -> Result<Option<Value>> {
	let Some(memory) = memory else {
		return Ok(semantic);
	};
	let output = json!({"thread":semantic,"memory":memory});
	if serde_json::to_vec(&output)?.len() > budget {
		// Degraded context stays visible when only memory runs out of space, so
		// the step is still recorded as degraded and never cached (ADR 0059).
		if semantic
			.as_ref()
			.and_then(aidash_domain::semantic::degraded::cause)
			.is_some()
		{
			let output = json!({"thread":semantic,"memory":{"status":"no_space"}});
			if serde_json::to_vec(&output)?.len() <= budget {
				return Ok(Some(output));
			}
		}
		return bounded_status("no_space", budget);
	}
	Ok(Some(output))
}

fn bounded_status(status: &str, budget: usize) -> Result<Option<Value>> {
	let value = json!({"status": status});
	if serde_json::to_vec(&value)?.len() > budget {
		return Err(Error::RemoteSemantic(
			crate::semantic::remote::Failure::ContextBudget,
		));
	}
	Ok(Some(value))
}

/// Source revisions an Ordered Retrieval Key pins.
pub(crate) struct SourceRevisions {
	pub index: Option<i64>,
	pub participant: Option<i64>,
	pub corpus: String,
}

/// Semantic index, Thread corpus and memory participant revisions an
/// Ordered Retrieval Key pins. Plain reads: the recheck before every reuse
/// enforces authority.
pub(crate) async fn source_revisions(store: &Store, run: &Run) -> Result<SourceRevisions> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let scope = store.run_tenancy(run.id).await?;
	let index: Option<i64> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("semantic_indexes"))
			.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(run.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(store.pool.in_scope(&scope))
	.await?;
	let binding = crate::database::native::query_as::<(uuid::Uuid, i64)>(
		&Query::select()
			.columns(["participant_id", "participant_revision"].map(Alias::new))
			.from(Alias::new("memory_run_bindings"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["participant_id", "participant_revision"])
	.fetch_optional(store.pool.in_scope(&scope))
	.await?;
	Ok(SourceRevisions {
		index,
		participant: binding.map(|(_, revision)| revision),
		corpus: corpus_digest(
			store,
			&scope,
			run.thread_id,
			binding.map(|(participant, _)| participant),
		)
		.await?,
	})
}

/// Runs a read's statements one after another, either on a pool or on an
/// open transaction such as a held authority lease, which must not wait for a
/// second pool connection.
pub(crate) trait CorpusReads: Send {
	fn executor(&mut self) -> impl crate::database::native::Executor + '_;
}
impl CorpusReads for crate::database::native::InScope<'_> {
	fn executor(&mut self) -> impl crate::database::native::Executor + '_ {
		*self
	}
}
impl<T: reinhardt::db::backends::TransactionExecutor + ?Sized> CorpusReads for &mut T {
	fn executor(&mut self) -> impl crate::database::native::Executor + '_ {
		&mut **self
	}
}

/// The Home corpus a remote Run's semantic read draws from: the grant's
/// Thread and, with native memory, the Home participant's banks. The Home
/// records it on every remote retrieval and compares it before admitting a
/// step that reuses that retrieval (ADR 0020).
pub(crate) async fn remote_corpus_digest(
	reads: impl CorpusReads,
	description: &aidash_domain::federation::execution::Description,
) -> Result<String> {
	let participant = description
		.semantic
		.native()
		.and_then(|native| native.participant.bank.participant);
	corpus_reads(reads, description.task.thread_id, participant).await
}

/// Digest of the content a Run's semantic read draws from: the Thread's
/// live semantic entries and, for a memory participant, its own and the
/// Thread-shared memory banks. `semantic_indexes.revision` changes only
/// with the index configuration and `participant_revision` only with the
/// participant; entry inserts, edits, deletions, indexing transitions and
/// memory unit mutations (which bump their bank's revision) change this.
pub async fn corpus_digest(
	store: &Store,
	scope: &aidash_application::tenancy::TenancyScope,
	thread: uuid::Uuid,
	participant: Option<uuid::Uuid>,
) -> Result<String> {
	corpus_reads(store.pool.in_scope(scope), thread, participant).await
}

async fn corpus_reads(
	mut reads: impl CorpusReads,
	thread: uuid::Uuid,
	participant: Option<uuid::Uuid>,
) -> Result<String> {
	use reinhardt::query::{
		Alias, Cond, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	};
	const ENTRY: [&str; 5] = ["id", "revision", "state", "index_revision", "point_id"];
	let entries = crate::database::native::query_as::<(uuid::Uuid, i64, String, i64, uuid::Uuid)>(
		&Query::select()
			.columns(ENTRY.map(Alias::new))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
			.and_where(Expr::col(Alias::new("deleted")).eq(false))
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&ENTRY)
	.fetch_all(reads.executor())
	.await?;
	let banks = match participant {
		Some(participant) => {
			crate::database::native::query_as::<(uuid::Uuid, i64)>(
				&Query::select()
					.columns(["id", "revision"].map(Alias::new))
					.from(Alias::new("memory_banks"))
					.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
					.and_where(
						Cond::any()
							.add(Expr::col(Alias::new("participant_id")).is_null())
							.add(
								Expr::col(Alias::new("participant_id"))
									.eq(Expr::value(participant)),
							),
					)
					.order_by(Alias::new("id"), Order::Asc)
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["id", "revision"])
			.fetch_all(reads.executor())
			.await?
		}
		None => Vec::new(),
	};
	Ok(aidash_domain::registry::rules::digest(
		&json!({"semantic_entries":entries,"memory_banks":banks}),
	))
}

#[cfg(test)]
#[path = "memory_context/tests.rs"]
mod tests;

/// Recovered source observations retain current authority and canonical revisions.
pub(crate) async fn recheck(
	store: &Store,
	lease: &mut Lease<'_>,
	_run: &Run,
	observed: &Value,
) -> Result<()> {
	let thread = observed.get("thread").unwrap_or(observed);
	// A partial result of an incomplete index carries real matches, so it is
	// rechecked like a complete one; only the outage marker holds no reads.
	if aidash_domain::semantic::degraded::holds_reads(thread) {
		aidash_application::semantic::retrieval::recheck(
			&mut crate::bootstrap::semantic_retrieval_scope(store, lease),
			&serde_json::from_value(thread.clone())?,
		)
		.await?;
	}
	if observed["memory"]["banks"].is_array() {
		return Err(Error::RemoteSemantic(
			crate::semantic::remote::Failure::Invalidated,
		));
	}
	Ok(())
}
