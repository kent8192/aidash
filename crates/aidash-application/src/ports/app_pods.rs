//! Where the App Pods of a Deployment run (#1658 d7): the Runner of a cluster,
//! or processes of this host.
use crate::{OutsideTx, Result};
pub use aidash_runner_protocol::app_pod::{
	AppPodKey, AppPodState, AppPodSummary, AppToolReply, CallAppTool, EnsureAppPod, StopAppPods,
	TOOL_SECONDS,
};
use async_trait::async_trait;
use std::sync::Arc;

/// Every call may be repeated: the key names one Pod.
#[async_trait]
pub trait AppPods: Send + Sync {
	/// Starts the Pod unless it exists, notes that it is used and says how far
	/// it is. It never waits for the Pod.
	async fn ensure(&self, outside: &mut OutsideTx, wanted: &EnsureAppPod) -> Result<AppPodState>;
	/// Hands a Pod that asked for it its package, a tar archive.
	async fn send_package(
		&self,
		outside: &mut OutsideTx,
		pod: &str,
		package: Arc<[u8]>,
	) -> Result<()>;
	/// Ends Pods once they finished the requests they have, and says how many
	/// are still ending.
	async fn stop(&self, outside: &mut OutsideTx, named: &StopAppPods) -> Result<usize>;
	async fn list(&self, outside: &mut OutsideTx) -> Result<Vec<AppPodSummary>>;
	/// Runs a bundled tool in its app's ready Pod.
	async fn call_tool(&self, outside: &mut OutsideTx, call: &CallAppTool) -> Result<AppToolReply>;
}
