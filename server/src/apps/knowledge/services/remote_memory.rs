//! Home-issued native memory mappings retain current participant, role and disclosure authority.
use super::native_memory as memory;
use crate::apps::knowledge::repositories::{access::Lease, native_memory as repository};
use crate::{Error, Result, database::native, store::Store};
use aidash_domain::{
	memory::*,
	registry::{EntityRef, Entry},
	semantic::remote::{NativeBinding, NativeOrigin, NativeRequest, Provider},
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

use aidash_domain::semantic::remote::NativeBank;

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
