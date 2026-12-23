//! Memory tools of a Run that a Remote Grant started, served by its Home (ADR 0126, 0139).
//!
//! The banks come from the Home's saved binding of the grant, revalidated against the Home's
//! current state, and never from the request. A recall reads the published Thread bank and
//! the Agent's participant bank; a write goes only to the participant bank. The operation id
//! of a call is derived from the admission and the call's key, so a resumed Run asks the same
//! operation again (ADR 0057).
use super::super::native_memory as memory;
use crate::apps::knowledge::repositories::{
	access::Lease, native_memory as repository, remote_memory_reads, units,
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result, store::Store};
use aidash_domain::{
	memory::{Change, Evidence, Recall, RecallQuery, Unit, Verification},
	semantic::{
		Failure,
		remote::{Binding as Semantic, NativeBinding, NativeContext, NativeRecall},
	},
};
use reinhardt::query::{Alias, Expr, ExprTrait, Query};
use uuid::Uuid;

struct RecallSelection {
	units: Vec<Unit>,
	bytes: usize,
	budget: usize,
	truncated: bool,
}

impl RecallSelection {
	fn new(budget: usize) -> Result<Self> {
		// Protect the tool result's byte budget, including the Ready envelope and Unit delimiters.
		let bytes =
			serde_json::to_vec(&memory::Outcome::Recall(Recall::Ready { units: vec![] }))?.len();
		Ok(Self {
			units: Vec::new(),
			bytes,
			budget,
			truncated: false,
		})
	}

	fn keep(&mut self, unit: &Unit) -> Result<bool> {
		let size = serde_json::to_vec(unit)?.len() + usize::from(!self.units.is_empty());
		if self.bytes.saturating_add(size) > self.budget {
			self.truncated = true;
			return Ok(false);
		}
		self.bytes += size;
		self.units.push(unit.clone());
		Ok(true)
	}

	fn finish(self) -> Result<serde_json::Value> {
		let outcome = memory::Outcome::Recall(if self.units.is_empty() {
			Recall::Empty
		} else {
			Recall::Ready { units: self.units }
		});
		let mut result = serde_json::to_value(outcome)?;
		if self.truncated {
			result["truncated"] = serde_json::json!(true);
		}
		Ok(result)
	}
}

/// The grant's native binding, still current on the Home.
pub(crate) async fn binding(
	store: &Store,
	lease: &mut Lease<'_>,
	grant: Uuid,
	exclusive_thread: bool,
) -> Result<NativeBinding> {
	let mut query = Query::select();
	query
		.column(Alias::new("semantic"))
		.from(Alias::new("authorization_remote_grants"))
		.and_where(Expr::col("id").eq(Expr::value(grant)));
	let saved: Option<serde_json::Value> = lock_order::scalar_optional(
		lease.tx().as_mut(),
		LockResource::AuthorizationRemoteGrants,
		vec![LockKey::Uuid(grant)],
		LockMode::Share,
		None,
		query,
	)
	.await?;
	let semantic: Semantic = serde_json::from_value(saved.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?)?;
	let binding = semantic
		.native()
		.ok_or_else(|| Error::Invalid("this Remote Grant carries no Home memory".into()))?
		.clone();
	let current = super::bind_mode(
		store.deployment.as_str(),
		lease,
		binding.participant.bank.thread,
		&binding.selection,
		binding.generation.as_ref(),
		exclusive_thread,
	)
	.await?
	.pinned_by(&binding);
	if current != binding {
		return Err(Error::RemoteSemantic(Failure::Invalidated));
	}
	Ok(binding)
}

fn operation_id(admission: Uuid, key: &str, bank: &aidash_domain::memory::Bank) -> Result<Uuid> {
	memory::request_id(
		admission,
		&format!("remote-tool:{key}:{}:{:?}", bank.thread, bank.participant),
	)
}

/// A recall or a reflection. A recall merges what both banks return, within the call's token
/// budget, and records each returned Unit against the grant so a later change to it withdraws
/// what the Run consumed, as for the Run's starting context.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn recall(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &memory::SavedLease,
	grant: Uuid,
	admission: Uuid,
	key: &str,
	query: RecallQuery,
	reflect: bool,
) -> Result<serde_json::Value> {
	let binding = saved
		.scoped(outside, store, Uuid::nil(), async |lease| {
			binding(store, lease, grant, false).await
		})
		.await?;
	if reflect {
		// A reflection is the Agent's own synthesis over its participant bank.
		let declared = binding
			.read_banks()
			.iter()
			.find(|declared| declared.bank == *binding.write_bank())
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		saved
			.scoped(outside, store, declared.bank.thread, async |lease| {
				units::authorize(lease, &declared.bank, "memory.disclose").await
			})
			.await?;
		let outcome = memory::operate_in(
			store,
			outside,
			saved,
			memory::Operation {
				operation_id: operation_id(admission, key, &declared.bank)?,
				provider: declared.provider.entry.clone(),
				bank: declared.bank.clone(),
				action: memory::Action::Reflect { query },
			},
			None,
		)
		.await?;
		return Ok(serde_json::to_value(outcome)?);
	}
	let mut candidates = Vec::new();
	let mut context = NativeContext { banks: vec![] };
	for declared in binding.read_banks() {
		let own = declared.bank == *binding.write_bank();
		let read = async {
			saved
				.scoped(outside, store, declared.bank.thread, async |lease| {
					units::authorize(lease, &declared.bank, "memory.read").await?;
					units::authorize(lease, &declared.bank, "memory.disclose").await
				})
				.await?;
			memory::operate_in(
				store,
				outside,
				saved,
				memory::Operation {
					operation_id: operation_id(admission, key, &declared.bank)?,
					provider: declared.provider.entry.clone(),
					bank: declared.bank.clone(),
					action: memory::Action::Recall {
						query: query.clone(),
					},
				},
				None,
			)
			.await
		}
		.await;
		let outcome = match read {
			Ok(outcome) => outcome,
			// A published bank this chain may not read is left out; the Agent's own bank is not.
			Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) if !own => {
				continue;
			}
			Err(error) => return Err(error),
		};
		let recall = match outcome {
			memory::Outcome::Recall(recall) => recall,
			_ => Recall::Empty,
		};
		if let Recall::Ready { units } = &recall {
			candidates.extend(units.iter().cloned());
		}
		context.banks.push(NativeRecall {
			bank: declared.bank.clone(),
			provider: declared.provider.entry.clone(),
			recall,
		});
	}
	// Prefer Units without Deletion Marks, then keep each that fits the byte budget.
	candidates.sort_by_key(|unit| !unit.deletion_marks.is_empty());
	let mut selected = RecallSelection::new(query.max_tokens)?;
	for unit in &candidates {
		selected.keep(unit)?;
	}
	for item in &mut context.banks {
		if let Recall::Ready { units } = &mut item.recall {
			units.retain(|unit| selected.units.iter().any(|selected| selected.id == unit.id));
			if units.is_empty() {
				item.recall = Recall::Empty;
			}
		}
	}
	if !selected.units.is_empty() {
		saved
			.scoped(outside, store, binding.write_bank().thread, async |lease| {
				let capacity = remote_memory_reads::capacity(lease, &binding).await?;
				remote_memory_reads::record(lease.tx(), grant, &binding, &context, capacity).await
			})
			.await?;
	}
	selected.finish()
}

/// A write, to the Agent's participant bank only. The Home holds no Journal of a Run that
/// executes elsewhere, so a change whose evidence is that Journal is refused with its reason
/// instead of failing inside the write; built-in memory facts need exactly that evidence.
pub(crate) async fn mutate(
	store: &Store,
	lease: &mut Lease<'_>,
	grant: Uuid,
	admission: Uuid,
	key: &str,
	changes: &[Change],
) -> Result<Vec<Unit>> {
	let binding = binding(store, lease, grant, true).await?;
	if !binding.writes_private_bank() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let mutation = aidash_domain::memory::Mutation {
		operation_id: memory::request_id(admission, key)?,
		provider: binding.participant.provider.clone(),
		bank: binding.write_bank().clone(),
		changes: changes.to_vec(),
	};
	repository::lock_thread(lease, mutation.bank.thread, true).await?;
	let held = memory::hold_mutation(lease, &mutation, None).await?;
	memory::scope(store, lease, &mutation.bank, "memory.write").await?;
	memory::bank_provider(lease, &mutation.bank, &mutation.provider).await?;
	let policy = memory::policy(lease, &mutation.bank.tenant, &mutation.provider).await?;
	let projection = held.preload_projection(lease, &mutation, &policy).await?;
	let builtin = mutation.provider.id
		== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& mutation.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	let model_status = if builtin {
		Verification::Recorded
	} else {
		Verification::Unverified
	};
	for change in &mutation.changes {
		if let Change::Add { content, .. } | Change::Correct { content, .. } = change {
			if content.verification != model_status {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			if builtin
				|| content.evidence.iter().any(
					|source| matches!(source, Evidence::JournalRange { run_id, .. } if *run_id == admission),
				) {
				return Err(Error::Invalid(
					"this Home does not hold the Journal of a Run that executes on another Node, so it cannot verify Journal evidence for a memory write".into(),
				));
			}
		}
		if let Change::Correct { id, .. } | Change::Delete { id, .. } = change {
			let existing = units::require(lease, *id, true).await?;
			if existing.bank != mutation.bank {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			if existing.content.verification != model_status {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
		}
	}
	memory::validate_direct_mutation(lease, &mutation, &policy).await?;
	repository::mutate_by_agent(lease, &mutation, &policy.bounds, projection).await
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::memory::{Bank, Content, Kind, Learning};

	fn unit(index: u128) -> Unit {
		let now = chrono::DateTime::from_timestamp(0, 0).unwrap();
		Unit {
			id: Uuid::from_u128(index),
			bank: Bank {
				home: "home".into(),
				tenant: "tenant".into(),
				thread: Uuid::from_u128(1),
				participant: None,
			},
			revision: 1,
			content: Content {
				mental_model: None,
				text: format!("Unit {index}"),
				kind: Kind::World,
				learning: Learning::Fact,
				verification: Verification::default(),
				occurred: None,
				entities: vec![],
				evidence: vec![],
				links: vec![],
			},
			learned_at: now,
			updated_at: now,
			deleted: false,
			stale: false,
			deletion_marks: vec![],
		}
	}

	#[test]
	fn recall_marks_the_byte_cut_and_keeps_more_than_eight_units_when_they_fit() {
		let units: Vec<_> = (1..=9).map(unit).collect();
		let expected = memory::Outcome::Recall(Recall::Ready {
			units: units.clone(),
		});
		let binding_bytes = serde_json::to_vec(&expected).unwrap().len();
		let mut selection = RecallSelection::new(binding_bytes).unwrap();
		for unit in &units {
			assert!(selection.keep(unit).unwrap());
		}
		assert!(!selection.keep(&unit(10)).unwrap());
		let mut result = selection.finish().unwrap();
		assert_eq!(
			result.as_object_mut().unwrap().remove("truncated"),
			Some(serde_json::json!(true))
		);
		assert_eq!(result, serde_json::to_value(expected).unwrap());
	}
}
