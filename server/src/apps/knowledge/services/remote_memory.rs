//! Home-issued native memory mappings retain current participant, role and disclosure authority.
use super::native_memory as memory;
use crate::apps::{
	identity::repositories::execution_settings,
	knowledge::repositories::{access::Lease, native_memory as repository},
	registry::repositories::bindings::system_definition,
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native, store::Store};
use aidash_domain::{
	memory::*,
	registry::{AgentConfig, EntityRef, Entry, bindings::QualifiedRef},
	semantic::remote::{NativeBank, NativeBinding, NativeOrigin, NativeRequest, Provider},
	tool::{
		preinstalled::{MemoryGroup, Preinstalled},
		providers::ToolDescriptor,
	},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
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

/// Every declaration for the same exact bank/provider contributes its cap.
fn declare_bank(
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

/// The Home participant is a logical Agent, not an executing Run. Its role
/// configuration has no snapshot operations. Resolve only the Internal
/// Preinstalled lookups here, including the current Tenant switch and
/// installed declarations, without admitting an unrelated model or Tool.
async fn lookup_enabled(
	lease: &mut Lease<'_>,
	tenant: &str,
	deployment: &str,
	reference: &EntityRef,
	config: &AgentConfig,
) -> Result<bool> {
	let agent = QualifiedRef {
		registry_deployment: deployment.into(),
		id: reference.id.clone(),
		version: reference.version.clone(),
	};
	let disabled =
		execution_settings::disabled_preinstalled_tools(&mut **lease.tx(), tenant).await?;
	let candidates = config.definition().participant_lookups(&agent, &disabled);
	if candidates.is_empty() {
		return Ok(false);
	}
	for target in candidates {
		// Internal tools are exempt from Catalog Approval. The current subject's
		// Registry restrictions and policy still apply to their exact revisions.
		let reference = target.local();
		let installed = match lease.access() {
			Some(access) => {
				crate::authorization::catalog::entry(access, &reference, "registry.read").await
			}
			None => system_definition(&mut **lease.tx(), deployment, &reference).await,
		};
		let entry = match installed {
			Err(Error::NotFound(_)) => return Ok(false),
			result => result?,
		};
		let descriptor: ToolDescriptor = serde_json::from_value(entry.config)?;
		if descriptor.preinstalled() != Some(Preinstalled::Internal(MemoryGroup::Lookup))
			|| descriptor.registry_deployment != deployment
			|| QualifiedRef::builtin(deployment, &descriptor.operation) != target
			|| !descriptor.narrow.scope.is_empty()
			|| !descriptor.narrow.limits.is_empty()
			|| descriptor.transport.is_some()
			|| !crate::tool::builtins().contains_key(&descriptor.operation)
		{
			return Ok(false);
		}
	}
	Ok(true)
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
	let mut auth_query = Query::select();
	auth_query
		.column(Alias::new("tenant"))
		.from(Alias::new("authorization_threads"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
	let tenant: String = lock_order::scalar_one(
		lease.tx().as_mut(),
		LockResource::AuthorizationThreads,
		vec![LockKey::Uuid(thread)],
		LockMode::Share,
		None,
		auth_query,
	)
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
	let template_bank = Bank {
		home: home.into(),
		tenant,
		thread,
		participant: Some(selection.participant),
	};
	// Discover the participant's Agent and declared banks before locking any
	// `memory_participants` row (2730), so banks (2660) always lock in canonical
	// rank order.
	let preview = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(selection.participant)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	if preview.try_get::<i64>("revision")? != selection.expected_revision {
		return Err(Error::Conflict("Home logical participant changed".into()));
	}
	let reference = EntityRef {
		id: preview.try_get("agent_id")?,
		version: preview.try_get("agent_version")?,
	};
	let agent = memory::definition(lease, &template_bank.tenant, &reference, "agent").await?;
	let config = super::super::repositories::bindings::configuration(
		lease,
		&template_bank.tenant,
		&agent,
		deployment,
	)
	.await?;
	if config.memory.as_ref() != Some(&selection.provider)
		|| !lookup_enabled(
			lease,
			&template_bank.tenant,
			deployment,
			&reference,
			&config,
		)
		.await?
	{
		return Err(Error::Conflict(
			"selected Home logical Agent does not enable this memory provider".into(),
		));
	}
	let mut bank = template_bank.clone();
	let generated_id = if let Some(origin) = generation {
		aidash_domain::nodes::NodeAddress::parse(&origin.node_id)?;
		if origin.node_id == home || origin.intent_id.is_nil() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let id = super::super::repositories::remote_participants::participant_id(
			&template_bank,
			origin,
		)?;
		bank.participant = Some(id);
		Some(id)
	} else {
		None
	};
	let mut declared = vec![(bank.clone(), selection.provider.clone(), usize::MAX)];
	// The published bank has no authored Registry Source. Both banks go through
	// the same sharing, read and disclosure checks below.
	declare_bank(
		&mut declared,
		Bank {
			participant: None,
			..bank.clone()
		},
		selection.provider.clone(),
		usize::MAX,
	);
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
		declare_bank(&mut declared, selected, source.memory, source.max_tokens);
	}
	// Lock all existing memory_banks (2660) in ID order before any
	// memory_participants (2730).
	let mut raw_bank_ids = Vec::new();
	if let Some(id) = repository::bank_id(lease, &template_bank, false).await? {
		raw_bank_ids.push(id);
	}
	for (declared_bank, _, _) in &declared {
		if let Some(id) = repository::bank_id(lease, declared_bank, false).await? {
			raw_bank_ids.push(id);
		}
	}
	let existing_bank_ids: lock_order::SortedIds<Uuid> = raw_bank_ids.into_iter().collect();
	for id in existing_bank_ids.iter().copied() {
		let keys = vec![LockKey::Uuid(id)];
		let behavior = lock_order::late(lease.tx(), LockResource::MemoryBanks, &keys);
		let mut bank_query = Query::select();
		bank_query
			.column(Alias::new("id"))
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col("id").eq(Expr::value(id)));
		lock_order::query_optional(
			lease.tx().as_mut(),
			LockResource::MemoryBanks,
			keys,
			LockMode::Share,
			behavior,
			bank_query,
			None,
		)
		.await?;
	}
	// Lock `selection.participant` and any generated participant in ascending
	// UUID order at rank 2730, then revalidate the unlocked preview fields.
	if let (Some(origin), Some(gen_id)) = (generation, generated_id) {
		if gen_id < selection.participant {
			bank = super::super::repositories::remote_participants::issue(
				lease,
				&template_bank,
				&reference,
				origin,
			)
			.await?;
			lock_selection(lease, selection, &reference).await?;
		} else {
			lock_selection(lease, selection, &reference).await?;
			bank = super::super::repositories::remote_participants::issue(
				lease,
				&template_bank,
				&reference,
				origin,
			)
			.await?;
		}
	} else {
		lock_selection(lease, selection, &reference).await?;
	}
	// Authorize after memory_banks (2660) and memory_participants (2730) are all
	// locked in canonical order.
	for action in ["memory.participant.use"] {
		if template_bank.home != home {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		super::super::repositories::units::authorize(lease, &template_bank, action).await?;
	}
	let mut banks = Vec::new();
	for (bank, provider, tokens) in declared {
		memory::require_builtin(&provider)?;
		if !super::super::repositories::sharing::may_read(lease, thread, &bank).await? {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
			));
		}
		for action in ["memory.read", "memory.disclose"] {
			if bank.home != home {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			super::super::repositories::units::authorize(lease, &bank, action).await?;
		}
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
	// orm-query-exception: `lock_order` adds the row lock to this query
	let mut rev_query = Query::select();
	rev_query
		.column(Alias::new("revision"))
		.from(Alias::new("memory_participants"))
		.and_where(Expr::col("id").eq(Expr::value(bank.participant.ok_or(
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope),
		)?)));
	let revision: i64 = lock_order::scalar_one(
		lease.tx().as_mut(),
		LockResource::MemoryParticipants,
		vec![LockKey::Uuid(bank.participant.ok_or(
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope),
		)?)],
		LockMode::Share,
		None,
		rev_query,
	)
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

async fn lock_selection(
	lease: &mut Lease<'_>,
	selection: &NativeRequest,
	reference: &EntityRef,
) -> Result<()> {
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_participants"))
		.and_where(Expr::col("id").eq(Expr::value(selection.participant)));
	let row = lock_order::query_one(
		lease.tx().as_mut(),
		LockResource::MemoryParticipants,
		vec![LockKey::Uuid(selection.participant)],
		LockMode::Share,
		None,
		query,
	)
	.await?;
	if row.try_get::<i64>("revision")? != selection.expected_revision
		|| row.try_get::<String>("agent_id")? != reference.id
		|| row.try_get::<String>("agent_version")? != reference.version
	{
		return Err(Error::Conflict("Home logical participant changed".into()));
	}
	Ok(())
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
	.await?
	.pinned_by(binding);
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
			let mut rev_query = Query::select();
			rev_query
				.column(Alias::new("revision"))
				.from(Alias::new("memory_banks"))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			Some(
				lock_order::scalar_one::<i64>(
					lease.tx().as_mut(),
					LockResource::MemoryBanks,
					vec![LockKey::Uuid(id)],
					LockMode::Share,
					None,
					rev_query,
				)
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn duplicate_source_caps_restrict_private_and_shared_banks_in_any_order() {
		let private = Bank {
			home: "aidash://home".into(),
			tenant: "acme".into(),
			thread: uuid::Uuid::now_v7(),
			participant: Some(uuid::Uuid::now_v7()),
		};
		let provider = EntityRef {
			id: "memory".into(),
			version: "1.0.0".into(),
		};
		for initial in [2048, usize::MAX] {
			for caps in [[80, 20], [20, 80]] {
				let mut declared = vec![(private.clone(), provider.clone(), initial)];
				let mut shared = private.clone();
				shared.participant = None;
				for cap in caps {
					declare_bank(&mut declared, private.clone(), provider.clone(), cap);
					declare_bank(&mut declared, shared.clone(), provider.clone(), cap / 2);
				}
				assert_eq!(
					declared,
					vec![
						(private.clone(), provider.clone(), 20),
						(shared, provider.clone(), 10)
					]
				);
				let other = EntityRef {
					id: "other".into(),
					version: "1.0.0".into(),
				};
				declare_bank(&mut declared, private.clone(), other.clone(), 50);
				assert_eq!(declared.len(), 3);
				assert_eq!(declared[2], (private.clone(), other, 50));
			}
		}
	}
}
