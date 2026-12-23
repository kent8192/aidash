//! App Pods of a cluster (#1658 d7).
use super::{Body, RunnerHttp, refusal};
use aidash_application::{
	Error, OutsideTx, Result,
	ports::{
		app_pods::{
			AppPodState, AppPodSummary, AppPods, AppToolReply, CallAppTool, EnsureAppPod,
			StopAppPods,
		},
		capabilities::runner::RunnerTransport,
	},
	upstream::Service,
};
use aidash_runner_protocol::app_pod::{
	APP_PODS_PATH, AppPodsStopped, ENSURE_PATH, STOP_PATH, TOOL_PATH, package_path,
};
use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::sync::Arc;

fn decode<T: DeserializeOwned>(reply: Value) -> Result<T> {
	serde_json::from_value(reply)
		.map_err(|error| Error::upstream(Service::Runner, "call Runner", error.to_string()))
}

impl RunnerHttp {
	async fn app_pods<T: DeserializeOwned>(
		&self,
		outside: &mut OutsideTx,
		path: &str,
		body: &(impl Serialize + Sync),
	) -> Result<T> {
		let body = serde_json::to_value(body)?;
		decode(self.request(outside, "POST", path, Some(&body)).await?)
	}
}

#[async_trait]
impl AppPods for RunnerHttp {
	async fn ensure(&self, outside: &mut OutsideTx, wanted: &EnsureAppPod) -> Result<AppPodState> {
		self.app_pods(outside, ENSURE_PATH, wanted).await
	}

	async fn send_package(
		&self,
		outside: &mut OutsideTx,
		pod: &str,
		package: Arc<[u8]>,
	) -> Result<()> {
		let path = package_path(pod);
		let trace = crate::telemetry::traceparent();
		let (status, reply) = self
			.raw_request(
				outside,
				"POST",
				&path,
				Some(Body::Archive(package)),
				trace.as_ref(),
			)
			.await?;
		if status.is_success() {
			return Ok(());
		}
		Err(refusal(&path, status.as_u16(), &reply, trace))
	}

	async fn stop(&self, outside: &mut OutsideTx, named: &StopAppPods) -> Result<usize> {
		let stopped: AppPodsStopped = self.app_pods(outside, STOP_PATH, named).await?;
		Ok(stopped.ending)
	}

	async fn list(&self, outside: &mut OutsideTx) -> Result<Vec<AppPodSummary>> {
		decode(self.request(outside, "GET", APP_PODS_PATH, None).await?)
	}

	async fn call_tool(&self, outside: &mut OutsideTx, call: &CallAppTool) -> Result<AppToolReply> {
		self.app_pods(outside, TOOL_PATH, call).await
	}
}
