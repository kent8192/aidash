//! Explicit Built-in Memory queries use the same Node and source gates.
use super::{
	MEMORY_READ_ATTEMPTS, Outcome, Rejoin, SavedLease, bank_provider, policy, repository,
	request_id, retry_cycle, scope,
};
use crate::{Error, Result, database::native, store::Store};
use aidash_application::memory::{Engine, SourceQueryMode};
use aidash_domain::{
	Run,
	memory::{Bank, Binding, Policy, Recall, SourceQuery, Unit},
	nodes::NodeAddress,
	registry::bindings::memory_defaults,
	semantic::indexing::content_digest,
};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use uuid::Uuid;

use crate::apps::knowledge::repositories::{
	access::Lease,
	bindings, memory_reads,
	memory_scope::{NativePhases, Scope},
};
use crate::apps::knowledge::services::memory_models::{Models, PreparedModels};

const MAX_NODE_BANKS: usize = 256;

/// A Run's source query runs Read/Call/Write phases outside any database
/// transaction across embeddings (ADR 0234). A Unit that changed in between
/// makes delivery or the recorded reads conflict; the query then runs again
/// from new snapshots.
pub(crate) async fn run_source_query(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	run: &Run,
	key: &str,
	query: SourceQuery,
	mode: SourceQueryMode,
) -> Result<serde_json::Value> {
	let mut attempt = 1;
	loop {
		match run_source_query_once(store, outside, saved, run, key, query.clone(), mode).await {
			Err(Error::Conflict(_)) if attempt < MEMORY_READ_ATTEMPTS => attempt += 1,
			result => return result,
		}
	}
}

async fn run_source_query_once(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &SavedLease,
	run: &Run,
	key: &str,
	query: SourceQuery,
	mode: SourceQueryMode,
) -> Result<serde_json::Value> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	let Some((binding, policy, readable, cycle)) = saved
		.scoped(outside, store, run.thread_id, async |lease| {
			// The binding below ranks after the Thread its bank belongs to.
			repository::lock_thread(lease, run.thread_id, false).await?;
			let binding =
				bindings::for_run(store, lease, run)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?;
			if binding.provider.id != memory_defaults::MEMORY_ID
				|| binding.provider.version != memory_defaults::VERSION
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			if crate::apps::knowledge::services::memory_lookup::lookup_disabled(
				&mut **lease.tx(),
				&binding.bank.tenant,
				run.context.binding_snapshot.as_deref(),
			)
			.await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let policy = policy(lease, &binding.bank.tenant, &binding.provider).await?;
			query.validate(&policy.bounds, mode == SourceQueryMode::Semantic)?;
			if query.max_tokens == 0 {
				return Ok(None);
			}

			let origin = NodeAddress::parse(&binding.bank.home)?;
			let target = query.node.as_ref().unwrap_or(&origin.node);
			let access = lease.require_access()?;
			if access.identity.tenant != binding.bank.tenant {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			access.use_node(target.clone()).await?;
			let home = store.deployment.node(target.clone()).to_string();
			let mut banks = node_banks(lease, &binding.bank.tenant, &home, &query).await?;
			if origin.node == *target
				&& query
					.source
					.thread
					.is_none_or(|thread| thread == binding.bank.thread)
			{
				banks.retain(|bank| bank != &binding.bank);
				banks.insert(0, binding.bank.clone());
			}
			let mut readable = Vec::new();
			for bank in banks {
				let result = async {
					repository::lock_thread(lease, bank.thread, false).await?;
					scope(store, lease, &bank, "memory.read").await?;
					bank_provider(lease, &bank, &binding.provider).await
				}
				.await;
				match result {
					Ok(()) => readable.push(bank),
					Err(
						Error::Forbidden
						| Error::ForbiddenBecause(_)
						| Error::NotFound(_)
						| Error::Conflict(_),
					) => {}
					Err(error) => return Err(error),
				}
			}
			let cycle = retry_cycle(lease, Some(run.id)).await?;
			Ok(Some((binding, policy, readable, cycle)))
		})
		.await?
	else {
		return Ok(serde_json::to_value(Outcome::Recall(Recall::NoSpace))?);
	};

	let mut ranked = Vec::new();
	let mut no_space = false;
	let mut unavailable = false;
	let semantic = mode == SourceQueryMode::Semantic;
	// Validate the shared model allowance before any embedding. REPL
	// queries are processed one bank at a time to bound retained candidates.
	let batch_size = if semantic { readable.len().max(1) } else { 1 };
	for (batch, banks) in readable.chunks(batch_size).enumerate() {
		let mut searchable = Vec::new();
		for bank in banks {
			let operation = request_id(
				run.id,
				&format!("source-query:{key}:{}:{:?}", bank.thread, bank.participant),
			)?;
			let prepared = async {
				let Some((models, candidates)) = saved
					.scoped(outside, store, bank.thread, async |lease| {
						repository::lock_thread(lease, bank.thread, false).await?;
						scope(store, lease, bank, "memory.read").await?;
						bank_provider(lease, bank, &binding.provider).await?;
						let models = query_models(
							store, lease, &binding, bank, &policy, run.id, operation, &query, mode,
						)
						.await?;
						let engine = Engine {
							provider: &binding.provider,
							policy: &policy,
							models: models.models(),
						};
						let candidates = engine
							.source_query_candidates(
								&mut Scope {
									store,
									lease,
									models: models.models(),
									delivered: &mut Vec::new(),
									start_keyword_scores: None,
									reopened: false,
								},
								bank,
								&query,
								mode,
							)
							.await?;
						Ok::<_, Error>(candidates.map(|candidates| (models, candidates)))
					})
					.await?
				else {
					return Ok(None);
				};
				let mut models = models.resolve_origins(outside).await?;
				models.work_run = Some(run.id);
				models.cycle = cycle;
				Ok(Some((models, candidates)))
			}
			.await;
			match prepared {
				Ok(Some((models, candidates))) => {
					if semantic && searchable.len() == policy.bounds.max_model_calls {
						return Err(Error::Invalid(
							"Memory Semantic Search exceeds its Node query allowance. Supply a Thread or Unit selector.".into(),
						));
					}
					searchable.push((bank, models, candidates));
				}
				Ok(None) => {}
				Err(Error::SemanticUnavailable | Error::RemoteSemantic(_)) if semantic => {
					unavailable = true;
				}
				Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_))
					if bank != &binding.bank => {}
				Err(error) => return Err(error),
			}
		}

		for (order, (bank, models, candidates)) in searchable.into_iter().enumerate() {
			let engine = Engine {
				provider: &binding.provider,
				policy: &policy,
				models: &models,
			};
			let rejoin = Rejoin {
				store,
				saved,
				bank,
				provider: &binding.provider,
				permission: "memory.read",
				writes: false,
				sources: &[],
				policy: &policy,
			};
			let mut delivered = Vec::new();
			let mut phases = NativePhases {
				store,
				models: &models,
				open: &rejoin,
				delivered: &mut delivered,
				start_keyword_scores: None,
				reopened: false,
			};
			let selected = engine
				.query_sources(outside, &mut phases, bank, candidates)
				.await
				.map_err(Error::from);
			match selected {
				Ok(Recall::Ready { units }) => {
					ranked.extend(
						units
							.into_iter()
							.enumerate()
							.map(|(rank, unit)| (rank, batch * batch_size + order, unit)),
					);
				}
				Ok(Recall::NoSpace) => no_space = true,
				Ok(Recall::Empty | Recall::Disabled) => {}
				Err(Error::SemanticUnavailable | Error::RemoteSemantic(_)) if semantic => {
					unavailable = true;
				}
				Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_))
					if bank != &binding.bank => {}
				Err(error) => return Err(error),
			}
		}
	}

	ranked.sort_by_key(|(rank, order, unit)| (!unit.deletion_marks.is_empty(), *rank, *order));
	let mut selected: Vec<Unit> = Vec::new();
	let mut expired = Vec::new();
	let mut payload = serde_json::Value::Null;
	if let Some(payload) = saved
		.scoped(outside, store, run.thread_id, async |lease| {
			for (_, _, unit) in ranked {
				if selected.len() == policy.bounds.max_results {
					break;
				}
				let prior_citations = expired.len();
				expired.extend(
					memory_reads::expired_citations(lease, &unit, policy.bounds.max_graph_visits)
						.await?,
				);
				selected.push(unit);
				let mut next = serde_json::to_value(Outcome::Recall(Recall::Ready {
					units: selected.clone(),
				}))?;
				if !expired.is_empty() {
					next["expired_sources"] = serde_json::to_value(&expired)?;
				}
				if serde_json::to_vec(&next)?.len() > query.max_tokens {
					selected.pop();
					expired.truncate(prior_citations);
					no_space = true;
				} else {
					payload = next;
				}
			}
			if !selected.is_empty() {
				memory_reads::record(lease, run.id, &selected).await?;
				return Ok(Some(payload));
			}
			Ok(None)
		})
		.await?
	{
		return Ok(payload);
	}
	if unavailable {
		return Err(Error::SemanticUnavailable);
	}
	Ok(serde_json::to_value(Outcome::Recall(if no_space {
		Recall::NoSpace
	} else {
		Recall::Empty
	}))?)
}

async fn node_banks(
	lease: &mut Lease<'_>,
	tenant: &str,
	home: &str,
	input: &SourceQuery,
) -> Result<Vec<Bank>> {
	let mut select = Query::select();
	select
		.columns(
			[("b", "home"), ("b", "tenant"), ("b", "thread_id")]
				.map(|(table, column)| (Alias::new(table), Alias::new(column))),
		)
		.from_as(Alias::new("memory_banks"), Alias::new("b"))
		.inner_join(
			Alias::new("memory_bank_settings"),
			Expr::col(("memory_bank_settings", "bank_id")).equals(("b", "id")),
		)
		.and_where(Expr::col(("b", "tenant")).eq(tenant))
		.and_where(Expr::col(("b", "home")).eq(home))
		.and_where(Expr::col(("b", "participant_id")).is_null())
		.and_where(
			Expr::col(("memory_bank_settings", "provider_id")).eq(memory_defaults::MEMORY_ID),
		)
		.and_where(
			Expr::col(("memory_bank_settings", "provider_version")).eq(memory_defaults::VERSION),
		)
		.order_by((Alias::new("b"), Alias::new("id")), Order::Asc)
		.limit(MAX_NODE_BANKS as u64 + 1);
	if let Some(thread) = input.source.thread {
		select.cond_where(source_bank_filter(
			Expr::col(("b", "thread_id")).eq(Expr::value(thread)),
			Expr::col(("task_executions", "thread_id")).eq(Expr::value(thread)),
		));
	}
	if let Some(run) = input.source.run {
		let run_thread = Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_owned();
		select.cond_where(source_bank_filter(
			Expr::col(("b", "thread_id")).in_subquery(run_thread).into(),
			Expr::col(("task_executions", "id")).eq(Expr::value(run)),
		));
	}
	if let Some(id) = input.id {
		select.and_where(
			Expr::col(("b", "id")).in_subquery(
				Query::select()
					.column(Alias::new("bank_id"))
					.from(Alias::new("memory_units"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_owned(),
			),
		);
	}
	let rows = native::query(&select.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **lease.tx())
		.await?;
	if rows.len() > MAX_NODE_BANKS {
		return Err(Error::Invalid(
			"Memory Node query exceeds its bank limit. Supply a Thread or Unit selector.".into(),
		));
	}
	rows.into_iter()
		.map(|row| {
			Ok(Bank {
				home: row.try_get("home")?,
				tenant: row.try_get("tenant")?,
				thread: row.try_get("thread_id")?,
				participant: None,
			})
		})
		.collect()
}

// A Drive publication can be stored in the Duty Thread with a Run origin in
// a different Thread. Candidate selection leaves authority to the source gate.
fn source_bank_filter(bank_thread: SimpleExpr, drive_origin: SimpleExpr) -> Condition {
	let drive_banks = Query::select()
		.column(("memory_dependencies", "bank_id"))
		.from(Alias::new("memory_dependencies"))
		.inner_join(
			Alias::new("drive_entries"),
			Expr::col(("drive_entries", "id")).equals(("memory_dependencies", "source_id")),
		)
		.inner_join(
			Alias::new("drive_versions"),
			Condition::all()
				.add(
					Expr::col(("drive_entries", "drive_id")).equals(("drive_versions", "drive_id")),
				)
				.add(
					Expr::col(("drive_entries", "added_in_version"))
						.equals(("drive_versions", "version")),
				),
		)
		.inner_join(
			Alias::new("task_executions"),
			Expr::col(("task_executions", "id")).equals(("drive_versions", "run_id")),
		)
		.and_where(Expr::col(("memory_dependencies", "source_kind")).eq("artifact"))
		.and_where(drive_origin)
		.to_owned();
	Condition::any()
		.add(bank_thread)
		.add(Expr::col(("b", "id")).in_subquery(drive_banks))
}

#[allow(clippy::too_many_arguments)] // Keep origin accounting and per-bank authority explicit.
async fn query_models(
	store: &Store,
	lease: &mut Lease<'_>,
	binding: &Binding,
	bank: &Bank,
	policy: &Policy,
	run: Uuid,
	operation: Uuid,
	query: &SourceQuery,
	mode: SourceQueryMode,
) -> Result<PreparedModels> {
	let digest = content_digest(&serde_json::to_string(&(
		mode == SourceQueryMode::Semantic,
		bank,
		query,
	))?);
	Models::resolve_node_query(
		store,
		lease,
		binding.provider.clone(),
		bank.clone(),
		policy.clone(),
		operation,
		digest,
		run,
	)
	.await
}
