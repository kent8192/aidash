//! Persistence port for append-only Deliverable lineage, Taint Disputes,
//! confirmed Deliverable Taints, and scoped Taint Waivers
//! (ADR 0253 Sections 3 & 5.5, #1510).

use crate::{Result, tenancy::TenancyScope};
use aidash_domain::{
	deliverable::DriveVersionRef,
	settlement::{
		ConfirmedResult, ConsumedInput, DeliverableBinding, DeliverableId, LineageGraph,
		NonEmptyReason, ProducedDeliverable, TaintDispute, TaintEvaluation, TaintRecord,
		TaintWaiver,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::BTreeSet;
use uuid::Uuid;

#[async_trait]
pub trait LineageRepository: Send + Sync {
	/// Replay all committed lineage events for `root_task_id` into a [`LineageGraph`].
	async fn load_graph(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
	) -> Result<LineageGraph>;

	async fn record_produced(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		deliverable: &ProducedDeliverable,
	) -> Result<()>;

	async fn record_binding(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		binding: &DeliverableBinding,
	) -> Result<()>;

	async fn record_confirmed_result(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		result: &ConfirmedResult,
	) -> Result<()>;

	async fn record_consumed_input(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		input: &ConsumedInput,
	) -> Result<()>;

	async fn record_derivation(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		derived: DeliverableId,
		inputs: &BTreeSet<DeliverableId>,
	) -> Result<()>;

	/// Record a non-blocking downstream dispute without halting sibling work.
	async fn record_dispute(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		dispute: &TaintDispute,
	) -> Result<()>;

	/// Promote an open dispute to a confirmed Deliverable Taint.
	#[allow(clippy::too_many_arguments)]
	async fn confirm_dispute(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		source_event_id: Uuid,
		dispute_id: Uuid,
		confirmed_by: &str,
		reason: &NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> Result<TaintRecord>;

	/// Apply Conductor `Replace`. Empty `invalidate_deliverables` records zero taints.
	#[allow(clippy::too_many_arguments)]
	async fn apply_replace(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		replaced_task_id: &str,
		invalidate_deliverables: &[DeliverableId],
		source_event_id: Uuid,
		reason: &NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> Result<Vec<TaintRecord>>;

	/// Apply a human Correction Request against exact `(drive_id, version, path)` bindings.
	#[allow(clippy::too_many_arguments)]
	async fn apply_correction_request(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		source_event_id: Uuid,
		correction_task_id: Uuid,
		drive_versions: &[DriveVersionRef],
		deliverable_ids: &[DeliverableId],
		reason: &NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> Result<Vec<(Uuid, TaintRecord)>>;

	/// Persist one or more per-target bound [`TaintWaiver`]s in one atomic action.
	async fn record_waivers(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		waivers: &[TaintWaiver],
	) -> Result<()>;

	async fn verify_unblocked_dispatch(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		task_id: &str,
		pinned_inputs: &BTreeSet<DeliverableId>,
	) -> Result<TaintEvaluation>;

	async fn verify_deliverable_reuse(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		consumer_task_id: &str,
		pinned_inputs: &BTreeSet<DeliverableId>,
	) -> Result<TaintEvaluation>;

	async fn verify_clean_parent_completion(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		parent_task_id: &str,
		pinned_inputs: &BTreeSet<DeliverableId>,
	) -> Result<TaintEvaluation>;

	/// Return the subset of `root_task_ids` that have at least one confirmed taint event.
	async fn roots_with_confirmed_taints(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_ids: &[Uuid],
	) -> Result<BTreeSet<Uuid>>;
}
