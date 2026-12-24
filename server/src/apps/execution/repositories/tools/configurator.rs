//! Dispatch the built-in agent's calls through the Deployment's own routes.
mod data_protection;
mod review;
use crate::{
	Error, Result, apps::identity::services::configurator::Caller, federation::Federation,
};
use aidash_application::tools::configurator::{normalize_nodes, route};
use aidash_domain::{
	Run,
	agent_result::Explain,
	coordination::{Refusal, configuration::ConfiguratorRefusal},
	tool::{ReceiptRefusal, configurator::permits},
};
use futures_util::StreamExt;
use reinhardt::{InjectionContext, Request, http::Handler};
use serde_json::{Value, json};
use std::sync::{
	Arc, OnceLock,
	atomic::{AtomicBool, Ordering},
};

struct Api<'a> {
	runtime: &'a Federation,
	caller: Caller,
	/// Set once a request that changes something has succeeded.
	applied: AtomicBool,
	/// Set while a request that changes something has no answer other than a server error.
	unanswered: AtomicBool,
}

impl Api<'_> {
	async fn call(&self, method: &str, path: &str, body: Value) -> Result<Value> {
		let secrets = path
			.split('?')
			.next()
			.unwrap_or("")
			.split('/')
			.any(|p| p == "secrets");
		// A Tenant Secret's hosts decide where its value is sent. A prompt-injected
		// Configurator must not redirect one, so the person changes them (ADR 0151).
		if secrets && method != "GET" && body.get("hosts").is_some() {
			return Err(Error::ToolRefused(
				ConfiguratorRefusal::SecretHostsChange.refused(),
			));
		}
		if !permits(self.caller.tenant(), method, path)
			|| body
				.get("tenant")
				.and_then(Value::as_str)
				.is_some_and(|t| t != self.caller.tenant())
			|| secrets && body.get("value").is_some()
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		let bytes = if body.is_null() {
			Vec::new()
		} else {
			serde_json::to_vec(&body)?
		};
		self.dispatch(method, path, "application/json", bytes).await
	}

	async fn dispatch(
		&self,
		method: &str,
		path: &str,
		content_type: &str,
		bytes: Vec<u8>,
	) -> Result<Value> {
		if !permits(self.caller.tenant(), method, path) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		let method = http::Method::from_bytes(method.as_bytes())
			.map_err(|_| Error::ToolRefused(ConfiguratorRefusal::HttpMethodInvalid.refused()))?;
		let writes = method != http::Method::GET;
		let mut request = Request::builder()
			.method(method)
			.uri(path)
			.header("content-type", content_type)
			.body(bytes.into())
			.build()
			.map_err(Error::Invalid)?;
		request.extensions.insert(self.caller.clone());
		let services = self
			.runtime
			.store
			.http_services
			.upgrade()
			.ok_or_else(|| Error::Unavailable("HTTP services unavailable".into()))?;
		let context = Arc::new(InjectionContext::builder(services).build());
		request.set_di_context(context.clone());
		let router = crate::routes().into_server().with_di_context(context);
		if writes {
			self.unanswered.store(true, Ordering::SeqCst);
		}
		self.caller
			.during(async {
				let mut response = router.handle(request).await?;
				let status = response.status;
				if writes && !status.is_server_error() {
					self.unanswered.store(false, Ordering::SeqCst);
					if status.is_success() {
						self.applied.store(true, Ordering::SeqCst);
					}
				}
				if status == http::StatusCode::NO_CONTENT {
					return Ok(Value::Null);
				}
				// Gateway wraps even buffered JSON as a stream. Do not subscribe to
				// event streams or read a file download into a model tool result.
				if response
					.headers
					.get(http::header::CONTENT_TYPE)
					.and_then(|value| value.to_str().ok())
					.and_then(|value| value.split(';').next())
					.is_some_and(|mime| mime != "application/json" && !mime.ends_with("+json"))
				{
					return Err(Error::ToolRefused(
						ConfiguratorRefusal::ResponseNotJson {
							words: format!("{status} {path}"),
						}
						.refused(),
					));
				}
				const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
				if response.body.len() > MAX_JSON_BYTES {
					return Err(Error::ToolRefused(
						ConfiguratorRefusal::ResponseTooLarge.refused(),
					));
				}
				let mut bytes = response.body.to_vec();
				if let Some(mut stream) = response.take_stream_body() {
					while let Some(chunk) = stream.next().await {
						let chunk = chunk.map_err(|error| Error::Internal(error.to_string()))?;
						if bytes.len().saturating_add(chunk.len()) > MAX_JSON_BYTES {
							return Err(Error::ToolRefused(
								ConfiguratorRefusal::ResponseTooLarge.refused(),
							));
						}
						bytes.extend_from_slice(&chunk);
					}
				}
				let value = if bytes.is_empty() {
					Value::Null
				} else {
					serde_json::from_slice(&bytes).map_err(|_| {
						Error::ToolRefused(
							ConfiguratorRefusal::ResponseNotJson {
								words: format!("{status} {path}"),
							}
							.refused(),
						)
					})?
				};
				if !status.is_success() {
					// Keep the complete error envelope in the tool failure, including code and details.
					return Err(Error::ToolRefused(
						ConfiguratorRefusal::ApiRefused {
							words: format!("{status} {path}: {value}"),
						}
						.refused(),
					));
				}
				Ok(value)
			})
			.await
	}

	async fn overview(&self, run: &Run) -> Result<Value> {
		let tenant = self.caller.tenant();
		let mut out = json!({"configurator":{"entry":{"id":run.agent_id,"version":run.agent_version},"node":run.node,"thread":run.thread_id}});
		for (name, path) in [
			("nodes", format!("/api/tenants/{tenant}/nodes")),
			("members", format!("/api/tenants/{tenant}/mappings")),
			(
				"catalog",
				format!("/api/authorization/{tenant}/catalog?node={}", run.node),
			),
			("connections", format!("/api/tenants/{tenant}/connections")),
			(
				"providers",
				format!("/api/tenants/{tenant}/provider-credential-bindings"),
			),
			("budgets", format!("/api/tenants/{tenant}/budgets")),
			(
				"approval",
				format!("/api/tenants/{tenant}/approval-preferences/mine"),
			),
		] {
			out[name] = match self.call("GET", &path, Value::Null).await {
				Ok(v) => v,
				Err(e) => json!({"error":
					Refusal::ConfigurationUnread { words: e.words() }.explain()
				}),
			};
		}
		Ok(out)
	}

	async fn scratch_space(&self, run: &Run, input: Value) -> Result<Value> {
		let id: uuid::Uuid = match input.get("scratch_space_id") {
			Some(id) => serde_json::from_value(id.clone())?,
			None => {
				let scope =
					aidash_application::tenancy::TenancyScope::tenant(self.caller.tenant())?;
				self.runtime
					.store
					.thread(&scope, run.thread_id)
					.await?
					.scratch_space_id
			}
		};
		let path = format!("/api/scratch-spaces/{id}");
		let mut space = self.call("GET", &path, Value::Null).await?;
		let mut settings = space["settings"].clone();
		let mut update = false;
		for field in ["allowed_hosts", "external_services", "execution_image"] {
			if let Some(value) = input.get(field) {
				settings[field] = value.clone();
				update = true;
			}
		}
		if !update {
			let node: aidash_domain::nodes::NodeName =
				serde_json::from_value(space["node"].clone())?;
			space["limits"] = self
				.call(
					"GET",
					&format!("/api/scratch-spaces/limits?node={node}"),
					Value::Null,
				)
				.await?;
			return Ok(space);
		}
		let revision = input.get("expected_revision").unwrap_or(&space["revision"]);
		self.call(
			"PUT",
			&format!("{path}/settings"),
			json!({"revision":revision,"settings":settings}),
		)
		.await?;
		self.call("GET", &path, Value::Null).await
	}

	async fn publish(&self, name: &str, input: &Value) -> Result<Value> {
		let mut draft = input["draft"].clone();
		if draft["entry"]["kind"] != "agent"
			|| !draft["entry"]["config"].is_object()
			|| !input["approval"].is_object()
		{
			return Err(Error::ToolRefused(
				ConfiguratorRefusal::DraftOrApprovalMissing.refused(),
			));
		}
		let config = &mut draft["entry"]["config"];
		if name == "agent_create" {
			const LANGUAGE: &str = "Reply in the requesting person's language from your first message, unless they ask for another language. For recurring work without a new message, use the language specified in the assignment.";
			config["instructions"] = match config.get("instructions") {
				Some(Value::String(instructions)) if !instructions.is_empty() => {
					json!(format!("{LANGUAGE}\n\n{instructions}"))
				}
				None | Some(Value::String(_)) => json!(LANGUAGE),
				Some(_) => {
					return Err(Error::ToolRefused(
						ConfiguratorRefusal::InstructionsNotText.refused(),
					));
				}
			};
		}
		let management = crate::apps::registry::services::management::RegistryManagement {
			runtime: self.runtime.clone(),
		};
		let actor = self.caller.actor();
		if name == "skill_add" {
			let mut skill = input["skill"].clone();
			if skill["kind"] != "skill"
				|| !skill["config"].is_object()
				|| !input["skill_approval"].is_object()
			{
				return Err(Error::ToolRefused(
					ConfiguratorRefusal::SkillOrApprovalMissing.refused(),
				));
			}
			if let Some(source) = input.get("source") {
				let imported = self
					.caller
					.during(management.skill_import(actor, serde_json::from_value(source.clone())?))
					.await?;
				let Some(selected) = imported.selected else {
					return Ok(json!({"choose_skill_path":imported.skills}));
				};
				skill["config"]["instructions"] = json!(selected.instructions);
				skill["config"]["files"] = json!(selected.files);
			}
			let entry = self.call("POST", "/api/registry", skill).await?;
			self.approve(&entry, input["skill_approval"].clone())
				.await?;
			append(
				config,
				"bindings",
				json!({"kind":"skill","target":{"registry_deployment":self.runtime.config.deployment.as_str(),"id":entry["id"],"version":entry["version"]}}),
			)?;
		} else if name == "agent_plugin_add" {
			let plugin = if let Some(source) = input.get("source") {
				let imported = self
					.caller
					.during(
						management
							.agent_plugin_import(actor, serde_json::from_value(source.clone())?),
					)
					.await?;
				let Some(selected) = imported.selected else {
					return Ok(json!({"choose_plugin_path":imported.plugins}));
				};
				json!(selected.reference)
			} else {
				serde_json::to_value(serde_json::from_value::<
					aidash_domain::agent_plugin::AgentPluginRef,
				>(input["plugin"].clone())?)?
			};
			append(config, "agent_plugins", plugin)?;
		}
		let saved = self
			.call("POST", "/api/workbench/drafts", draft.clone())
			.await?;
		let id = saved["id"]
			.as_str()
			.ok_or_else(|| Error::ToolRefused(ConfiguratorRefusal::DraftWithoutId.refused()))?;
		let registered = self
			.call(
				"POST",
				&format!("/api/workbench/drafts/{id}/register"),
				json!({"expected_revision":saved["revision"]}),
			)
			.await
			.map_err(|error| match api_answer(error) {
				Ok(reason) => Error::Invalid(format!(
					"Draft {id} at revision {} was saved. Registration was refused: {reason}",
					saved["revision"]
				)),
				Err(other) => other,
			})?;
		let approved = self
			.approve(&registered["entry"], input["approval"].clone())
			.await
			.map_err(|error| match api_answer(error) {
				Ok(reason) => Error::Invalid(format!(
					"Draft {id} was registered as {}@{}. Approval of the registered version was refused: {reason}",
					registered["entry"]["id"], registered["entry"]["version"]
				)),
				Err(other) => other,
			})?;
		Ok(json!({"draft":id,"registered":registered,"approval":approved}))
	}

	async fn approve(&self, entry: &Value, mut approval: Value) -> Result<Value> {
		approval["entry"] = json!({"id":entry["id"],"version":entry["version"]});
		approval["enabled"] = json!(true);
		self.call(
			"POST",
			&format!("/api/authorization/{}/catalog", self.caller.tenant()),
			approval,
		)
		.await
	}

	async fn attachment(&self, input: &Value) -> Result<Value> {
		use base64::Engine;
		let thread: uuid::Uuid = serde_json::from_value(input["thread"].clone())?;
		let filename = input["filename"].as_str().ok_or_else(|| {
			Error::ToolRefused(
				ConfiguratorRefusal::AttachmentFieldMissing {
					words: "filename".into(),
				}
				.refused(),
			)
		})?;
		let media = input["media_type"].as_str().ok_or_else(|| {
			Error::ToolRefused(
				ConfiguratorRefusal::AttachmentFieldMissing {
					words: "media_type".into(),
				}
				.refused(),
			)
		})?;
		let key: uuid::Uuid = serde_json::from_value(input["idempotency_key"].clone())?;
		let data = input["data"].as_str().ok_or_else(|| {
			Error::ToolRefused(
				ConfiguratorRefusal::AttachmentFieldMissing {
					words: "data".into(),
				}
				.refused(),
			)
		})?;
		if data.len() > 8 * 1024 * 1024 * 4 / 3 + 4 {
			return Err(Error::ToolRefused(
				ConfiguratorRefusal::AttachmentTooLarge.refused(),
			));
		}
		let bytes = base64::engine::general_purpose::STANDARD
			.decode(data)
			.map_err(|_| Error::ToolRefused(ConfiguratorRefusal::AttachmentNotBase64.refused()))?;
		if bytes.len() > 8 * 1024 * 1024 {
			return Err(Error::ToolRefused(
				ConfiguratorRefusal::AttachmentTooLarge.refused(),
			));
		}
		let media = if media == "application/octet-stream" {
			aidash_domain::provider::generated_file_media_type(filename, &bytes).unwrap_or(media)
		} else {
			media
		};
		use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
		let query = format!(
			"filename={}&media_type={}&idempotency_key={key}",
			utf8_percent_encode(filename, NON_ALPHANUMERIC),
			utf8_percent_encode(media, NON_ALPHANUMERIC)
		);
		self.dispatch(
			"POST",
			&format!("/api/threads/{thread}/attachments?{query}"),
			"application/octet-stream",
			bytes,
		)
		.await
	}

	async fn typed(&self, name: &str, mut input: Value) -> Result<Value> {
		if name == "reference_upload" && input.get("thread").is_some() {
			return self.attachment(&input).await;
		}
		if matches!(name, "agent_create" | "skill_add" | "agent_plugin_add") {
			return self.publish(name, &input).await;
		}
		let route = route(name).ok_or_else(|| {
			Error::ToolRefused(ConfiguratorRefusal::UnknownConfigurationTool.refused())
		})?;
		let mut method = route.method;
		let mut path = route.path.replace("{tenant}", self.caller.tenant());
		let args = input
			.as_object_mut()
			.ok_or_else(|| Error::ToolRefused(ConfiguratorRefusal::ArgumentsNotObject.refused()))?;
		for segment in route.path.split('/') {
			if let Some(key) = segment.strip_prefix('{').and_then(|v| v.strip_suffix('}'))
				&& key != "tenant"
			{
				let value = args.remove(key).ok_or_else(|| {
					Error::ToolRefused(
						ConfiguratorRefusal::ArgumentMissing {
							words: key.to_string(),
						}
						.refused(),
					)
				})?;
				let param = value
					.as_str()
					.filter(|v| {
						!v.is_empty()
							&& v.bytes()
								.all(|b| b.is_ascii_alphanumeric() || b"-._@".contains(&b))
					})
					.ok_or_else(|| {
						Error::ToolRefused(
							ConfiguratorRefusal::ArgumentInvalid {
								words: key.to_string(),
							}
							.refused(),
						)
					})?;
				path = path.replace(segment, param);
			}
		}
		let mut body = input;
		if !body.is_object() {
			return Err(Error::ToolRefused(
				ConfiguratorRefusal::ArgumentsNotObject.refused(),
			));
		}
		match name {
			"mcp_server_add"
				if body["config"]["transport"] != "mcp"
					&& body["config"]["transport"]["transport"] != "mcp" =>
			{
				return Err(Error::ToolRefused(
					ConfiguratorRefusal::DefinitionExpected {
						words: "MCP tool".into(),
					}
					.refused(),
				));
			}
			"catalog_approve" => body["enabled"] = json!(true),
			"node_update" => {
				let action = body.as_object_mut().and_then(|o| o.remove("action"));
				match action.as_ref().and_then(Value::as_str) {
					Some("label") => {}
					Some("default") => {
						method = "POST";
						path.push_str("/default");
						body = Value::Null;
					}
					Some("instructions") => {
						method = "PUT";
						path.push_str("/instructions");
					}
					_ => {
						return Err(Error::ToolRefused(
							ConfiguratorRefusal::NodeUpdateUnknown.refused(),
						));
					}
				}
			}
			"budget_set" => {
				if let Some(id) = body.as_object_mut().and_then(|o| o.remove("budget")) {
					let budget =
						uuid::Uuid::parse_str(id.as_str().unwrap_or("")).map_err(|_| {
							Error::ToolRefused(
								ConfiguratorRefusal::ArgumentInvalid {
									words: "budget".into(),
								}
								.refused(),
							)
						})?;
					method = "PUT";
					path.push_str(&format!("/{budget}"));
					let revision = body["expected_revision"].take();
					body = body["definition"].take();
					if !body.is_object() {
						return Err(Error::ToolRefused(
							ConfiguratorRefusal::DefinitionExpected {
								words: "Budget".into(),
							}
							.refused(),
						));
					}
					body["expected_revision"] = revision;
				} else {
					body = body["definition"].take();
				}
			}
			"node_registration" => {
				let mut out = json!({});
				if let Some(reg) = body.get("registration") {
					out["registration"] = self.call(method, &path, reg.clone()).await?;
				}
				if let Some(mapping) = body.get("peer_mapping") {
					out["peer_mapping"] = self
						.call(
							"POST",
							&format!("/api/authorization/{}/peer-mappings", self.caller.tenant()),
							mapping.clone(),
						)
						.await?;
				}
				if out == json!({}) {
					return Err(Error::ToolRefused(
						ConfiguratorRefusal::RegistrationOrMappingMissing.refused(),
					));
				}
				return Ok(out);
			}
			"tool_add" | "mcp_server_add" if body["kind"] != "tool" => {
				return Err(Error::ToolRefused(
					ConfiguratorRefusal::DefinitionExpected {
						words: "tool".into(),
					}
					.refused(),
				));
			}
			_ => {}
		}
		self.call(method, &path, body).await
	}
}

/// The words of an API answer that a later step reports with what was kept.
fn api_answer(error: Error) -> std::result::Result<String, Error> {
	match error {
		Error::Invalid(reason) => Ok(reason),
		Error::ToolRefused(refusal) => match *refusal {
			ReceiptRefusal::Coordination(Refusal::Configurator(
				ConfiguratorRefusal::ApiRefused { words },
			)) => Ok(words),
			other => Err(Error::ToolRefused(Box::new(other))),
		},
		other => Err(other),
	}
}

fn append(config: &mut Value, field: &str, value: Value) -> Result<()> {
	let items = config
		.as_object_mut()
		.and_then(|object| {
			object
				.entry(field)
				.or_insert_with(|| json!([]))
				.as_array_mut()
		})
		.ok_or_else(|| {
			Error::ToolRefused(
				ConfiguratorRefusal::ArgumentInvalid {
					words: field.to_string(),
				}
				.refused(),
			)
		})?;
	if !items.contains(&value) {
		items.push(value);
	}
	Ok(())
}

/// Run one configuration tool on a task of its own. It sends whole requests
/// through the Deployment's routes, and each route opens the `OutsideTx` root of
/// its task, which the tool call that waits here already holds (ADR 0234).
pub(super) async fn execute(f: &Federation, run: &Run, name: &str, input: Value) -> Result<Value> {
	let (f, run, name) = (f.clone(), run.clone(), name.to_owned());
	let done = crate::database::provider_io::try_isolated_task_scoped(async move {
		perform(&f, &run, &name, input).await
	})
	.await
	// The task may have applied a change before it was lost, so its outcome is unknown.
	.map_err(|error| Error::Internal(error.to_string()))?;
	done.apply_refusal_note();
	done.value
}

async fn perform(f: &Federation, run: &Run, name: &str, mut input: Value) -> Result<Value> {
	let api = Api {
		runtime: f,
		caller: Caller::from_run(f, run).await?,
		applied: AtomicBool::new(false),
		unanswered: AtomicBool::new(false),
	};
	normalize_nodes(&f.store.deployment, name, &mut input)?;
	let result = match name {
		"aidash_api" => {
			api.call(
				input["method"].as_str().unwrap_or(""),
				input["path"].as_str().unwrap_or(""),
				input["body"].clone(),
			)
			.await
		}
		"aidash_api_catalog" => catalog(api.caller.tenant(), input["query"].as_str().unwrap_or("")),
		"tenant_overview" => api.overview(run).await,
		"scratch_space_configure" => api.scratch_space(run, input).await,
		"data_protection_set" => api.set_data_protection(input).await,
		"catalog_review_approve" => api.review_approve(serde_json::from_value(input)?).await,
		_ => api.typed(name, input).await,
	};
	settle(
		result,
		api.unanswered.load(Ordering::SeqCst),
		api.applied.load(Ordering::SeqCst),
	)
}

/// What a configuration call answers, given whether a change of it is unanswered or applied.
fn settle(result: Result<Value>, unanswered: bool, applied: bool) -> Result<Value> {
	match result {
		Err(error) if unanswered || applied => {
			let words = error.words();
			// Judged in the form the harness receives it. An error that would read as
			// "nothing ran" is untrue after a change, and `Internal` loses the answer of a
			// change that must not be sent again.
			let error = super::operation_error(error);
			if !error.reads_as_nothing_ran()
				&& !matches!(error, aidash_application::Error::Internal(_))
			{
				Err(error.into())
			} else if unanswered {
				Ok(Refusal::ConfigurationOutcomeUnknown { words }.receipt("uncertain"))
			} else {
				Ok(Refusal::ConfigurationPartlyApplied { words }.after_kept_part())
			}
		}
		result => result,
	}
}

fn catalog(tenant: &str, query: &str) -> Result<Value> {
	static DOC: OnceLock<Value> = OnceLock::new();
	let doc = match DOC.get() {
		Some(doc) => doc,
		None => {
			let value = serde_json::to_value(crate::config::openapi::openapi()?)?;
			DOC.get_or_init(|| value)
		}
	};
	let terms = query.to_lowercase();
	let mut matches = vec![];
	let mut truncated = false;
	for (path, methods) in doc["paths"].as_object().into_iter().flatten() {
		let sample = path
			.split('/')
			.map(|p| {
				if p == "{tenant}" {
					tenant
				} else if p.starts_with('{') {
					"id"
				} else {
					p
				}
			})
			.collect::<Vec<_>>()
			.join("/");
		for (method, op) in methods.as_object().into_iter().flatten() {
			let verb = method.to_uppercase();
			if !permits(tenant, &verb, &sample) {
				continue;
			}
			let hay =
				format!("{verb} {path} {} {}", op["operationId"], op["summary"]).to_lowercase();
			if !terms.split_whitespace().all(|s| hay.contains(s)) {
				continue;
			}
			if matches.len() == 12 {
				truncated = true;
				break;
			}
			let successful = op["responses"]
				.as_object()
				.and_then(|responses| responses.iter().find(|(status, _)| status.starts_with('2')));
			let response = successful
				.map(|(_, value)| expand(doc, &value["content"]["application/json"]["schema"], 0));
			matches.push(json!({
				"method": verb,
				"path": path,
				"operation": op["operationId"],
				"parameters": op["parameters"],
				"request": expand(doc, &op["requestBody"]["content"]["application/json"]["schema"], 0),
				"status": successful.map(|(status, _)| status),
				"response": response,
			}));
		}
		if truncated {
			break;
		}
	}
	Ok(json!({"operations":matches,"truncated":truncated}))
}

// Expand a component at the operation boundary, preserving nested references
// to keep recursive documents and tool results bounded.
fn expand(doc: &Value, schema: &Value, depth: usize) -> Value {
	if depth < 2
		&& let Some(pointer) = schema["$ref"].as_str().and_then(|r| r.strip_prefix('#'))
		&& let Some(value) = doc.pointer(pointer)
	{
		return expand(doc, value, depth + 1);
	}
	schema.clone()
}

#[cfg(test)]
mod settle_tests {
	use super::*;
	use rstest::rstest;

	fn failure() -> Result<Value> {
		Err(Error::Invalid("409 /api/x: {}".into()))
	}

	#[rstest]
	#[case::unanswered(true, false, "uncertain")]
	#[case::partly_applied(false, true, "refused")]
	fn a_failure_after_a_change_is_a_receipt(
		#[case] unanswered: bool,
		#[case] applied: bool,
		#[case] status: &str,
	) {
		let receipt = settle(failure(), unanswered, applied).unwrap();

		assert_eq!(receipt["status"], status, "{receipt}");
		let refusal: aidash_domain::tool::ReceiptRefusal =
			serde_json::from_value(receipt["refusal"].clone()).unwrap();
		let explanation = refusal.explain();
		assert_eq!(
			explanation.code().as_str(),
			if unanswered {
				"configuration_outcome_unknown"
			} else {
				"configuration_partly_applied"
			}
		);
	}

	#[rstest]
	fn a_failure_before_any_change_stays_the_calls_error() {
		assert!(matches!(
			settle(failure(), false, false),
			Err(Error::Invalid(_))
		));
	}
}
