//! Whether a step may still use the definitions its Run was admitted with.
use super::{Access, WorkerAuthority};
use crate::{Error, Result, apps::identity::repositories::catalog::NativeCatalog, domain::Run};
use aidash_application::{
	OutsideTx,
	authorization::{execution::guard::definition_changed, refusal_note},
	ports::bindings::{BindingAuthority, BindingDemand},
};
use aidash_domain::{
	ForbiddenReason,
	registry::{
		EntityRef,
		bindings::{ResolvedBinding, memory_defaults},
		rules::digest,
	},
};

/// What every check decides: whether the Run may read the definition.
const READ: &str = "registry.read";

pub(super) struct SnapshotAuthority {
	pub(super) authority: WorkerAuthority,
	pub(super) run: Run,
}

impl SnapshotAuthority {
	fn acts_for(&self, run: &Run) -> aidash_application::Result<()> {
		if run.id == self.run.id {
			Ok(())
		} else {
			Err(aidash_application::Error::ForbiddenBecause(
				ForbiddenReason::WrongScope,
			))
		}
	}
}

#[async_trait::async_trait]
impl BindingAuthority for SnapshotAuthority {
	async fn refresh(&self, outside: &mut OutsideTx, run: &Run) -> aidash_application::Result<()> {
		self.acts_for(run)?;
		aidash_application::authorization::tools::refresh(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, run),
		)
		.await?;
		Ok(())
	}

	async fn check(
		&self,
		outside: &mut OutsideTx,
		run: &Run,
		binding: &ResolvedBinding,
	) -> aidash_application::Result<()> {
		self.acts_for(run)?;
		let mut phase = self.authority.phase(outside).await?;
		let result = usable(
			&mut crate::bootstrap::catalog_scope(&mut phase),
			binding,
			BindingDemand::Required,
		)
		.await;
		phase.finish(result).await.map_err(Into::into)
	}

	async fn available<'a>(
		&self,
		outside: &mut OutsideTx,
		run: &Run,
		bindings: Vec<(&'a ResolvedBinding, BindingDemand)>,
	) -> aidash_application::Result<Vec<&'a ResolvedBinding>> {
		self.acts_for(run)?;
		if bindings.is_empty() {
			return Ok(vec![]);
		}
		let mut phase = self.authority.phase(outside).await?;
		let result = all_usable(&mut phase, bindings).await;
		phase.finish(result).await.map_err(Into::into)
	}
}

/// Check `bindings` in one transaction. A refusal is no database error, so the
/// transaction goes on with the next Binding, and a denied read is audited by
/// itself at once.
async fn all_usable<'a>(
	access: &mut Access,
	bindings: Vec<(&'a ResolvedBinding, BindingDemand)>,
) -> Result<Vec<&'a ResolvedBinding>> {
	let named = |metadata: bool| -> Vec<EntityRef> {
		bindings
			.iter()
			.filter(|(binding, demand)| {
				binding.identity.registry_deployment == access.node_id
					&& (*demand == BindingDemand::Metadata) == metadata
			})
			.map(|(binding, _)| binding.identity.local())
			.collect()
	};
	let (deciders, references) = (named(true), named(false));
	let mut catalog = crate::bootstrap::catalog_scope(access)
		.for_batch(READ, &references, &deciders)
		.await?;
	let mut available = Vec::with_capacity(bindings.len());
	for (binding, demand) in bindings {
		let check = usable(&mut catalog, binding, demand);
		if demand == BindingDemand::Optional {
			// What refused it is not why a later part of the step is refused.
			let (checked, _) = refusal_note::scoped(check).await;
			if matches!(checked, Err(Error::ForbiddenBecause(_))) {
				continue;
			}
			checked?;
		} else {
			check.await?;
		}
		available.push(binding);
	}
	Ok(available)
}

/// Whether the current definition of `binding` meets `demand` and is still the
/// one that its Run pinned.
async fn usable(
	catalog: &mut NativeCatalog<'_>,
	binding: &ResolvedBinding,
	demand: BindingDemand,
) -> Result<()> {
	if binding.identity.registry_deployment != catalog.0.node_id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let reference = binding.identity.local();
	let current = match demand {
		BindingDemand::Metadata => catalog.metadata(&reference).await?,
		BindingDemand::Optional | BindingDemand::Required => {
			aidash_application::authorization::catalog::entry(catalog, &reference, READ).await?
		}
	};
	let current = memory_defaults::as_pinned(current, &binding.definition);
	// The snapshot has proven that `binding.digest` is the digest of
	// `binding.definition`, so an equal definition needs no second hash.
	if current != binding.definition && digest(&serde_json::to_value(&current)?) != binding.digest {
		return Err(definition_changed(&reference).into());
	}
	if demand != BindingDemand::Metadata {
		crate::marketplace::check_pinned(catalog.0, &current).await?;
	}
	Ok(())
}

#[cfg(test)]
#[path = "binding_authority/tests.rs"]
mod tests;
