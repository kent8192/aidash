//! Persistence port for append-only Deliverable lineage, Taint Disputes,
//! confirmed Deliverable Taints, and scoped Taint Waivers
//! (ADR 0253 Sections 3 & 5.5, #1510).

use crate::{Result, tenancy::TenancyScope};
use aidash_domain::settlement::{
	DeliverableId, LineageGraph, NonEmptyReason, ProducedDeliverable, TaintRecord,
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

	/// Return the subset of `root_task_ids` that have at least one confirmed taint event.
	async fn roots_with_confirmed_taints(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &TenancyScope,
		root_task_ids: &[Uuid],
	) -> Result<BTreeSet<Uuid>>;
}
