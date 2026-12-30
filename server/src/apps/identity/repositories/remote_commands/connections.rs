//! Home-owned personal calls resolve only destinations pinned by the verified remote grant.
use aidash_application::{
	Error, Result,
	authorization::commands::effects::ConnectionWork,
	oauth_connections::Owner,
	ports::tools::{ListFailure, PluginServer, PluginSessions, ToolTransport},
	tenant_secrets::{CallSecret, SecretCall, endpoint_destination},
};
use aidash_domain::{
	agent_plugin::{McpServer, RemoteServer, interaction::ToolRound},
	identity::commands::connections::{ConnectionCall, Kind, ToolKey},
	oauth_connections::{ConnectionState, canonical_resource},
	registry::bindings::BindingSnapshot,
	tool::outside::{Ended, OutsideRefusal},
	tool::{SecretOwner, ToolConfig, providers::ToolDescriptor},
};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

mod journal;

enum Target {
	Registry {
		config: ToolConfig,
		preinstalled: bool,
	},
	Plugin {
		server: PluginServer,
		config: RemoteServer,
		schema_digest: Option<String>,
	},
}
impl Target {
	/// Whether the tool may be called again after its answer was lost or withheld.
	fn replay_safe(&self) -> bool {
		match self {
			Self::Registry { config, .. } => matches!(
				config,
				ToolConfig::Http { replay, .. } | ToolConfig::Mcp { replay, .. }
					if matches!(replay.as_str(), "read_only" | "idempotent")
			),
			// No Agent Plugin tool is replayed (ADR 0073).
			Self::Plugin { .. } => false,
		}
	}
}
fn target(snapshot: &BindingSnapshot, call: &ConnectionCall, list: bool) -> Result<Target> {
	let target = match &call.tool_key {
		ToolKey::Registry {
			registry_deployment,
			id,
			version,
		} => {
			if list {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let entry = &snapshot
				.bindings
				.iter()
				.find(|b| {
					b.definition.kind == "tool"
						&& b.identity.registry_deployment == *registry_deployment
						&& b.identity.id == *id
						&& b.identity.version == *version
						&& b.excluded_reason.is_none()
				})
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?
				.definition;
			let config = match aidash_domain::tool::legacy_config(&entry.config)? {
				Some(config) => config,
				None => serde_json::from_value::<ToolDescriptor>(entry.config.clone())?
					.transport
					.ok_or_else(|| {
						Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted)
					})?,
			};
			jsonschema::validator_for(&entry.schema)
				.map_err(|_| {
					Error::Internal("the stored schema of an admitted tool does not compile".into())
				})?
				.validate(&call.arguments)
				.map_err(|_| Error::Invalid("invalid tool arguments".into()))?;
			match &config {
				ToolConfig::Mcp {
					endpoint,
					tool_name,
					secret,
					..
				} if canonical_resource(endpoint).ok().as_deref()
					== Some(call.resource.as_str())
					&& *tool_name == call.tool_name
					&& *secret == call.secret_name
					&& call.kind == Kind::Connection => {}
				// A non-OAuth MCP endpoint is pinned verbatim, like an HTTP tool's.
				ToolConfig::Mcp {
					endpoint,
					tool_name,
					secret,
					..
				} if *endpoint == call.resource
					&& canonical_resource(endpoint).is_err()
					&& *tool_name == call.tool_name
					&& *secret == call.secret_name
					&& secret.is_some()
					&& call.kind == Kind::PersonalSecret => {}
				ToolConfig::Http {
					oauth_connection: Some(resource),
					endpoint,
					..
				} if call.kind == Kind::Connection
					&& call.tool_name.is_empty()
					&& call.secret_name.is_none()
					&& canonical_resource(resource)? == call.resource
					&& aidash_domain::oauth_connections::validate_destination(
						resource, endpoint,
					)
					.is_ok() => {}
				ToolConfig::Http {
					endpoint, secret, ..
				} if *endpoint == call.resource
					&& call.tool_name.is_empty()
					&& *secret == call.secret_name
					&& secret.is_some()
					&& call.kind == Kind::PersonalSecret => {}
				_ => {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
			}
			Target::Registry {
				config,
				preinstalled: aidash_application::registry::system::is_external_preinstalled(entry),
			}
		}
		ToolKey::Plugin {
			plugin,
			digest,
			server,
			schema_digest,
		} => {
			if call.kind != Kind::Connection
				|| call.secret_name.is_some()
				|| (!list && schema_digest.is_none())
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let agent = aidash_application::plugin_tools::agent_bindings(snapshot)?;
			let reference = agent
				.agent_plugins
				.iter()
				.find(|p| p.name == *plugin && p.digest == *digest)
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
			let Some(McpServer::Remote(config)) = reference.servers.get(server) else {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			};
			if canonical_resource(config.url.as_str())? != call.resource {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			Target::Plugin {
				server: PluginServer {
					plugin: plugin.clone(),
					digest: digest.clone(),
					server: server.clone(),
				},
				config: config.clone(),
				schema_digest: schema_digest.clone(),
			}
		}
	};
	Ok(target)
}
/// Validate the admitted identity and destination before current policy or any replay lookup.
pub(super) fn authorization<'a>(
	snapshot: &'a BindingSnapshot,
	call: &ConnectionCall,
	list: bool,
) -> Result<(&'a aidash_domain::registry::Entry, &'static str)> {
	target(snapshot, call, list)?;
	let (definition, action) = match &call.tool_key {
		ToolKey::Registry {
			registry_deployment,
			id,
			version,
		} => (
			snapshot
				.bindings
				.iter()
				.find(|binding| {
					binding.identity.registry_deployment == *registry_deployment
						&& binding.identity.id == *id
						&& binding.identity.version == *version
				})
				.map(|binding| &binding.definition),
			"tool.invoke",
		),
		ToolKey::Plugin { .. } => (
			snapshot
				.definitions
				.iter()
				.find(|definition| definition.identity == snapshot.agent)
				.map(|definition| &definition.definition),
			"agent.execute",
		),
	};
	Ok((
		definition.ok_or_else(|| {
			Error::Internal("the admitted definition of this connection call is missing".into())
		})?,
		action,
	))
}

fn endpoint(target: &Target) -> &str {
	match target {
		Target::Registry {
			config: ToolConfig::Mcp { endpoint, .. } | ToolConfig::Http { endpoint, .. },
			..
		} => endpoint,
		Target::Plugin { config, .. } => config.url.as_str(),
		_ => unreachable!("external target"),
	}
}
fn personal_only(target: &Target) -> bool {
	matches!(
		target,
		Target::Registry {
			config: ToolConfig::Http {
				secret_owner: SecretOwner::Personal,
				..
			} | ToolConfig::Mcp {
				secret_owner: SecretOwner::Personal,
				..
			},
			..
		}
	)
}
pub(super) fn unowned(
	snapshot: &BindingSnapshot,
	call: &ConnectionCall,
	list: bool,
) -> Result<Value> {
	let target = target(snapshot, call, list)?;
	Ok(
		if matches!(
			&target,
			Target::Registry {
				config: ToolConfig::Http {
					oauth_connection: Some(_),
					..
				},
				..
			}
		) {
			let receipt = json!({"error":"connection_required","hint":aidash_domain::oauth_connections::reconnect(&call.resource)});
			let refusal = OutsideRefusal::ConnectionRequired {
				resource: Some(call.resource.clone()),
			};
			json!({"outcome":"result","result":refusal.mark(Ended::Refused, receipt)})
		} else if personal_only(&target) {
			let receipt = json!({"error":"secret_unavailable","resource":call.resource});
			let refusal = OutsideRefusal::SecretUnavailable { hint: None };
			json!({"outcome":"result","result":refusal.mark(Ended::Refused, receipt)})
		} else {
			json!({"outcome":"not_personal"})
		},
	)
}
async fn auth(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	owner: &Owner,
	call: &ConnectionCall,
	target: &Target,
	admission: Uuid,
) -> Result<Option<CallSecret>> {
	if let Target::Registry {
		config: ToolConfig::Http {
			oauth_connection: Some(resource),
			..
		},
		..
	} = target
	{
		return crate::apps::execution::repositories::mcp_connections::for_owner(
			outside,
			store,
			owner,
			resource,
			secret_call(target, admission)?,
		)
		.await
		.map(Some)
		.map_err(|_| {
			OutsideRefusal::OauthConnectionUnusable {
				resource: resource.clone(),
			}
			.error()
			.into()
		});
	}
	if call.kind == Kind::Connection
		&& let Some(service) = &store.oauth_connections
		&& service
			.list(owner)
			.await?
			.iter()
			.any(|c| c.resource == call.resource && c.state == ConnectionState::Active)
	{
		return crate::apps::execution::repositories::mcp_connections::for_owner(
			outside,
			store,
			owner,
			&call.resource,
			secret_call(target, admission)?,
		)
		.await
		.map_err(|error| match error {
			// W4 service errors carry a stable code before transport; preserve its provenance.
			Error::Invalid(ref code)
				if code == aidash_domain::oauth_connections::CONNECTION_REQUIRED =>
			{
				Error::Connection(
					aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
						resource: call.resource.clone(),
					},
				)
			}
			other => other,
		})
		.map(Some);
	}
	if let (Some(name), Some(service)) = (&call.secret_name, &store.tenant_secrets)
		&& let Some(row) = service
			.personal(&owner.tenant, &owner.subject, name)
			.await?
	{
		// A pending or host-mismatched personal row cannot fall through to another person's authority.
		return service
			.call_secret_row(&row, endpoint(target), secret_call(target, admission)?)
			.await
			.map(Some);
	}
	if personal_only(target) {
		return Err(OutsideRefusal::SecretUnavailable { hint: None }
			.error()
			.into());
	}
	Ok(None)
}
/// The broker grant for a Home-side call: the pinned destination, its transport's methods and
/// the remote admission as the Run subject.
fn secret_call(target: &Target, admission: Uuid) -> Result<SecretCall> {
	Ok(SecretCall {
		destination: endpoint_destination(endpoint(target))?,
		methods: if matches!(
			target,
			Target::Registry {
				config: ToolConfig::Http { .. },
				..
			}
		) {
			vec!["POST".into()]
		} else {
			vec!["POST".into(), "GET".into(), "DELETE".into()]
		},
		attach: aidash_capability::tenant_secret::Attach::Bearer,
		subject: aidash_capability::tenant_secret::SecretSubject::Run {
			run: admission.to_string(),
			call: Uuid::now_v7(),
		},
		max_response_bytes: Some(256_000),
	})
}
/// What a failed Home-side call answers the other Node. Adapter errors may contain HTTP details,
/// so only the cause Aidash names crosses, beside the legacy `error` code.
fn error_value(error: &Error, resource: &str, replay_safe: bool) -> Value {
	let unavailable = |code: &str| json!({"error":code,"resource":resource});
	let connection_unavailable = || {
		OutsideRefusal::ConnectionUnavailable {
			resource: Some(resource.to_owned()),
		}
		.mark(Ended::Refused, unavailable("connection_unavailable"))
	};
	let secret_unavailable = || {
		OutsideRefusal::SecretUnavailable { hint: None }
			.mark(Ended::Refused, unavailable("secret_unavailable"))
	};
	if let Error::ToolRefused(refusal) = error
		&& let Some(refusal) = OutsideRefusal::named(refusal)
	{
		return match refusal {
			OutsideRefusal::ConnectionUnavailable { .. } => connection_unavailable(),
			OutsideRefusal::SecretUnavailable { .. } => secret_unavailable(),
			other => other.clone().mark(
				Ended::Refused,
				json!({"error":"mcp_connection_call_failed"}),
			),
		};
	}
	// The broker and the OAuth service answer with these port signals.
	if let Error::Invalid(message) = error {
		if message == aidash_domain::oauth_connections::CONNECTION_UNAVAILABLE {
			return connection_unavailable();
		}
		if message == aidash_domain::tenant_secrets::UNAVAILABLE {
			return secret_unavailable();
		}
	}
	if error.is_external()
		&& error.to_string() == aidash_domain::oauth_connections::CONNECTION_UNAVAILABLE
	{
		return connection_unavailable();
	}
	if let Error::Port(source) = error
		&& let Some(failure @ (ListFailure::ListingTooLarge | ListFailure::ListingTimeout)) =
			source.downcast_ref::<ListFailure>()
	{
		return OutsideRefusal::ListingFailed {
			cause: failure.code().to_owned(),
		}
		.mark(
			Ended::Refused,
			json!({"error":failure.code(),"message":failure.to_string()}),
		);
	}
	// A call whose answer was lost may have run. A brokered call that got no answer reads
	// as an unavailable broker whether or not the broker had forwarded it.
	let ended = if error.answer_may_be_lost() || matches!(error, Error::BrokerUnavailable { .. }) {
		Ended::sent(replay_safe)
	} else {
		Ended::Failed
	};
	OutsideRefusal::RemoteConnectionFailed
		.mark(ended, json!({"error":"mcp_connection_call_failed"}))
}

/// A server that asks for input during a call made through this Home's connection. The call
/// was sent by then.
fn remote_refused(replay_safe: bool) -> Value {
	OutsideRefusal::RemoteConnectionRefused.mark(
		Ended::sent(replay_safe),
		json!({"error":"connection_remote_refused"}),
	)
}

/// Re-checks live grant, Run, target, and owner authority before starting a
/// journal marker and again immediately before physical HTTP/MCP dispatch,
/// without holding a database transaction across external I/O.
#[async_trait::async_trait]
pub(crate) trait DispatchFence: Send + Sync {
	async fn recheck(&self, outside: &mut aidash_application::OutsideTx) -> Result<()>;
}

pub(crate) async fn execute(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	snapshot: &BindingSnapshot,
	grant: Uuid,
	admission: Uuid,
	work: &ConnectionWork,
	fence: &dyn DispatchFence,
) -> Result<Value> {
	let ConnectionWork { owner, call, list } = work;
	let list = *list;
	let target = target(snapshot, call, list)?;
	// Listing changes nothing.
	let replay_safe = list || target.replay_safe();
	// Refuse withdrawal before writing a started journal marker.
	fence.recheck(outside).await?;
	let journal = if list {
		None
	} else {
		match journal::start(outside, store, owner, grant, admission, call).await? {
			journal::Start::Replay(result) => {
				return Ok(json!({"outcome":"result","result":result}));
			}
			journal::Start::Send(id) => Some(id),
		}
	};
	let prepared = async {
		let Some(auth) = auth(outside, store, owner, call, &target, admission).await? else {
			return Ok(None);
		};
		if let Some(id) = journal {
			journal::authentication(outside, store, owner, id, &auth).await?;
		}
		Ok(Some(auth))
	}
	.await;
	let result = match prepared {
		Ok(None) => Ok(None),
		Err(error) => Err(error),
		Ok(Some(auth)) => {
			// Recheck again after credential resolution so withdrawal winning
			// before physical dispatch abandons the unstarted marker and sends nothing.
			if let Err(error) = fence.recheck(outside).await {
				if let Some(id) = journal {
					journal::abandon(outside, store, owner, id).await?;
				}
				return Err(error);
			}
			match target {
				Target::Registry {
					config,
					preinstalled,
				} => {
					crate::bootstrap::tool_transport(store)
						.with_preinstalled(preinstalled)
						.invoke(
							outside,
							&config,
							call.arguments.clone(),
							&call.idempotency_key,
							Some(&auth),
						)
						.await
				}
				Target::Plugin {
					server,
					config,
					schema_digest,
				} => {
					// A fresh session per call; it is always ended before returning across Nodes.
					let sessions =
						crate::apps::execution::repositories::mcp_connections::session_manager(
							store,
						)
						.scoped(&owner.tenant);
					let session = Uuid::now_v7();
					let result = if list {
						sessions
							.list(outside, session, &server, &config, Some(&auth))
							.await
							.and_then(|tools| serde_json::to_value(tools).map_err(Into::into))
					} else {
						let refusing = Arc::new(RefuseInput::default());
						let result = match sessions
							.round(
								outside,
								session,
								&server,
								&config,
								&call.tool_name,
								schema_digest.as_deref().unwrap_or_default(),
								// The Home journal executes at most once. Any peer response is
								// definitive, including an unsafe 5xx; do not retry it here.
								false,
								call.arguments.clone(),
								&call.idempotency_key,
								None,
								Some(refusing.clone()),
								Some(&auth),
							)
							.await
						{
							Ok(ToolRound::Complete(value)) => Ok(value),
							Ok(ToolRound::InputRequired(_)) => Ok(remote_refused(replay_safe)),
							Err(error) => Err(error),
						};
						if refusing.0.load(std::sync::atomic::Ordering::SeqCst) {
							Ok(remote_refused(replay_safe))
						} else {
							result
						}
					};
					sessions.close(outside, session).await;
					result
				}
			}
			.map(Some)
		}
	};
	let (value, failed) = match result {
		Ok(Some(value)) => (value, false),
		Ok(None) => {
			if let Some(id) = journal {
				journal::abandon(outside, store, owner, id).await?;
			}
			return Ok(json!({"outcome":"not_personal"}));
		}
		Err(Error::ToolRefused(refusal))
			if matches!(
				OutsideRefusal::named(&refusal),
				Some(OutsideRefusal::OauthConnectionUnusable { .. })
			) =>
		{
			if let Some(id) = journal {
				journal::abandon(outside, store, owner, id).await?;
			}
			let receipt = json!({"error":"connection_required","resource":call.resource,"hint":aidash_domain::oauth_connections::reconnect(&call.resource)});
			let refusal = OutsideRefusal::OauthConnectionUnusable {
				resource: call.resource.clone(),
			};
			return Ok(json!({"outcome":"result","result":refusal.mark(Ended::Refused, receipt)}));
		}
		Err(Error::Connection(cause)) => {
			if let Some(id) = journal {
				journal::abandon(outside, store, owner, id).await?;
			}
			return Ok(json!({"outcome":"connection","cause":cause}));
		}
		Err(Error::Port(error))
			if error.is::<aidash_application::ports::tools::McpSessionMemoryShort>() =>
		{
			if let Some(id) = journal {
				journal::abandon(outside, store, owner, id).await?;
			}
			return Err(Error::Port(error));
		}
		Err(error) => (error_value(&error, &call.resource, replay_safe), true),
	};
	if let Some(id) = journal {
		journal::finish(outside, store, owner, id, &value, failed).await?;
	}
	Ok(if list && !failed {
		json!({"outcome":"tools","tools":value})
	} else {
		json!({"outcome":"result","result":value})
	})
}
#[derive(Default)]
struct RefuseInput(std::sync::atomic::AtomicBool);
#[async_trait::async_trait]
impl aidash_application::ports::tools::PluginInputs for RefuseInput {
	async fn request(
		&self,
		_: String,
		_: aidash_domain::agent_plugin::interaction::InputRequest,
	) -> Result<Value> {
		self.0.store(true, std::sync::atomic::Ordering::SeqCst);
		Err(Error::Invalid("connection_remote_refused".into()))
	}
}
