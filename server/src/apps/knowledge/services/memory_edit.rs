//! Host side of ADR 0217. Only the authenticated human answer adapters can
//! finish a proposal. A model-supplied approval-shaped prompt is insufficient.
use crate::{
	Error, Result,
	apps::{
		identity::repositories::{execution_settings, remote_commands::humans},
		knowledge::{
			models::memory_documents::MemoryDocument as Document,
			repositories::{
				access::Lease,
				memory_documents::{Address, phase2},
				memory_edit::{self as repo, Reader},
			},
		},
	},
	authorization::access::Access,
	store::Store,
};
use aidash_domain::{
	HumanRequest, Run,
	memory::{
		documents::{DocumentKind, MemoryScope, PersonalOwner},
		edit::{Amend, Operation, Proposal, Target},
	},
	registry::rules::digest,
	tool::{KnowledgeRefusal, Settlement, preinstalled::MemoryGroup},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
struct Confirmation {
	document_id: Uuid,
	revision: i64,
	target_scope: MemoryScope,
	stable_section_id: String,
	before: String,
	exact_wording: String,
	previous_applicability: Option<String>,
	applicability: Option<String>,
	action: Proposal,
	author: String,
	edit: Amend,
}

const PREFIX: &str = "Confirm this Built-in Memory verification change?\n";

async fn authority(access: &mut Access, scope: &MemoryScope) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let settings = execution_settings::get(&mut **access.tx, &tenant).await?;
	if MemoryGroup::Edit.disabled(&settings.disabled_preinstalled_tools, &[]) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let (kind, id, node) = match scope {
		MemoryScope::Personal(PersonalOwner::Subject(owner))
			if owner == &access.identity.subject =>
		{
			("personal", owner.as_str(), None)
		}
		MemoryScope::Personal(PersonalOwner::RemoteParticipant { participant, .. }) => {
			("personal", participant.as_str(), None)
		}
		MemoryScope::Personal(_) => {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		MemoryScope::Node(node) => {
			access.use_node(node.clone()).await?;
			("node", node.as_str(), Some(node.as_str()))
		}
		MemoryScope::Tenant => ("tenant", tenant.as_str(), None),
	};
	let resource = access.resource(
		"memory",
		format!("{kind}/{id}"),
		json!({"scope":kind,"node":node,"shared":kind!="personal","owner":id}),
	);
	access.require(&resource, "memory.write").await
}

pub(crate) async fn local(
	store: &Store,
	access: &mut Access,
	run: &Run,
	edit: &Amend,
) -> Result<Value> {
	if !run.is_local(store.deployment.as_str())
		|| run.agent_id == aidash_domain::tool::conductor::ID
		|| run
			.context
			.standing_instructions
			.as_ref()
			.is_some_and(|s| !s.duty.trim().is_empty())
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let scope = match edit.scope {
		Target::Personal => {
			MemoryScope::Personal(PersonalOwner::Subject(access.identity.subject.clone()))
		}
		Target::Tenant => MemoryScope::Tenant,
		Target::Node => MemoryScope::Node(edit.node.clone().unwrap_or_else(|| run.node.clone())),
	};
	repo::ensure_interactive(&mut **access.tx, run.thread_id, Some(run.task_id)).await?;
	let local = Origin::Local(run);
	apply(store, access, local, scope, edit).await
}

async fn participant(
	store: &Store,
	access: &mut Access,
	grant: Uuid,
) -> Result<(MemoryScope, Uuid)> {
	let mut lease = Lease::Inherited(access);
	let binding = super::remote_memory::tools::binding(store, &mut lease, grant, false).await?;
	if !binding.writes_private_bank() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let bank = binding.write_bank();
	crate::apps::knowledge::repositories::units::authorize(&mut lease, bank, "memory.write")
		.await?;
	Ok((
		MemoryScope::Personal(PersonalOwner::RemoteParticipant {
			home_node: bank.home.clone(),
			participant: bank
				.participant
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				))?
				.to_string(),
		}),
		bank.thread,
	))
}

pub(crate) async fn remote(
	store: &Store,
	access: &mut Access,
	grant: Uuid,
	admission: Uuid,
	edit: &Amend,
) -> Result<Value> {
	if edit.scope != Target::Personal {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let (scope, thread) = participant(store, access, grant).await?;
	repo::ensure_interactive(&mut **access.tx, thread, None).await?;
	apply(
		store,
		access,
		Origin::Remote {
			grant,
			admission,
			thread,
		},
		scope,
		edit,
	)
	.await
}

enum Origin<'a> {
	Local(&'a Run),
	Remote {
		grant: Uuid,
		admission: Uuid,
		thread: Uuid,
	},
}

async fn apply(
	store: &Store,
	access: &mut Access,
	origin: Origin<'_>,
	scope: MemoryScope,
	edit: &Amend,
) -> Result<Value> {
	edit.validate()?;
	authority(access, &scope).await?;
	let tenant = &access.identity.tenant;
	let subject = &access.identity.subject;
	let local = matches!(origin, Origin::Local(_));
	let (run, thread, grant) = match origin {
		Origin::Local(run) => (run.id, run.thread_id, None),
		Origin::Remote {
			grant,
			admission,
			thread,
		} => (admission, thread, Some(grant)),
	};
	let reader = Reader {
		tenant,
		subject,
		run,
		thread,
		grant,
	};
	let tx = &mut *access.tx;
	let address = Address {
		tenant,
		scope: &scope,
		path: &edit.path,
	};
	// These change what the index shows, so they rewrite it with the document.
	let reindex = edit.operation != Operation::ProposeVerification
		&& (matches!(
			edit.operation,
			Operation::Create | Operation::MarkSuperseded
		) || edit.summary.is_some());
	let known = address.find(&mut **tx, false).await?;
	let inputs = repo::inputs(tx, &reader, &scope, known.as_ref()).await?;
	let existing = repo::lock(tx, &address, known.as_ref(), reindex).await?;
	let revision = existing.as_ref().map_or(0, |d| d.revision);
	let unchanged =
		known.map(|d| (d.id, d.revision)) == existing.as_ref().map(|d| (d.id, revision));
	let mut doc = existing
		.unwrap_or_else(|| address.new_document(DocumentKind::Topic, edit.path.as_str(), ""));
	let key = digest(&json!(edit.idempotency_key));
	let receipt = &doc.metadata.0["receipts"][&key];
	let section = edit.section();
	if !receipt.is_null() {
		if receipt["digest"] != digest(&json!(edit)) {
			// The remote command route answers 409, so only a local call is typed.
			return Err(if local {
				Error::ToolRefused(KnowledgeRefusal::MemoryIdempotencyReused.boxed())
			} else {
				Error::Conflict("memory idempotency key reused with different input".into())
			});
		}
		return Ok(
			json!({"document_id":doc.id,"revision":receipt["revision"],"section_id":section,"replayed":true}),
		);
	}
	if revision != edit.expected_revision {
		return Ok(KnowledgeRefusal::MemoryRevisionConflict {
			current_revision: revision,
		}
		.receipt(Settlement::Rejected));
	}
	let active = repo::active(tx, &doc, true).await?;
	if !unchanged || !inputs.covers(tx, &doc, &active).await? {
		return Err(if local {
			Error::ToolRefused(KnowledgeRefusal::MemoryChanged.boxed())
		} else {
			changed()
		});
	}
	let old = active.iter().find(|a| a.section == section);
	let body = edit.preview(&doc.body, old.is_some(), Utc::now().date_naive())?;
	if edit.operation == Operation::ProposeVerification {
		let preview = Confirmation {
			document_id: doc.id,
			revision,
			target_scope: scope.clone(),
			stable_section_id: section,
			before: edit.wording(&doc.body)?.into(),
			exact_wording: edit.wording(&body)?.into(),
			previous_applicability: old.map(|a| a.row.applicability.clone()),
			applicability: edit.applicability.clone(),
			action: edit.proposal.unwrap_or(Proposal::Promote),
			author: subject.clone(),
			edit: edit.clone(),
		};
		let prompt = format!("{PREFIX}{}", serde_json::to_string_pretty(&preview)?);
		let request_key = format!("memory-verification:{run}:{}:{key}", doc.id);
		let request = match origin {
			Origin::Local(run) => {
				store
					.human_request_in(tx, run, "APPROVAL_REQUIRED", &prompt, &request_key)
					.await?
			}
			Origin::Remote {
				grant,
				admission,
				thread,
			} => {
				humans::create_in(
					tx,
					grant,
					admission,
					thread,
					"APPROVAL_REQUIRED",
					&prompt,
					&request_key,
				)
				.await?
			}
		};
		if let Some(response) = request.response {
			return Ok(json!({"response":response}));
		}
		// The binding lives only on the locked document, never in model arguments.
		doc.metadata.0["pending_verification"][request.id.to_string()] =
			json!(digest(&json!([run, grant, prompt])));
		repo::save(&mut **tx, &doc).await?;
		return Ok(json!({"human_request_id":request.id,"status":"pending_verification"}));
	}
	repo::persist(tx, &mut doc, body, &reader, inputs, edit, None).await?;
	if reindex {
		phase2::rebuild_index(tx, tenant, &scope).await?;
	}
	Ok(json!({"document_id":doc.id,"revision":doc.revision,"section_id":section}))
}

fn changed() -> Error {
	Error::Conflict("Memory changed. Re-read and propose the change again.".into())
}

/// Called inside the human.answer transaction, after authentication and the
/// first successful answer. Automatic decisions and worker replies do not enter.
pub(crate) async fn confirmed(
	store: &Store,
	access: &mut Access,
	request: &HumanRequest,
	grant: Option<Uuid>,
) -> Result<()> {
	if request.kind != "APPROVAL_REQUIRED"
		|| request.response.as_ref() != Some(&json!({"approved":true}))
	{
		return Ok(());
	}
	let Some(text) = request.prompt.strip_prefix(PREFIX) else {
		return Ok(());
	};
	let Ok(preview) = serde_json::from_str::<Confirmation>(text) else {
		return Ok(());
	};
	let actor = access.identity.subject.clone();
	if request.answered_by.as_deref() != Some(actor.as_str())
		|| access.subjects.as_slice() != [actor.as_str()]
		|| !access
			.snapshot
			.bundle
			.subjects
			.get(&actor)
			.is_some_and(|s| s.kind == aidash_domain::policy::SubjectKind::User)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let scope = &preview.target_scope;
	if let Some(id) = grant {
		let (home, thread) = participant(store, access, id).await?;
		if home != *scope || thread != request.thread_id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
	} else if matches!(
		scope,
		MemoryScope::Personal(PersonalOwner::RemoteParticipant { .. })
	) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	authority(access, scope).await?;
	let reader = Reader {
		tenant: &access.identity.tenant,
		subject: &preview.author,
		run: request.run_id,
		thread: request.thread_id,
		grant,
	};
	let tx = &mut *access.tx;
	let edit = &preview.edit;
	let address = Address {
		tenant: reader.tenant,
		scope,
		path: &edit.path,
	};
	let current = |doc: &Document| {
		doc.id == preview.document_id
			&& doc.revision == preview.revision
			&& doc.revision == edit.expected_revision
	};
	let known = address
		.find(&mut **tx, false)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if !current(&known) {
		return Err(changed());
	}
	let inputs = repo::inputs(tx, &reader, scope, Some(&known)).await?;
	let mut doc =
		repo::lock(tx, &address, Some(&known), true)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
	if !current(&doc) {
		return Err(changed());
	}
	let bound = digest(&json!([request.run_id, grant, request.prompt]));
	if doc.metadata.0["pending_verification"][request.id.to_string()] != bound
		|| edit.operation != Operation::ProposeVerification
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let active = repo::active(tx, &doc, true).await?;
	if !inputs.covers(tx, &doc, &active).await? {
		return Err(changed());
	}
	let protected = active.iter().any(|a| a.section == edit.section());
	let body = edit.preview(&doc.body, protected, Utc::now().date_naive())?;
	if edit.wording(&doc.body)? != preview.before || edit.wording(&body)? != preview.exact_wording {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let confirmation = Some((actor.as_str(), active));
	repo::persist(tx, &mut doc, body, &reader, inputs, edit, confirmation).await?;
	phase2::rebuild_index(tx, reader.tenant, scope).await
}
