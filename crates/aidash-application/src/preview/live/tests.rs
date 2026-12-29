//! Live preview limits, startup and termination.
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
struct Fake {
	domain: Option<String>,
	ceilings: Limits,
	workspace: Option<Limits>,
	current: Option<Uuid>,
	run: Option<RunAuthority>,
	pinned: BTreeMap<Uuid, RunAuthority>,
	rows: BTreeMap<Uuid, LivePreview>,
}

impl Fake {
	fn new() -> Self {
		let mut scope = Self {
			domain: Some("aidashusercontent.app".into()),
			ceilings: Limits::default(),
			..Self::default()
		};
		scope.run = Some(RunAuthority {
			workspace_id: scope.workspace_id(),
			run_id: Uuid::new_v4().into(),
			task_id: Uuid::new_v4().into(),
			generation: aidash_domain::ExecutionGeneration::FIRST.next().unwrap(),
		});
		scope
	}
}

#[async_trait]
impl Scope for Fake {
	fn workspace_id(&self) -> WorkspaceId {
		Uuid::from_u128(1).into()
	}
	fn domain(&self) -> Option<&str> {
		self.domain.as_deref()
	}
	fn ceilings(&self) -> Limits {
		self.ceilings.clone()
	}
	async fn workspace_limits(&mut self, _workspace: WorkspaceId) -> Result<Option<Limits>> {
		Ok(self.workspace.clone())
	}
	async fn run(&mut self) -> Result<RunAuthority> {
		self.run.ok_or(Error::Unauthorized)
	}
	async fn current(&mut self, _run: RunId) -> Result<Option<LivePreview>> {
		Ok(self.current.and_then(|id| self.rows.get(&id).cloned()))
	}
	async fn by_id(&mut self, id: Uuid) -> Result<Option<LivePreview>> {
		Ok(self.rows.get(&id).cloned())
	}
	async fn insert(&mut self, preview: &LivePreview, authority: &RunAuthority) -> Result<()> {
		if self.run.as_ref() != Some(authority) {
			return Err(Error::Unauthorized);
		}
		self.pinned.insert(preview.id, *authority);
		self.rows.insert(preview.id, preview.clone());
		self.current = Some(preview.id);
		Ok(())
	}
	async fn authorized(&mut self, id: Uuid) -> Result<bool> {
		Ok(self
			.pinned
			.get(&id)
			.is_some_and(|authority| Some(authority) == self.run.as_ref()))
	}
	async fn save(&mut self, preview: &LivePreview) -> Result<()> {
		self.rows.insert(preview.id, preview.clone());
		Ok(())
	}
	async fn unsettled(&mut self) -> Result<Vec<LivePreview>> {
		Ok(self
			.rows
			.values()
			.filter(|preview| !preview.state().is_stopped() || preview.needs_termination())
			.cloned()
			.collect())
	}
}

#[tokio::test]
async fn replacing_a_start_and_losing_the_lease_end_access_even_on_an_idle_socket() {
	let mut scope = Fake::new();
	let first = start(&mut scope, &request("server", 3000)).await.unwrap();
	let next = start(&mut scope, &request("server", 3001)).await.unwrap();
	let now = Utc::now();
	let old = serving(&mut scope, first, "10.0.0.2", "", now)
		.await
		.unwrap();
	assert_eq!(old.status.stop_reason, Some(StopReason::Replaced));
	let id = next.id;
	serving(&mut scope, next, "10.0.0.3", "", now)
		.await
		.unwrap();
	let later = now + chrono::Duration::seconds(1);
	let response = admit_request(&mut scope, id, false, later)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(response.last_request_at, now);
	let response = admit_request(&mut scope, id, true, later)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(response.last_request_at, later);
	let run = scope.run.as_mut().unwrap();
	run.generation = run.generation.next().unwrap();
	assert!(
		admit_request(&mut scope, id, false, later)
			.await
			.unwrap()
			.is_none()
	);
	assert_eq!(
		scope.rows[&id].stop_reason(),
		Some(StopReason::RunAuthorityRevoked)
	);
	assert_eq!(sweep(&mut scope, later).await.unwrap().terminate.len(), 2);
}

fn request(command: &str, port: u16) -> Start {
	Start {
		command: command.into(),
		port,
	}
}

#[tokio::test]
async fn a_deployment_without_a_preview_domain_starts_nothing() {
	let mut scope = Fake::new();
	scope.domain = None;
	let error = start(&mut scope, &request("python3 -m http.server 3000", 3000))
		.await
		.unwrap_err();
	assert_eq!(
		error.pod_fault(),
		Some(&aidash_domain::capabilities::faults::PodFault::PreviewUnavailable),
		"{error}"
	);
}

#[tokio::test]
async fn a_workspace_lowers_the_limits_and_a_start_uses_them() {
	let mut scope = Fake::new();
	scope.workspace = Some(Limits::new(300, 1800).unwrap());
	let preview = start(&mut scope, &request("python3 -m http.server 3000", 3000))
		.await
		.unwrap();
	assert_eq!(preview.limits, Limits::new(300, 1800).unwrap());
	assert_eq!(
		preview.expires_at,
		preview.started_at + chrono::TimeDelta::seconds(1800)
	);
}

#[tokio::test]
async fn a_started_preview_reports_where_it_serves_but_never_the_address() {
	let mut scope = Fake::new();
	let preview = start(&mut scope, &request("python3 -m http.server 3000", 3000))
		.await
		.unwrap();
	let started = serving(
		&mut scope,
		preview,
		"10.0.0.7",
		"listening on 3000",
		Utc::now(),
	)
	.await
	.unwrap();
	assert_eq!(started.status.state, State::Running);
	assert_eq!(
		serde_json::to_value(&started.status)
			.unwrap()
			.get("pod_host"),
		None
	);
	assert_eq!(started.startup_log, "listening on 3000");
}

#[tokio::test]
async fn the_idle_limit_stops_it_and_waits_for_termination_proof() {
	let mut scope = Fake::new();
	scope.ceilings = Limits::new(60, 600).unwrap();
	let preview = start(&mut scope, &request("python3 -m http.server 3000", 3000))
		.await
		.unwrap();
	let started_at = Utc::now();
	serving(&mut scope, preview.clone(), "10.0.0.7", "", started_at)
		.await
		.unwrap();
	let sweep = sweep(&mut scope, started_at + chrono::TimeDelta::seconds(61))
		.await
		.unwrap();
	assert_eq!(sweep.terminate.len(), 1);
	assert_eq!(sweep.terminate[0].stop_reason(), Some(StopReason::Idle));
	assert!(settled(&mut scope, preview.id).await.unwrap().is_some());
}

#[tokio::test]
async fn the_absolute_limit_stops_it_even_with_fresh_requests() {
	let mut scope = Fake::new();
	scope.ceilings = Limits::new(300, 600).unwrap();
	let preview = start(&mut scope, &request("python3 -m http.server 3000", 3000))
		.await
		.unwrap();
	let started_at = Utc::now();
	serving(&mut scope, preview.clone(), "10.0.0.7", "", started_at)
		.await
		.unwrap();
	// A fresh request within the idle limit, but past the absolute deadline.
	scope
		.rows
		.get_mut(&preview.id)
		.unwrap()
		.touched(started_at + chrono::TimeDelta::seconds(599));
	let sweep = sweep(&mut scope, started_at + chrono::TimeDelta::seconds(601))
		.await
		.unwrap();
	assert_eq!(sweep.terminate[0].stop_reason(), Some(StopReason::Absolute));
}

#[tokio::test]
async fn stopping_is_idempotent_and_keeps_the_first_reason() {
	let mut scope = Fake::new();
	let preview = start(&mut scope, &request("python3 -m http.server 3000", 3000))
		.await
		.unwrap();
	serving(&mut scope, preview.clone(), "10.0.0.7", "", Utc::now())
		.await
		.unwrap();
	let stopped = stop(&mut scope, preview.id, StopReason::RunCancelled)
		.await
		.unwrap();
	assert_eq!(stopped.stop_reason(), Some(StopReason::RunCancelled));
	let again = stop(&mut scope, preview.id, StopReason::Idle)
		.await
		.unwrap();
	assert_eq!(again.stop_reason(), Some(StopReason::RunCancelled));
}

#[tokio::test]
async fn a_late_start_reply_leaves_the_stopped_process_to_be_reaped() {
	let mut scope = Fake::new();
	let preview = start(&mut scope, &request("server", 3000)).await.unwrap();
	stop(&mut scope, preview.id, StopReason::RunAuthorityRevoked)
		.await
		.unwrap();
	settled(&mut scope, preview.id).await.unwrap();
	let reply = serving(&mut scope, preview, "10.0.0.7", "", Utc::now())
		.await
		.unwrap();
	assert_eq!(
		reply.status.stop_reason,
		Some(StopReason::RunAuthorityRevoked)
	);
	assert_eq!(
		sweep(&mut scope, Utc::now()).await.unwrap().terminate.len(),
		1
	);
}
