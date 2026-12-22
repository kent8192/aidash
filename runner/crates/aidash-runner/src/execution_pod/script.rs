//! Script tool calls in the Run's Task Pod (`/v2/scripts/run`, `/v2/scripts/stop`).
//!
//! A call is a command record of kind `script`, so the Run's stop, the Pod's
//! removal and a Runner restart treat it as any other command. A claim beside
//! the records says which Pod took an operation ID. An ID whose script once
//! started is never started again.
use super::*;
use crate::script::{
	self, KIND, LAST_LOOK, LAUNCHER, Launch, MAX_SECONDS, Payload, blocking, conflict,
};
use aidash_runner_protocol::{
	EgressCredential,
	script::{ScriptReceipt, ScriptRun, ScriptStatus, ScriptStop},
};
use serde::de::DeserializeOwned;
use std::{io::ErrorKind, path::Path};
use tokio::time::Instant;

const GUEST_ROOT: &str = "/scratch-system/image-root/rootfs";
/// Runs the image whose digest a receipt names.
const IMAGE_CONTAINER: &str = "image-root";
const STAGE: &str = r#"umask 077 && rm -rf -- "$1" && mkdir -- "$1" && cat > "$1/payload.json""#;
const UNSTAGE: &str = r#"rm -rf -- "$1""#;
/// Longer than a command record is kept.
const CLAIM_KEPT: Duration = Duration::from_secs(7 * 86400);
const LOOK_AGAIN: Duration = Duration::from_millis(500);
/// Within the time the server waits for a stop.
const STOP_LIMIT: Duration = Duration::from_secs(40);

/// Splits a request from what the Task Pod client adds to every body.
fn parse<T: DeserializeOwned>(body: &[u8]) -> Reply<(Value, T)> {
	let mut request: Value = serde_json::from_slice(body).map_err(|_| bad())?;
	let fields = request.as_object_mut().ok_or_else(bad)?;
	let mut place = json!({"scratch_space_id":fields.get("scratch_space_id")});
	for key in ["placement", "lease_expires_at", "confirmed_layer_owner"] {
		if let Some(value) = fields.remove(key) {
			place[key] = value
		}
	}
	let request = serde_json::from_value(request).map_err(|_| bad())?;
	Ok((place, request))
}

fn load(path: &Path) -> Reply<Option<Value>> {
	match read(path) {
		Ok(value) => Ok(Some(value)),
		Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
		Err(_) => Err(unavailable()),
	}
}

/// Whether the Pod's own image is the one a version names.
fn runs_image(pod: &Pod, wanted: &str) -> bool {
	pod.spec
		.as_ref()
		.and_then(|s| s.init_containers.as_ref())
		.and_then(|all| all.iter().find(|c| c.name == IMAGE_CONTAINER))
		.and_then(|c| c.image.as_deref())
		.is_some_and(|image| {
			script::pin(image).is_some_and(|digest| script::pin(wanted) == Some(digest))
		})
}

/// What a command record says about its script.
fn receipt(operation: Uuid, r: &Value) -> Reply<ScriptReceipt> {
	if active(r) {
		return Ok(script::running(operation));
	}
	let bytes = |stream: &str| {
		r[stream]
			.as_str()
			.and_then(|s| STANDARD.decode(s).ok())
			.unwrap_or_default()
	};
	let end = match r["status"].as_str() {
		Some("completed") => script::conclude(
			r["exit_code"].as_i64(),
			&bytes("stdout"),
			&bytes("stderr"),
			r["truncated"] != true,
		),
		Some("timed_out") => script::timed_out(),
		Some("stopped") if r["stop_reason"] == "timed_out" => script::timed_out(),
		Some("stopped" | "refused") => script::cancelled(),
		Some("cancelled") => script::failed("the script did not start"),
		Some("interrupted") => script::failed("the Task Pod ended before the script did"),
		_ => return Err(unavailable()),
	};
	let image = r["image_digest"]
		.as_str()
		.ok_or_else(|| fail("image_status_unavailable"))?;
	Ok(script::ended(operation, end, image))
}

/// One checked `ScriptRun`, with its credential apart from everything recorded.
struct Call {
	place: Value,
	run: ScriptRun,
	digest: String,
	credential: Option<EgressCredential>,
}

fn call(body: &[u8]) -> Reply<Call> {
	let (place, mut run) = parse::<ScriptRun>(body)?;
	if run.seconds.get() > MAX_SECONDS {
		return Err(bad());
	}
	let credential = run.proxy_credential.take();
	let digest = script::identity(&run)?;
	Ok(Call {
		place,
		run,
		digest,
		credential,
	})
}

fn prepare(run: &ScriptRun) -> Reply<Payload> {
	script::verify(&run.program)?;
	Launch {
		language: run.program.language,
		source: &run.program.source,
		effects: &run.program.effects,
		bundled_app: run.program.bundled_app,
		node: Some(&run.node),
		input: &run.input,
		mock_models: None,
		seconds: run.seconds.get(),
		artifacts: &run.program.artifacts,
	}
	.payload()
}

impl Controller {
	pub(crate) async fn script(
		&self,
		task: Option<&str>,
		route: &str,
		body: Bytes,
	) -> Reply<Response> {
		let receipt = match route {
			"scripts/run" => {
				let call = blocking(move || call(&body)).await?;
				self.run_script(task, call).await?
			}
			"scripts/stop" => {
				let (place, stop) = parse::<ScriptStop>(&body)?;
				self.stop_script(task, &place, &stop).await?
			}
			_ => return Ok(StatusCode::NOT_FOUND.into_response()),
		};
		Ok(Json(receipt).into_response())
	}

	/// The Pod a request names, once its placement is confirmed. Results and
	/// stops stay available while admission is closed.
	async fn script_pod(&self, task: Option<&str>, place: &Value, route: &str) -> Reply<Self> {
		match task {
			Some(task) if self.admitted() => self.bind_task(place, task, route).await?,
			Some(task) if place["placement"]["task_id"] == task => {}
			None if place["placement"].is_null() => {}
			_ => return Err(bad()),
		}
		self.execution_scope(place)
	}

	fn claim_file(&self, operation: Uuid) -> PathBuf {
		self.global_root
			.join("script-operations")
			.join(format!("{operation}.json"))
	}

	/// The Pod that took a claimed operation.
	fn claimed(&self, claim: &Value) -> Reply<Self> {
		let mut pod = self.clone();
		pod.root = self
			.global_root
			.join(claim["scope"].as_str().ok_or_else(unavailable)?);
		Ok(pod)
	}

	/// The Pod whose records hold this same request, if its script was started.
	fn started_script(&self, operation: Uuid, digest: &str, here: &Self) -> Reply<Option<Self>> {
		let claim = load(&self.claim_file(operation))?;
		if claim.as_ref().is_some_and(|c| c["digest"] != digest) {
			return Err(conflict());
		}
		let pod = match &claim {
			Some(claim) => self.claimed(claim)?,
			None => here.clone(),
		};
		let Some(record) = load(&pod.command_file(&operation.to_string())?)? else {
			// It ran, and what became of it is no longer known.
			if claim.is_some_and(|c| c["started"] == true) {
				return Err(fail("command_interrupted"));
			}
			return Ok(None);
		};
		if record["status"] == "refused" {
			return Err(fail("command_refused"));
		}
		if record["kind"] != KIND || record["client_digest"] != digest {
			return Err(conflict());
		}
		Ok(Some(pod))
	}

	async fn run_script(&self, task: Option<&str>, call: Call) -> Reply<ScriptReceipt> {
		let until = script::hold(&self.config);
		let operation = call.run.operation_id;
		let digest = call.digest.clone();
		let here = self.script_pod(task, &call.place, "scripts/run").await?;
		let mut pod = self.started_script(operation, &digest, &here)?;
		if pod.is_none() {
			let starter = here.clone();
			let started = self
				.scripts
				.join((KIND, operation), &digest, until, async move {
					starter.start_script(call).await
				})
				.await?;
			if started.is_none() {
				return Ok(script::running(operation));
			}
			pod = self.started_script(operation, &digest, &here)?;
		}
		let pod = pod.ok_or_else(unavailable)?;
		loop {
			// Another Task may hold the lock, or the Pod may answer slowly.
			let look = pod.look_at_script(operation, None);
			let receipt = match tokio::time::timeout_at(until + LAST_LOOK, look).await {
				Ok(receipt) => receipt?,
				Err(_) => return Ok(script::running(operation)),
			};
			if receipt.status != ScriptStatus::Running || Instant::now() >= until {
				return Ok(receipt);
			}
			tokio::time::sleep_until((Instant::now() + LOOK_AGAIN).min(until)).await;
		}
	}

	/// Starts the script unless it already was. Answers once it is recorded.
	async fn start_script(&self, call: Call) -> Reply<ScriptReceipt> {
		let Call {
			place,
			run,
			digest,
			credential,
		} = call;
		let operation = run.operation_id;
		if self.started_script(operation, &digest, self)?.is_some() {
			return Ok(script::running(operation));
		}
		if !self.admitted() {
			return Err(fail("admission_unverified"));
		}
		// A script without Declared Effects has nothing to reach.
		let credential = credential.filter(|_| !run.program.effects.is_empty());
		if let Some(credential) = &credential {
			proxy(&self.config, &credential.0)?;
		}
		let (run, payload) = blocking(move || {
			let payload = prepare(&run)?;
			Ok((run, payload))
		})
		.await?;
		let name = pod_name(&place)?;
		let pod = self
			.pod(&name)
			.await?
			.ok_or_else(|| fail("pod_unavailable"))?;
		let image = script::image_digest(&pod, IMAGE_CONTAINER)
			.ok_or_else(|| fail("image_status_unavailable"))?;
		if let Some(wanted) = &run.program.image
			&& !runs_image(&pod, wanted)
		{
			return Err(fail("settings_mismatch"));
		}
		let scope = self
			.root
			.strip_prefix(&self.global_root)
			.ok()
			.and_then(Path::to_str)
			.ok_or_else(unavailable)?;
		let claim_file = self.claim_file(operation);
		let mut claim = json!({"operation_id":operation,"digest":digest,"scope":scope,"scratch_space_id":run.scratch_space_id,"run_id":run.run_id,"image_digest":image,"started":false,"claimed_at":now()});
		save(&claim_file, &claim).map_err(|_| unavailable())?;
		if let Some(claims) = claim_file.parent() {
			script::prune(claims, CLAIM_KEPT, |path| {
				path.extension().is_some_and(|e| e == "json")
			});
		}
		let folder = format!("/tmp/aidash-script-{operation}");
		let mut command = json!({"operation_id":operation,"scratch_space_id":run.scratch_space_id,"run_id":run.run_id,"placement":place["placement"],"code":format!("exec python3 -I -B {LAUNCHER} {folder} {} file",payload.digest),"timeout_seconds":run.seconds,"background":false,"image_digest":image,"staged":folder});
		if let Some(credential) = credential {
			command["proxy_credential"] = json!(credential)
		}
		let started = match self.stage(&name, &folder, payload.bytes).await {
			Ok(()) => {
				let _lock = self.execution_lock.lock().await;
				self.submit_internal(command, KIND, Some(digest)).await
			}
			Err(error) => Err(error),
		};
		if let Err(error) = started {
			// A refusal recorded by a stop keeps its claim.
			if load(&self.command_file(&operation.to_string())?)?.is_none() {
				let _ = std::fs::remove_file(&claim_file);
			}
			self.unstage(&name, &folder).await;
			return Err(error);
		}
		claim["started"] = json!(true);
		if save(&claim_file, &claim).is_err() {
			// The command record still answers for the script while it is kept.
			tracing::warn!(%operation, "a started script's claim was not updated");
		}
		Ok(script::running(operation))
	}

	async fn in_guest(&self, pod: &str, command: Vec<String>, input: Vec<u8>) -> bool {
		let result = self
			.kube
			.exec(Exec {
				pod: pod.into(),
				container: "execution".into(),
				command,
				input,
				cap: 4096,
				deadline: Duration::from_secs(60),
			})
			.await;
		matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
	}

	fn guest_command(&self, pod: &str, script: &str, folder: &str) -> Reply<Vec<String>> {
		let space = read(&self.space_file(pod)).map_err(|_| fail("admission_unverified"))?;
		let mode = if space["docker_enabled"] == true {
			"docker"
		} else {
			"normal"
		};
		Ok([
			HELPER,
			"guest-exec",
			mode,
			GUEST_ROOT,
			".",
			"/bin/sh",
			"-c",
			script,
			"sh",
			folder,
		]
		.map(String::from)
		.to_vec())
	}

	/// Puts the payload where only the script's own launcher reads it.
	async fn stage(&self, pod: &str, folder: &str, payload: Vec<u8>) -> Reply<()> {
		let command = self.fence_exec(self.guest_command(pod, STAGE, folder)?)?;
		if self.in_guest(pod, command, payload).await {
			Ok(())
		} else {
			Err(fail("pod_unavailable"))
		}
	}

	/// Removes what a script that did not end by itself left in the Pod. The
	/// folder is in memory and goes with the Pod at the latest.
	pub(super) async fn unstage(&self, pod: &str, folder: &str) {
		if let Ok(command) = self.guest_command(pod, UNSTAGE, folder)
			&& !self.in_guest(pod, command, vec![]).await
		{
			tracing::warn!(pod, "a script's files were not removed");
		}
	}

	/// The script's current receipt. Processes it left behind are stopped first,
	/// and `reason` stops the script itself.
	async fn look_at_script(&self, operation: Uuid, reason: Option<&str>) -> Reply<ScriptReceipt> {
		let _lock = self.execution_lock.lock().await;
		let mut record =
			load(&self.command_file(&operation.to_string())?)?.ok_or_else(unavailable)?;
		let unknown = |error| match reason {
			Some(_) => Err(error),
			// The Pod did not answer this time. The script may go on.
			None => Ok(script::running(operation)),
		};
		if let Err(error) = self.settle(&mut record, reason).await {
			return unknown(error);
		}
		if let Some(left) = record["left_running"].as_str()
			&& let Some(mut left) = load(&self.command_file(left)?)?
		{
			if let Err(error) = self.settle(&mut left, Some("stopped")).await {
				return unknown(error);
			}
			if active(&left) {
				return Ok(script::running(operation));
			}
		}
		receipt(operation, &record)
	}

	/// Records that this operation never starts, if nothing recorded it before.
	async fn refuse_script(&self, place: &Value, stop: &ScriptStop, claim: &Value) -> Reply<()> {
		let _lock = self.execution_lock.lock().await;
		if load(&self.command_file(&stop.operation_id.to_string())?)?.is_some() {
			return Ok(());
		}
		if claim["started"] == true {
			return Err(fail("command_not_found"));
		}
		let mut image = claim["image_digest"].clone();
		if image.is_null() {
			let pod = self.pod(&pod_name(place)?).await?;
			image = json!(pod.and_then(|pod| script::image_digest(&pod, IMAGE_CONTAINER)));
		}
		self.persist(&json!({"operation_id":stop.operation_id,"scratch_space_id":allocation(place)?,"run_id":stop.run_id,"kind":KIND,"status":"refused","image_digest":image,"terminal_at":now()}))
	}

	async fn stop_script(
		&self,
		task: Option<&str>,
		place: &Value,
		stop: &ScriptStop,
	) -> Reply<ScriptReceipt> {
		let deadline = Instant::now() + STOP_LIMIT;
		let here = self.script_pod(task, place, "scripts/stop").await?;
		let operation = stop.operation_id;
		let claim = load(&self.claim_file(operation))?.unwrap_or_default();
		let pod = if claim.is_null() {
			here
		} else {
			if claim["run_id"] != json!(stop.run_id)
				|| claim["scratch_space_id"] != json!(stop.scratch_space_id)
			{
				return Err(conflict());
			}
			self.claimed(&claim)?
		};
		pod.refuse_script(place, stop, &claim).await?;
		let record = load(&pod.command_file(&operation.to_string())?)?.ok_or_else(unavailable)?;
		if record["run_id"] != json!(stop.run_id) {
			return Err(conflict());
		}
		if record["status"] == "refused" {
			return receipt(operation, &record);
		}
		if record["kind"] != KIND {
			return Err(conflict());
		}
		loop {
			let look = pod.look_at_script(operation, Some("stopped"));
			let last = match tokio::time::timeout_at(deadline, look).await {
				Ok(Ok(receipt)) if receipt.status != ScriptStatus::Running => return Ok(receipt),
				Ok(Err(error)) => error,
				_ => fail("termination_unconfirmed"),
			};
			if Instant::now() + LOOK_AGAIN >= deadline {
				return Err(last);
			}
			tokio::time::sleep(LOOK_AGAIN).await;
		}
	}
}

#[cfg(test)]
mod tests;
