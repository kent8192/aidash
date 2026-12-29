//! Viewer-scoped read port for deterministic work, settlement, taint, and
//! Kanban report projections (ADR 0253 Section 5.6, #1868, #1902).

use crate::Result;
use aidash_domain::{nodes::NodeName, settlement::ReportSnapshot};
use async_trait::async_trait;

/// Reads a deterministic, model-free [`ReportSnapshot`] for `node` under the
/// bound viewer's live authority. Implementations must not read a shared
/// materialized `report_snapshots` table across viewers.
#[async_trait]
pub trait ReportProjectionReader: Send + Sync {
	async fn node_report(
		&self,
		outside: &mut crate::OutsideTx,
		node: &NodeName,
	) -> Result<ReportSnapshot>;
}
