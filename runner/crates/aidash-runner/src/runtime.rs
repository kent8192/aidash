//! Runtime-specific admission and node-guard evidence.
use crate::{Controller, ExecutionPodErrorCode as Code, Reply, refusal, unavailable};
use aidash_runner_protocol::task::{AcceleratorRequest, RuntimeKind};
use axum::http::StatusCode;
use serde_json::Value;

pub(crate) trait SandboxRuntime: Send + Sync {
	fn kind(&self) -> RuntimeKind;
	fn class(&self, docker: bool) -> Reply<&str>;
	fn admit(&self, accelerators: &[AcceleratorRequest]) -> Reply<()>;
	fn verify_kernel(&self, report: &Value) -> bool;
	fn guest_processes(&self, limits: &Value) -> Reply<u64>;
	fn stop_action(&self) -> &'static str;
}

pub(crate) struct Gvisor {
	class: String,
	docker_class: Option<String>,
}

fn unverified() -> crate::Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::AdmissionUnverified,
		"Runtime admission is not verified",
	)
}

impl SandboxRuntime for Gvisor {
	fn kind(&self) -> RuntimeKind {
		RuntimeKind::Gvisor
	}

	fn class(&self, docker: bool) -> Reply<&str> {
		if docker {
			return self
				.docker_class
				.as_deref()
				.filter(|class| !class.is_empty() && *class != self.class)
				.ok_or_else(unverified);
		}
		if self.class.is_empty() {
			return Err(unverified());
		}
		Ok(&self.class)
	}

	fn admit(&self, accelerators: &[AcceleratorRequest]) -> Reply<()> {
		if !accelerators.is_empty() {
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::AcceleratorUnavailable,
				"accelerators are not supported by this runtime",
			));
		}
		Ok(())
	}

	fn verify_kernel(&self, report: &Value) -> bool {
		report["kernel"]
			.as_str()
			.is_some_and(|s| s.to_ascii_lowercase().contains("gvisor"))
	}

	fn guest_processes(&self, limits: &Value) -> Reply<u64> {
		let guest = limits["guest_processes"].as_u64().ok_or_else(unavailable)?;
		let host = limits["host_tasks"].as_u64().unwrap_or_default();
		if guest == 0 || limits["swap_bytes"] != 0 || host.saturating_sub(64) / 3 != guest {
			return Err(unverified());
		}
		Ok(guest)
	}

	fn stop_action(&self) -> &'static str {
		"terminate"
	}
}

fn select(config: &Value, kind: RuntimeKind) -> Reply<Box<dyn SandboxRuntime>> {
	match kind {
		RuntimeKind::Gvisor => Ok(Box::new(Gvisor {
			class: config["runtime_class"].as_str().unwrap_or("runsc").into(),
			docker_class: config["docker_runtime_class"]
				.as_str()
				.filter(|_| config["allow_docker"] == true)
				.map(String::from),
		})),
		RuntimeKind::MicroVm => Err(refusal(
			StatusCode::CONFLICT,
			Code::RuntimeUnavailable,
			"micro_vm runtime is not configured",
		)),
	}
}

pub(crate) fn configured(config: &Value) -> Reply<Box<dyn SandboxRuntime>> {
	let kind = config
		.get("default_runtime")
		.map(|v| serde_json::from_value(v.clone()))
		.transpose()
		.map_err(|_| unverified())?
		.unwrap_or_default();
	select(config, kind)
}

impl Controller {
	pub(crate) fn runtime(&self, kind: RuntimeKind) -> Reply<Box<dyn SandboxRuntime>> {
		select(&self.config, kind)
	}
}
