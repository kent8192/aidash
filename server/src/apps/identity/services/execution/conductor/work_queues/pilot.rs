//! Consumer-authority `OutsideTx` verification, explicit `config_generation`-bound
//! waivers, and pilot progress/intervention Conductor wakes (ADR 0238 Section 4, #1846, #1849).

use super::{
	Access, Error, Federation, JournalChange, Result, Saved, notify_run_caused,
	persist_state_in_tx, sync_queue, teams,
};
use crate::{
	apps::{
		drives, execution::models::subnode_journal::batch,
		identity::services::access::SubjectIdentity, workspaces::repositories::lineage,
	},
	database::{native, provider_io},
	store::Store,
};
use aidash_domain::{
	nodes::NodeName,
	settlement::{
		ConsumerReceipt, DeliverableBinding, DeliverableId, DispatchRole, NonEmptyReason,
		PilotInterventionReason, PilotVerificationOutcome, QueueAdmissionDecision, Sha256Digest,
		UnverifiableReason, VerificationAuthority,
	},
	topology::work_queue::WorkQueueState,
};
use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

const PILOT_TAINT_NAMESPACE: Uuid = Uuid::from_u128(0x2075_003b_0000_7000_8000_0000_0000_0001);

/// Result of reading settled deliverable bytes outside any DB transaction under
/// the intended consumer's authority (never host-admin BlobStore reads).
#[derive(Debug, Clone)]
pub(crate) enum PilotReadOutcome {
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
/// transactions (ADR 0219 / ADR 0234 / ADR 0238 Section 4).
#[async_trait::async_trait]
pub(crate) trait ConsumerAuthorityReader: Send + Sync {
	async fn read_under_consumer_authority(
		&self,
		deliverable_id: DeliverableId,
		authority: &VerificationAuthority,
		destination: &str,
	) -> PilotReadOutcome;
}

/// Production Drive reader enforcing the intended consumer's `Access` grant in
/// a short read transaction, closing it before reading bytes from BlobStore.
pub(crate) struct DriveConsumerAuthorityReader {
	store: Store,
	consumer_identity: SubjectIdentity,
	node: NodeName,
	path: String,
	version: Option<i64>,
}

impl DriveConsumerAuthorityReader {
	pub(crate) fn new(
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
			Err(Error::Forbidden(_)) => {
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

#[derive(Debug, Clone)]
pub(crate) struct PilotVerificationRequest {
	pub root_thread_id: Uuid,
	pub queue_name: String,
	pub item_id: String,
	pub delivery_ref: Option<Uuid>,
	pub deliverable_id: DeliverableId,
	pub expected_config_generation: u64,
	pub authority: VerificationAuthority,
	pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PilotVerificationStepResult {
	Verified {
		receipt: ConsumerReceipt,
	},
	RepairableFailure {
		attempts: u32,
		taint_recorded: bool,
		intervention: Option<PilotInterventionReason>,
	},
	Unverifiable {
		attempts: u32,
		reason: UnverifiableReason,
		deadline_at: Option<DateTime<Utc>>,
		intervention: Option<PilotInterventionReason>,
	},
	StaleGeneration,
}

struct ReadSnapshot {
	root_task_id: Uuid,
	expected_digest: Sha256Digest,
	producer: String,
	consumer: String,
	tools_fingerprint: String,
	destination: String,
	config_generation: u64,
}

fn sha256_digest(bytes: &[u8]) -> Sha256Digest {
	let hex = format!("{:x}", Sha256::digest(bytes));
	Sha256Digest::parse(&hex).expect("sha2 hex output is always 64 lowercase hex chars")
}

fn intervention_for(state: &WorkQueueState, now: DateTime<Utc>) -> Option<PilotInterventionReason> {
	match state.evaluate_admission("", DispatchRole::BulkItem, now) {
		QueueAdmissionDecision::RequireIntervention { reason } => Some(reason),
		_ => None,
	}
}

fn deadline_for(state: &WorkQueueState, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
	match state.evaluate_admission("", DispatchRole::BulkItem, now) {
		QueueAdmissionDecision::HoldUnverifiable { deadline_at, .. } => Some(deadline_at),
		_ => None,
	}
}

fn mismatch_source_event_id(
	queue_name: &str,
	item_id: &str,
	deliverable_id: DeliverableId,
	observed: &Sha256Digest,
) -> Uuid {
	Uuid::new_v5(
		&PILOT_TAINT_NAMESPACE,
		format!(
			"{queue_name}:{item_id}:{}:{}",
			deliverable_id.as_uuid(),
			observed.as_str()
		)
		.as_bytes(),
	)
}

/// Emit an explicit Conductor wake notice for pilot completion, failure, or
/// Intervention escalation (overriding ADR 0215's silent ordinary-item completion).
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
	let Some(conductor) = state.runtime.conductor else {
		return Ok(());
	};
	let Some(queue_rt) = state.runtime.queues.get(queue_name) else {
		return Ok(());
	};
	if !queue_rt.state.is_pilot_item(item_id) {
		return Ok(());
	}
	let msg = format!("Work Queue {queue_name:?} pilot item {item_id:?} {status_label}: {detail}");
	let key = format!(
		"{}wq-pilot:{root_thread_id}:{queue_name}:{item_id}:{status_label}:{}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		queue_rt.state.pilot_gate.config_generation
	);
	notify_run_caused(store, tx, conductor, &msg, key, state.cause()).await
}

/// Verify one settled pilot deliverable outside any DB transaction under
/// consumer authority, then re-check `config_generation` and commit in a short
/// write transaction (ADR 0219, ADR 0234, ADR 0238 Section 4).
pub(crate) async fn verify_pilot_delivery_outside_tx(
	f: &Federation,
	identity: &SubjectIdentity,
	request: &PilotVerificationRequest,
	reader: &dyn ConsumerAuthorityReader,
) -> Result<PilotVerificationStepResult> {
	provider_io::require_no_transaction("pilot gate verification");

	// Phase 1: short read transaction to capture immutable expectations and binding.
	let snapshot = {
		let mut access = Access::begin(&f.store, identity).await?;
		let result = native::borrowed(async {
			let Some(saved) = super::super::saved(&mut access, request.root_thread_id).await?
			else {
				return Err(Error::NotFound("Conducted Card not found".into()));
			};
			let queue = saved
				.runtime
				.queues
				.get(&request.queue_name)
				.ok_or_else(|| Error::NotFound("Work Queue not found".into()))?;
			let pg = &queue.state.pilot_gate;
			if pg.config_generation != request.expected_config_generation {
				return Ok(None);
			}
			let root_task_id = lineage::owning_root_task_id_of_thread_in(
				&mut **access.tx,
				&access.identity.tenant,
				request.root_thread_id,
			)
			.await?
			.ok_or_else(|| Error::NotFound("Owning Root Task not found".into()))?;
			let graph =
				lineage::load_graph_in(&mut **access.tx, &access.identity.tenant, root_task_id)
					.await?;
			let produced = graph
				.produced()
				.get(&request.deliverable_id)
				.ok_or_else(|| Error::NotFound("Produced Deliverable not found".into()))?;
			let expected_digest = produced.digest().cloned().ok_or_else(|| {
				Error::Invalid("Deliverable has no SHA-256 digest to verify".into())
			})?;
			Ok(Some(ReadSnapshot {
				root_task_id,
				expected_digest,
				producer: pg.producer.clone(),
				consumer: pg.consumer.clone(),
				tools_fingerprint: pg.tools_fingerprint.clone(),
				destination: pg.destination.clone(),
				config_generation: pg.config_generation,
			}))
		})
		.await;
		access.finish(result).await?
	};
	let Some(snapshot) = snapshot else {
		return Ok(PilotVerificationStepResult::StaleGeneration);
	};

	// Phase 2: consumer-authority byte read strictly outside any DB transaction.
	let read_outcome = reader
		.read_under_consumer_authority(
			request.deliverable_id,
			&request.authority,
			&snapshot.destination,
		)
		.await;

	// Phase 3: short write transaction re-checking live state and config_generation.
	batch::retry!(async {
		let mut access = Access::begin(&f.store, identity).await?;
		batch::begin(&mut **access.tx).await?;
		let result = native::borrowed(async {
			if !teams::lock_open_root(&mut access, request.root_thread_id).await? {
				return Ok(PilotVerificationStepResult::StaleGeneration);
			}
			let Some(mut state) = super::super::saved(&mut access, request.root_thread_id).await?
			else {
				return Ok(PilotVerificationStepResult::StaleGeneration);
			};
			let current_pg = match state.runtime.queues.get(&request.queue_name) {
				Some(q) => q.state.pilot_gate.clone(),
				None => return Err(Error::NotFound("Work Queue not found".into())),
			};
			if current_pg.config_generation != snapshot.config_generation
				|| current_pg.producer != snapshot.producer
				|| current_pg.consumer != snapshot.consumer
				|| current_pg.tools_fingerprint != snapshot.tools_fingerprint
				|| current_pg.destination != snapshot.destination
			{
				return Ok(PilotVerificationStepResult::StaleGeneration);
			}
			let tenant = access.identity.tenant.clone();
			match &read_outcome {
				PilotReadOutcome::Bytes(bytes) => {
					let observed_digest = sha256_digest(bytes);
					if observed_digest == snapshot.expected_digest {
						let receipt = ConsumerReceipt::new(
							request.deliverable_id,
							snapshot.producer.clone(),
							snapshot.consumer.clone(),
							snapshot.tools_fingerprint.clone(),
							snapshot.destination.clone(),
							snapshot.config_generation,
							observed_digest,
							request.authority.clone(),
							request.now,
						)?;
						if let Some(delivery_ref) = request.delivery_ref {
							let wq_binding = state
								.runtime
								.queues
								.get_mut(&request.queue_name)
								.and_then(|q| {
									q.update_progress(&request.item_id, |prog| {
										prog.deliveries.get_mut(&delivery_ref).map(|d| {
											d.bind_consumer_receipt(
												&request.queue_name,
												&request.item_id,
												receipt.clone(),
											)
										})
									})
								})
								.flatten()
								.ok_or_else(|| {
									Error::NotFound("Work Queue Delivery not found".into())
								})?
								.map_err(|why| Error::Conflict(why.into()))?;
							lineage::record_binding_in(
								&mut **access.tx,
								&tenant,
								snapshot.root_task_id,
								&wq_binding,
							)
							.await?;
						}
						lineage::record_binding_in(
							&mut **access.tx,
							&tenant,
							snapshot.root_task_id,
							&DeliverableBinding::ConsumerVerified {
								receipt: receipt.clone(),
							},
						)
						.await?;
						state
							.change_in(
								&f.store,
								&mut **access.tx,
								JournalChange::PilotGateUpdated {
									queue: request.queue_name.clone(),
									expected_config_generation: snapshot.config_generation,
									config: None,
									binding: None,
									pilot_items: BTreeSet::new(),
									pilot_verifier_items: BTreeSet::new(),
									verification: Some(PilotVerificationOutcome::Verified {
										receipt: receipt.clone(),
									}),
								},
								format!(
									"pilot-verify:{}:{}:g{}",
									request.queue_name, request.item_id, snapshot.config_generation
								),
							)
							.await?;
						sync_queue(&mut state, &request.queue_name)?;
						notify_pilot_progress_if_needed(
							&f.store,
							access.tx.native_mut(),
							&state,
							request.root_thread_id,
							&request.queue_name,
							&request.item_id,
							"verified",
							"Consumer verification matched SHA-256 digest; bulk dispatch cleared.",
						)
						.await?;
						f.store
							.event(
								access.tx.native_mut(),
								Some(request.root_thread_id),
								"work_queue.pilot_verified",
								json!({
									"queue": request.queue_name,
									"item_id": request.item_id,
									"deliverable_id": request.deliverable_id,
									"config_generation": snapshot.config_generation,
								}),
							)
							.await?;
						persist_state_in_tx(&mut **access.tx, request.root_thread_id, &mut state)
							.await?;
						Ok(PilotVerificationStepResult::Verified { receipt })
					} else {
						let reason = NonEmptyReason::parse(format!(
							"Consumer digest mismatch: expected {}, observed {}",
							snapshot.expected_digest.as_str(),
							observed_digest.as_str()
						))?;
						let source_event_id = mismatch_source_event_id(
							&request.queue_name,
							&request.item_id,
							request.deliverable_id,
							&observed_digest,
						);
						lineage::record_digest_mismatch_taint_in(
							&mut **access.tx,
							&tenant,
							snapshot.root_task_id,
							source_event_id,
							request.deliverable_id,
							snapshot.expected_digest.clone(),
							observed_digest,
							&reason,
							request.now,
						)
						.await?;
						let attempts = match &current_pg.verification {
							PilotVerificationOutcome::RepairableFailure { attempts, .. } => {
								attempts.saturating_add(1)
							}
							_ => 1,
						};
						state
							.change_in(
								&f.store,
								&mut **access.tx,
								JournalChange::PilotGateUpdated {
									queue: request.queue_name.clone(),
									expected_config_generation: snapshot.config_generation,
									config: None,
									binding: None,
									pilot_items: BTreeSet::new(),
									pilot_verifier_items: BTreeSet::new(),
									verification: Some(
										PilotVerificationOutcome::RepairableFailure {
											attempts,
											reason: reason.clone(),
										},
									),
								},
								format!(
									"pilot-mismatch:{}:{}:g{}:a{attempts}",
									request.queue_name, request.item_id, snapshot.config_generation
								),
							)
							.await?;
						sync_queue(&mut state, &request.queue_name)?;
						let intervention = intervention_for(
							&state.runtime.queues[&request.queue_name].state,
							request.now,
						);
						let label = if intervention.is_some() {
							"intervention"
						} else {
							"repair_required"
						};
						notify_pilot_progress_if_needed(
							&f.store,
							access.tx.native_mut(),
							&state,
							request.root_thread_id,
							&request.queue_name,
							&request.item_id,
							label,
							reason.as_str(),
						)
						.await?;
						if let Some(reason_code) = intervention {
							f.store
								.event(
									access.tx.native_mut(),
									Some(request.root_thread_id),
									"work_queue.pilot_intervention",
									json!({
										"queue": request.queue_name,
										"item_id": request.item_id,
										"reason": reason_code,
										"attempts": attempts,
									}),
								)
								.await?;
						}
						persist_state_in_tx(&mut **access.tx, request.root_thread_id, &mut state)
							.await?;
						Ok(PilotVerificationStepResult::RepairableFailure {
							attempts,
							taint_recorded: true,
							intervention,
						})
					}
				}
				PilotReadOutcome::MissingExpectedOutput(detail) => {
					let reason = NonEmptyReason::parse(detail.clone())?;
					let attempts = match &current_pg.verification {
						PilotVerificationOutcome::RepairableFailure { attempts, .. } => {
							attempts.saturating_add(1)
						}
						_ => 1,
					};
					state
						.change_in(
							&f.store,
							&mut **access.tx,
							JournalChange::PilotGateUpdated {
								queue: request.queue_name.clone(),
								expected_config_generation: snapshot.config_generation,
								config: None,
								binding: None,
								pilot_items: BTreeSet::new(),
								pilot_verifier_items: BTreeSet::new(),
								verification: Some(PilotVerificationOutcome::RepairableFailure {
									attempts,
									reason: reason.clone(),
								}),
							},
							format!(
								"pilot-missing:{}:{}:g{}:a{attempts}",
								request.queue_name, request.item_id, snapshot.config_generation
							),
						)
						.await?;
					sync_queue(&mut state, &request.queue_name)?;
					let intervention = intervention_for(
						&state.runtime.queues[&request.queue_name].state,
						request.now,
					);
					let label = if intervention.is_some() {
						"intervention"
					} else {
						"repair_required"
					};
					notify_pilot_progress_if_needed(
						&f.store,
						access.tx.native_mut(),
						&state,
						request.root_thread_id,
						&request.queue_name,
						&request.item_id,
						label,
						reason.as_str(),
					)
					.await?;
					if let Some(reason_code) = intervention {
						f.store
							.event(
								access.tx.native_mut(),
								Some(request.root_thread_id),
								"work_queue.pilot_intervention",
								json!({
									"queue": request.queue_name,
									"item_id": request.item_id,
									"reason": reason_code,
									"attempts": attempts,
								}),
							)
							.await?;
					}
					persist_state_in_tx(&mut **access.tx, request.root_thread_id, &mut state)
						.await?;
					Ok(PilotVerificationStepResult::RepairableFailure {
						attempts,
						taint_recorded: false,
						intervention,
					})
				}
				PilotReadOutcome::Unverifiable { reason, detail } => {
					let (attempts, first_observed_at) = match &current_pg.verification {
						PilotVerificationOutcome::Unverifiable {
							attempts,
							first_observed_at,
							..
						} => (attempts.saturating_add(1), *first_observed_at),
						_ => (1, request.now),
					};
					state
						.change_in(
							&f.store,
							&mut **access.tx,
							JournalChange::PilotGateUpdated {
								queue: request.queue_name.clone(),
								expected_config_generation: snapshot.config_generation,
								config: None,
								binding: None,
								pilot_items: BTreeSet::new(),
								pilot_verifier_items: BTreeSet::new(),
								verification: Some(PilotVerificationOutcome::Unverifiable {
									attempts,
									first_observed_at,
									reason: *reason,
								}),
							},
							format!(
								"pilot-unverifiable:{}:{}:g{}:a{attempts}",
								request.queue_name, request.item_id, snapshot.config_generation
							),
						)
						.await?;
					sync_queue(&mut state, &request.queue_name)?;
					let queue_state = &state.runtime.queues[&request.queue_name].state;
					let intervention = intervention_for(queue_state, request.now);
					let deadline_at = deadline_for(queue_state, request.now);
					if let Some(reason_code) = intervention {
						notify_pilot_progress_if_needed(
							&f.store,
							access.tx.native_mut(),
							&state,
							request.root_thread_id,
							&request.queue_name,
							&request.item_id,
							"intervention",
							detail,
						)
						.await?;
						f.store
							.event(
								access.tx.native_mut(),
								Some(request.root_thread_id),
								"work_queue.pilot_intervention",
								json!({
									"queue": request.queue_name,
									"item_id": request.item_id,
									"reason": reason_code,
									"attempts": attempts,
									"unverifiable_reason": reason,
								}),
							)
							.await?;
					}
					persist_state_in_tx(&mut **access.tx, request.root_thread_id, &mut state)
						.await?;
					Ok(PilotVerificationStepResult::Unverifiable {
						attempts,
						reason: *reason,
						deadline_at,
						intervention,
					})
				}
			}
		})
		.await;
		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await
	})
	.await
}

/// Record an explicit Conductor Pilot Gate waiver bound to the live
/// `config_generation` with a validated [`NonEmptyReason`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn waive_pilot_gate(
	f: &Federation,
	identity: &SubjectIdentity,
	root_thread_id: Uuid,
	queue_name: &str,
	expected_config_generation: u64,
	waived_by: &str,
	reason: NonEmptyReason,
) -> Result<()> {
	if waived_by.trim().is_empty() {
		return Err(Error::Invalid("waived_by must not be empty".into()));
	}
	batch::retry!(async {
		let mut access = Access::begin(&f.store, identity).await?;
		batch::begin(&mut **access.tx).await?;
		let result = native::borrowed(async {
			if !teams::lock_open_root(&mut access, root_thread_id).await? {
				return Err(Error::Conflict("Conducted Card is not open.".into()));
			}
			let Some(mut state) = super::super::saved(&mut access, root_thread_id).await? else {
				return Err(Error::NotFound("Conducted Card not found".into()));
			};
			let current_gen = state
				.runtime
				.queues
				.get(queue_name)
				.ok_or_else(|| Error::NotFound("Work Queue not found".into()))?
				.state
				.pilot_gate
				.config_generation;
			if current_gen != expected_config_generation {
				return Err(Error::Conflict(
					"Pilot Gate configuration changed; reload before recording a waiver.".into(),
				));
			}
			state
				.change_in(
					&f.store,
					&mut **access.tx,
					JournalChange::PilotGateUpdated {
						queue: queue_name.to_owned(),
						expected_config_generation,
						config: None,
						binding: None,
						pilot_items: BTreeSet::new(),
						pilot_verifier_items: BTreeSet::new(),
						verification: Some(PilotVerificationOutcome::ExplicitWaiver {
							config_generation: expected_config_generation,
							waived_by: waived_by.to_owned(),
							reason: reason.clone(),
						}),
					},
					format!("pilot-waive:{queue_name}:g{expected_config_generation}"),
				)
				.await?;
			sync_queue(&mut state, queue_name)?;
			f.store
				.event(
					access.tx.native_mut(),
					Some(root_thread_id),
					"work_queue.pilot_waived",
					json!({
						"queue": queue_name,
						"config_generation": expected_config_generation,
						"waived_by": waived_by,
						"reason": reason.as_str(),
					}),
				)
				.await?;
			if let Some(conductor) = state.runtime.conductor {
				let msg = format!(
					"Work Queue {queue_name:?} Pilot Gate waived for generation {expected_config_generation} by {waived_by}: {}",
					reason.as_str()
				);
				notify_run_caused(
					&f.store,
					access.tx.native_mut(),
					conductor,
					&msg,
					format!("{}wq-pilot-waive:{root_thread_id}:{queue_name}:g{expected_config_generation}", aidash_domain::run_input::TEAM_NOTICE_PREFIX),
					state.cause(),
				)
				.await?;
			}
			persist_state_in_tx(&mut **access.tx, root_thread_id, &mut state).await?;
			Ok(())
		})
		.await;
		let result = batch::finish(&mut **access.tx, result).await;
		access.finish(result).await
	})
	.await
}

#[cfg(test)]
#[path = "pilot/tests.rs"]
mod tests;
