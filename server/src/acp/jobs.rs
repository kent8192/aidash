//! The jobs of External Agents on the Runner. A Worker starts the job of a turn and waits for its
//! end. What came of the turn arrives through [`complete`] alone.
use super::*;
use aidash_harness::acp::{self, Completion, Outcome};
use aidash_integrations::runner::RunnerRefusal;
use aidash_runner_protocol::job::{AcpControl, Call, Gateway, Job, JobRequest, JobResponse};
use secrecy::ExposeSecret;
use sha2::{Digest as _, Sha256};

pub(super) const TURN_SECONDS: u32 = 1800;
const POLL: Duration = Duration::from_secs(1);
/// How often in a row the Runner may fail to answer before its job counts as lost.
const MOST_FAILURES: u32 = 60;
/// Reasons for which only the person can bring their account back.
const SIGNED_OUT: [&str; 3] = [
	"authentication_required",
	"interactive_authentication_required",
	"authentication_unavailable",
];

/// The Runner names the storage and the lock of a job by a digest.
pub(super) fn profile_id(name: &str) -> String {
	format!("{:x}", Sha256::digest(name.as_bytes()))
}

/// One job under its operation.
#[derive(Clone)]
pub(super) struct Remote {
	runner: Runner,
	operation: OperationId,
}

impl Remote {
	pub fn new(runner: Runner, operation: OperationId) -> Self {
		Self { runner, operation }
	}

	async fn call(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		action: &str,
		body: Option<&Value>,
	) -> app::Result<Value> {
		let path = format!("/v3/external-agent-jobs/{}{action}", self.operation);
		self.runner.http.request(outside, method, &path, body).await
	}

	/// What the Runner says about the job. `None` if it has none.
	pub async fn look(&self, outside: &mut OutsideTx) -> app::Result<Option<JobResponse>> {
		let found = self.call(outside, "GET", "", None).await?;
		if found["status"] == "absent" {
			return Ok(None);
		}
		Ok(Some(serde_json::from_value(found)?))
	}

	/// Submitting the same job again does not start another one.
	pub async fn submit(&self, outside: &mut OutsideTx, request: &JobRequest) -> app::Result<()> {
		let body = serde_json::to_value(request)?;
		self.runner
			.http
			.request(outside, "POST", "/v3/external-agent-jobs", Some(&body))
			.await?;
		Ok(())
	}

	async fn attach(&self, outside: &mut OutsideTx, control: &AcpControl) -> app::Result<()> {
		let body = serde_json::to_value(control)?;
		self.call(outside, "POST", "/control", Some(&body)).await?;
		Ok(())
	}

	/// End the job. One that has not started never does.
	pub async fn cancel(&self, outside: &mut OutsideTx) -> app::Result<()> {
		self.call(outside, "POST", "/cancel", None).await?;
		Ok(())
	}

	/// Let the Runner forget a job that has ended.
	pub async fn forget(&self, outside: &mut OutsideTx) {
		if let Err(error) = self.call(outside, "POST", "/ack", None).await {
			tracing::debug!(%error, operation = %self.operation, "A job was not acknowledged");
		}
	}
}

pub(super) fn has_ended(job: &JobResponse) -> bool {
	matches!(
		job.status.as_str(),
		"cancelled" | "failed" | "completed" | "uncertain"
	)
}

/// Whether the Runner refused a request for good.
fn is_final(error: &app::Error) -> bool {
	RunnerRefusal::of(error).is_some_and(|refusal| {
		(400..500).contains(&refusal.status) && !matches!(refusal.status, 408 | 409 | 429)
	})
}

/// Cancels the job if whoever waits for it is dropped.
struct Waiting {
	job: Option<Remote>,
}

impl Drop for Waiting {
	fn drop(&mut self) {
		let Some(job) = self.job.take() else { return };
		let operation = job.operation;
		tokio::spawn(async move {
			for _ in 0..5 {
				let job = job.clone();
				let ended = try_isolated_root(move |outside| {
					Box::pin(async move { job.cancel(outside).await })
				})
				.await;
				match ended {
					Ok(Ok(())) => return,
					// The process stops. The next Worker of the Run finds the job.
					Err(_) => return,
					Ok(Err(error)) => {
						tracing::warn!(%error, %operation, "Could not cancel a job");
					}
				}
				tokio::time::sleep(POLL).await;
			}
		});
	}
}

fn request_of(
	store: &Store,
	runner: &Runner,
	tenant: TenantId,
	turn: &acp::Turn,
) -> app::Result<JobRequest> {
	let settings = runner.external_agents()?;
	let (auth, operation) = (turn.authority, turn.operation);
	let harness = turn.agent.harness;
	let (profile, gateway) = match turn.auth_mode {
		ExternalAgentAuthMode::SubscriptionOAuth => (format!("acp:{tenant}:{harness}"), None),
		ExternalAgentAuthMode::ApiKeyGateway => {
			let (base_url, token) = gateway::address(store, runner, tenant, turn)?;
			let headers = [(
				aidash_domain::external_agent::GATEWAY_HEADER.to_owned(),
				token.expose_secret().to_owned(),
			)];
			(
				format!("acp-run:{tenant}:{harness}:{}", auth.run_id),
				Some(Gateway {
					base_url,
					headers: headers.into(),
				}),
			)
		}
	};
	let token = tokens::of_run(store, tokens::Purpose::Control, tenant, auth, operation)?;
	Ok(JobRequest {
		operation_id: operation.get(),
		profile_id: profile_id(&profile),
		tenant: Some(tenant.to_string()),
		job: Job {
			harness: harness.to_string(),
			timeout_seconds: TURN_SECONDS,
			// The Pod takes the prompt from its manifest, which has no limit of the Runner.
			request: Call::Prompt {
				text: "The manifest has the prompt.".into(),
				model: turn.agent.model.clone(),
				session: turn.session.as_ref().map(|(id, _)| id.clone()),
			},
			permission_wait_seconds: None,
			gateway,
		},
		files: None,
		profile_mode: None,
		credential_generation: None,
		instance: None,
		control: Some(AcpControl {
			url: format!("{}{ROUTES}jobs/{operation}", settings.control_url),
			token: token.expose_secret().to_owned(),
			egress_ip: None,
			egress_port: None,
		}),
	})
}

pub(crate) async fn cancel_turn(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	intent: acp::UrgentCancel,
) -> app::Result<bool> {
	if auth.generation != intent.generation {
		return Err(app::Error::Conflict("Stale ACP cancellation".into()));
	}
	let runner = Runner::for_agents(store)
		.await?
		.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))?;
	Remote::new(runner, intent.operation)
		.cancel(outside)
		.await?;
	Ok(true)
}

/// Have the job of `turn` run, and wait until it is over. See
/// [`aidash_harness::Runtime::take_turn`] for what the result means.
pub(crate) async fn take_turn(
	store: &Store,
	outside: &mut OutsideTx,
	turn: acp::Turn,
) -> app::Result<()> {
	let runner = Runner::for_agents(store)
		.await?
		.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))?;
	let ws = turn.authority.workspace_id;
	let tenant = store
		.read_task(outside, ws, turn.authority.task_id, |state, _| {
			Ok(state.tenant.id)
		})
		.await?;
	let request = request_of(store, &runner, tenant, &turn)?;
	let job = Remote::new(runner.clone(), turn.operation);
	let mut waiting = Waiting {
		job: Some(job.clone()),
	};
	let ended = wait(outside, &job, &request, || {
		request_of(store, &runner, tenant, &turn)
	})
	.await;
	if ended.is_ok() {
		waiting.job = None;
		job.forget(outside).await;
	}
	ended.or_else(|end| match end {
		End::Refused(error) => {
			waiting.job = None;
			Err(error)
		}
		// Whatever is left of it is cancelled by the guard. The turn counts as lost.
		End::Unknown => Ok(()),
	})
}

enum End {
	/// It never started and never will.
	Refused(app::Error),
	Unknown,
}

async fn wait(
	outside: &mut OutsideTx,
	job: &Remote,
	request: &JobRequest,
	renew: impl Fn() -> app::Result<JobRequest> + Sync,
) -> Result<(), End> {
	let mut failures = 0;
	let mut is_known = false;
	loop {
		let step = async {
			let Some(found) = job.look(outside).await? else {
				if is_known {
					return Ok(true);
				}
				job.submit(outside, request).await?;
				is_known = true;
				return Ok(false);
			};
			is_known = true;
			if found.awaiting_control == Some(true) {
				// Another Runner has the job and lost its token with the first one.
				if let Some(control) = renew()?.control {
					job.attach(outside, &control).await?;
				}
			}
			Ok::<_, app::Error>(has_ended(&found))
		}
		.await;
		match step {
			Ok(true) => return Ok(()),
			Ok(false) => failures = 0,
			Err(error) if !is_known && is_final(&error) => return Err(End::Refused(error)),
			Err(error) => {
				failures += 1;
				if failures == MOST_FAILURES {
					tracing::warn!(%error, "The Runner does not answer about an External Agent job");
					return Err(End::Unknown);
				}
			}
		}
		tokio::time::sleep(POLL).await;
	}
}

/// Take in how a turn ended. An account or a key that the vendor refused is out of use first, so
/// that the Run waits for it and does not try it again.
pub(super) async fn complete(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	auth: RunAuthority,
	operation: OperationId,
	completion: Completion,
) -> app::Result<()> {
	if let Outcome::Failed { reason, .. } = &completion.reply.outcome {
		let is_signed_out = SIGNED_OUT.contains(&reason.as_str());
		if is_signed_out || reason == "api_key_rejected" {
			let turn = store
				.read_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| Ok(acp::turn(state, auth, operation, now).ok()),
				)
				.await?;
			if let Some(turn) = turn {
				match (turn.auth_mode, turn.agent.connection_id) {
					(ExternalAgentAuthMode::SubscriptionOAuth, _) if is_signed_out => {
						profiles::signed_out(store, outside, tenant, auth, turn.agent.harness)
							.await?;
					}
					(ExternalAgentAuthMode::ApiKeyGateway, Some(connection)) => {
						store
							.connection_refused(outside, tenant, connection, turn.started_at)
							.await?;
					}
					_ => {}
				}
			}
		}
	}
	let quota_bytes = crate::worker::checkpoint_quota()
		.unwrap_or_else(|_| aidash_domain::CheckpointPolicy::default().quota_bytes);
	acp::complete_with_quota(outside, store, auth, operation, completion, quota_bytes).await
}
