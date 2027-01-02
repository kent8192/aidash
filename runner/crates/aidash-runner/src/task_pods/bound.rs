//! One Task call, bound to the Pod incarnation its placement names.
use super::*;
use aidash_runner_protocol::{
	BrowserCallRequest, BrowserStartRequest, CommandRequest, FileManifestRequest, FilePatchRequest,
	FileReadRequest, FileSearchRequest, FileWriteRequest, LogRequest, McpCallRequest,
	McpStartRequest, PreviewStartRequest, PythonStartRequest,
	script::{ScriptRun, ScriptStop},
	task::{
		AcpStart, BackgroundEndedRequest, BrowserRequest, ChangeRequest, ClearThread,
		OperationRequest, PackagesRequest, RefuseCommand, RunRequest, ScratchArchiveReadRequest,
		ScratchArchiveWriteRequest, ScratchFingerprintRequest, SpaceRequest, StopRun,
		ViewerHeartbeat,
	},
};

/// What must hold before a call reaches its Pod.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Gate {
	/// The placement is live. While admission is closed this holds without
	/// asking Kubernetes, so that running operations stay supervised.
	Supervision,
	/// Like `Supervision`, but the placement may also be one that a later generation
	/// replaced. That lets a call read its journal, and renews no lease.
	Journal,
	/// The placement is live, also while admission is closed.
	Placement,
	/// The placement is live, and this Runner proved its sandbox.
	Admission,
	/// A read allowed under the caller's own grant, even after suspension.
	Read,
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
	AcpStart,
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
	PackagesRequest,
	ScratchArchiveReadRequest,
	ScratchArchiveWriteRequest,
	ScratchFingerprintRequest,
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
		let supervises = matches!(gate, Gate::Supervision | Gate::Journal);
		let placement = if supervises && !self.admitted() {
			let p = serde_json::to_value(&call.placement).map_err(|_| bad())?;
			validate(&p, &task.to_string())?;
			if gate != Gate::Journal {
				self.require_running(&p)?;
			}
			p
		} else {
			let p = accept(task, &call)?;
			match self.live_placement(&p).await {
				Ok(live) => {
					if !matches!(gate, Gate::Read | Gate::Journal) {
						self.renew_lease(&p, call.lease_expires_at.unsigned_abs())
							.await?;
					}
					live
				}
				Err(error)
					if gate == Gate::Journal
						&& *error.code() == Code::StaleGeneration
						&& self.is_replaced(&p).await? =>
				{
					p
				}
				Err(error) => return Err(error),
			}
		};
		if matches!(gate, Gate::Admission | Gate::Read) {
			self.require_admission()?;
		}
		let mut bound = self.bound(&placement)?;
		if gate == Gate::Read {
			bound.scope.read_deadline = Some(call.lease_expires_at.unsigned_abs());
		}
		Ok((bound, call.request))
	}

	pub(crate) fn bound(&self, placement: &V) -> Reply<Bound> {
		Ok(Bound {
			scope: self.execution_scope(&json!({"placement":placement}))?,
			space: id(&placement["scratch_space_id"])?.into(),
			allocation: allocation(placement),
			pod: name(placement),
		})
	}

	/// Whether a later generation took the place of this one, so that nothing starts
	/// in it any more.
	async fn is_replaced(&self, p: &V) -> Reply<bool> {
		match self.refuse_replaced(p).await {
			Ok(_) => Ok(false),
			Err(error) if *error.code() == Code::StaleGeneration => Ok(true),
			Err(error) => Err(error),
		}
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

	pub(super) async fn live_placement(&self, p: &V) -> Reply<V> {
		self.refuse_retired(p)?;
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
