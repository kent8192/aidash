//! What a Pod is told before a turn, and again when the Goal changes meanwhile.
use super::*;
use aidash_domain::{RunKind, agent_plugin::PluginFile, ids::PluginId};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use secrecy::ExposeSecret;

/// The entry of one file of a Plugin. Text stays readable.
fn file(file: PluginFile) -> Value {
	match String::from_utf8(file.bytes) {
		Ok(content) => json!({"path": file.path, "content": content, "encoding": "utf8"}),
		Err(error) => json!({
			"path": file.path,
			"content": STANDARD.encode(error.as_bytes()),
			"encoding": "base64",
		}),
	}
}

/// A directory name for a Skill. Its version is no part of it, so a session finds it again.
fn slug(name: &str, id: Uuid) -> String {
	let words: Vec<_> = name
		.split(|c: char| !c.is_ascii_alphanumeric())
		.filter(|word| !word.is_empty())
		.map(str::to_ascii_lowercase)
		.collect();
	let mut slug = words.join("-");
	slug.truncate(64);
	if slug.is_empty() {
		slug = format!("skill-{}", id.simple());
	}
	slug
}

/// Outcome of building a turn manifest: either the JSON manifest or an isolation refusal when
/// the `x-aidash-acp-adapter` header is missing or does not match `Harness::verified_adapter()`.
pub(super) enum ManifestReply {
	Ok(Value),
	NotIsolated {
		expected: String,
		got: Option<String>,
	},
}

pub(super) async fn of(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	auth: RunAuthority,
	operation: OperationId,
	adapter_header: Option<&str>,
) -> app::Result<ManifestReply> {
	let (turn, skills, index, workspace_allows_all_hosts) = store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			let turn = aidash_harness::acp::turn(state, auth, operation, now)?;
			state.admit(auth, now)?;
			let mut skills = Vec::new();
			if turn.role == RunKind::Participant {
				for name in &turn.uses.skills {
					// One that was turned off meanwhile is not offered any more.
					let Some(skill) = state.registry.skills.get(name).filter(|s| s.enabled) else {
						continue;
					};
					let entry = &skill.definition;
					let label = entry.name.values().next().map_or("", String::as_str);
					skills.push(json!({
						"slug": slug(label, skill.id),
						"description": entry.description.values().next(),
						"instructions": entry.config["instructions"].as_str().unwrap_or_default(),
						"files": [],
					}));
				}
			}
			let workspace_allows_all_hosts =
				turn.role == RunKind::Participant && state.workspace.network.allow_all;
			Ok((
				turn,
				skills,
				index(state, auth, now)?,
				workspace_allows_all_hosts,
			))
		})
		.await?;
	let expected_adapter = format!(
		"{}@{}",
		turn.agent.harness.as_str(),
		turn.agent.harness.verified_adapter()
	);
	if adapter_header.map(str::trim) != Some(expected_adapter.as_str()) {
		return Ok(ManifestReply::NotIsolated {
			expected: expected_adapter,
			got: adapter_header.map(str::to_owned),
		});
	}

	let turn = archives::verified_turn(store, outside, turn).await?;
	archives::prune(store, outside, &turn).await?;

	let mut plugins = Vec::new();
	if turn.role == RunKind::Participant {
		for id in &turn.uses.plugins {
			let id: PluginId = id
				.parse()
				.map_err(|_| app::Error::Internal("invalid Plugin id".into()))?;
			let (loaded, files) =
				match crate::worker::plugin_package(store, outside, auth, id).await {
					Ok(package) => package,
					// An Administrator turned it off, or removed it.
					Err(app::Error::NotFound(_)) => continue,
					Err(error) => return Err(error),
				};
			plugins.push(json!({
				"name": loaded.manifest.name,
				"files": files.into_iter().map(file).collect::<Vec<_>>(),
				"skill_directories": loaded
					.skills
					.iter()
					.map(|skill| &skill.directory)
					.collect::<Vec<_>>(),
			}));
		}
	}

	let runner = Runner::for_agents(store)
		.await?
		.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))?;
	let delegated_sandbox = turn.auth_mode == ExternalAgentAuthMode::SubscriptionOAuth
		&& turn.agent.harness == Harness::Antigravity;
	let allow_search_web = delegated_sandbox
		&& workspace_allows_all_hosts
		&& crate::egress::operator_allows_all_from_env();
	let proxy = if !delegated_sandbox && turn.role == RunKind::Participant {
		gateway::proxy(store, &runner, tenant, auth)?
	} else {
		None
	};
	// Brokered and API-key turns route model requests through the Egress gateway (ADR 0295 OA1,
	// OA3). Delegated-sandbox Antigravity personal-subscription turns authenticate directly from
	// `acp-auth` over the vendor proxy and receive `gateway: null` (ADR 0298).
	let gateway = if delegated_sandbox {
		Value::Null
	} else {
		let (base_url, token) = gateway::address(store, &runner, tenant, &turn)?;
		let header = aidash_domain::external_agent::GATEWAY_HEADER;
		json!({"base_url": base_url, "headers": {header: token.expose_secret()}})
	};
	Ok(ManifestReply::Ok(json!({
		"harness": turn.agent.harness,
		"timeout_seconds": jobs::TURN_SECONDS,
		"request": {
			"operation": "prompt",
			"session": turn.session.map(|(id, _)| id),
			"text": turn.prompt,
			"model": turn.agent.model,
		},
		"delegated_sandbox": delegated_sandbox,
		"allow_search_web": allow_search_web,
		"gateway": gateway,
		"proxy": proxy.as_ref().map(ExposeSecret::expose_secret),
		"role_kind": turn.role,
		"skills": skills,
		"plugins": plugins,
		"context_index": index,
		"session_archive_url": "archives/session",
		"work_archive_url": Value::Null,
	})))
}

/// What the Agent finds in its context directory. It reads the files themselves with tools.
fn index(state: &WorkspaceState, auth: RunAuthority, now: DateTime<Utc>) -> app::Result<Value> {
	let task = state.task(auth.task_id)?;
	let shared = crate::worker::shared_files(state, auth, None, now)?;
	Ok(json!({
		"goal": {
			"task": task.task.title,
			"revision": task.task.current_goal_revision,
			"text": task.goals.last().map(|goal| &goal.text),
		},
		"files": shared["files"],
		"artifacts": shared["artifacts"],
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_skill_directory_is_a_plain_name() {
		let id = Uuid::from_u128(7);
		assert_eq!(slug("Tables & Charts/../x", id), "tables-charts-x");
		assert_eq!(slug("表", id), format!("skill-{}", id.simple()));
	}

	#[test]
	fn a_file_that_is_no_text_is_encoded() {
		let of = |bytes: &[u8]| {
			file(PluginFile {
				path: "a".into(),
				bytes: bytes.into(),
			})
		};
		assert_eq!(of(b"text")["encoding"], "utf8");
		assert_eq!(of(&[0xff, 0])["content"], "/wA=");
	}
}
