//! Run-shape-aware L0 `INDEX.md` / `MEMORY.md` injection and live hydration
//! with per-delivered-entry Read Recheck dependencies (ADR 0217 and ADR 0218).
use super::{Reader, db, lookup_disabled, node_allowed, participant, scope_allowed};
use crate::apps::identity::{models::AuthorizationThread, services::execution};
use crate::{Error, Result, authorization::access::Access, database::native, store::Store};
use aidash_application::ports::execution::StartMemory;
use aidash_domain::{
	Run, Task,
	memory::{
		documents::{IndexAllocation, MemoryScope, PersonalOwner},
		l0::{
			DeliveredDocument, RunMemoryShape, ScopedIndexCandidate, entry_provenance,
			pack_l0_indexes, parse_index_entries, task_requests_share_intended,
			uses_builtin_memory_l0,
		},
	},
	nodes::NodeAddress,
	policy::SubjectKind,
	registry::bindings::BindingSnapshot,
	semantic::remote::Binding as RemoteSemanticBinding,
	tool::conductor,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use uuid::Uuid;

const TRUNCATION_NOTE: &str = "Truncated in reverse priority (Personal -> Node -> Tenant) to fit the 1,500-token L0 ceiling; use memory_list, memory_grep, or memory_read for additional entries.";

pub(crate) async fn start_l0(store: &Store, run: &Run, task: &Task) -> Result<Option<StartMemory>> {
	let mut access = execution::access_for_run(store, &run.metadata(), true)
		.await?
		.ok_or(Error::Forbidden)?;
	let result = start_l0_in(&mut access, run, task).await;
	access.finish(result).await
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
	if lookup_disabled(&mut **access.tx, &tenant, Some(snapshot)).await? {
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
	store: &Store,
	run: &Run,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	let mut access = execution::access_for_run(store, &run.metadata(), true)
		.await?
		.ok_or(Error::Forbidden)?;
	let result = hydrate_l0_in(&mut access, run, documents).await;
	access.finish(result).await
}

pub(crate) async fn hydrate_l0_in(
	access: &mut Access,
	run: &Run,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	execution::memory_run_check(access, &run.metadata()).await?;
	let tenant = access.identity.tenant.clone();
	if lookup_disabled(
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
	share_intended: bool,
) -> Result<Option<StartMemory>> {
	if let Some(pin) = snapshot
		&& !uses_builtin_memory_l0(pin)
	{
		return Ok(None);
	}
	let tenant = access.identity.tenant.clone();
	if lookup_disabled(&mut **access.tx, &tenant, snapshot).await? {
		return Ok(None);
	}
	let saved: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("semantic"))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("id").eq(Expr::value(grant)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let Some(saved) = saved else {
		return Ok(None);
	};
	let semantic: RemoteSemanticBinding = serde_json::from_value(saved)?;
	if semantic.native().is_none() {
		return Ok(None);
	}
	let mut lease = crate::semantic::service::Lease::Inherited(access);
	let binding = super::super::remote_memory::tools::binding(store, &mut lease, grant).await?;
	let bank = binding.write_bank();
	for action in ["memory.read", "memory.disclose"] {
		crate::apps::knowledge::repositories::units::authorize(&mut lease, bank, action).await?;
	}
	let participant_authorized = binding
		.read_banks()
		.iter()
		.any(|source| source.bank == *bank);
	let shared_authorized = binding
		.read_banks()
		.iter()
		.any(|source| source.bank.participant.is_none());
	if !participant_authorized && !shared_authorized {
		return Ok(None);
	}
	let home = NodeAddress::parse(&bank.home)?;
	let owner = participant(bank)?;
	let PersonalOwner::RemoteParticipant {
		home_node,
		participant,
	} = owner
	else {
		return Err(Error::Forbidden);
	};
	let node_authorized = shared_authorized && node_allowed(access, &home.node).await?;
	let shape = RunMemoryShape::RemoteGrant {
		home_node,
		node: home.node,
		participant,
		shared_authorized,
		node_authorized,
		share_intended: share_intended || !participant_authorized,
	};
	let packed = fetch_and_pack(access, Reader::Grant(grant), &shape).await?;
	Ok(Some(StartMemory {
		sources: vec![],
		documents: packed.documents,
		content: packed.content,
	}))
}

pub(crate) async fn remote_hydrate_l0(
	store: &Store,
	access: &mut Access,
	grant: Uuid,
	snapshot: Option<&BindingSnapshot>,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	let tenant = access.identity.tenant.clone();
	if lookup_disabled(&mut **access.tx, &tenant, snapshot).await? {
		return Ok(json!({"status": "disabled"}));
	}
	let mut lease = crate::semantic::service::Lease::Inherited(access);
	let binding = super::super::remote_memory::tools::binding(store, &mut lease, grant).await?;
	let bank = binding.write_bank().clone();
	for action in ["memory.read", "memory.disclose"] {
		crate::apps::knowledge::repositories::units::authorize(&mut lease, &bank, action).await?;
	}
	let shared_authorized = binding
		.read_banks()
		.iter()
		.any(|source| source.bank.participant.is_none());
	hydrate_documents(
		access,
		Reader::Grant(grant),
		Some(&bank),
		!shared_authorized,
		documents,
	)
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
	.ok_or(Error::Forbidden)?;
	let meta = db::thread_l0_meta(&mut **access.tx, &tenant, run.thread_id)
		.await?
		.ok_or(Error::Forbidden)?;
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
			.ok_or(Error::Forbidden)?;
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
	let recovery = access.tx.try_native_mut()?.pool().memory_recovery();
	if let Some(recovery) = &recovery {
		recovery.require_serving()?;
	}
	let mut candidates = Vec::new();
	for scope in shape.scopes() {
		if let MemoryScope::Node(node) = &scope
			&& !node_allowed(access, node).await?
		{
			continue;
		}
		let Some(doc) = db::index_document(&mut **access.tx, &tenant, &scope).await? else {
			continue;
		};
		let rows = db::provenance_entries(&mut **access.tx, &tenant, doc.id, doc.revision).await?;
		let mut entries = Vec::new();
		for entry in parse_index_entries(&doc.body) {
			let proofs = entry_provenance(&entry, &rows);
			if db::authorized(
				&mut **access.tx,
				&tenant,
				&access.subjects,
				&scope,
				&proofs,
				recovery.as_deref(),
			)
			.await?
			{
				entries.push((entry, proofs));
			}
		}
		if !entries.is_empty() {
			candidates.push(ScopedIndexCandidate {
				document_id: doc.id,
				revision: doc.revision,
				scope,
				path: doc.path,
				entries,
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

async fn hydrate_documents(
	access: &mut Access,
	reader: Reader,
	remote: Option<&aidash_domain::memory::Bank>,
	forbid_shared: bool,
	documents: &[DeliveredDocument],
) -> Result<Value> {
	let tenant = access.identity.tenant.clone();
	let recovery = access.tx.try_native_mut()?.pool().memory_recovery();
	if let Some(recovery) = &recovery {
		recovery.require_serving()?;
	}
	let mut candidates = Vec::new();
	let mut prior_truncated = false;
	for delivered in documents {
		prior_truncated |= delivered.truncated;
		if forbid_shared && matches!(delivered.scope, MemoryScope::Tenant | MemoryScope::Node(_)) {
			continue;
		}
		if !scope_allowed(access, reader, remote, &delivered.scope).await? {
			continue;
		}
		let Some(body) = db::document_body_at_revision(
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
		let rows = db::provenance_entries(
			&mut **access.tx,
			&tenant,
			delivered.document_id,
			delivered.revision,
		)
		.await?;
		let mut entries = Vec::new();
		for entry in parse_index_entries(&body) {
			if !delivered.entry_indices.contains(&entry.index) {
				continue;
			}
			let proofs = entry_provenance(&entry, &rows);
			if db::authorized(
				&mut **access.tx,
				&tenant,
				&access.subjects,
				&delivered.scope,
				&proofs,
				recovery.as_deref(),
			)
			.await?
			{
				entries.push((entry, proofs));
			}
		}
		if !entries.is_empty() {
			candidates.push(ScopedIndexCandidate {
				document_id: delivered.document_id,
				revision: delivered.revision,
				scope: delivered.scope.clone(),
				path: delivered.path.clone(),
				entries,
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
