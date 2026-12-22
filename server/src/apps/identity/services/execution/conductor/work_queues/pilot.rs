//! Consumer-authority `OutsideTx` verification, a person's waiver, and the Conductor
//! wakes of the Pilot Gate (ADR 0253 Section 4, #1846, #1849).

use super::{
	Access, Error, Federation, JournalChange, Result, Saved, notify_run_caused,
	persist_state_in_tx, sync_queue, teams,
};
use crate::{
	apps::{drives, execution::models::subnode_journal::batch, workspaces::repositories::lineage},
	authorization::identity::{Actor, SubjectIdentity},
	database::{native, provider_io},
	store::Store,
};
use aidash_domain::{
	ForbiddenReason,
	nodes::NodeName,
	settlement::{
		CheckFinding, ConsumerReceipt, DeliverableBinding, DeliverableId, GateOperator,
		GateOperatorKind, GateRefusal, NonEmptyReason, PilotCheck, PilotExit, PilotGate,
		PilotGateEvent, PilotGateInput, PilotInterventionReason, PilotVerificationOutcome, QueueId,
		Sha256Digest, UnverifiableReason, VerificationAuthority,
	},
};
use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

const PILOT_TAINT_NAMESPACE: Uuid = Uuid::from_u128(0x2075_003b_0000_7000_8000_0000_0000_0001);

/// Result of reading settled deliverable bytes outside any DB transaction under
/// the intended consumer's authority (never host-admin BlobStore reads).
#[derive(Debug, Clone)]
pub enum PilotReadOutcome {
	/// Consumer read the exact deliverable bytes under consumer authority.
	Bytes(Vec<u8>),
	/// Confirmed missing expected deliverable output (repairable, no taint).
	MissingExpectedOutput(String),
	/// Transiently unverifiable (never creates Deliverable Taint).
	Unverifiable {
		reason: UnverifiableReason,
		detail: String,
	},
}

/// Port executing consumer-authority byte reads strictly outside open DB
/// transactions (ADR 0219 / ADR 0234 / ADR 0253 Section 4).
#[async_trait::async_trait]
pub trait ConsumerAuthorityReader: Send + Sync {
	async fn read_under_consumer_authority(
		&self,
		deliverable_id: DeliverableId,
		authority: &VerificationAuthority,
		destination: &str,
	) -> PilotReadOutcome;
}

/// Production Drive reader enforcing the intended consumer's `Access` grant in
/// a short read transaction, closing it before reading bytes from BlobStore.
pub struct DriveConsumerAuthorityReader {
	store: Store,
	consumer_identity: SubjectIdentity,
	node: NodeName,
	path: String,
	version: Option<i64>,
}

impl DriveConsumerAuthorityReader {
	pub fn new(
		store: Store,
		consumer_identity: SubjectIdentity,
		node: NodeName,
		path: impl Into<String>,
		version: Option<i64>,
	) -> Self {
		Self {
			store,
			consumer_identity,
			node,
			path: path.into(),
			version,
		}
	}
}

#[async_trait::async_trait]
impl ConsumerAuthorityReader for DriveConsumerAuthorityReader {
	async fn read_under_consumer_authority(
		&self,
		_deliverable_id: DeliverableId,
		_authority: &VerificationAuthority,
		_destination: &str,
	) -> PilotReadOutcome {
		provider_io::require_no_transaction("pilot gate consumer-authority read");
		let authorized = async {
			let mut access = Access::begin(&self.store, &self.consumer_identity).await?;
			let res = drives::repository::authorize_drive_file_digest(
				&mut access,
				&self.node,
				&self.path,
				self.version,
			)
			.await;
			access.finish(res).await
		}
		.await;
		let digest_hex = match authorized {
			Ok(Some(digest)) => digest,
			Ok(None) => {
				return PilotReadOutcome::MissingExpectedOutput(format!(
					"Expected deliverable at {} was not found under consumer authority.",
					self.path
				));
			}
			Err(error) if error.is_forbidden() => {
				return PilotReadOutcome::Unverifiable {
					reason: UnverifiableReason::PermissionPending,
					detail: "Consumer role does not yet hold read authority for the deliverable."
						.into(),
				};
			}
			Err(Error::NodeUnreachable { .. }) => {
				return PilotReadOutcome::Unverifiable {
					reason: UnverifiableReason::SilentNode,
					detail: "Owning Node did not respond during consumer-authority check.".into(),
				};
			}
			Err(Error::NotFound(_)) => {
				return PilotReadOutcome::Unverifiable {
					reason: UnverifiableReason::PublicationPending,
					detail: "Drive publication is not yet visible to the consumer.".into(),
				};
			}
			Err(error) => {
				return PilotReadOutcome::Unverifiable {
					reason: UnverifiableReason::TemporaryStorageUnavailable,
					detail: format!("Consumer-authority check temporarily unavailable: {error}"),
				};
			}
		};
		let Ok(blob_digest) = digest_hex.parse() else {
			return PilotReadOutcome::MissingExpectedOutput(
				"Authorized Drive entry carried an invalid content digest.".into(),
			);
		};
		let blobs = match self.store.capabilities.blob_store().await {
			Ok(blobs) => blobs,
			Err(error) => {
				return PilotReadOutcome::Unverifiable {
					reason: UnverifiableReason::TemporaryStorageUnavailable,
					detail: format!("Blob storage temporarily unavailable: {error}"),
				};
			}
		};
		match blobs
			.get(&self.consumer_identity.tenant, blob_digest, None)
			.await
		{
			Ok(Some(mut reader)) => {
				let mut bytes = Vec::new();
				if let Err(error) = reader.read_to_end(&mut bytes).await {
					return PilotReadOutcome::Unverifiable {
						reason: UnverifiableReason::TemporaryStorageUnavailable,
						detail: format!("Failed to stream deliverable bytes: {error}"),
					};
				}
				PilotReadOutcome::Bytes(bytes)
			}
			Ok(None) => PilotReadOutcome::Unverifiable {
				reason: UnverifiableReason::PublicationPending,
				detail: "Authorized deliverable digest is not yet materialized in storage.".into(),
			},
			Err(error) => PilotReadOutcome::Unverifiable {
				reason: UnverifiableReason::TemporaryStorageUnavailable,
				detail: format!("Blob storage read temporarily unavailable: {error}"),
			},
		}
	}
}

/// One consumer read of the current pilot sample.
#[derive(Debug, Clone)]
pub struct PilotVerificationRequest {
	pub root_thread_id: Uuid,
	pub queue_name: String,
	/// The Work Queue Delivery the proof is bound to, when there is one.
	pub delivery_ref: Option<Uuid>,
	pub authority: VerificationAuthority,
	pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PilotVerificationStepResult {
	Verified {
		receipt: Box<ConsumerReceipt>,
	},
	/// The sample ended without proof.
	RepairableFailure {
		attempts: u32,
		taint_recorded: bool,
		intervention: Option<PilotInterventionReason>,
	},
	Unverifiable {
		reason: UnverifiableReason,
		deadline_at: Option<DateTime<Utc>>,
		intervention: Option<PilotInterventionReason>,
	},
	/// The sample, its result or the configuration changed during the read.
	/// Nothing was recorded.
	Stale,
}

fn sha256_digest(bytes: &[u8]) -> Result<Sha256Digest> {
	Ok(Sha256Digest::parse(&format!(
		"{:x}",
		Sha256::digest(bytes)
	))?)
}

fn mismatch_source_event_id(check: &PilotCheck, observed: &Sha256Digest) -> Uuid {
	Uuid::new_v5(
		&PILOT_TAINT_NAMESPACE,
		format!(
			"{}:{}:{}",
			check.route.queue.root_thread_id(),
			check.sequence,
			observed.as_str()
		)
		.as_bytes(),
	)
}

fn refused(refusal: GateRefusal) -> Error {
	match refusal {
		GateRefusal::Unauthorized => Error::ForbiddenBecause(ForbiddenReason::PolicyDenied),
		GateRefusal::Invalid => Error::Invalid(refusal.to_string()),
		_ => Error::Conflict(refusal.to_string()),
	}
}

fn queue_id(state: &Saved, queue_name: &str) -> Result<QueueId> {
	let stream = state
		.stream
		.as_ref()
		.ok_or_else(|| Error::NotFound("Conducted Card not found".into()))?;
	Ok(QueueId::new(
		stream.tenant.clone(),
		stream.subnode,
		queue_name,
	)?)
}

fn gate<'a>(state: &'a Saved, queue_name: &str) -> Result<Option<&'a PilotGate>> {
	Ok(state
		.state
		.queues
		.get(queue_name)
		.ok_or_else(|| Error::NotFound("Work Queue not found".into()))?
		.state
		.pilot_gate
		.as_ref())
}

/// Decide one gate input on the journaled queue. Changes nothing.
pub(crate) fn decide(
	state: &Saved,
	queue_name: &str,
	input: &PilotGateInput,
	now: DateTime<Utc>,
) -> Result<std::result::Result<Vec<PilotGateEvent>, GateRefusal>> {
	let queue = queue_id(state, queue_name)?;
	Ok(state
		.state
		.queues
		.get(queue_name)
		.ok_or_else(|| Error::NotFound("Work Queue not found".into()))?
		.decide_pilot(&queue, input, now))
}

/// Journal what a fact that already happened means to the gate. A queue without
/// a live gate takes no notice. Any other refusal fails the transaction: the
/// fact and the gate would disagree about the queue.
pub(crate) async fn observe_in(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	input: &PilotGateInput,
	now: DateTime<Utc>,
) -> Result<()> {
	if gate(state, queue_name)?.is_none_or(|gate| !gate.is_active() || gate.is_closed()) {
		return Ok(());
	}
	let events = decide(state, queue_name, input, now)?.map_err(refused)?;
	let key = format!("pilot:{queue_name}:{}", state.state.sequence);
	record_in(store, tx, state, queue_name, events, key).await
}

/// Journal decided gate events and refresh the queue the dispatcher reads.
pub(crate) async fn record_in(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	events: Vec<PilotGateEvent>,
	key: String,
) -> Result<()> {
	if events.is_empty() {
		return Ok(());
	}
	let gate = queue_id(state, queue_name)?;
	state
		.change_in(
			store,
			tx,
			JournalChange::PilotGateRecorded {
				queue: queue_name.to_owned(),
				gate,
				events,
			},
			key,
		)
		.await?;
	sync_queue(state, queue_name)?;
	Ok(())
}

/// Tell the Conductor how a pilot goes on. Ordinary items complete silently
/// (ADR 0215); a pilot never does, because the whole queue waits for it.
#[allow(clippy::too_many_arguments)]
async fn notify_conductor(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	status_label: &str,
	detail: &str,
	occasion: &str,
) -> Result<()> {
	let Some(conductor) = state.runtime.conductor else {
		return Ok(());
	};
	let msg = format!("Work Queue {queue_name:?} pilot item {item_id:?} {status_label}: {detail}");
	let key = format!(
		"{}wq-pilot:{root_thread_id}:{queue_name}:{item_id}:{status_label}:{occasion}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
	);
	notify_run_caused(store, tx, conductor, &msg, key, state.cause()).await
}

/// Notify the Conductor about the attempt of `item_id` when it is the current
/// pilot sample.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn notify_pilot_progress_if_needed(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	status_label: &str,
	detail: &str,
) -> Result<()> {
	let Some(queue) = state.runtime.queues.get(queue_name) else {
		return Ok(());
	};
	if !queue.state.is_pilot_item(item_id) {
		return Ok(());
	}
	let epoch = queue
		.state
		.pilot_gate
		.as_ref()
		.and_then(PilotGate::epoch)
		.unwrap_or_default();
	notify_conductor(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		status_label,
		detail,
		&format!("e{epoch}"),
	)
	.await
}

/// Start the check of the current sample, or take over one whose reader was
/// lost: reading again is harmless and only the first conclusion counts.
async fn start_check(
	f: &Federation,
	identity: &SubjectIdentity,
	request: &PilotVerificationRequest,
) -> Result<Option<PilotCheck>> {
	batch::retry!(async {
		let mut access = Access::begin(&f.store, identity).await?;
		batch::begin(&mut **access.tx).await?;
		let result = native::borrowed(async {
			if !teams::lock_open_root(&mut access, request.root_thread_id).await? {
				return Ok(None);
			}
			let Some(mut state) = super::super::saved(&mut access, request.root_thread_id).await?
			else {
				return Err(Error::NotFound("Conducted Card not found".into()));
			};
			let queue = &request.queue_name;
			if let Some(check) = gate(&state, queue)?.and_then(PilotGate::pending_check) {
				return Ok(Some(check.clone()));
			}
			let events = match decide(&state, queue, &PilotGateInput::StartCheck, request.now)? {
				Ok(events) => events,
				Err(
					GateRefusal::CheckNotReady | GateRefusal::NotActivated | GateRefusal::Closed,
				) => return Ok(None),
				Err(refusal) => return Err(refused(refusal)),
			};
			let check = events.iter().find_map(|event| match event {
				PilotGateEvent::CheckStarted(check) => Some(check.clone()),
				_ => None,
			});
			if let Some(check) = &check {
				let key = format!("pilot-check:{queue}:{}:start", check.sequence);
				record_in(&f.store, &mut **access.tx, &mut state, queue, events, key).await?;
				persist_state_in_tx(&mut **access.tx, request.root_thread_id, &mut state).await?;
			}
			Ok(check)
		})
		.await;
		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await
	})
	.await
}

/// What the read means to the gate.
fn finding(
	request: &PilotVerificationRequest,
	outcome: PilotReadOutcome,
) -> Result<(CheckFinding, String)> {
	Ok(match outcome {
		PilotReadOutcome::Bytes(bytes) => (
			CheckFinding::Read {
				observed: sha256_digest(&bytes)?,
				authority: request.authority.clone(),
			},
			"The consumer read the pilot result.".into(),
		),
		PilotReadOutcome::MissingExpectedOutput(detail) => (
			CheckFinding::Missing {
				reason: NonEmptyReason::parse(detail.clone())?,
			},
			detail,
		),
		PilotReadOutcome::Unverifiable { reason, detail } => {
			(CheckFinding::Unverifiable { reason }, detail)
		}
	})
}

/// Verify the current pilot sample under consumer authority: journal the check,
/// read outside any DB transaction, then conclude against the live gate in a
/// short write transaction (ADR 0219, ADR 0234, ADR 0253 Section 4).
pub async fn verify_pilot_delivery_outside_tx(
	f: &Federation,
	identity: &SubjectIdentity,
	request: &PilotVerificationRequest,
	reader: &dyn ConsumerAuthorityReader,
) -> Result<PilotVerificationStepResult> {
	provider_io::require_no_transaction("pilot gate verification");
	let Some(check) = start_check(f, identity, request).await? else {
		return Ok(PilotVerificationStepResult::Stale);
	};
	let outcome = match &check.delivery {
		Some(delivery) => {
			reader
				.read_under_consumer_authority(
					delivery.deliverable_id,
					&request.authority,
					check.route.endpoints.destination(),
				)
				.await
		}
		None => PilotReadOutcome::Unverifiable {
			reason: UnverifiableReason::PublicationPending,
			detail: "The pilot sample has no delivered result yet.".into(),
		},
	};
	let (finding, detail) = finding(request, outcome)?;

	batch::retry!(async {
		let mut access = Access::begin(&f.store, identity).await?;
		batch::begin(&mut **access.tx).await?;
		let result = native::borrowed(async {
			if !teams::lock_open_root(&mut access, request.root_thread_id).await? {
				return Ok(PilotVerificationStepResult::Stale);
			}
			let Some(mut state) = super::super::saved(&mut access, request.root_thread_id).await?
			else {
				return Ok(PilotVerificationStepResult::Stale);
			};
			conclude_in(
				f,
				&mut access,
				&mut state,
				request,
				&check,
				&finding,
				&detail,
			)
			.await
		})
		.await;
		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await
	})
	.await
}

async fn conclude_in(
	f: &Federation,
	access: &mut Access,
	state: &mut Saved,
	request: &PilotVerificationRequest,
	check: &PilotCheck,
	finding: &CheckFinding,
	detail: &str,
) -> Result<PilotVerificationStepResult> {
	let queue = &request.queue_name;
	let root = request.root_thread_id;
	let input = PilotGateInput::ConcludeCheck {
		check: Box::new(check.clone()),
		finding: finding.clone(),
	};
	let events = match decide(state, queue, &input, request.now)? {
		Ok(events) => events,
		Err(GateRefusal::Stale | GateRefusal::Closed | GateRefusal::Conflict) => {
			return Ok(PilotVerificationStepResult::Stale);
		}
		Err(refusal) => return Err(refused(refusal)),
	};
	if events.is_empty() {
		// Another reader already recorded this conclusion.
		return step_result(state, queue, finding, false);
	}
	let failure = events.iter().find_map(|event| match event {
		PilotGateEvent::SampleFailed { reason } => Some(reason.clone()),
		_ => None,
	});
	let mut taint_recorded = false;
	if let Some(receipt) = events.iter().find_map(|event| match event {
		PilotGateEvent::ClearanceGranted(receipt) => Some(receipt.clone()),
		_ => None,
	}) {
		bind_receipt_in(access, state, request, check, receipt).await?;
	} else if let (CheckFinding::Read { observed, .. }, Some(delivery), Some(reason)) =
		(finding, &check.delivery, &failure)
	{
		let tenant = access.identity.tenant.clone();
		let root_task_id = owning_root_task(access, root).await?;
		lineage::record_digest_mismatch_taint_in(
			&mut **access.tx,
			&tenant,
			root_task_id,
			mismatch_source_event_id(check, observed),
			delivery.deliverable_id,
			delivery.digest.clone(),
			observed.clone(),
			reason,
			request.now,
		)
		.await?;
		taint_recorded = true;
	}
	let key = format!("pilot-check:{queue}:{}:conclude", check.sequence);
	record_in(&f.store, &mut **access.tx, state, queue, events, key).await?;
	if taint_recorded && let Some(delivery) = &check.delivery {
		// The same bytes delivered again must not become a sample.
		let tainted = PilotGateInput::DeliverableTainted(delivery.deliverable_id);
		let events = decide(state, queue, &tainted, request.now)?.map_err(refused)?;
		let key = format!("pilot-check:{queue}:{}:taint", check.sequence);
		record_in(&f.store, &mut **access.tx, state, queue, events, key).await?;
	}

	let result = step_result(state, queue, finding, taint_recorded)?;
	let detail = failure.as_ref().map_or(detail, NonEmptyReason::as_str);
	let (label, event, attempts) = match &result {
		PilotVerificationStepResult::Verified { .. } => {
			(Some("verified"), Some("work_queue.pilot_verified"), 0)
		}
		PilotVerificationStepResult::RepairableFailure {
			attempts,
			intervention,
			..
		} => match intervention {
			Some(_) => (
				Some("intervention"),
				Some("work_queue.pilot_intervention"),
				*attempts,
			),
			None => (Some("repair_required"), None, *attempts),
		},
		PilotVerificationStepResult::Unverifiable {
			intervention: Some(_),
			..
		} => (
			Some("intervention"),
			Some("work_queue.pilot_intervention"),
			0,
		),
		PilotVerificationStepResult::Unverifiable { .. } | PilotVerificationStepResult::Stale => {
			(None, None, 0)
		}
	};
	if let Some(label) = label {
		notify_conductor(
			&f.store,
			access.tx.native_mut(),
			state,
			root,
			queue,
			&check.item_id,
			label,
			detail,
			&format!("c{}", check.sequence),
		)
		.await?;
	}
	if let Some(event) = event {
		f.store
			.event(
				access.tx.native_mut(),
				Some(root),
				event,
				json!({
					"queue": queue,
					"item_id": check.item_id,
					"deliverable_id": check.delivery.as_ref().map(|d| d.deliverable_id),
					"config_generation": check.route.config_generation,
					"attempts": attempts,
				}),
			)
			.await?;
	}
	persist_state_in_tx(&mut **access.tx, root, state).await?;
	Ok(result)
}

async fn owning_root_task(access: &mut Access, root_thread_id: Uuid) -> Result<Uuid> {
	lineage::owning_root_task_id_of_thread_in(
		&mut **access.tx,
		&access.identity.tenant,
		root_thread_id,
	)
	.await?
	.ok_or_else(|| Error::NotFound("Owning Root Task not found".into()))
}

/// Bind the proof to the Delivery it was read through and to the lineage of the
/// Deliverable, without waiting for a wave manifest.
async fn bind_receipt_in(
	access: &mut Access,
	state: &mut Saved,
	request: &PilotVerificationRequest,
	check: &PilotCheck,
	receipt: ConsumerReceipt,
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let root_task_id = owning_root_task(access, request.root_thread_id).await?;
	if let Some(delivery_ref) = request.delivery_ref {
		let binding = state
			.runtime
			.queues
			.get_mut(&request.queue_name)
			.and_then(|queue| {
				queue.update_progress(&check.item_id, |progress| {
					progress.deliveries.get_mut(&delivery_ref).map(|delivery| {
						delivery.bind_consumer_receipt(
							&request.queue_name,
							&check.item_id,
							receipt.clone(),
						)
					})
				})
			})
			.flatten()
			.ok_or_else(|| Error::NotFound("Work Queue Delivery not found".into()))?
			.map_err(|why| Error::Conflict(why.into()))?;
		lineage::record_binding_in(&mut **access.tx, &tenant, root_task_id, &binding).await?;
	}
	lineage::record_binding_in(
		&mut **access.tx,
		&tenant,
		root_task_id,
		&DeliverableBinding::ConsumerVerified {
			receipt: Box::new(receipt),
		},
	)
	.await
}

/// Report where the gate stands after the conclusion.
fn step_result(
	state: &Saved,
	queue_name: &str,
	finding: &CheckFinding,
	taint_recorded: bool,
) -> Result<PilotVerificationStepResult> {
	let Some(gate) = gate(state, queue_name)? else {
		return Ok(PilotVerificationStepResult::Stale);
	};
	let verification = gate.verification();
	let intervention = match &verification {
		Some(PilotVerificationOutcome::InterventionRequired { reason }) => Some(*reason),
		_ => None,
	};
	Ok(match (verification, finding) {
		(Some(PilotVerificationOutcome::Verified { receipt }), _) => {
			PilotVerificationStepResult::Verified { receipt }
		}
		(_, CheckFinding::Unverifiable { reason }) => PilotVerificationStepResult::Unverifiable {
			reason: *reason,
			deadline_at: gate.unverifiable_window().map(|window| window.deadline_at),
			intervention,
		},
		_ => PilotVerificationStepResult::RepairableFailure {
			attempts: gate.repair_attempts_used().unwrap_or_default(),
			taint_recorded,
			intervention,
		},
	})
}

/// A person waives the Pilot Gate for its current configuration. The person's
/// access to the Card is read again in the transaction that records the waiver.
pub async fn waive_pilot_gate(
	f: &Federation,
	identity: &SubjectIdentity,
	root_thread_id: Uuid,
	queue_name: &str,
	expected_epoch: u64,
	reason: NonEmptyReason,
) -> Result<()> {
	batch::retry!(async {
		let mut lease = crate::apps::workspaces::access::Lease::begin(
			&f.store,
			Actor::Subject(identity.clone()),
			root_thread_id,
			"message.create",
		)
		.await?;
		batch::begin(&mut **lease.access_mut().tx).await?;
		let result = native::borrowed(async {
			let access = lease.access_mut();
			crate::apps::identity::services::person::require_person(access).await?;
			if !teams::lock_open_root(access, root_thread_id).await? {
				return Err(Error::Conflict("Conducted Card is not open.".into()));
			}
			let Some(mut state) = super::super::saved(access, root_thread_id).await? else {
				return Err(Error::NotFound("Conducted Card not found".into()));
			};
			let waived_by = access.identity.subject.clone();
			let input = PilotGateInput::Operator {
				epoch: expected_epoch,
				operator: GateOperator {
					kind: GateOperatorKind::Person,
					subject: waived_by.clone(),
					authority_current: true,
				},
				exit: PilotExit::Waive {
					reason: reason.clone(),
				},
			};
			let events = decide(&state, queue_name, &input, Utc::now())?.map_err(refused)?;
			record_in(
				&f.store,
				&mut **access.tx,
				&mut state,
				queue_name,
				events,
				format!("pilot-waive:{queue_name}:e{expected_epoch}"),
			)
			.await?;
			f.store
				.event(
					access.tx.native_mut(),
					Some(root_thread_id),
					"work_queue.pilot_waived",
					json!({
						"queue": queue_name,
						"epoch": expected_epoch,
						"waived_by": waived_by,
						"reason": reason.as_str(),
					}),
				)
				.await?;
			if let Some(conductor) = state.runtime.conductor {
				let msg = format!(
					"Work Queue {queue_name:?} Pilot Gate waived by {waived_by}: {}",
					reason.as_str()
				);
				notify_run_caused(
					&f.store,
					access.tx.native_mut(),
					conductor,
					&msg,
					format!(
						"{}wq-pilot-waive:{root_thread_id}:{queue_name}:e{expected_epoch}",
						aidash_domain::run_input::TEAM_NOTICE_PREFIX
					),
					state.cause(),
				)
				.await?;
			}
			persist_state_in_tx(&mut **access.tx, root_thread_id, &mut state).await?;
			Ok(())
		})
		.await;
		let result = batch::finish(&mut **lease.access_mut().tx, result).await;
		lease.finish(result).await
	})
	.await
}

#[cfg(test)]
#[path = "pilot/tests.rs"]
mod tests;
