//! A turn shares command admission, supervision, recovery and suspension.
//! Its only durable result here is the signed process receipt. The control
//! process sends the actual reply directly to the server.
use super::*;
use crate::{conflict, external_agent, task_pods::Bound};
use aidash_runner_protocol::{
	ExecutionPodErrorCode as Code,
	job::{DELEGATED_EXEC_SOCKET_PATH, DELEGATED_EXEC_TOKEN_PATH, JobResponse},
	task::AcpStart,
};

fn mismatch() -> Failure {
	conflict("The operation does not match this ACP turn")
}

fn auth_exit_code(outcome: &Outcome) -> i32 {
	match outcome {
		Outcome::Remote(status) if status.status.as_deref() == Some("Success") => 0,
		Outcome::Remote(status) => status
			.details
			.as_ref()
			.and_then(|d| d.causes.as_ref())
			.and_then(|causes| {
				causes
					.iter()
					.find(|c| c.reason.as_deref() == Some("ExitCode"))
			})
			.and_then(|c| c.message.as_deref())
			.and_then(|m| m.parse::<i32>().ok())
			.unwrap_or(1),
		Outcome::Unknown(_) => 1,
	}
}

fn response(record: &Value) -> Reply<JobResponse> {
	let status = match record["status"].as_str() {
		Some("stopped") => "cancelled",
		Some("timed_out") => "failed",
		Some("completed") if record["exit_code"] != 0 => "uncertain",
		Some(status) => status,
		None => return Err(unavailable()),
	};
	serde_json::from_value(json!({
		"operation_id": record["operation_id"], "status": status,
		"exit_code": record["exit_code"], "unknown": record["unknown"],
		"stop_reason": record["stop_reason"]
	}))
	.map_err(|_| unavailable())
}

impl Bound {
	fn acp_record(&self, id: &str) -> Reply<Option<Value>> {
		let generation = &self.scope.placement.as_ref().ok_or_else(bad)?["task_generation"];
		match self.scope.record(canonical(id)?) {
			Ok(r) if r["kind"] == "acp" && r["task_generation"] == *generation => Ok(Some(r)),
			Ok(_) => Err(mismatch()),
			Err(e) if *e.code() == Code::CommandNotFound => {
				if self
					.scope
					.command_file(id)?
					.with_extension("expired")
					.try_exists()
					.map_err(unreadable)?
				{
					return Err(mismatch());
				}
				Ok(None)
			}
			Err(e) => Err(e),
		}
	}

	pub(super) async fn start_acp(&self, request: AcpStart) -> Reply<JobResponse> {
		let scope = &self.scope;
		let config = &scope.config["external_agent_jobs"];
		if request.delegated_auth {
			if request.harness != "antigravity" {
				return Err(bad());
			}
			if let Some(gateway) = request.gateway.as_ref() {
				external_agent::validate_gateway(gateway, config)?;
			}
		} else {
			let gateway = request.gateway.as_ref().ok_or_else(bad)?;
			external_agent::validate_gateway(gateway, config)?;
			if !matches!(
				request.harness.as_str(),
				"claude_code" | "codex" | "antigravity"
			) {
				return Err(bad());
			}
		}
		external_agent::validate_control(&request.control)?;
		if !(1..=3600).contains(&request.timeout_seconds)
			|| request.run_id.is_empty()
			|| request.run_id.len() > 256
			|| request.run_id.chars().any(char::is_control)
		{
			return Err(bad());
		}
		if !config["image"].is_string() {
			return Err(unavailable());
		}
		let vendor_proxy = if request.delegated_auth {
			external_agent::vendor_proxy_url(config)?
		} else {
			None
		};
		let id = request.operation_id.to_string();
		let placement = scope.placement.as_ref().ok_or_else(bad)?;
		let _lock = scope.journal_lock.lock().await;
		scope.require_running(placement)?;
		let digest = request_identity(&json!(request));
		if let Some(record) = self.acp_record(&id)? {
			if record["unknown"] != true && record["request_digest"] != digest {
				return Err(mismatch());
			}
			return response(&record);
		}

		scope.require_admission()?;
		if request.delegated_auth
			&& let Some(live_pod) = scope.pod(&self.pod).await?
			&& !has_acp_auth_container(&live_pod)
		{
			return Err(discarded());
		}
		let (_, uid, slots) = scope
			.admit_operation(&self.pod, &self.allocation, &request.run_id, "acp", false)
			.await?;
		if request.delegated_auth {
			let live_pod = scope.pod(&self.pod).await?.ok_or_else(discarded)?;
			if !has_acp_auth_container(&live_pod) {
				return Err(discarded());
			}
		}
		// Never run two ACP turns concurrently in the same Run's Execution Pod
		// (ADR 0295 H3): the previous turn must reach a terminal state first.
		let concurrent_turn = scope.records()?.iter().any(|r| {
			r["kind"] == "acp"
				&& r["pod_uid"] == uid
				&& r["run_id"] == request.run_id
				&& active(r) && r["operation_id"] != id
		});
		if concurrent_turn {
			return Err(crate::refusal(
				StatusCode::CONFLICT,
				"queue_full".into(),
				"An ACP turn is already active for this Run",
			));
		}
		let proof = token();
		let timeout = request.timeout_seconds + 450;
		if request.delegated_auth || request.control.egress_ip.is_some() {
			// A placement-specific endpoint must not change another Pod's policy.
			let rules = if request.delegated_auth {
				external_agent::delegated_turn_egress(
					Some(&request.control),
					config,
					scope.config["namespace"].as_str(),
				)?
			} else {
				external_agent::control_rules(
					Some(&request.control),
					config,
					scope.config["namespace"].as_str(),
				)?
			};
			let pod_id = placement["pod_id"].as_str().ok_or_else(bad)?;
			let policy = json!({
				"apiVersion":"networking.k8s.io/v1",
				"kind":"NetworkPolicy",
				"metadata":{
					"name":format!("aidash-acp-{pod_id}"),
					"ownerReferences":[{"apiVersion":"v1","kind":"Pod","name":self.pod,"uid":uid}]
				},
				"spec":{
					"podSelector":{"matchLabels":{
						"aidash.run/pod":pod_id,
						"aidash.run/pod-generation":placement["pod_generation"].to_string()
					}},
					"policyTypes":["Egress"],
					"egress":rules
				}
			});
			scope
				.kube
				.apply_policy(&serde_json::from_value(policy).map_err(|_| bad())?)
				.await
				.map_err(|_| unavailable())?;
		}
		if request.delegated_auth {
			let mut command = vec![
				HELPER.into(),
				"supervise".into(),
				"normal".into(),
				"acp-delegated".into(),
				id.clone(),
				request.run_id.clone(),
				".".into(),
				timeout.to_string(),
				uid.clone(),
				String::new(),
				"0".into(),
				"proof-stdin".into(),
			];
			let mut input = format!("{proof}\n");
			if let Some(credential) = request.proxy_credential {
				command.push("proxy-stdin".into());
				input.push_str(&proxy(&scope.config, &credential.0)?);
				input.push('\n');
			}
			let supervisor_exec = Exec {
				pod: self.pod.clone(),
				container: "execution".into(),
				command: scope.fence_exec(command)?,
				input: input.into_bytes(),
				cap: 0,
				deadline: Duration::from_secs(u64::from(timeout) + 15),
			};
			let mut auth_command = vec![
				"/usr/bin/env".into(),
				"AIDASH_ACP_HARNESS=antigravity".into(),
				format!("AIDASH_ACP_CONTROL_URL={}", request.control.url),
				"AIDASH_ACP_CONTROL_TOKEN_STDIN=1".into(),
				"AIDASH_ACP_DELEGATED_SANDBOX=1".into(),
				format!("AIDASH_ACP_OPERATION_ID={id}"),
				format!("AIDASH_ACP_EXEC_SOCKET={DELEGATED_EXEC_SOCKET_PATH}"),
				format!("AIDASH_ACP_EXEC_TOKEN_FILE={DELEGATED_EXEC_TOKEN_PATH}"),
				"AIDASH_ACP_PROFILE_DIR=/var/lib/aidash-acp/home".into(),
				"AIDASH_ACP_SESSION_DIR=/var/lib/aidash-acp/session".into(),
				"AIDASH_ACP_WORK_DIR=/work".into(),
				"AIDASH_ACP_CONTEXT_DIR=/context".into(),
				"AIDASH_ACP_TEMP_DIR=/tmp".into(),
				"AIDASH_ACP_STAGE_ROOT=/run/aidash-acp-stage".into(),
				"AIDASH_ACP_STAGE_WORK_DIR=/work".into(),
				format!("AIDASH_ACP_STAGED_MANIFEST=/run/aidash-acp-stage/manifests/{id}.json"),
			];
			if let Some(proxy_url) = vendor_proxy {
				auth_command.push(format!("AIDASH_ACP_HTTPS_PROXY={proxy_url}"));
			}
			auth_command.push("/usr/local/bin/aidash-acp".into());
			auth_command.push("control".into());
			let auth_exec = Exec {
				pod: self.pod.clone(),
				container: "acp-auth".into(),
				command: auth_command,
				input: format!("{}\n", request.control.token).into_bytes(),
				cap: 0,
				deadline: Duration::from_secs(u64::from(timeout) + 15),
			};
			let record = json!({
				"operation_id":id, "kind":"acp", "delegated_auth":true, "run_id":request.run_id,
				"scratch_space_id":self.allocation, "task_generation":placement["task_generation"],
				"pod":self.pod, "pod_uid":uid, "status":"running", "background":false,
				"persistent_stop":true, "command_slots":slots, "accepted_at":now(),
				"running_at":now(), "timeout_seconds":timeout, "request_digest":digest,
				"result_proof_key":proof
			});
			scope.touch(&self.pod, &uid)?;
			scope.persist(&record)?;
			let controller = scope.clone();
			let pod_name = self.pod.clone();
			tokio::spawn(async move {
				let sup_controller = controller.clone();
				let sup_handle = tokio::spawn(async move {
					sup_controller.kube.exec(supervisor_exec).await;
				});
				let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
				let mut ready = false;
				while tokio::time::Instant::now() < ready_deadline {
					if let Ok(rec) = controller.record(&id)
						&& !active(&rec)
					{
						break;
					}
					if let Ok(status) = controller
						.helper(&pod_name, &["delegated-ready", &id, &uid])
						.await
					{
						if status["ready"] == true {
							ready = true;
							break;
						}
						if status["ended"] == true {
							break;
						}
					}
					if sup_handle.is_finished() {
						break;
					}
					tokio::time::sleep(Duration::from_millis(25)).await;
				}
				if ready {
					let auth_outcome = controller.kube.exec(auth_exec).await;
					let exit_code = auth_exit_code(&auth_outcome.outcome);
					if controller.terminate_acp_auth(&pod_name).await.is_ok() {
						let _ = controller
							.amend(&id, |r| {
								r["acp_auth_stopped"] = json!(true);
								controller.persist(r)
							})
							.await;
					}
					let stop_requested = controller.record(&id).is_ok_and(|r| {
						r["stop_pending"] == true || !r["requested_stop_reason"].is_null()
					});
					let exit_str = exit_code.to_string();
					if stop_requested
						|| controller
							.helper(&pod_name, &["finish-delegated", &id, &uid, &exit_str])
							.await
							.is_err()
					{
						let _ = controller.helper(&pod_name, &["stop", &id, &uid]).await;
					}
				} else {
					let _ = controller.helper(&pod_name, &["stop", &id, &uid]).await;
					if controller.terminate_acp_auth(&pod_name).await.is_ok() {
						let _ = controller
							.amend(&id, |r| {
								r["acp_auth_stopped"] = json!(true);
								controller.persist(r)
							})
							.await;
					}
				}
				let _ = sup_handle.await;
				controller.follow_command(&id).await;
			});
			return response(&record);
		}
		let mut command = vec![
			HELPER.into(),
			"supervise".into(),
			"normal".into(),
			"acp".into(),
			id.clone(),
			request.run_id.clone(),
			".".into(),
			timeout.to_string(),
			uid.clone(),
			json!([request.harness, request.control.url]).to_string(),
			"0".into(),
			"proof-stdin".into(),
		];
		let mut input = format!("{proof}\n");
		if let Some(credential) = request.proxy_credential {
			command.push("proxy-stdin".into());
			input.push_str(&proxy(&scope.config, &credential.0)?);
			input.push('\n');
		}
		input.push_str(&request.control.token);
		input.push('\n');
		let exec = Exec {
			pod: self.pod.clone(),
			container: "execution".into(),
			command: scope.fence_exec(command)?,
			input: input.into_bytes(),
			cap: 0,
			deadline: Duration::from_secs(u64::from(timeout) + 15),
		};
		let record = json!({
			"operation_id":id, "kind":"acp", "run_id":request.run_id, "scratch_space_id":self.allocation,
			"task_generation":placement["task_generation"], "pod":self.pod, "pod_uid":uid,
			"status":"running", "background":false, "persistent_stop":true,"command_slots":slots,
			"accepted_at":now(), "running_at":now(), "timeout_seconds":timeout,
			"request_digest":digest, "result_proof_key":proof
		});
		scope.touch(&self.pod, &uid)?;
		scope.persist(&record)?;
		let controller = scope.clone();
		tokio::spawn(async move {
			controller.kube.exec(exec).await;
			controller.follow_command(&id).await;
		});
		response(&record)
	}

	pub(super) async fn acp_operation(&self, id: &str, cancel: bool) -> Reply<JobResponse> {
		let scope = &self.scope;
		{
			let _lock = scope.journal_lock.lock().await;
			let Some(record) = self.acp_record(id)? else {
				if !cancel {
					return response(&json!({"operation_id":id,"status":"absent"}));
				}
				// A late start of this exact operation cannot undo cancellation.
				let record = json!({
					"operation_id":id, "kind":"acp", "status":"cancelled",
					"terminal_at":now(), "unknown":true,
					"task_generation":scope.placement.as_ref().ok_or_else(bad)?["task_generation"]
				});
				scope.persist(&record)?;
				return response(&record);
			};
			if !active(&record) {
				return response(&record);
			}
		}
		if !cancel {
			return response(&scope.settle(id, None).await?);
		}
		// A successful stop-command only acknowledges the stop marker. Wait
		// for the supervisor's receipt without holding the Pod journal lock.
		let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
		let mut record = scope.settle(id, Some(Stop::operation("cancelled"))).await?;
		while active(&record) {
			if tokio::time::Instant::now() >= deadline {
				return Err(fail("stop_failed"));
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
			record = scope.settle(id, None).await?;
		}
		response(&record)
	}
}
