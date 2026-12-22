//! Home-issued native memory mappings retain current participant, role and disclosure authority.
use super::{memory_models::Models, native_memory as memory};
use crate::apps::knowledge::repositories::{access::Lease, native_memory as repository};
use crate::{Error, Result, database::native, federation::Federation, store::Store};
use aidash_domain::{
	memory::*,
	registry::{EntityRef, Entry},
	semantic::remote::{
		NativeBank, NativeBinding, NativeContext, NativeOrigin, NativeRecall, NativeRequest,
		Operation, Provider,
	},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use uuid::Uuid;

pub(crate) mod tools;

pub(crate) fn descriptor(home: &str, entry: &Entry) -> Result<Provider> {
	Ok(Provider {
		node_id: home.into(),
		entry: EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		},
		digest: aidash_domain::registry::rules::digest(&serde_json::to_value(entry)?),
		configuration_digest: aidash_domain::registry::rules::digest(&entry.config),
	})
}

pub(crate) async fn bind(
	deployment: &str,
	lease: &mut Lease<'_>,
	thread: Uuid,
	selection: &NativeRequest,
	generation: Option<&NativeOrigin>,
) -> Result<NativeBinding> {
	if selection.participant.is_nil() || selection.expected_revision < 1 {
		return Err(Error::Invalid(
			"native Home memory requires an observed logical participant revision".into(),
		));
	}
	// Both initial binding and cached stamp validation must precede
	// participant and bank reads with the same Thread fence as upgrades.
	repository::lock_thread(lease, thread, false).await?;
	let tenant: String = native::query_scalar(
		&Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("authorization_threads"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	// The Thread's memory lives at the Node the Thread belongs to.
	let node: String = native::query_scalar(
		&Query::select()
			.column(Alias::new("node"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	let home = format!("{deployment}/{node}");
	let home = home.as_str();
	let mut bank = Bank {
		home: home.into(),
		tenant,
		thread,
		participant: Some(selection.participant),
	};
	for action in ["memory.participant.use"] {
		if bank.home != home {
			return Err(Error::Forbidden);
		}
		super::super::repositories::units::authorize(lease, &bank, action).await?;
	}
	let row = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(selection.participant)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	if row.try_get::<i64>("revision")? != selection.expected_revision {
		return Err(Error::Conflict("Home logical participant changed".into()));
	}
	let reference = EntityRef {
		id: row.try_get("agent_id")?,
		version: row.try_get("agent_version")?,
	};
	let agent = memory::definition(lease, &bank.tenant, &reference, "agent").await?;
	let config = super::super::repositories::bindings::configuration(
		lease,
		&bank.tenant,
		&agent,
		deployment,
	)
	.await?;
	if config.memory.as_ref() != Some(&selection.provider)
		|| !aidash_domain::tool::contract::AgentFlag::MemoryRead.permitted(&config)
	{
		return Err(Error::Conflict(
			"selected Home logical Agent does not enable this memory provider".into(),
		));
	}
	if let Some(origin) = generation {
		aidash_domain::nodes::NodeAddress::parse(&origin.node_id)?;
		if origin.node_id == home || origin.intent_id.is_nil() {
			return Err(Error::Forbidden);
		}
		bank = super::super::repositories::remote_participants::issue(
			lease,
			&bank,
			&reference,
			&selection.provider,
			origin,
		)
		.await?;
	}
	let mut declared = vec![(bank.clone(), selection.provider.clone(), usize::MAX)];
	for source in &config.sources {
		let entry = memory::definition(lease, &bank.tenant, source, "source").await?;
		let source: SourceConfig = serde_json::from_value(entry.config)?;
		if source.max_tokens == 0 {
			return Err(Error::Invalid(
				"Home memory Source requires a finite context limit".into(),
			));
		}
		let mut selected = bank.clone();
		if source.scope == SourceScope::Thread {
			selected.participant = None;
		}
		super::memory_context::declare_bank(
			&mut declared,
			selected,
			source.memory,
			source.max_tokens,
		);
	}
	let mut banks = Vec::new();
	for (bank, provider, tokens) in declared {
		if provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			&& provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION
			&& !super::super::repositories::sharing::may_read(lease, thread, &bank).await?
		{
			return Err(Error::Forbidden);
		}
		for action in ["memory.read", "memory.disclose"] {
			if bank.home != home {
				return Err(Error::Forbidden);
			}
			super::super::repositories::units::authorize(lease, &bank, action).await?;
		}
		memory::bank_provider(lease, &bank, &provider).await?;
		let policy = memory::policy(lease, &bank.tenant, &provider).await?;
		let definition = memory::definition(lease, &bank.tenant, &provider, "memory").await?;
		let mut roles = Vec::new();
		for (reference, kind) in policy.role_references() {
			let entry = memory::definition(lease, &bank.tenant, reference, kind).await?;
			if kind == "reranker"
				&& let RerankerConfig::Model { model } =
					serde_json::from_value(entry.config.clone())?
			{
				roles.push(descriptor(
					deployment,
					&memory::definition(lease, &bank.tenant, &model, "model").await?,
				)?);
			}
			let descriptor = descriptor(deployment, &entry)?;
			if !roles.contains(&descriptor) {
				roles.push(descriptor);
			}
		}
		banks.push(NativeBank {
			bank,
			provider: descriptor(deployment, &definition)?,
			roles,
			max_context_tokens: tokens.min(policy.bounds.max_context_tokens),
			cache_max_age_seconds: u64::from(policy.retention.model_result_days) * 86_400,
			cache_max_attempts: policy.bounds.max_retries,
		});
	}
	let revision: i64 = native::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(bank.participant.ok_or(Error::Forbidden)?)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	Ok(NativeBinding {
		selection: selection.clone(),
		generation: generation.cloned(),
		participant: Binding {
			bank,
			participant_revision: revision,
			agent: reference,
			provider: selection.provider.clone(),
		},
		agent: descriptor(deployment, &agent)?,
		banks,
	})
}

pub(crate) async fn stamp(
	store: &Store,
	lease: &mut Lease<'_>,
	binding: &NativeBinding,
) -> Result<String> {
	let current = bind(
		store.deployment.as_str(),
		lease,
		binding.participant.bank.thread,
		&binding.selection,
		binding.generation.as_ref(),
	)
	.await?;
	if &current != binding {
		return Err(Error::RemoteSemantic(
			aidash_domain::semantic::Failure::Configuration,
		));
	}
	// Equality with the freshly bound banks proves they all belong to
	// the Thread locked by bind, including Thread-scoped sources.
	let mut revisions = vec![];
	for declared in &binding.banks {
		let revision = if let Some(id) = repository::bank_id(lease, &declared.bank, false).await? {
			Some(
				native::query_scalar::<i64>(
					&Query::select()
						.column(Alias::new("revision"))
						.from(Alias::new("memory_banks"))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.lock(LockType::Share)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut **lease.tx())
				.await?,
			)
		} else {
			None
		};
		revisions.push((&declared.bank, revision));
	}
	Ok(aidash_domain::registry::rules::digest(
		&json!({"binding":binding,"revisions":revisions,"authority":lease.saved()?}),
	))
}

/// Recall for a remote Run runs Read/Call/Write phases outside any database
/// transaction across embeddings and reranking (ADR 0234). A bank that changed
/// in between conflicts; the recall then runs again from new snapshots.
pub(crate) async fn retrieve(
	runtime: &Federation,
	outside: &mut aidash_application::OutsideTx,
	saved: &memory::SavedLease,
	receiver: &str,
	binding: &NativeBinding,
	operation: &Operation,
	cycle: i32,
	budget: usize,
) -> Result<NativeContext> {
	let mut attempt = 1;
	loop {
		match retrieve_once(
			runtime, outside, saved, receiver, binding, operation, cycle, budget,
		)
		.await
		{
			Err(Error::Conflict(_)) if attempt < memory::MEMORY_READ_ATTEMPTS => attempt += 1,
			result => return result,
		}
	}
}

#[allow(clippy::too_many_arguments)]
async fn retrieve_once(
	runtime: &Federation,
	outside: &mut aidash_application::OutsideTx,
	saved: &memory::SavedLease,
	receiver: &str,
	binding: &NativeBinding,
	operation: &Operation,
	cycle: i32,
	budget: usize,
) -> Result<NativeContext> {
	let thread = binding.participant.bank.thread;
	{
		let mut lease = saved.open(&runtime.store, thread).await?;
		let stamped = stamp(&runtime.store, &mut lease, binding).await;
		saved.drain(&mut lease);
		lease.finish(stamped).await?;
	}
	let mut context = NativeContext { banks: vec![] };
	for declared in &binding.banks {
		let placeholder = NativeRecall {
			bank: declared.bank.clone(),
			provider: declared.provider.entry.clone(),
			recall: Recall::NoSpace,
		};
		let mut trial = context.clone();
		trial.banks.push(placeholder.clone());
		let overhead = serde_json::to_vec(&trial)?.len();
		if overhead > budget {
			return Err(Error::RemoteSemantic(
				aidash_domain::semantic::Failure::ContextBudget,
			));
		}
		let available = (budget - overhead).min(declared.max_context_tokens);
		let recall = if available == 0 {
			Recall::NoSpace
		} else {
			let prepared = {
				let mut lease = saved.open(&runtime.store, thread).await?;
				let loaded = async {
					let policy =
						memory::policy(&mut lease, &declared.bank.tenant, &declared.provider.entry)
							.await?;
					if repository::bank_id(&mut lease, &declared.bank, false)
						.await?
						.is_none()
					{
						return Ok(None);
					}
					let query = RecallQuery {
						text: aidash_domain::semantic::remote::bounded_query(
							&operation.query,
							policy.bounds.max_input_bytes,
						)
						.0,
						time: None,
						kinds: vec![],
						max_tokens: available,
					};
					let digest = aidash_domain::registry::rules::digest(
						&json!({"operation":operation,"bank":declared.bank,"provider":declared.provider,"query":query}),
					);
					let id = memory::request_id(operation.id, &digest)?;
					let models = Models::resolve(
						&runtime.store,
						&mut lease,
						declared.provider.entry.clone(),
						declared.bank.clone(),
						policy.clone(),
						id,
						digest,
						None,
					)
					.await?;
					Ok(Some((policy, query, models)))
				}
				.await;
				saved.drain(&mut lease);
				lease.finish(loaded).await?
			};
			let Some((policy, query, models)) = prepared else {
				context.banks.push(NativeRecall {
					recall: Recall::Empty,
					..placeholder
				});
				if serde_json::to_vec(&context)?.len() > budget {
					return Err(Error::RemoteSemantic(
						aidash_domain::semantic::Failure::ContextBudget,
					));
				}
				continue;
			};
			let mut models = models.resolve_origins(outside).await?;
			// A resume keeps the remote operation ID but opens a new journal
			// cycle, which renews this Home's memory retry ledger (ADR 0057).
			models.cycle = cycle;
			models.remote = Some(super::remote_memory_models::Origin {
				runtime: runtime.clone(),
				receiver: receiver.into(),
				operation: operation.clone(),
				binding: binding.clone(),
			});
			let engine = aidash_application::memory::Engine {
				provider: &declared.provider.entry,
				policy: &policy,
				models: &models,
			};
			let rejoin = memory::Rejoin {
				store: &runtime.store,
				saved,
				bank: &declared.bank,
				provider: &declared.provider.entry,
				permission: "memory.read",
				writes: false,
				policy: &policy,
			};
			let mut delivered = Vec::new();
			let mut phases = crate::apps::knowledge::repositories::memory_scope::NativePhases {
				store: &runtime.store,
				models: &models,
				open: &rejoin,
				delivered: &mut delivered,
				start_keyword_scores: None,
				reopened: false,
			};
			engine
				.recall(outside, &mut phases, &declared.bank, &query)
				.await?
		};
		context.banks.push(NativeRecall {
			recall,
			..placeholder
		});
		if serde_json::to_vec(&context)?.len() > budget {
			return Err(Error::RemoteSemantic(
				aidash_domain::semantic::Failure::ContextBudget,
			));
		}
	}
	Ok(context)
}
