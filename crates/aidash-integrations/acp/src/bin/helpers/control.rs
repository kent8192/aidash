//! `aidash-acp control`: one job of an External Agent, driven by Aidash's internal
//! control API and not by the Runner (ADR 0279).
//!
//! 1. Fetch the manifest and restore the session. The Runner owns live Scratch.
//! 2. Give a prompt's agent the Shared Task Context (ADR 0291).
//! 3. Run the turn. Meanwhile its records stream to Aidash and its tool calls are
//!    answered.
//! 4. Save what the next job goes on from, then report the outcome.
//!
//! What the agent wrote to `/work` stays private. Peers get only what it publishes.

use std::{
	env,
	error::Error,
	fs::DirBuilder,
	future::pending,
	os::unix::fs::DirBuilderExt,
	path::{Path, PathBuf},
	pin::pin,
	sync::Arc,
	time::{Duration, Instant},
};

use aidash_acp::{
	CancellationToken, ExternalAgentRecord, GatewayConfig, Recorder, SandboxMounts,
	SandboxPermissionBroker,
	antigravity_auth::{
		parse_antigravity_bundle, read_antigravity_token, sha256_bytes, write_antigravity_token,
		zeroize_and_unlink_antigravity_token,
	},
	beneath::remove,
	coordination::{Interrupt, Role},
	delegated::{install_agy_pre_tool_hook, rewrite_stdio_mcp_servers},
	process::{self, Harness, Host, Job, JobRequest, Mounts},
	shared_context::{
		BridgeCommand, Plugin, SharedContext, Skill, Staged, StagedSkill,
		cleanup_staged_with_manifest,
	},
};
use aidash_runner_protocol::job::{
	HARNESS_NOT_ISOLATED_CODE, HARNESS_NOT_ISOLATED_REASON, LocalAuthBundleGrant, OAuthRefreshGrant,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::mpsc, time::timeout};

use super::{
	bridge::{Bridge, ContextIndex, Socket},
	client::{ControlClient, Failure, Patience},
	pod::{self, Directories},
	sign_in,
	storage::{Archives, Storage},
};

/// Combined budget for startup fetches (manifest, sign-in, session and `/work`),
/// counted from job start so that slow ones cannot starve the agent timeout or
/// the uploads after the job.
const STARTUP_STAGING_BUDGET: Duration = Duration::from_secs(300);
/// Upper bound for the initial manifest fetch inside `STARTUP_STAGING_BUDGET`.
const MANIFEST_FETCH_BUDGET: Duration = Duration::from_secs(120);
/// How long the last records may take to reach Aidash after the turn.
const RECORDS_GRACE: Duration = Duration::from_secs(30);
/// Grace window for post-job uploads and the final `/complete` commit inside the
/// Runner Pod's `activeDeadlineSeconds` (`timeout + 450`) and token/lease lifetime
/// (`timeout + 540`).
const FINISH_UPLOAD_GRACE: Duration = Duration::from_secs(120);
/// Time reserved inside `finish_deadline` so earlier uploads cannot consume
/// the whole window and starve the final `/complete` commit.
const COMPLETE_RESERVE: Duration = Duration::from_secs(30);
/// `STARTUP_STAGING_BUDGET` (300 s) + `FINISH_UPLOAD_GRACE` (120 s), leaving
/// 30 s termination slack inside the Runner Pod's `activeDeadlineSeconds`
/// (`timeout + 450`).
const POD_DEADLINE_MARGIN_SECONDS: u64 = 420;
/// How long one small request may take.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// How much one request with records carries, unless a single record is larger.
const RECORDS_BYTES: usize = 256 << 10;

/// Compute the deadline for post-job uploads and `/complete` without shortening
/// retries when the agent itself used up `timeout_seconds`, while staying
/// inside the Pod's `activeDeadlineSeconds` (`timeout + 450`).
fn compute_finish_deadline(now: Instant, started_at: Instant, timeout_seconds: u64) -> Instant {
	let grace_deadline = now + FINISH_UPLOAD_GRACE;
	let pod_deadline = started_at
		+ Duration::from_secs(timeout_seconds.saturating_add(POD_DEADLINE_MARGIN_SECONDS));
	grace_deadline.min(pod_deadline)
}

/// Reserve a slice at the end of `finish_deadline` for `/complete`.
fn upload_deadline_for_finish(finish_deadline: Instant, now: Instant) -> Instant {
	let remaining = finish_deadline.saturating_duration_since(now);
	let reserve = COMPLETE_RESERVE.min(remaining / 2);
	finish_deadline - reserve
}

/// What Aidash wants this Pod to do.
#[derive(Deserialize)]
struct Manifest {
	harness: Harness,
	timeout_seconds: u64,
	request: JobRequest,
	#[serde(default)]
	gateway: Option<GatewayConfig>,
	/// Optional credentialed Workspace proxy.
	#[serde(default)]
	proxy: Option<String>,
	/// Run `Harness::Antigravity` in 2-container delegated sandbox mode using
	/// personal-subscription OAuth without a model gateway (ADR 0298).
	#[serde(default)]
	delegated_sandbox: bool,
	/// Whether `search_web` is allowed during a delegated sandbox turn (ADR 0298).
	#[serde(default)]
	allow_search_web: bool,
	#[serde(flatten)]
	task: TaskContext,
	#[serde(flatten)]
	archives: Archives,
}

/// What a prompt's agent gets from its Task.
#[derive(Default, Deserialize)]
#[serde(default)]
struct TaskContext {
	role_kind: Role,
	skills: Vec<Skill>,
	plugins: Vec<Plugin>,
	context_index: ContextIndex,
}

// Read the installed adapter, not a requested version or a value from the guest.
fn adapter_version(bin: &Path, harness: Harness) -> Option<String> {
	let modules = bin.parent()?;
	let package = match harness {
		Harness::ClaudeCode => "claude-agent-acp",
		Harness::Codex => "codex-acp",
		Harness::Antigravity => {
			return std::fs::read_to_string(modules.parent()?.join("agy.version"))
				.ok()
				.map(|v| v.trim().to_owned());
		}
	};
	let path = modules
		.join("@agentclientprotocol")
		.join(package)
		.join("package.json");
	let metadata: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
	metadata["version"].as_str().map(str::to_owned)
}

impl Manifest {
	async fn fetch(
		control: &mut ControlClient,
		adapters: &Path,
		deadline: Instant,
	) -> Result<Option<Self>, Box<dyn Error>> {
		let harness: Harness = serde_json::from_value(env::var("AIDASH_ACP_HARNESS")?.into())?;
		let version = adapter_version(adapters, harness).filter(|v| !v.is_empty());
		control.adapter = version
			.as_ref()
			.map(|v| format!("{}@{v}", harness.as_str()));
		let patience = Patience::until(deadline, REQUEST_LIMIT);
		let manifest: Self = match control.get("manifest", patience).await {
			Err(Failure::Refused {
				status: reqwest::StatusCode::CONFLICT,
				code: Some(code),
				..
			}) if code == HARNESS_NOT_ISOLATED_CODE => {
				let report = process::Report::failed(HARNESS_NOT_ISOLATED_REASON);
				let complete = json!({"reply":report,"write_back_failed":[]});
				control
					.post(
						"complete",
						complete.to_string(),
						Patience::once(REQUEST_LIMIT),
					)
					.await?;
				return Ok(None);
			}
			result => result?.ok_or("Aidash has no manifest for this job")?,
		};
		if version.is_none() || manifest.harness != harness {
			return Err("unverified ACP adapter".into());
		}
		let turn = matches!(
			manifest.request,
			JobRequest::Prompt { .. } | JobRequest::RecoverHistory { .. }
		);
		let delegated_sandbox = manifest.delegated_sandbox
			|| env::var_os("AIDASH_ACP_DELEGATED_SANDBOX").is_some_and(|v| v == "1");
		let local_auth_turn = turn && harness == Harness::Antigravity && delegated_sandbox;
		if (turn && manifest.gateway.is_none() && !local_auth_turn)
			|| (!turn && manifest.gateway.is_some())
			|| (delegated_sandbox && turn && harness != Harness::Antigravity)
			|| (!turn && env::var_os("AIDASH_ACP_GUEST_EXEC").is_some())
			|| (turn && env::var_os("AIDASH_ACP_AUTH_JOB").is_some())
			|| (matches!(
				manifest.request,
				JobRequest::Authenticate | JobRequest::Renew
			) && !matches!(harness, Harness::ClaudeCode | Harness::Antigravity))
		{
			return Err("invalid ACP isolation mode".into());
		}
		Ok(Some(manifest))
	}
}

/// The Shared Task Context of one prompt.
struct Participation {
	role: Role,
	shared: SharedContext,
	socket: Socket,
	staged: Staged,
}

/// Removes staged Skills from `/work` on every exit path (including mid-staging errors,
/// cancellation, or drop), keeping the exclusion manifest until removal actually succeeds
/// (ADR 0295 H7, M-R2-03).
struct StagedCleanup {
	work: PathBuf,
	owner: String,
	skills: Vec<StagedSkill>,
	created_dirs: Vec<PathBuf>,
	manifest: Option<PathBuf>,
	cleaned: bool,
}

impl StagedCleanup {
	/// Arm cleanup BEFORE staging touches `/work` so any partial staging failure or SIGKILL
	/// is already tracked by `AIDASH_ACP_STAGED_MANIFEST` (ADR 0295 M-R2-03).
	fn arm(work: PathBuf) -> Self {
		let manifest = env::var_os("AIDASH_ACP_STAGED_MANIFEST")
			.filter(|value| !value.is_empty())
			.map(PathBuf::from);
		Self {
			work,
			owner: String::new(),
			skills: Vec::new(),
			created_dirs: Vec::new(),
			manifest,
			cleaned: false,
		}
	}

	fn manifest(&self) -> Option<&Path> {
		self.manifest.as_deref()
	}

	fn record_fallback(&mut self, staged: &Staged) {
		self.owner = staged.owner.clone();
		self.skills = staged.skill_entries.clone();
		self.created_dirs = staged.created_dirs.clone();
	}

	fn finish(&mut self) {
		if self.cleaned {
			return;
		}
		self.cleaned = true;
		cleanup_staged_with_manifest(
			&self.work,
			self.manifest.as_deref(),
			&self.owner,
			&self.skills,
			&self.created_dirs,
		);
	}
}

impl Drop for StagedCleanup {
	fn drop(&mut self) {
		self.finish();
	}
}

/// Ensures the Antigravity OAuth token file in `HOME` is always zero-overwritten and
/// unlinked on every exit path, including early errors or cancellation (ADR 0298).
struct TokenCleanupGuard(PathBuf);

impl Drop for TokenCleanupGuard {
	fn drop(&mut self) {
		let _ = zeroize_and_unlink_antigravity_token(&self.0);
	}
}

impl Participation {
	fn begin(
		task: &TaskContext,
		directories: &Directories,
		program: &Path,
		manifest: Option<&Path>,
		delegated_sandbox: bool,
	) -> Result<Self, Box<dyn Error>> {
		let Directories {
			context,
			work,
			temp,
			stage_root,
			stage_work,
			..
		} = directories;
		let mut shared = SharedContext::create(context.clone(), work.clone(), temp.clone())?;
		if let Some(root) = stage_root {
			shared = shared.with_stage_root(root.clone(), stage_work.clone());
		}
		if delegated_sandbox {
			shared = shared.with_hook_forwarder(program.to_path_buf());
		}
		task.context_index.write(&shared)?;
		let socket = Socket::open(temp)?;
		let bridge = BridgeCommand {
			program,
			socket: socket.path(),
		};
		let staged = shared.stage_with_manifest(
			task.role_kind,
			&task.skills,
			&task.plugins,
			bridge,
			manifest,
		)?;
		Ok(Self {
			role: task.role_kind,
			shared,
			socket,
			staged,
		})
	}
}

pub(crate) async fn run() -> Result<(), Box<dyn Error>> {
	let started = Instant::now();
	let program = env::current_exe()?;
	pod::conceal_memory()?;
	let mut control = ControlClient::from_env()?;
	let mut stopped = pin!(pod::termination()?);
	let directories = Directories::from_env()?;
	let manifest = tokio::select! {
		result = Manifest::fetch(&mut control, &directories.adapters, started + MANIFEST_FETCH_BUDGET) => result?,
		() = &mut stopped => return Err("stopped during manifest fetch".into()),
	};
	let Some(manifest) = manifest else {
		return Ok(());
	};
	let delegated_sandbox = manifest.delegated_sandbox
		|| env::var_os("AIDASH_ACP_DELEGATED_SANDBOX").is_some_and(|v| v == "1");
	let delegated_antigravity = delegated_sandbox
		&& manifest.harness == Harness::Antigravity
		&& matches!(
			manifest.request,
			JobRequest::Prompt { .. } | JobRequest::RecoverHistory { .. }
		);
	let proxy = if manifest.gateway.is_some() {
		env::var("AIDASH_ACP_RUN_PROXY").ok().or(manifest.proxy)
	} else {
		pod::proxy()?
	};
	let mut staged_cleanup = StagedCleanup::arm(
		directories
			.stage_work
			.clone()
			.unwrap_or_else(|| directories.work.clone()),
	);
	let manifest_path = staged_cleanup.manifest().map(Path::to_path_buf);
	let preparation = async {
		let storage = Storage {
			control: &control,
			directories: &directories,
			harness: manifest.harness,
			archives: manifest.archives.used_by(&manifest.request),
		};
		let budget = STARTUP_STAGING_BUDGET;
		let patience = Patience::until(started + budget, budget);
		storage.restore(&manifest.request, patience).await?;
		let participation = matches!(manifest.request, JobRequest::Prompt { .. })
			.then(|| {
				Participation::begin(
					&manifest.task,
					&directories,
					&program,
					manifest_path.as_deref(),
					delegated_antigravity,
				)
			})
			.transpose()?;
		let job = Job {
			harness: manifest.harness,
			timeout_seconds: manifest.timeout_seconds,
			request: manifest.request,
			gateway: manifest.gateway,
			permission_wait_seconds: None,
			delegated_sandbox,
			allow_search_web: manifest.allow_search_web,
		};
		let refresh =
			if job.harness == Harness::ClaudeCode && matches!(job.request, JobRequest::Renew) {
				Some(
					control
						.get::<OAuthRefreshGrant>("auth/refresh", Patience::once(REQUEST_LIMIT))
						.await?
						.ok_or("no refresh grant")?,
				)
			} else {
				None
			};
		// Stage Antigravity personal-subscription OAuth token from `GET auth/bundle` for
		// out-of-band renewal (`Renew`) and delegated sandbox turns (ADR 0298).
		let auth_bundle_state = if job.harness == Harness::Antigravity
			&& (matches!(job.request, JobRequest::Renew) || delegated_antigravity)
		{
			let bundle_patience = if matches!(job.request, JobRequest::Renew) {
				Patience::once(REQUEST_LIMIT)
			} else {
				Patience::until(started + budget, REQUEST_LIMIT)
			};
			let grant: LocalAuthBundleGrant = control
				.get("auth/bundle", bundle_patience)
				.await?
				.ok_or("no Antigravity auth bundle grant")?;
			let raw = write_antigravity_token(&directories.profile, &grant.bundle_b64)?;
			Some((sha256_bytes(&raw), grant.credential_generation))
		} else {
			None
		};
		if delegated_antigravity {
			install_agy_pre_tool_hook(&directories.profile, &program)?;
		}
		Ok::<_, Box<dyn Error>>((storage, job, participation, refresh, auth_bundle_state))
	};
	let (storage, job, mut participation, refresh, auth_bundle_state) = tokio::select! {
		prepared = preparation => prepared?,
		() = &mut stopped => return Err("the Pod was stopped before the turn began".into()),
	};
	let _token_cleanup = (job.harness == Harness::Antigravity)
		.then(|| TokenCleanupGuard(directories.profile.clone()));
	if let Some(participation) = &participation {
		staged_cleanup.record_fallback(&participation.staged);
	}

	let timeout_seconds = job.timeout_seconds;
	let request = job.request.clone();
	let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
	let challenge = matches!(request, JobRequest::Authenticate)
		.then(|| sign_in_directory(&directories.temp))
		.transpose()?;
	let challenge_file = challenge.as_ref().map(|dir| dir.join("challenge.json"));
	let mounts = Mounts {
		adapters: &directories.adapters,
		profile: &directories.profile,
		work: &directories.work,
		session: Some(&directories.session),
		authentication_challenge_file: challenge_file.as_deref(),
		proxy: proxy.as_deref(),
	};

	let cancel = CancellationToken::new();
	let (outbox, inbox) = mpsc::unbounded_channel();
	let records = Recorder::default();
	let mut host = Host {
		refresh,
		auth_bundle_generation: auth_bundle_state.map(|(_, generation)| generation),
		context_dir: Some(directories.context.clone()),
		operation_id: env::var("AIDASH_ACP_OPERATION_ID")
			.ok()
			.filter(|v| !v.trim().is_empty())
			.or_else(|| control.operation_id()),
		records: records.clone(),
		..Host::default()
	};
	if let Some(Participation { staged, .. }) = &mut participation {
		let mounts = SandboxMounts {
			work: directories.work.clone(),
			temp: directories.temp.clone(),
			context: directories.context.clone(),
			profile: directories.profile.clone(),
			session: directories.session.clone(),
		};
		let broker = SandboxPermissionBroker::new(mounts, cancel.clone());
		host.permissions = Some(Arc::new(broker));
		let mcp_servers = std::mem::take(&mut staged.mcp_servers);
		host.mcp_servers = if delegated_antigravity {
			rewrite_stdio_mcp_servers(mcp_servers, &program, &directories.work)
		} else {
			mcp_servers
		};
		host.skipped_servers = std::mem::take(&mut staged.skipped_servers);
	}

	let turn = async {
		let stream = move |record: ExternalAgentRecord| {
			let record = serde_json::to_string(&record).expect("a record is JSON");
			// Nobody listens any more once Aidash refused a record.
			let _ = outbox.send(record);
		};
		let add = stream.clone();
		let record = |payload: Value| {
			if let Some(record) = records.record("source_read", payload) {
				add(record);
			}
		};
		let service = async {
			if let Some(participation) = &participation {
				let bridge = Bridge {
					control: &control,
					shared: &participation.shared,
					deadline,
					cancel: &cancel,
					record: &record,
				};
				bridge
					.listen(&participation.socket, participation.role)
					.await;
			}
			if let Some(directory) = &challenge {
				sign_in::relay(&control, directory).await;
			}
			pending().await
		};
		let mut service = pin!(service);
		let mut run = pin!(process::run_streaming(
			mounts,
			job,
			cancel.clone(),
			host,
			stream
		));
		loop {
			tokio::select! {
				report = &mut run => return report,
				() = &mut stopped, if !cancel.is_cancelled() => cancel.cancel(),
				() = &mut service => {}
			}
		}
	};
	let mut delivery = pin!(deliver(&control, inbox, &cancel, deadline));
	let report = tokio::select! {
		report = turn => report?,
		Err(failure) = &mut delivery => return Err(refused(failure)),
	};
	timeout(RECORDS_GRACE, delivery)
		.await
		.map_err(|_| "the turn's records did not reach Aidash in time")?
		.map_err(refused)?;
	if let Some(directory) = &challenge {
		remove(directory)?;
	}

	// Use a dedicated post-job finish deadline so a job that consumed all of
	// `timeout_seconds` still retries uploads and `/complete` within the Pod
	// grace window, reserving time at the end so uploads never starve `/complete`.
	let now = Instant::now();
	let finish = compute_finish_deadline(now, started, timeout_seconds);
	let uploads = upload_deadline_for_finish(finish, now);

	// Monotonic CAS writeback of refreshed Antigravity OAuth tokens after a delegated
	// sandbox turn, followed by unconditional zeroize-and-unlink of the token file (ADR 0298).
	if delegated_antigravity && let Some((initial_sha256, base_generation)) = auth_bundle_state {
		if let Ok(current_raw) = read_antigravity_token(&directories.profile)
			&& sha256_bytes(&current_raw) != initial_sha256
			&& let Ok(upload) = parse_antigravity_bundle(&current_raw, Some(base_generation))
		{
			let cas_patience = Patience::until(uploads, REQUEST_LIMIT);
			match control.upload_auth_bundle(&upload, cas_patience).await {
				Ok(()) => {}
				Err(Failure::Refused {
					status: reqwest::StatusCode::CONFLICT,
					..
				}) => {
					// Another concurrent Run already advanced the credential generation;
					// losing a monotonic CAS race is expected and must not fail the turn.
				}
				Err(failure) => {
					eprintln!("could not write back refreshed auth bundle: {failure}");
				}
			}
		}
		let _ = zeroize_and_unlink_antigravity_token(&directories.profile);
	}

	let skills = participation.map_or_else(Vec::new, |participation| participation.staged.skills);
	let lost = storage
		.save(
			&request,
			&report.outcome,
			&skills,
			auth_bundle_state.map(|(_, generation)| generation),
			Patience::until(uploads, FINISH_UPLOAD_GRACE),
		)
		.await?;
	if storage.harness == Harness::Antigravity {
		let _ = zeroize_and_unlink_antigravity_token(&directories.profile);
	}
	// Remove staged Skills from `/work` before reporting `/complete` so post-turn
	// Execution Pod sync and Step checkpoints never inherit Aidash-staged Skills.
	staged_cleanup.finish();
	let complete = json!({"reply": report, "write_back_failed": lost}).to_string();
	let patience = Patience::until(finish, REQUEST_LIMIT);
	control.post("complete", complete, patience).await?;
	Ok(())
}

/// The directory in which the vendor's challenge appears.
fn sign_in_directory(temp: &Path) -> Result<PathBuf, Box<dyn Error>> {
	let directory = temp.join("acp-control-sign-in");
	remove(&directory)?;
	DirBuilder::new().mode(0o700).create(&directory)?;
	Ok(directory)
}

/// Send the turn's records to Aidash in order until the last sender is gone. An
/// outage delays them, and a refusal is an error.
async fn deliver(
	control: &ControlClient,
	mut inbox: mpsc::UnboundedReceiver<String>,
	cancel: &CancellationToken,
	turn_ends: Instant,
) -> Result<(), Failure> {
	#[derive(Default, Deserialize)]
	#[serde(default)]
	struct Receipt {
		interrupt: Option<Interrupt>,
	}
	let patience = Patience::until(turn_ends + 2 * RECORDS_GRACE, REQUEST_LIMIT);
	let mut next = inbox.recv().await;
	while let Some(mut batch) = next.take() {
		while let Ok(record) = inbox.try_recv() {
			if batch.len() + record.len() > RECORDS_BYTES {
				next = Some(record);
				break;
			}
			batch.push(',');
			batch.push_str(&record);
		}
		let body = format!(r#"{{"records":[{batch}]}}"#);
		let receipt = control.post("events", body, patience).await?;
		// Aidash may answer with nothing at all.
		let receipt: Receipt = serde_json::from_slice(&receipt).unwrap_or_default();
		if receipt.interrupt.is_some() {
			cancel.cancel();
		}
		if next.is_none() {
			next = inbox.recv().await;
		}
	}
	Ok(())
}

fn refused(failure: Failure) -> Box<dyn Error> {
	format!("Aidash did not take the turn's records: {failure}").into()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn upload_deadline_reserves_slice_for_complete() {
		let now = Instant::now();
		let full = now + Duration::from_secs(120);
		assert_eq!(
			upload_deadline_for_finish(full, now).duration_since(now),
			Duration::from_secs(90)
		);
		let tight = now + Duration::from_secs(20);
		assert_eq!(
			upload_deadline_for_finish(tight, now).duration_since(now),
			Duration::from_secs(10)
		);
	}

	#[test]
	fn slow_staging_preserves_agent_and_finish_budgets_inside_pod_deadline() {
		let started_at = Instant::now();
		let runner_pod_margin = Duration::from_secs(450);
		for (timeout_seconds, staging_elapsed) in [(600, 200), (600, 300), (10, 300)] {
			assert!(Duration::from_secs(staging_elapsed) <= STARTUP_STAGING_BUDGET);
			let agent_end = started_at + Duration::from_secs(staging_elapsed + timeout_seconds);
			let finish_deadline = compute_finish_deadline(agent_end, started_at, timeout_seconds);
			assert_eq!(
				finish_deadline.duration_since(agent_end),
				FINISH_UPLOAD_GRACE,
				"timeout={timeout_seconds} staging={staging_elapsed}"
			);
			let runner_deadline =
				started_at + Duration::from_secs(timeout_seconds) + runner_pod_margin;
			assert!(
				runner_deadline.duration_since(finish_deadline) >= Duration::from_secs(30),
				"timeout={timeout_seconds} staging={staging_elapsed}"
			);
		}
	}
}
