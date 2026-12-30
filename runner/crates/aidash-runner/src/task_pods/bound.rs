//! One Task call, bound to the Pod incarnation its placement names.
use super::*;
use aidash_runner_protocol::{
	BrowserCallRequest, BrowserStartRequest, CommandRequest, FileManifestRequest, FilePatchRequest,
	FileReadRequest, FileSearchRequest, FileWriteRequest, LogRequest, McpCallRequest,
	McpStartRequest, PreviewStartRequest, PythonStartRequest,
	script::{ScriptRun, ScriptStop},
	task::{
		BackgroundEndedRequest, BrowserRequest, ChangeRequest, ClearThread, OperationRequest,
		RefuseCommand, RunRequest, SpaceRequest, StopRun, ViewerHeartbeat,
	},
};

/// What must hold before a call reaches its Pod.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Gate {
	/// The placement is live. While admission is closed this holds without
	/// asking Kubernetes, so that running operations stay supervised.
	Supervision,
	/// The placement is live, also while admission is closed.
	Placement,
	/// The placement is live, and this Runner proved its sandbox.
	Admission,
}

/// The Scratch Space a request names, if it names one.
pub(crate) trait Named {
	fn space(&self) -> Option<String> {
		None
	}
}
macro_rules! named {
	($($request:ty),+) => {
		$(impl Named for $request {
			fn space(&self) -> Option<String> {
				Some(self.scratch_space_id.to_string())
			}
		})+
	};
}
named!(
	BackgroundEndedRequest,
	BrowserStartRequest,
	ChangeRequest,
	CommandRequest,
	FileManifestRequest,
	FilePatchRequest,
	FileReadRequest,
	FileSearchRequest,
	FileWriteRequest,
	McpStartRequest,
	PreviewStartRequest,
	PythonStartRequest,
	RefuseCommand,
	RunRequest,
	ScriptRun,
	ScriptStop,
	SpaceRequest,
	StopRun,
	ViewerHeartbeat
);
impl Named for BrowserCallRequest {}
impl Named for BrowserRequest {}
impl Named for LogRequest {}
impl Named for McpCallRequest {}
impl Named for OperationRequest {}
impl Named for ClearThread {
	fn space(&self) -> Option<String> {
		Some(self.settings.scratch_space_id.to_string())
	}
}

/// The Pod incarnation of one call.
pub(crate) struct Bound {
	/// Its journal, and the placement every exec in it is fenced with.
	pub(crate) scope: Controller,
	pub(crate) space: String,
	/// How the journal names the incarnation. Callers know only the Space.
	pub(crate) allocation: String,
	pub(crate) pod: String,
}

impl Controller {
	/// Fence one Task call by what Kubernetes holds and renew its exec lease.
	pub(crate) async fn bind<T: Named>(
		&self,
		task: Uuid,
		call: TaskRequest<T>,
		gate: Gate,
	) -> Reply<(Bound, T)> {
		same_space(&call)?;
		let placement = if gate == Gate::Supervision && !self.admitted() {
			let p = serde_json::to_value(&call.placement).map_err(|_| bad())?;
			validate(&p, &task.to_string())?;
			p
		} else {
			let p = accept(task, &call)?;
			self.refuse_retired(&p)?;
			let live = self.live_placement(&p).await?;
			self.renew_lease(&p, call.lease_expires_at.unsigned_abs())
				.await?;
			live
		};
		if gate == Gate::Admission {
			self.require_admission()?;
		}
		let scope = self.execution_scope(&json!({"placement":placement}))?;
		let bound = Bound {
			scope,
			space: call.placement.scratch_space_id.to_string(),
			allocation: allocation(&placement),
			pod: name(&placement),
		};
		Ok((bound, call.request))
	}

	pub(crate) fn require_admission(&self) -> Reply<()> {
		if self.admitted() {
			return Ok(());
		}
		Err(refusal(
			StatusCode::CONFLICT,
			Code::AdmissionUnverified,
			"Runner admission is not verified",
		))
	}

	async fn live_placement(&self, p: &V) -> Reply<V> {
		let (pod, claim) = self.held(p).await?;
		let effective = match &pod {
			Some(pod) => live::effective(pod, p)?,
			None => p.clone(),
		};
		if let Some(claim) = &claim {
			live::check_claim(p, claim)?;
			live::check_storage(p, claim)?;
		}
		if pod.is_none() {
			self.refuse_other_writers(p).await?;
		}
		Ok(effective)
	}
}

/// A request that names a Space names the one of its placement.
pub(super) fn same_space<T: Named>(call: &TaskRequest<T>) -> Reply<()> {
	let space = call.placement.scratch_space_id.to_string();
	if call.request.space().is_some_and(|named| named != space) {
		return Err(bad());
	}
	Ok(())
}
