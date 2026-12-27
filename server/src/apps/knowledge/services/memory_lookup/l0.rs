//! Run-shape-aware L0 `INDEX.md` injection and live hydration
//! with per-delivered-entry Read Recheck dependencies (ADR 0241 and ADR 0242).
use super::{
	Reader, db, document_lookup_disabled, node_allowed, reads_shared, scope_allowed, with_step_memo,
};
use crate::apps::identity::{models::AuthorizationThread, services::execution};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_application::ports::execution::StartMemory;
use aidash_domain::{
	Run, Task,
	memory::{
		documents::{INDEX_PATH, IndexAllocation, MemoryScope, PersonalOwner, ProvenanceRef},
		l0::{
			DeliveredDocument, RunMemoryShape, ScopedIndexCandidate, TRUNCATION_NOTE,
			entry_provenance, pack_l0_indexes, parse_index_entries, task_requests_share_intended,
			uses_builtin_memory_l0,
		},
	},
	nodes::NodeAddress,
	policy::SubjectKind,
	registry::bindings::BindingSnapshot,
	semantic::remote::Binding as RemoteSemanticBinding,
	tool::conductor,
};
use reinhardt::query::{Alias, Expr, ExprTrait, Query};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

pub(crate) async fn start_l0(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	task: &Task,
) -> Result<Option<StartMemory>> {
	with_step_memo(async {
		let mut access =
			execution::required_access_for_run(outside, store, &run.metadata(), true).await?;
		let result = start_l0_in(&mut access, run, task).await;
		access.finish(result).await
	})
	.await
}

pub(crate) async fn start_l0_in(
	access: &mut Access,
	run: &Run,
	task: &Task,
) -> Result<Option<StartMemory>> {
	execution::memory_run_check(access, &run.metadata()).await?;
	let Some(snapshot) = run.context.binding_snapshot.as_deref() else {
		return Ok(None);
	};
	if !uses_builtin_memory_l0(snapshot) {
		return Ok(None);
	}
	let tenant = access.identity.tenant.clone();
	if document_lookup_disabled(&mut **access.tx, &tenant, Some(snapshot)).await? {
		return Ok(None);
	}
	let share_intended =
		run.context.share_intended || task_requests_share_intended(&task.requirements);
	let shape = classify_local_shape(access, run, task, share_intended).await?;
	let packed = fetch_and_pack(access, Reader::Run(run.id), &shape).await?;
	Ok(Some(StartMemory {
		sources: vec![],
		documents: packed.documents,
		content: packed.content,
	}))
}

pub(crate) async fn hydrate_l0(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	with_step_memo(async {
		let mut access =
			execution::required_access_for_run(outside, store, &run.metadata(), true).await?;
		let result = hydrate_l0_in(&mut access, run, documents).await;
		access.finish(result).await
	})
	.await
}

pub(crate) async fn hydrate_l0_in(
	access: &mut Access,
	run: &Run,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	execution::memory_run_check(access, &run.metadata()).await?;
	let tenant = access.identity.tenant.clone();
	if document_lookup_disabled(
		&mut **access.tx,
		&tenant,
		run.context.binding_snapshot.as_deref(),
	)
	.await?
	{
		return Ok(json!({"status": "disabled"}));
	}
	hydrate_documents(access, Reader::Run(run.id), None, false, documents).await
}

pub(crate) async fn remote_start_l0(
	store: &Store,
	access: &mut Access,
	grant: Uuid,
	snapshot: Option<&BindingSnapshot>,
) -> Result<Option<StartMemory>> {
	with_step_memo(async {
		if let Some(pin) = snapshot
			&& !uses_builtin_memory_l0(pin)
		{
			return Ok(None);
		}
		let tenant = access.identity.tenant.clone();
		let saved: Option<Value> = crate::database::lock_order::late::scalar_optional(
			&mut **access.tx,
			crate::database::lock_order::LockResource::AuthorizationRemoteGrants,
			vec![crate::database::lock_order::LockKey::Uuid(grant)],
			crate::database::lock_order::LockMode::Share,
			Query::select()
				.column(Alias::new("semantic"))
				.from(Alias::new("authorization_remote_grants"))
				.and_where(Expr::col("id").eq(Expr::value(grant)))
				.to_owned(),
		)
		.await?;
		let Some(saved) = saved else {
			return Ok(None);
		};
		let semantic: RemoteSemanticBinding = serde_json::from_value(saved)?;
		if semantic.native().is_none() {
			return Ok(None);
		}
		if document_lookup_disabled(&mut **access.tx, &tenant, snapshot).await? {
			if db::fixed_start(&mut **access.tx, &tenant, grant)
				.await?
				.is_none()
			{
				db::fix_start(&mut **access.tx, &tenant, grant, &[]).await?;
			}
			return Ok(None);
		}
		let mut lease = crate::semantic::service::Lease::Inherited(access);
		let binding = super::super::remote_memory::tools::binding(store, &mut lease, grant).await?;
		let bank = binding.write_bank();
		for action in ["memory.read", "memory.disclose"] {
			crate::apps::knowledge::repositories::units::authorize(&mut lease, bank, action)
				.await?;
		}
		// The grant's private partition is only read on request (ADR 0241).
		if !reads_shared(&binding) {
			return Ok(None);
		}
		start_grant(access, grant, bank).await.map(Some)
	})
	.await
}

/// What the Run of a grant gets at its start from the shared memory of its Home.
/// The caller has checked that the grant may read `bank`. A request that is sent
/// again gets the rows of the first one, as far as the Run may still read them.
/// Rows that the index got since are never added.
pub(crate) async fn start_grant(
	access: &mut Access,
	grant: Uuid,
	bank: &aidash_domain::memory::Bank,
) -> Result<StartMemory> {
	let tenant = access.identity.tenant.clone();
	let reader = Reader::Grant(grant);
	if let Some(documents) = db::fixed_start(&mut **access.tx, &tenant, grant).await? {
		let content = hydrate_documents(access, reader, Some(bank), false, &documents).await?;
		return Ok(StartMemory {
			sources: vec![],
			documents,
			content,
		});
	}
	let home = NodeAddress::parse(&bank.home)?;
	let node_authorized = node_allowed(access, &home.node).await?;
	let shape = RunMemoryShape::RemoteGrant {
		node: home.node,
		node_authorized,
	};
	let packed = fetch_and_pack(access, reader, &shape).await?;
	// A Run keeps its own delivery in its Context Journal. A grant's Run lives
	// on another host, so the Home has to remember what it sent.
	db::fix_start(&mut **access.tx, &tenant, grant, &packed.documents).await?;
	Ok(StartMemory {
		sources: vec![],
		documents: packed.documents,
		content: packed.content,
	})
}

pub(crate) async fn remote_hydrate_l0(
	store: &Store,
	access: &mut Access,
	grant: Uuid,
	snapshot: Option<&BindingSnapshot>,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	with_step_memo(async {
		let tenant = access.identity.tenant.clone();
		if document_lookup_disabled(&mut **access.tx, &tenant, snapshot).await? {
			return Ok(json!({"status": "disabled"}));
		}
		let mut lease = crate::semantic::service::Lease::Inherited(access);
		let binding = super::super::remote_memory::tools::binding(store, &mut lease, grant).await?;
		let bank = binding.write_bank().clone();
		for action in ["memory.read", "memory.disclose"] {
			crate::apps::knowledge::repositories::units::authorize(&mut lease, &bank, action)
				.await?;
		}
		let shared_authorized = reads_shared(&binding);
		hydrate_documents(
			access,
			Reader::Grant(grant),
			Some(&bank),
			!shared_authorized,
			documents,
		)
		.await
	})
	.await
}

async fn classify_local_shape(
	access: &mut Access,
	run: &Run,
	task: &Task,
	share_intended: bool,
) -> Result<RunMemoryShape> {
	let account = &access.identity;
	let tenant = account.tenant.clone();
	let subject = account.subject.clone();
	let current = AuthorizationThread::owner_in(
		&mut **access.tx,
		run.thread_id,
		&tenant,
		true,
		Some(&subject),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let meta = db::thread_l0_meta(&mut **access.tx, &tenant, run.thread_id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	// Incoming federated Thread must never leak this host's Personal L0.
	if meta.incoming_admission.is_some() {
		return Ok(RunMemoryShape::Collaborative {
			node: run.node.clone(),
		});
	}
	// Duty Runs always use their own `(duty_id, thread_generation)` partition
	// (ADR 0145), isolated from the requester's individual Personal memory.
	if let Some(duty_id) = current.duty_id {
		let duty_thread = db::duty_thread_id(&mut **access.tx, &tenant, duty_id)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		return Ok(RunMemoryShape::Duty {
			node: run.node.clone(),
			duty_id,
			thread_generation: PersonalOwner::duty_thread_generation(duty_thread),
		});
	}
	if run.agent_id == conductor::ID
		|| meta.node_readable
		|| meta.card_thread_id.is_some()
		|| meta.created_by != subject
		|| (meta.conducted && task.parent_id.is_some())
	{
		return Ok(RunMemoryShape::Collaborative {
			node: run.node.clone(),
		});
	}
	let resource = access.thread(run.thread_id).await?;
	let other_people = access.snapshot.bundle.subjects.iter().any(|(id, person)| {
		id != &subject
			&& person.enabled
			&& person.kind == SubjectKind::User
			&& access
				.snapshot
				.bundle
				.evaluate(&access.evaluation(id, &resource, "thread.read"))
				.allowed
	});
	if other_people {
		return Ok(RunMemoryShape::Collaborative {
			node: run.node.clone(),
		});
	}
	Ok(RunMemoryShape::Individual {
		node: run.node.clone(),
		subject,
		share_intended,
	})
}

async fn fetch_and_pack(
	access: &mut Access,
	reader: Reader,
	shape: &RunMemoryShape,
) -> Result<aidash_domain::memory::l0::PackedL0> {
	let tenant = access.identity.tenant.clone();
	let mut scopes = Vec::new();
	for scope in shape.scopes() {
		if let MemoryScope::Node(node) = &scope
			&& !node_allowed(access, node).await?
		{
			continue;
		}
		scopes.push(scope);
	}
	let indexes = db::index_documents(&mut **access.tx, &tenant, &scopes).await?;
	let revisions: Vec<_> = indexes
		.iter()
		.map(|(_, doc)| (doc.id, doc.revision))
		.collect();
	let (rows, authority) = proofs(access, &tenant, &revisions).await?;
	let mut candidates = Vec::new();
	for (scope, doc) in indexes {
		let rows = rows
			.get(&(doc.id, doc.revision))
			.map_or(&[][..], Vec::as_slice);
		let entries: Vec<_> = parse_index_entries(&doc.body)
			.into_iter()
			.filter_map(|entry| {
				let proofs = entry_provenance(&entry, rows);
				authority
					.permits(&access.subjects, Some(&scope), &proofs)
					.then_some((entry, proofs))
			})
			.collect();
		if !entries.is_empty() {
			candidates.push(ScopedIndexCandidate {
				document_id: doc.id,
				revision: doc.revision,
				scope,
				path: doc.path,
				entries,
				omitted_count: doc.omitted_count,
			});
		}
	}
	let packed = pack_l0_indexes(candidates, IndexAllocation::default());
	for (doc, proofs) in packed
		.documents
		.iter()
		.zip(packed.provenance_per_document.iter())
	{
		db::record(
			&mut **access.tx,
			&tenant,
			reader,
			doc.document_id,
			doc.revision,
			&doc.scope,
			proofs,
		)
		.await?;
	}
	Ok(packed)
}

/// Every provenance row of these index revisions, and the current authority over
/// all of them at once. An index has hundreds of rows, so a query per row would
/// delay the start of the Run.
async fn proofs(
	access: &mut Access,
	tenant: &str,
	revisions: &[(Uuid, i64)],
) -> Result<(HashMap<(Uuid, i64), Vec<db::Proof>>, db::Authority)> {
	let rows = db::provenance_entries(&mut **access.tx, tenant, revisions).await?;
	let refs: Vec<ProvenanceRef> = rows.values().flatten().map(|(_, r)| *r).collect();
	let authority = super::live::LiveSources::default()
		.authority(access, &refs)
		.await?;
	Ok((rows, authority))
}

pub(crate) async fn hydrate_documents(
	access: &mut Access,
	reader: Reader,
	remote: Option<&aidash_domain::memory::Bank>,
	forbid_shared: bool,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	let tenant = access.identity.tenant.clone();
	// The receiver sends this list, so the Home's own record of the rows that the
	// grant got at its start decides. Anything else goes through `memory_read`.
	let mut starts = if let Reader::Grant(grant) = reader {
		db::fixed_start(&mut **access.tx, &tenant, grant)
			.await?
			.unwrap_or_default()
	} else {
		vec![]
	};
	let mut found = Vec::new();
	let mut prior_truncated = false;
	for delivered in documents {
		if matches!(reader, Reader::Run(_)) {
			prior_truncated |= delivered.truncated;
		}
		if forbid_shared && matches!(delivered.scope, MemoryScope::Tenant | MemoryScope::Node(_)) {
			continue;
		}
		if !scope_allowed(access, reader, remote, &delivered.scope).await? {
			continue;
		}
		if delivered.path != INDEX_PATH {
			continue;
		}
		let (entries, omitted_count) = if matches!(reader, Reader::Grant(_)) {
			// A participant's own memory is only read on request (ADR 0241).
			if matches!(delivered.scope, MemoryScope::Personal(_)) {
				continue;
			}
			let Some(at) = starts.iter().position(|start| {
				start.scope == delivered.scope
					&& start.document_id == delivered.document_id
					&& start.revision == delivered.revision
			}) else {
				continue;
			};
			let start = starts.swap_remove(at);
			let entries: BTreeSet<usize> = delivered
				.entry_indices
				.iter()
				.copied()
				.filter(|index| start.entry_indices.contains(index))
				.collect();
			prior_truncated |= start.truncated;
			(entries, start.omitted_count)
		} else {
			(
				delivered.entry_indices.iter().copied().collect(),
				delivered.omitted_count,
			)
		};
		let Some(index) = db::index_at_revision(
			&mut **access.tx,
			&tenant,
			&delivered.scope,
			delivered.document_id,
			delivered.revision,
		)
		.await?
		else {
			continue;
		};
		found.push((delivered, index, entries, omitted_count));
	}
	let revisions: Vec<_> = found
		.iter()
		.map(|(delivered, ..)| (delivered.document_id, delivered.revision))
		.collect();
	let (rows, authority) = proofs(access, &tenant, &revisions).await?;
	let mut candidates = Vec::new();
	for (delivered, index, entries, omitted_count) in found {
		let rows = rows
			.get(&(delivered.document_id, delivered.revision))
			.map_or(&[][..], Vec::as_slice);
		let entries: Vec<_> = parse_index_entries(&index.body)
			.into_iter()
			.filter(|entry| entries.contains(&entry.index))
			.filter_map(|entry| {
				let proofs = entry_provenance(&entry, rows);
				// A row without sources cannot prove that the withdrawal which
				// retired this index spared it.
				let unproven = proofs.is_empty() && index.retired;
				(!unproven && authority.permits(&access.subjects, Some(&delivered.scope), &proofs))
					.then_some((entry, proofs))
			})
			.collect();
		if !entries.is_empty() {
			candidates.push(ScopedIndexCandidate {
				document_id: delivered.document_id,
				revision: delivered.revision,
				scope: delivered.scope.clone(),
				path: delivered.path.clone(),
				entries,
				omitted_count,
			});
		}
	}
	let mut content = pack_l0_indexes(candidates, IndexAllocation::default()).content;
	if prior_truncated && content["status"] == "ready" {
		content["truncated"] = json!(true);
		if content.get("truncation_note").is_none() {
			content["truncation_note"] = json!(TRUNCATION_NOTE);
		}
	}
	Ok(content)
}
