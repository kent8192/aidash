//! Every inference receives bounded Home memory with exact role and source provenance.
use super::native_memory::{self as memory, Action, Operation, Outcome};
use crate::apps::knowledge::repositories::{access::Lease, bindings, native_memory as repository};
use crate::{
	Error, Result,
	domain::{Run, Task},
	registry::AgentConfig,
	store::Store,
};
use aidash_domain::registry::EntityRef;
use aidash_domain::{context::sources::RetrievalKey, memory::*, semantic::InputRead};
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
	outside: &mut aidash_application::OutsideTx,
	saved: &memory::SavedLease,
	run: &Run,
	task: &Task,
	inputs: &[(InputRead, String)],
	budget: usize,
	agent: &AgentConfig,
	key: Option<&RetrievalKey>,
) -> Result<Context> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	// Built-in Memory recalls once at Run start, never per step (#852).
	if agent.memory.as_ref().is_none_or(|memory| {
		memory.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
	}) || !aidash_domain::tool::contract::AgentFlag::MemoryRead.permitted(agent)
	{
		return Ok(Context::status(bounded_status("disabled", budget)?));
	}
	let primary_automatic = !run
		.context
		.binding_snapshot
		.as_ref()
		.is_some_and(|snapshot| {
			snapshot.bindings.iter().any(|binding| {
				binding.excluded_reason.is_none()
					&& binding.definition.kind == "memory"
					&& agent.memory.as_ref() == Some(&binding.identity.local())
					&& binding
						.definition
						.config
						.get("context_source")
						.and_then(|value| {
							serde_json::from_value::<
								aidash_domain::context::source::SourceDeclaration,
							>(value.clone())
							.ok()
						})
						.is_some_and(|declaration| {
							matches!(
								declaration.pin,
								aidash_domain::context::source::PinPolicy::OnDemand
							)
						})
			})
		});
	// This branch precedes bank binding, source authorization and provider I/O.
	if !primary_automatic && agent.sources.is_empty() {
		return Ok(Context::status(None));
	}
	let (binding, declared, query, boundary) = saved
		.scoped(outside, store, run.thread_id, async |lease| {
			crate::apps::execution::services::task_evidence::record(lease.tx(), run, task).await?;
			let binding = bindings::load(lease.tx(), &run.metadata())
				.await?
				.ok_or_else(|| {
					Error::Conflict("enabled memory requires a Home-issued participant".into())
				})?;
			if agent.memory.as_ref() != Some(&binding.provider) {
				return Err(Error::Conflict("Run memory definition changed".into()));
			}
			let mut declared = if primary_automatic {
				vec![(binding.bank.clone(), binding.provider.clone(), budget)]
			} else {
				vec![]
			};
			for reference in &agent.sources {
				let entry =
					memory::definition(lease, &binding.bank.tenant, reference, "source").await?;
				let source: SourceConfig = serde_json::from_value(entry.config.clone())?;
				if let Some(access) = lease.access() {
					access.track_registry(&[entry]).await?;
				}
				if source.max_tokens == 0 {
					return Err(Error::Invalid(
						"memory Source needs a finite token budget".into(),
					));
				}
				let mut bank = binding.bank.clone();
				if source.scope == SourceScope::Thread {
					bank.participant = None;
				}
				declare_bank(&mut declared, bank, source.memory, source.max_tokens);
			}
			let query = aidash_domain::context::source::QueryMaterial::for_task(
				task,
				inputs,
				aidash_domain::context::source::MAX_SOURCE_BYTES,
			)
			.text;
			let boundary = match key {
				Some(key) => serde_json::to_value(key)?,
				None => {
					json!({"task_revision":task.revision,"inputs":inputs.iter().map(|(read,_)|read).collect::<Vec<_>>(),"step":run.step,"run_revision":run.revision})
				}
			};
			Ok((binding, declared, query, boundary))
		})
		.await?;
	let mut delivered = Vec::new();
	let mut envelope =
		json!({"home":store.deployment,"binding":binding,"boundary":boundary,"banks":[]});
	// UTF-8 bytes are the declared conservative tokenizer's token upper bound.
	// Count wrappers, identity, roles and complete source envelopes as well.
	for (ordinal, (bank, provider, declared_tokens)) in declared.into_iter().enumerate() {
		let (policy, roles, exists) = saved
			.scoped(outside, store, bank.thread, async |lease| {
				memory::scope(store, lease, &bank, "memory.read").await?;
				memory::bank_provider(lease, &bank, &provider).await?;
				let policy = memory::policy(lease, &bank.tenant, &provider).await?;
				let roles = json!({"extraction":policy.extraction,"derivation":policy.derivation,"reflection":policy.reflection,"embedding":policy.embedding,"reranker":policy.reranker,"tokenizer":policy.tokenizer});
				let mut dependencies =
					vec![memory::definition(lease, &bank.tenant, &provider, "memory").await?];
				for (reference, kind) in policy.role_references() {
					dependencies.push(
						memory::definition(lease, &bank.tenant, reference, kind).await?,
					);
				}
				if let Some(access) = lease.access() {
					access.track_memory_registry(&dependencies).await?;
				}
				let tokenizer: TokenizerConfig = serde_json::from_value(
					memory::definition(lease, &bank.tenant, &policy.tokenizer, "tokenizer")
						.await?
						.config,
				)?;
				match tokenizer {
					TokenizerConfig::Utf8UpperBound => {}
				}
				let exists = repository::bank_id(lease, &bank, false)
					.await?
					.is_some();
				Ok((policy, roles, exists))
			})
			.await?;
		let placeholder =
			json!({"bank":bank,"provider":provider,"roles":roles,"recall":{"status":"no_space"}});
		let mut trial = envelope.clone();
		trial["banks"]
			.as_array_mut()
			.unwrap()
			.push(placeholder.clone());
		let overhead = serde_json::to_vec(&trial)?.len();
		if overhead > budget {
			if ordinal == 0 {
				return Ok(Context::status(bounded_status("no_space", budget)?));
			}
			break;
		}
		let available = budget - overhead;
		let max_tokens = available
			.min(declared_tokens)
			.min(policy.bounds.max_context_tokens);
		let recall = if max_tokens == 0 {
			Recall::NoSpace
		} else if !exists {
			Recall::Empty
		} else {
			let limited_query = RecallQuery {
				text: bounded_query(&query, policy.bounds.max_input_bytes).to_owned(),
				time: None,
				kinds: vec![],
				max_tokens,
			};
			let key = serde_json::to_string(
				&json!({"purpose":"inference-memory","boundary":boundary,"provider":provider,"bank":bank,"query":limited_query}),
			)?;
			let result = memory::operate_staged(
				store,
				outside,
				saved,
				Operation {
					operation_id: memory::request_id(run.id, &key)?,
					provider: provider.clone(),
					bank: bank.clone(),
					action: Action::Recall {
						query: limited_query,
					},
				},
				Some(run.id),
				&mut delivered,
			)
			.await?;
			let Outcome::Recall(recall) = result else {
				return Err(Error::SemanticUnavailable);
			};
			recall
		};
		let item = json!({"bank":bank,"provider":provider,"roles":roles,"recall":recall});
		envelope["banks"].as_array_mut().unwrap().push(item);
		if serde_json::to_vec(&envelope)?.len() > budget {
			return Err(Error::SemanticUnavailable);
		}
	}
	Ok(Context {
		value: Some(envelope),
	})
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

/// Truncate only the retrieval query; source identity and accepted-input revisions
/// remain complete in the envelope. UTF-8 characters are never split.
fn bounded_query(text: &str, limit: usize) -> &str {
	let mut end = text.len().min(limit);
	while !text.is_char_boundary(end) {
		end -= 1;
	}
	&text[..end]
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
		self.reborrow()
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
	run: &Run,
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
		for bank in observed["memory"]["banks"].as_array().into_iter().flatten() {
			for item in bank["recall"]["units"].as_array().into_iter().flatten() {
				let unit: Unit = serde_json::from_value(item.clone())?;
				current_unit(store, lease, run, &unit).await?;
			}
		}

		// Lost authority keeps the generic authority pause (ADR 0013); any other
		// cause pauses with its exact semantic reason, never a re-retrieval.
		match super::super::repositories::memory_reads::invalidity(lease, run.id).await? {
			None => {}
			Some(crate::semantic::remote::Failure::Authority) => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			Some(failure) => return Err(Error::RemoteSemantic(failure)),
		}
	}
	Ok(())
}

pub(crate) async fn current_unit(
	store: &Store,
	lease: &mut Lease<'_>,
	run: &Run,
	unit: &Unit,
) -> Result<()> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	// Peek at the bank's settings unlocked so `sharing::Reader::for_bank`
	// (Tenants 160 -> Threads 1560 -> AuthorizationThreads 1570 ->
	// MemoryTenantScope 2640) runs BEFORE `scope` (2650/2660/2730) and
	// `units::load` (2800).
	let builtin_id = aidash_domain::registry::bindings::memory_defaults::MEMORY_ID;
	let builtin_version = aidash_domain::registry::bindings::memory_defaults::VERSION;
	let preview_provider = if let Some(bank_id) =
		super::super::repositories::native_memory::bank_id(lease, &unit.bank, false).await?
	{
		crate::database::native::query(
			&Query::select()
				.columns(["provider_id", "provider_version"].map(Alias::new))
				.from(Alias::new("memory_bank_settings"))
				.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **lease.tx())
		.await?
		.map(|row| -> Result<aidash_domain::registry::EntityRef> {
			Ok(aidash_domain::registry::EntityRef {
				id: row.try_get("provider_id")?,
				version: row.try_get("provider_version")?,
			})
		})
		.transpose()?
	} else {
		None
	};
	let preview_builtin = preview_provider
		.as_ref()
		.is_none_or(|p| p.id == builtin_id && p.version == builtin_version);
	let metadata = run.metadata();
	let reader = if preview_builtin {
		Some(
			super::super::repositories::sharing::Reader::for_bank(lease, &unit.bank, &metadata)
				.await?,
		)
	} else {
		None
	};
	super::native_memory::scope(store, lease, &unit.bank, "memory.read").await?;
	let current = super::super::repositories::units::load(lease, unit.id, false).await?;
	if current.as_ref() != Some(unit) || !unit.visible() {
		return Err(Error::RemoteSemantic(
			crate::semantic::remote::Failure::Invalidated,
		));
	}
	// A bank without settings is the initial Built-in Memory bank. Its Units
	// still need the requester's Thread read; only an explicitly non-built-in
	// settings row may skip the check.
	let settings = super::super::repositories::bank_settings::get(lease, &unit.bank).await?;
	let provider = settings
		.as_ref()
		.map(|settings| settings.provider.clone())
		.unwrap_or_else(|| aidash_domain::registry::EntityRef {
			id: builtin_id.into(),
			version: builtin_version.into(),
		});
	if provider.id == builtin_id && provider.version == builtin_version {
		let policy = memory::policy(lease, &unit.bank.tenant, &provider).await?;
		if let Some(reader) = reader {
			if !reader
				.permits(lease, unit, policy.bounds.max_graph_visits)
				.await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				));
			}
		} else {
			return Err(Error::Conflict("memory bank policy changed".into()));
		}
	}
	Ok(())
}
/// Automatic retrieval stages Units, but does not attest they reached a model.
/// Only exact final candidates at accepted inference enter #125's read journal.
pub(crate) async fn accept(
	store: &Store,
	lease: &mut Lease<'_>,
	run: &Run,
	units: &[Unit],
) -> Result<()> {
	for unit in units {
		current_unit(store, lease, run, unit).await?;
	}
	if !units.is_empty() {
		super::super::repositories::memory_reads::record(lease, run.id, units).await?;
	}
	Ok(())
}
