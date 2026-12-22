//! A local Entry Point may consume inputs of a received Conductor. Home must
//! answer before we hold the child lease. Only the current, locked receiver
//! authority can make that answer usable.
use crate::{
	Error, Result,
	apps::{
		execution::models::RunInput,
		identity::repositories::{node_registrations, peer_admission, peer_mappings},
		knowledge::repositories::receiver_caches,
		workspaces::repositories::conducted,
	},
	authorization::{
		Authorization,
		access::{Access, BorrowedAccess},
		execution::conductor::teams,
		identity::{SubjectIdentity, require_live_subject},
	},
	database::native,
	federation::Federation,
};
use aidash_application::{
	authorization::peer::{admission, mappings},
	ports::authorization::peer::PeerInspectionScope,
};
use aidash_domain::{
	Run, RunMetadata,
	federation::execution::{Described, Description, admission::Record},
	nodes::{NodeAddress, NodeName},
	policy::identifier,
	tenancy::TenantName,
};
use uuid::Uuid;

pub(crate) struct Prepared {
	run: Uuid,
	receiver: NodeName,
	source: String,
	grant: Uuid,
	reply: aidash_application::Result<Described>,
}

fn pinned(record: &Record, run: &RunMetadata) -> Result<Description> {
	let description: Description = serde_json::from_value(record.description.clone())?;
	if !record.matches_run(run, &description) || record.node != run.node {
		return Err(Error::Forbidden);
	}
	Ok(description)
}

/// The callback can itself inspect this deployment, including in process.
/// Release the discovery read before asking. A missing or replaced admission
/// cannot transfer this reply to another worker.
pub(crate) async fn prepare(f: &Federation, run: &Run) -> Result<Option<Box<Prepared>>> {
	if !run.is_local(f.store.deployment.as_str()) {
		return Ok(None);
	}
	let scope = f.store.run_tenancy(run.id).await?;
	let candidate = f
		.store
		.pool
		.scoped(&scope, async |tx| {
			let Some((card, id)) = teams::node_input_candidate(&mut **tx, &run.metadata()).await?
			else {
				return Ok(None);
			};
			if conducted::receiving_thread(&mut **tx, id).await? != Some(card)
				|| !receiver_caches::readable(tx, id).await?
			{
				return Ok(None);
			}
			let parent = RunInput::read_run(&mut **tx, id).await?;
			discover(&mut **tx, &parent.metadata()).await
		})
		.await?;
	match candidate {
		Some(record) => Ok(Some(describe(f, record).await)),
		None => Ok(None),
	}
}

pub(crate) async fn discover(
	db: impl native::Executor,
	run: &RunMetadata,
) -> Result<Option<Record>> {
	let record = peer_admission::record_in(db, run.id).await?;
	if let Some(record) = &record {
		pinned(record, run)?;
	}
	Ok(record)
}

pub(crate) async fn describe(f: &Federation, record: Record) -> Box<Prepared> {
	let Record {
		id: run,
		node: receiver,
		source_node: source,
		grant_id: grant,
		..
	} = record;
	let reply = admission::described(
		&crate::bootstrap::peer_admission_repository(f),
		&receiver,
		&source,
		grant,
	)
	.await;
	Box::new(Prepared {
		run,
		receiver,
		source,
		grant,
		reply,
	})
}

/// Re-resolve the Peer Mapping before taking the policy and credential locks.
/// The mapping and registration are then checked again under their own locks.
/// A same-Tenant sibling instead uses the source subject and must pass node.use.
async fn mapped_in<'a>(
	f: &Federation,
	owner: &'a mut Access,
	receiver: &NodeName,
	description: &Description,
	retire: &mut Option<Uuid>,
) -> aidash_application::Result<BorrowedAccess<'a>> {
	let source = NodeAddress::parse(&description.source_node)?;
	let subject = description.source_subject.as_str();
	identifier(subject)?;
	let tenant = TenantName::new(owner.identity.tenant.clone())?;
	let tx = owner.tx.native_mut();
	if node_registrations::name_tenant(&mut **tx, receiver.as_str())
		.await?
		.as_deref()
		!= Some(tenant.as_str())
	{
		return Err(aidash_application::Error::Forbidden);
	}
	let sibling = source.deployment == f.config.deployment
		&& node_registrations::name_tenant(&mut **tx, source.node.as_str())
			.await?
			.ok_or_else(|| aidash_application::Error::NotFound("node not found".into()))?
			== tenant.as_str();
	let (mapping, credential_id, local) = if sibling {
		(None, Uuid::nil(), subject.to_owned())
	} else {
		let mapping = peer_mappings::resolved_in(&mut **tx, &tenant, receiver, &source, subject)
			.await?
			.ok_or(aidash_application::Error::Forbidden)?;
		let local = peer_mappings::credential_subject_in(&mut **tx, &mapping)
			.await?
			.ok_or(aidash_application::Error::Forbidden)?;
		let credential = mapping.credential_id;
		(Some(mapping), credential, local)
	};
	let identity = SubjectIdentity {
		http_session: None,
		credential_id,
		tenant: tenant.to_string(),
		subject: local,
	};
	let snapshot = Authorization::load(tx, &identity.tenant).await?;
	let mut reader = owner.borrow_recipient(&identity, snapshot)?;
	let checked: aidash_application::Result<()> = async {
		let access = &mut *reader;
		access.set_node(receiver.clone());
		if let Some(mapping) = mapping {
			if let Some(id) = identity.removed_binding_in(&mut access.tx).await? {
				*retire = Some(id);
				return Err(aidash_application::Error::Forbidden);
			}
			identity
				.lock_under_policy(&mut access.tx, &access.snapshot)
				.await
				.map_err(|error| mappings::authority_error(error.into()))?;
			mappings::check_mapping(
				peer_mappings::AccessScope { access },
				&f.config.deployment,
				&tenant,
				receiver,
				&source,
				subject,
				&mapping,
			)
			.await?;
		} else {
			require_live_subject(&mut **access.tx, &access.snapshot, subject)
				.await
				.map_err(|error| mappings::authority_error(error.into()))?;
			mappings::same_tenant(
				peer_mappings::AccessScope {
					access: &mut *access,
				},
				&source,
				subject,
			)?;
			access.use_node(receiver.clone()).await?;
		}
		Ok(())
	}
	.await;
	if let Err(error) = checked {
		reader.finish_borrow().await?;
		return Err(error);
	}
	Ok(reader)
}

async fn worker_lease_in(
	f: &Federation,
	owner: &mut Access,
	run: &RunMetadata,
	prepared: Option<Box<Prepared>>,
	retire: &mut Option<Uuid>,
) -> Result<()> {
	if !receiver_caches::readable(&mut owner.tx, run.id).await? {
		return Err(Error::RemoteSemantic(
			aidash_domain::semantic::Failure::Invalidated,
		));
	}
	let stored = peer_admission::record_in(&mut **owner.tx, run.id)
		.await?
		.ok_or_else(|| {
			Error::from(
				aidash_application::authorization::worker_entry::unliftable_refusal(
					"require_node_inputs",
					"the Run that admitted this Node's inputs holds no lease",
				),
			)
		})?;
	let original = pinned(&stored, run)?;
	let prepared = prepared
		.filter(|proof| {
			proof.run == run.id
				&& proof.receiver == stored.node
				&& proof.source == run.home_node
				&& proof.grant == stored.grant_id
		})
		.ok_or(Error::Forbidden)?;
	let classify = |error| admission::worker_lease_error(&original, error);
	let Described {
		description,
		corpus_digest,
	} = prepared.reply.map_err(classify)?;
	admission::validate_receiver(
		f.config.deployment.as_str(),
		&stored.node,
		&run.home_node,
		&description,
	)
	.map_err(classify)?;
	let mut reader = mapped_in(f, owner, &stored.node, &description, retire)
		.await
		.map_err(classify)?;
	let result: Result<()> = async {
		let mut scope =
			crate::bootstrap::peer_inspection_scope(f, &mut reader, stored.node.clone());
		admission::check_receiver(&mut scope, &run.home_node, &description)
			.await
			.map_err(|error| classify(scope.access.named(error.into()).into()))?;
		// Keep the original SKIP LOCKED update ahead of the admission SHARE.
		if stored.with_tool_request(&description)?.is_some() {
			let identity = scope.identity();
			let subjects = scope.subjects().to_vec();
			peer_admission::save_tool_request(
				&mut **scope.access.tx,
				run.id,
				&identity,
				&subjects,
				&description,
			)
			.await?;
		}
		admission::bind_receiver_worker(&mut scope, run, &description, corpus_digest)
			.await
			.map_err(|error| scope.access.named(error.into()))?;
		if run.agent_id == aidash_domain::tool::conductor::ID {
			let root = conducted::received_root(scope.access, run.id)
				.await?
				.ok_or(Error::Forbidden)?;
			scope.access.context["thread_id"] = serde_json::json!(root.thread_id);
		}
		Ok(())
	}
	.await;
	reader.finish_borrow().await?;
	result
}

/// Keep cleanup outside the borrowed future. Even a rejected resume must
/// release the worker locks before erasing quotations or retiring an Identity.
pub(crate) struct RecheckFailure {
	pub(crate) error: Error,
	pub(crate) erase_run: Option<crate::domain::RunMetadata>,
	pub(crate) retire_binding: Option<Uuid>,
}

/// Borrowed counterpart of [`require`] for `Access::scoped` callers.
pub(crate) async fn check_in(
	f: &Federation,
	owner: &mut Access,
	id: Uuid,
	prepared: Option<Box<Prepared>>,
) -> std::result::Result<(), RecheckFailure> {
	let parent = RunInput::read_run(&mut **owner.tx, id)
		.await
		.map_err(|error| RecheckFailure {
			error,
			erase_run: None,
			retire_binding: None,
		})?;
	let run = parent.metadata();
	let mut retire = None;
	let result = native::borrowed(Box::pin(worker_lease_in(
		f,
		owner,
		&run,
		prepared,
		&mut retire,
	)))
	.await;
	match result {
		Ok(()) => Ok(()),
		Err(error) => {
			let erase = matches!(
				error,
				Error::RemoteSemantic(
					aidash_domain::semantic::Failure::Invalidated
						| aidash_domain::semantic::Failure::Authority
						| aidash_domain::semantic::Failure::Configuration
				)
			);
			Err(RecheckFailure {
				error,
				erase_run: erase.then_some(run),
				retire_binding: retire,
			})
		}
	}
}

pub(crate) async fn require(
	f: &Federation,
	mut owner: Access,
	id: Uuid,
	prepared: Option<Box<Prepared>>,
) -> Result<Access> {
	let parent = match RunInput::read_run(&mut **owner.tx, id).await {
		Ok(parent) => parent,
		Err(error) => {
			return Err(owner
				.reject_worker(error)
				.await
				.err()
				.unwrap_or(Error::Forbidden));
		}
	};
	let run = &parent.metadata();
	let mut retire = None;
	let result = native::borrowed(Box::pin(worker_lease_in(
		f,
		&mut owner,
		run,
		prepared,
		&mut retire,
	)))
	.await;
	let Err(error) = result else {
		return Ok(owner);
	};
	let erase = matches!(
		error,
		Error::RemoteSemantic(
			aidash_domain::semantic::Failure::Invalidated
				| aidash_domain::semantic::Failure::Authority
				| aidash_domain::semantic::Failure::Configuration
		)
	);
	let rejected = owner.reject_worker(error).await;
	if erase
		&& let Err(error) =
			crate::apps::knowledge::repositories::remote_memory_reads::erase_receiver(&f.store, run)
				.await
	{
		tracing::warn!(run=%run.id, %error, "invalidated receiver quotation cleanup remains pending or failed");
	}
	if let Some(id) = retire {
		SubjectIdentity::retire_binding(&f.store.pool, id).await?;
	}
	Err(rejected.err().unwrap_or(Error::Forbidden))
}
