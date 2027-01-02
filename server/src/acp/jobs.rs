//! External Agent turns inside the Run's Execution Pod (`PL1`, `PL2`, `contracts.md` #8) plus
//! `Remote` auth-job helpers for separate short-lived sign-in and renewal Pods (`OA4`, `OA6`).
use super::*;
use crate::{
	registry::pod_lease_for as lease_for,
	worker::pod_tools::{AcpPodSession, is_pod_gone_error},
};
use aidash_application::{
	ports::tools::SessionScope,
	provider_access::{Context as AccessContext, ProviderAccess as _},
};
use aidash_domain::{PodReason, RunKind, RunPodState, plan_connections::Disposition};
use aidash_harness::acp::{self, Completion, Outcome};
use aidash_integrations::runner::RunnerRefusal;
use aidash_runner_protocol::{
	job::{AcpControl, Gateway, JobRequest, JobResponse},
	task::AcpStart,
};
use secrecy::ExposeSecret;
use sha2::{Digest as _, Sha256};
use std::num::NonZeroU64;

pub(super) const TURN_SECONDS: u32 = 1800;
const POLL: Duration = Duration::from_secs(1);
/// How often in a row the Runner may fail to answer before its operation counts as lost.
const MOST_FAILURES: u32 = 60;
/// Reasons for which only the person can bring their account back.
const SIGNED_OUT: [&str; 3] = [
	"authentication_required",
	"interactive_authentication_required",
	"authentication_unavailable",
];

/// The Runner names the storage and the lock of an auth job by a digest.
pub(super) fn profile_id(name: &str) -> String {
	format!("{:x}", Sha256::digest(name.as_bytes()))
}

/// One short-lived auth job (`Call::Authenticate` or `Call::Renew`) under `/v3/external-agent-jobs`.
/// Prompt turns never use this path; they run inside the Run's shared Execution Pod.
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

	/// What the Runner says about the auth job. `None` if it has none.
	pub async fn look(&self, outside: &mut OutsideTx) -> app::Result<Option<JobResponse>> {
		let found = self.call(outside, "GET", "", None).await?;
		if found["status"] == "absent" {
			return Ok(None);
		}
		Ok(Some(serde_json::from_value(found)?))
	}

	/// Submitting the same auth job again does not start another one.
	pub async fn submit(&self, outside: &mut OutsideTx, request: &JobRequest) -> app::Result<()> {
		let body = serde_json::to_value(request)?;
		self.runner
			.http
			.request(outside, "POST", "/v3/external-agent-jobs", Some(&body))
			.await?;
		Ok(())
	}

	/// End the auth job. One that has not started never does.
	pub async fn cancel(&self, outside: &mut OutsideTx) -> app::Result<()> {
		self.call(outside, "POST", "/cancel", None).await?;
		Ok(())
	}

	/// Let the Runner forget an auth job that has ended.
	pub async fn forget(&self, outside: &mut OutsideTx) {
		if let Err(error) = self.call(outside, "POST", "/ack", None).await {
			tracing::debug!(%error, operation = %self.operation, "An auth job was not acknowledged");
		}
	}
}

pub(super) fn has_ended(job: &JobResponse) -> bool {
	matches!(
		job.status.as_str(),
		"cancelled" | "failed" | "completed" | "uncertain" | "interrupted"
	)
}

/// Whether the Runner refused a request for good.
fn is_final(error: &app::Error) -> bool {
	RunnerRefusal::of(error).is_some_and(|refusal| {
		(400..500).contains(&refusal.status) && !matches!(refusal.status, 408 | 409 | 429)
	})
}

/// Cancels ONLY this ACP operation inside the shared Execution Pod if whoever waits for it is
/// dropped (never stops the whole Pod; `pods/suspend` ends the rest).
struct Waiting {
	target: Option<(Runner, RunAuthority, NonZeroU64, OperationId)>,
}

impl Drop for Waiting {
	fn drop(&mut self) {
		let Some((runner, auth, pod_generation, operation)) = self.target.take() else {
			return;
		};
		tokio::spawn(async move {
			for _ in 0..5 {
				let runner = runner.clone();
				let ended = try_isolated_root(move |outside| {
					Box::pin(async move {
						let lease = lease_for(
							SessionScope::Run(auth),
							pod_generation,
							Utc::now() + chrono::Duration::seconds(30),
						);
						runner
							.http
							.pod(&lease)
							.acp_cancel(outside, operation.get())
							.await
					})
				})
				.await;
				match ended {
					Ok(Ok(_)) => return,
					Err(_) => return,
					Ok(Err(error)) => {
						tracing::warn!(%error, %operation, "Could not cancel an ACP turn in the Execution Pod");
					}
				}
				tokio::time::sleep(POLL).await;
			}
		});
	}
}

fn acp_start_request(
	store: &Store,
	runner: &Runner,
	tenant: TenantId,
	turn: &acp::Turn,
	proxy_credential: Option<aidash_runner_protocol::EgressCredential>,
) -> app::Result<AcpStart> {
	let settings = runner.external_agents()?;
	let (auth, operation) = (turn.authority, turn.operation);
	let delegated_auth = turn.auth_mode == ExternalAgentAuthMode::SubscriptionOAuth
		&& turn.agent.harness == Harness::Antigravity;
	let gateway = if delegated_auth {
		None
	} else {
		let (base_url, gateway_token) = gateway::address(store, runner, tenant, turn)?;
		let headers = [(
			aidash_domain::external_agent::GATEWAY_HEADER.to_owned(),
			gateway_token.expose_secret().to_owned(),
		)];
		Some(Gateway {
			base_url,
			headers: headers.into(),
		})
	};
	let control_token = tokens::of_run(store, tokens::Purpose::Control, tenant, auth, operation)?;
	Ok(AcpStart {
		scratch_space_id: auth.run_id.to_string(),
		run_id: auth.run_id.to_string(),
		operation_id: operation.get(),
		harness: turn.agent.harness.to_string(),
		timeout_seconds: TURN_SECONDS,
		delegated_auth,
		gateway,
		control: AcpControl {
			url: format!("{}{ROUTES}jobs/{operation}", settings.control_url),
			token: control_token.expose_secret().to_owned(),
			egress_ip: None,
			egress_port: None,
		},
		proxy_credential,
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
	let Some(pod) = store
		.get_execution_pod(outside, auth.workspace_id, auth.run_id)
		.await?
	else {
		return Ok(false);
	};
	if matches!(pod.state, RunPodState::Releasing | RunPodState::Gone) {
		return Ok(false);
	}
	let expires_at = store
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				Ok(state
					.admit(auth, now)?
					.lease_expires_at
					.unwrap_or(now + chrono::Duration::seconds(30)))
			},
		)
		.await?;
	let lease = lease_for(SessionScope::Run(auth), pod.pod_generation, expires_at);
	let reply = runner
		.http
		.pod(&lease)
		.acp_cancel(outside, intent.operation.get())
		.await?;
	Ok(has_ended(&reply))
}

/// Run `turn` inside the Run's shared Execution Pod (`PL1`, `PL2`), driving periodic checkpoints
/// and package tracking while waiting for the turn to end.
pub(crate) async fn take_turn(
	store: &Store,
	outside: &mut OutsideTx,
	turn: acp::Turn,
) -> app::Result<()> {
	let runner = Runner::for_agents(store)
		.await?
		.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))?;
	let auth = turn.authority;
	let tenant = store
		.read_task(outside, auth.workspace_id, auth.task_id, |state, _| {
			Ok(state.tenant.id)
		})
		.await?;
	// Ensure a Claude Code or Antigravity subscription access token is fresh before starting the
	// turn Pod operation so renewal always runs out-of-band in a short-lived auth Pod
	// (ADR 0295 OA6, ADR 0298).
	if turn.auth_mode == ExternalAgentAuthMode::SubscriptionOAuth
		&& matches!(
			turn.agent.harness,
			Harness::ClaudeCode | Harness::Antigravity
		) {
		let generation = accounts::ready(store, outside, tenant, turn.agent.harness).await?;
		acp::record_subscription_generation(outside, store, auth, turn.operation, generation)
			.await?;
	}
	let judge = turn.role == RunKind::GoalJudge;
	let delegated_auth = turn.auth_mode == ExternalAgentAuthMode::SubscriptionOAuth
		&& turn.agent.harness == Harness::Antigravity;
	let mut session =
		AcpPodSession::prepare(store, outside, &runner, auth, judge, turn.operation.get()).await?;
	let proxy_credential = if delegated_auth {
		session.sandbox_egress(outside).await?
	} else {
		session.harness_egress(outside).await?
	};
	let request = acp_start_request(store, &runner, tenant, &turn, proxy_credential)?;
	let pod_generation = session.pod_generation();
	let mut waiting = Waiting {
		target: Some((runner.clone(), auth, pod_generation, turn.operation)),
	};
	let outcome = wait_pod_turn(outside, &runner, &mut session, &request).await;
	match outcome {
		Ok(()) => {
			waiting.target = None;
			session.finish(outside).await;
			Ok(())
		}
		Err(End::PodLost(reason)) => {
			waiting.target = None;
			session.finish_pod_lost(outside, reason).await;
			// The turn was already started (or uncertainly dispatched) when the Pod died; count it as lost.
			Ok(())
		}
		Err(End::Refused { error, pod_lost }) => {
			waiting.target = None;
			if pod_lost {
				session.finish_pod_lost(outside, None).await;
			}
			Err(error)
		}
		Err(End::Unknown) => {
			// Whatever is left is cancelled by `Waiting::drop`. The turn counts as lost.
			Ok(())
		}
	}
}

enum End {
	/// Proven never started before any ambiguous dispatch failure.
	Refused {
		error: app::Error,
		pod_lost: bool,
	},
	/// The Execution Pod died while the turn was running or after an ambiguous start attempt.
	PodLost(Option<PodReason>),
	Unknown,
}

fn pod_loss_reason(stop_reason: Option<&str>) -> Option<PodReason> {
	match stop_reason? {
		"pod_oom" | "out_of_memory" => Some(PodReason::OutOfMemory),
		"pod_evicted" | "evicted" => Some(PodReason::Evicted),
		"pod_lost" => Some(PodReason::PodLost),
		_ => None,
	}
}

async fn wait_pod_turn(
	outside: &mut OutsideTx,
	runner: &Runner,
	session: &mut AcpPodSession<'_>,
	request: &AcpStart,
) -> Result<(), End> {
	let mut failures = 0;
	let mut is_known = false;
	// Once an `acp_start` call is transmitted and fails ambiguously (timeout/5xx/transport),
	// the Runner may already have accepted and started the operation. A subsequent refusal or
	// pod-loss can no longer certify `ProvenUnqueued` (ADR 0295 H4).
	let mut dispatch_attempted = false;
	let operation_id = request.operation_id;
	loop {
		let lease = match session.lease(outside).await {
			Ok(lease) => lease,
			Err(error)
				if error.is_forbidden()
					|| matches!(
						error,
						app::Error::Domain(_)
							| app::Error::ToolRefused(_)
							| app::Error::NotFound(_)
					) =>
			{
				// The Task stopped or Run authority ended; exit immediately so `Waiting::drop`
				// cancels any in-Pod ACP turn and the Worker lets go of the Run cleanly.
				return Err(if is_known || dispatch_attempted {
					End::Unknown
				} else {
					End::Refused {
						error,
						pod_lost: false,
					}
				});
			}
			Err(error) => {
				dispatch_attempted = true;
				failures += 1;
				if failures == MOST_FAILURES {
					tracing::warn!(%error, "Could not renew Execution Pod lease for ACP turn");
					return Err(End::Unknown);
				}
				tokio::time::sleep(POLL).await;
				continue;
			}
		};
		let step = async {
			let found = if !is_known {
				let reply = runner.http.pod(&lease).acp_start(outside, request).await?;
				dispatch_attempted = true;
				is_known = true;
				reply
			} else {
				let reply = runner
					.http
					.pod(&lease)
					.acp_status(outside, operation_id)
					.await?;
				if reply.status == "absent" {
					return Ok::<_, app::Error>(Some(None));
				}
				reply
			};
			if has_ended(&found) {
				return Ok(Some(pod_loss_reason(found.stop_reason.as_deref())));
			}
			session.tick_periodic(outside, &lease).await?;
			Ok(None)
		}
		.await;
		match step {
			Ok(Some(Some(loss))) => return Err(End::PodLost(Some(loss))),
			Ok(Some(None)) => return Ok(()),
			Ok(None) => failures = 0,
			Err(error) if !is_known && !dispatch_attempted && is_final(&error) => {
				return Err(End::Refused {
					error,
					pod_lost: false,
				});
			}
			Err(error) if !is_known && !dispatch_attempted && is_pod_gone_error(&error) => {
				return Err(End::Refused {
					error,
					pod_lost: true,
				});
			}
			Err(error) if (is_known || dispatch_attempted) && is_pod_gone_error(&error) => {
				return Err(End::PodLost(None));
			}
			Err(error) if dispatch_attempted && is_final(&error) => {
				// M-R2-01: After an ambiguous `acp_start`, `acp_status == "absent"` alone cannot
				// fence a delayed in-flight start request. Persist a cancellation tombstone on the
				// Runner via `acp_cancel`: ONLY `status == "cancelled"` with `unknown == Some(true)`
				// proves the operation never started AND blocks any late `acp_start` durably.
				if let Ok(lease) = session.lease(outside).await
					&& let Ok(reply) = runner
						.http
						.pod(&lease)
						.acp_cancel(outside, operation_id)
						.await
				{
					if reply.status == "cancelled" && reply.unknown == Some(true) {
						return Err(End::Refused {
							error,
							pod_lost: false,
						});
					}
					if let Some(loss) = pod_loss_reason(reply.stop_reason.as_deref()) {
						return Err(End::PodLost(Some(loss)));
					}
					if has_ended(&reply) {
						return Ok(());
					}
				}
				return Err(End::Unknown);
			}
			Err(error) => {
				dispatch_attempted = true;
				failures += 1;
				if failures == MOST_FAILURES {
					tracing::warn!(%error, "The Runner does not answer about an External Agent turn");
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
		// Under the OAuth gateway, a rejected subscription token also surfaces as
		// `api_key_rejected` because the harness sees a gateway (ADR 0295 OA6).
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
				match (turn.auth_mode, turn.agent.harness, turn.agent.connection_id) {
					(
						ExternalAgentAuthMode::SubscriptionOAuth,
						Harness::ClaudeCode | Harness::Antigravity,
						_,
					) => {
						accounts::signed_out(
							store,
							outside,
							tenant,
							turn.agent.harness,
							turn.rejected_subscription_generation
								.or(turn.subscription_credential_generation),
							turn.started_at,
						)
						.await?;
					}
					(ExternalAgentAuthMode::SubscriptionOAuth, Harness::Codex, _) => {
						if let Ok(plan) = crate::identity::plan_access(store, outside, auth).await {
							let context = AccessContext {
								tenant_id: tenant,
								workspace_id: Some(auth.workspace_id),
								run: Some(auth),
								..AccessContext::default()
							};
							let _ = plan
								.plan_rejected(outside, &context, Disposition::RefreshThenReconnect)
								.await;
						}
					}
					(ExternalAgentAuthMode::ApiKeyGateway, _, Some(connection)) => {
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
