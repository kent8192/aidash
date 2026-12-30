//! A Run inspection holds one current disclosure transaction through its bounded projection.
use crate::Result;
use aidash_domain::{
	RawRun, RunInspection, RunMetadata, context::lifecycle::JournalState,
	invocation::InvocationSummary, policy::Resource, run_state::RunReadsBlock,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
#[derive(Debug)]
pub struct RunDetails {
	pub intervention: Option<aidash_domain::intervention::Summary>,
	pub intervention_detail: Option<String>,
	pub memory_notice_received: bool,
	/// Why the journal events are gone, or `None` while they can be inspected.
	pub journal_state: Option<JournalState>,
	pub provider_tool_activity: Vec<aidash_domain::tool::provider_tools::Activity>,
	pub egress_requests: Vec<aidash_domain::egress::RequestRecord>,
	pub egress_waits: Vec<EgressWait>,
	pub stints: StintPage,
	pub run: RunInspection,
	/// The call the Run is paused on, only for a caller who may decline it.
	pub declinable_call: Option<aidash_domain::run_state::DeclinableCall>,
	pub invocations: Vec<InvocationSummary>,
	pub memory: Option<aidash_domain::memory::Binding>,
	pub media_input_routes: Vec<Vec<String>>,
}
#[derive(Debug, Clone, Copy)]
pub struct InspectionCursor {
	pub started_at: chrono::DateTime<chrono::Utc>,
	pub id: Uuid,
}

#[derive(Debug, Default)]
pub struct InspectionPage {
	pub offset: u64,
	pub stints_after: Option<InspectionCursor>,
	pub model_calls_after: Option<InspectionCursor>,
}

#[derive(Debug, Default)]
pub struct StintPage {
	pub items: Vec<aidash_domain::model_call::Stint>,
	pub next_stints_after: Option<InspectionCursor>,
	pub next_model_calls_after: Option<InspectionCursor>,
}

/// A Host connection that waited before the gateway admitted it.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct EgressWait {
	pub id: Uuid,
	pub host: String,
	pub wait_ms: u64,
}

#[async_trait]
pub trait RunDetailsScope: Send {
	fn node_id(&self) -> &str;
	fn set_context(&mut self, context: Value);
	/// A Run's check begins: forget the Node an earlier Run's check gave up on (#770).
	fn begin_run_check(&mut self) {}
	/// The Node this Run's check gave up on because it did not answer (#770).
	fn take_run_silence(&mut self) -> Option<String> {
		None
	}
	async fn run(&mut self, id: Uuid) -> Result<Option<RawRun>>;
	/// The existing Runs among `ids`, in no particular order. One read where the
	/// adapter can batch it.
	async fn runs(&mut self, ids: &[Uuid]) -> Result<Vec<RawRun>> {
		let mut runs = Vec::with_capacity(ids.len());
		for id in ids {
			if let Some(run) = self.run(*id).await? {
				runs.push(run);
			}
		}
		Ok(runs)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource>;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	/// State can preload under the exact authority used by these visibility checks.
	/// Every Run given here is checked under that same authority.
	async fn prepare_visible(&mut self, _runs: &[RunInspection]) -> Result<()> {
		Ok(())
	}
	async fn run_visible(&mut self, run: &RunInspection) -> Result<bool>;
	/// Called only for visible Runs. Remote inspection never fetches detail.
	async fn intervention(
		&mut self,
		_id: Uuid,
		_local: bool,
	) -> Result<Option<(aidash_domain::intervention::Summary, Option<String>)>> {
		Ok(None)
	}
	/// What the failed [`Self::run_visible`] found in the Run's reads, in terms
	/// this reader may see. `None` when the reader's own policy hides the Run.
	async fn run_reads_block(&mut self, run: &RunInspection) -> Result<Option<RunReadsBlock>>;
	/// Whether the caller may decline the call the paused Run stopped on: the Run's person under
	/// `run.control`, anyone else under `run.decline_call`. Decided without writing a denial.
	async fn may_decline(&mut self, _run: &RunInspection) -> Result<bool> {
		Ok(false)
	}
	/// Preserve the original 100-row created_at/idempotency-key page and bounded JSON preview.
	async fn egress_requests(
		&mut self,
		_id: Uuid,
		_offset: u64,
	) -> Result<Vec<aidash_domain::egress::RequestRecord>> {
		Ok(vec![])
	}
	async fn egress_waits(&mut self, _run: &RunMetadata, _offset: u64) -> Result<Vec<EgressWait>> {
		Ok(vec![])
	}
	async fn stints(&mut self, _id: Uuid, _page: &InspectionPage) -> Result<StintPage> {
		Ok(StintPage::default())
	}
	/// Whether a memory deletion notice reached this Run's Context Journal.
	async fn memory_notice_received(&mut self, _id: Uuid) -> Result<bool> {
		Ok(false)
	}
	/// The state of a Context Journal whose events have left the database.
	async fn journal_state(&mut self, _id: Uuid) -> Result<Option<JournalState>> {
		Ok(None)
	}
	async fn provider_tool_activity(
		&mut self,
		_id: Uuid,
		_offset: u64,
	) -> Result<Vec<aidash_domain::tool::provider_tools::Activity>> {
		Ok(vec![])
	}
	async fn invocations(&mut self, id: Uuid, offset: u64) -> Result<Vec<InvocationSummary>>;
	async fn memory(&mut self, run: &RunMetadata)
	-> Result<Option<aidash_domain::memory::Binding>>;
}
/// Work that borrows one [`RunDetailsScope`] and leaves the transaction with its scope.
pub type RunDetailsScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn RunDetailsScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait RunDetailsRepository: Send + Sync {
	/// The media input routes of `run`'s executable Binding snapshot.
	async fn media_input_routes(
		&self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
	) -> Result<Vec<Vec<String>>>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		work: RunDetailsScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}
