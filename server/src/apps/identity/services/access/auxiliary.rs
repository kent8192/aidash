//! One worker step can reauthorize on several leases. Share only its audit
//! counters. Policy answers and the authority transaction stay on each Access.
use super::{Access, Decision, DecisionOwner, DecisionRow, Evaluation, Pool};
use crate::apps::identity::models::{AuthorizationDecisionCount, CountIncrement};
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;

tokio::task_local! {
	static STEP: Arc<Mutex<Step>>;
}

#[derive(Clone)]
pub(crate) struct StepHandle(Option<Arc<Mutex<Step>>>);

impl StepHandle {
	pub(crate) fn capture() -> Self {
		Self(STEP.try_with(Arc::clone).ok())
	}

	pub(crate) async fn scope<T>(&self, work: impl Future<Output = T>) -> T {
		match &self.0 {
			Some(step) => STEP.scope(step.clone(), work).await,
			None => work.await,
		}
	}
}

/// Enter once per lease attempt, including failure handling. Never expose a
/// lease token in audit history. Dropping this future cannot publish completion.
pub(crate) async fn audit_worker_step<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
	let step = Arc::new(Mutex::new(Step {
		id: Uuid::new_v4(),
		writers: Vec::new(),
	}));
	let result = STEP.scope(step.clone(), work).await;
	for writer in &mut step.lock().await.writers {
		writer.flush(true, &[]).await?;
	}
	result
}

/// Finish any increments before handing off the result of a walk, including
/// when another Node must verify a dependency before the walk itself ends.
pub(crate) async fn before_effect() -> Result<()> {
	if let Ok(step) = STEP.try_with(Arc::clone) {
		for writer in &mut step.lock().await.writers {
			writer.flush(false, &[]).await?;
		}
	}
	Ok(())
}

/// Share the audit transaction with newly coalesced allows at the boundary.
/// The worker's authority transaction remains open throughout the commit.
pub(super) async fn commit_rows(pool: &Pool, tenant: &str, rows: &[DecisionRow]) -> Result<()> {
	if let Ok(step) = STEP.try_with(Arc::clone)
		&& let Some(writer) = step
			.lock()
			.await
			.writers
			.iter_mut()
			.find(|w| w.matches(pool, tenant))
	{
		return writer.flush(false, rows).await;
	}
	commit_batch(pool, tenant, &[], rows).await
}

/// The authority owner may itself hold a conflicting lock. Abort before
/// releasing an effect if the independent writer cannot reach its cursor.
async fn commit_batch(
	pool: &Pool,
	tenant: &str,
	updates: &[(&DecisionRow, CountIncrement)],
	rows: &[DecisionRow],
) -> Result<()> {
	let mut tx = pool.begin_audit(&TenancyScope::tenant(tenant)?).await?;
	AuthorizationDecisionCount::append(&mut *tx, tenant, updates, rows).await?;
	tx.commit().await
}

struct Step {
	id: Uuid,
	writers: Vec<Writer>,
}

/// Never direct audit data to another Cell. Clones of the same pool share
/// their options object for the lifetime of the pool.
struct Writer {
	pool: Pool,
	tenant: String,
	groups: BTreeMap<Key, Group>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Key {
	owner: DecisionOwner,
	subject: String,
	action: String,
	kind: String,
	id: String,
	revision: i64,
	reason: String,
}

impl Key {
	fn new(owner: DecisionOwner, input: &Evaluation, decision: &Decision) -> Self {
		Self {
			owner,
			subject: input.subject.clone(),
			action: input.action.clone(),
			kind: input.resource.kind.clone(),
			id: input.resource.id.clone(),
			revision: decision.revision,
			reason: decision.reason.clone(),
		}
	}
}

struct Group {
	first: DecisionRow,
	next: CountIncrement,
	/// An interrupted commit may still succeed. Until confirmed, retry
	/// exactly the same delta and ordinal, even at the end of the step.
	sending: bool,
}

impl Writer {
	fn matches(&self, pool: &Pool, tenant: &str) -> bool {
		self.tenant == tenant && std::ptr::eq(self.pool.options(), pool.options())
	}

	/// The independent audit connection takes only the Tenant audit lock
	/// and references committed policy history. It never reads worker rows.
	/// Serialize these writes so parallel tools consume one audit slot.
	async fn send(&mut self, rows: &[DecisionRow]) -> Result<()> {
		let updates: Vec<_> = self
			.groups
			.values()
			.filter(|group| group.sending)
			.map(|group| (&group.first, group.next))
			.collect();
		if updates.is_empty() && rows.is_empty() {
			return Ok(());
		}
		commit_batch(&self.pool, &self.tenant, &updates, rows).await?;
		for group in self.groups.values_mut().filter(|group| group.sending) {
			group.sending = false;
			group.next.increment += 1;
			group.next.evaluations = 0;
			group.next.reuses = 0;
		}
		Ok(())
	}

	async fn flush(&mut self, complete: bool, rows: &[DecisionRow]) -> Result<()> {
		if self.groups.values().any(|group| group.sending) {
			self.send(&[]).await?;
		}
		for group in self.groups.values_mut() {
			group.next.complete = complete;
			group.sending = complete || group.next.evaluations != 0 || group.next.reuses != 0;
		}
		self.send(rows).await
	}

	fn observe(
		&mut self,
		step_id: Uuid,
		owner: DecisionOwner,
		input: &Evaluation,
		decision: &Decision,
		reused: bool,
	) -> Result<()> {
		let key = Key::new(owner, input, decision);
		let group = self.groups.entry(key).or_insert_with(|| Group {
			first: DecisionRow {
				owner: Some(owner),
				input: input.clone(),
				decision: decision.clone(),
				coalesced: false,
			},
			next: CountIncrement {
				step_id,
				group_id: Uuid::new_v4(),
				increment: 0,
				evaluations: 0,
				reuses: 0,
				total_evaluations: 0,
				total_reuses: 0,
				complete: false,
			},
			sending: false,
		});
		if reused {
			if group.next.total_evaluations == 0 {
				return Err(Error::Conflict("missing first auxiliary evaluation".into()));
			}
			group.next.reuses += 1;
			group.next.total_reuses += 1;
		} else {
			group.next.evaluations += 1;
			group.next.total_evaluations += 1;
		}
		group.sending = group.next.increment == 0;
		Ok(())
	}
}

impl Access {
	/// Only the explicit auxiliary path can count denials. Ordinary checks,
	/// request refusals and Run stops still go through record().
	pub(super) async fn record_auxiliary(
		&mut self,
		visible: super::drive::VisibleChecks<'_>,
		reused: bool,
	) -> Result<()> {
		let records = visible.records();
		for chain in records {
			self.note_outcome(chain);
		}
		if !self.audit {
			return Ok(());
		}
		let owner = records[0]
			.first()
			.and_then(|(input, _)| self.audit_class(&input.action).0);
		let Some((owner, step)) = owner.zip(STEP.try_with(Arc::clone).ok()) else {
			if !reused {
				for chain in records {
					self.record_rows(chain).await?;
				}
			}
			return Ok(());
		};
		if records
			.into_iter()
			.flatten()
			.any(|(_, decision)| !decision.allowed)
		{
			let mut step = step.lock().await;
			let id = step.id;
			let writer = match step
				.writers
				.iter()
				.position(|writer| writer.matches(&self.pool, &self.identity.tenant))
			{
				Some(index) => &mut step.writers[index],
				None => {
					step.writers.push(Writer {
						pool: self.pool.clone(),
						tenant: self.identity.tenant.clone(),
						groups: BTreeMap::new(),
					});
					step.writers.last_mut().expect("writer just added")
				}
			};
			if writer.groups.values().any(|group| group.sending) {
				self.tx.audit_dependency(writer.send(&[])).await?;
			}
			for (input, decision) in records.into_iter().flatten().filter(|(_, d)| !d.allowed) {
				// Even a repeated subject in one chain must start with exactly
				// one durable evaluation. Other new groups can share a commit.
				if !reused
					&& writer
						.groups
						.get(&Key::new(owner, input, decision))
						.is_some_and(|group| group.sending)
				{
					self.tx.audit_dependency(writer.send(&[])).await?;
				}
				writer.observe(id, owner, input, decision, reused)?;
			}
			self.tx.audit_dependency(writer.send(&[])).await?;
		}
		if !reused {
			let allowed: Vec<_> = records
				.into_iter()
				.flatten()
				.filter(|(_, d)| d.allowed)
				.cloned()
				.collect();
			self.record_rows(&allowed).await?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::policy::Resource;
	use serde_json::json;
	use std::collections::BTreeSet;

	#[test]
	fn auxiliary_denials_are_distinct_by_owner_subject_action_resource_revision_and_reason() {
		let id = Uuid::new_v4();
		let owner = DecisionOwner::Run(id);
		let input = Evaluation {
			subject: "reader".into(),
			action: "node.administer".into(),
			resource: Resource {
				tenant: "acme".into(),
				kind: "node".into(),
				id: "primary".into(),
				attributes: json!({}),
			},
			environment: json!({}),
		};
		let decision = Decision {
			allowed: false,
			reason: "explicit_deny".into(),
			matched_policies: vec!["private".into()],
			effective_roles: BTreeSet::new(),
			revision: 2,
		};
		let mut groups = BTreeSet::new();
		assert!(groups.insert(Key::new(owner, &input, &decision)));
		assert!(!groups.insert(Key::new(owner, &input, &decision)));
		assert!(groups.insert(Key::new(DecisionOwner::RemoteGrant(id), &input, &decision)));
		assert!(groups.insert(Key::new(
			DecisionOwner::Run(Uuid::new_v4()),
			&input,
			&decision
		)));
		for changed in [
			Evaluation {
				subject: "helper".into(),
				..input.clone()
			},
			Evaluation {
				action: "node.use".into(),
				..input.clone()
			},
			Evaluation {
				resource: Resource {
					id: "other".into(),
					..input.resource.clone()
				},
				..input.clone()
			},
			Evaluation {
				resource: Resource {
					kind: "thread".into(),
					..input.resource.clone()
				},
				..input.clone()
			},
		] {
			assert!(groups.insert(Key::new(owner, &changed, &decision)));
		}
		for changed in [
			Decision {
				revision: 3,
				..decision.clone()
			},
			Decision {
				reason: "no_matching_allow".into(),
				..decision.clone()
			},
		] {
			assert!(groups.insert(Key::new(owner, &input, &changed)));
		}
	}
}
