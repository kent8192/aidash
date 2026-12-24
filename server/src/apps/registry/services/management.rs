//! Management use cases.
use crate::apps::identity::services::tenant_secret_readiness;
use crate::apps::registry::serializers::agent_plugin_import::{
	AgentPluginImportResult, AttachListing, PluginImportRequest, PluginToolsRequest,
};
use crate::apps::registry::serializers::contracts::{
	McpToolHint, McpToolHintRequest, ReferenceRevocationHint,
};
use crate::apps::registry::services::agent_plugin_import;
use crate::{
	Error, Result,
	apps::execution::repositories::capability_objects::{NewObject, SealedObject},
	apps::registry::repositories::{
		requests::TenantRegistration,
		script_tools::{ScriptToolDependency, record_dependency},
		sql::SqlScope,
	},
	authorization::{
		access::Access,
		catalog,
		identity::{Actor, SubjectIdentity},
	},
	federation::Federation,
	registry::{EntityRef, Entry, Search},
	store::Store,
};
use aidash_application::ports::registry::DefinitionLookup as _;
use aidash_application::tenant_secrets::readiness::{Fact, Kind, Target};
use http::HeaderMap;
use reinhardt::injectable;
use uuid::Uuid;

/// Whether this person may register `entry`, decided before any slow or outside
/// work for it. Registration decides again in its own transaction.
async fn authorize_create(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	entry: &Entry,
) -> Result<()> {
	let id = if entry.id.is_empty() {
		aidash_domain::identity::tenant_administration::COLLECTION
	} else {
		&entry.id
	};
	let target = format!("{}/{id}", entry.kind);
	let attributes =
		serde_json::json!({"kind": entry.kind, "id": entry.id, "version": entry.version});
	Access::scoped(outside, store, identity, async |access| {
		let resource = access.resource("registry", target, attributes);
		access.require(&resource, "registry.create").await
	})
	.await
}

/// What a Script tool version brings to its registration: the packages fetched
/// for it, stored already, and what its examples answered. The objects keep the
/// packages from collection until the version that names them is committed.
pub(crate) struct ScriptGate {
	bundles: Vec<(super::script_deps::Bundle, SealedObject)>,
	report: super::script_tests::ExampleTestReport,
}

/// Fetches the packages a Script tool version locks and runs its examples with
/// them. It takes minutes and reaches other services, so the caller has checked
/// that this person may register the version.
pub(crate) async fn test_script_version(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	version: &EntityRef,
	config: &aidash_domain::tool::script::ScriptToolConfig,
) -> Result<ScriptGate> {
	crate::http::waiting::admit(tenant)?;
	let locks = super::script_deps::validate_dependencies(config.language, &config.dependencies)?;
	let bundles =
		super::script_deps::fetch_bundles(outside, &*crate::bootstrap::script_packages(), locks)
			.await?;
	let artifacts: Vec<_> = bundles
		.iter()
		.flat_map(|bundle| bundle.artifacts.iter().cloned())
		.collect();
	let report = super::script_tests::run_example_tests(
		outside,
		&crate::bootstrap::runner_transport(store),
		config,
		&artifacts,
		super::script_tests::Subject {
			tenant,
			tool_id: &version.id,
			tool_version: &version.version,
		},
	)
	.await?;
	let bundles = store_bundles(outside, store, tenant, bundles).await?;
	Ok(ScriptGate { bundles, report })
}

/// Stores the dependency bundles with no transaction open (ADR 0234).
async fn store_bundles(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	bundles: Vec<super::script_deps::Bundle>,
) -> Result<Vec<(super::script_deps::Bundle, SealedObject)>> {
	let mut stored = Vec::with_capacity(bundles.len());
	for bundle in bundles {
		let object = store
			.capabilities
			.stage_bytes(
				outside,
				&store.pool,
				tenant,
				NewObject {
					area: None,
					kind: "script_dependencies",
					size: bundle.bytes.len() as u64,
					grandfather_existing: false,
				},
				&bundle.bytes,
				Some(&bundle.digest),
			)
			.await?;
		stored.push((bundle, object));
	}
	Ok(stored)
}

/// Records the dependency bundles and test receipts of a version registered in
/// this transaction.
pub(crate) async fn record_script_version(
	access: &mut Access,
	version: &EntityRef,
	gate: &mut ScriptGate,
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	// Registration may have given the entry its ID after the examples ran.
	for receipt in &mut gate.report.receipts {
		receipt.tool_id.clone_from(&version.id);
		receipt.tool_version.clone_from(&version.version);
	}
	super::script_tests::enforce_registration_gate(&mut **access.tx, &gate.report).await?;
	for (bundle, object) in &gate.bundles {
		object.hold_for_owner(&mut **access.tx, &tenant).await?;
		record_dependency(
			&mut **access.tx,
			&ScriptToolDependency {
				tenant: tenant.clone(),
				tool_id: version.id.clone(),
				tool_version: version.version.clone(),
				ecosystem: bundle.ecosystem.clone(),
				lock_digest: bundle.lock_digest.clone(),
				digest: bundle.digest.clone(),
				created_at: chrono::Utc::now(),
			},
		)
		.await?;
	}
	Ok(())
}

#[derive(Clone)]
pub struct RegistryManagement {
	pub(crate) runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> RegistryManagement {
	RegistryManagement { runtime }
}
impl RegistryManagement {
	/// Definitions belong to Tenants (ADR 0029): a Deployment Administrator reads none.
	pub(crate) async fn registry_list(&self, actor: Actor, search: Search) -> Result<Response> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let entries =
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| catalog::list(outside, &f.store, &identity, &search).await,
			))
			.await?;
		crate::marketplace::registry_response(&f.store, &identity, entries, false).await
	}
	pub(crate) async fn registry_get(
		&self,
		actor: Actor,
		(id, version): (String, String),
	) -> Result<Response> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let entry = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				catalog::get(outside, &f.store, &identity, &EntityRef { id, version }).await
			}),
		)
		.await?;
		crate::marketplace::registry_response(&f.store, &identity, vec![entry], true).await
	}
	/// The versions in the subject's Tenant it may read, each with its approval
	/// state and history; a page covers 100 stored versions.
	pub(crate) async fn registry_versions(
		&self,
		actor: Actor,
		page: crate::apps::registry::serializers::contracts::VersionPage,
	) -> Result<crate::apps::registry::serializers::contracts::RegistryVersions> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					crate::apps::registry::repositories::versions::page(
						access,
						f.config.deployment.as_str(),
						page.node,
						page.offset,
					)
					.await
				})
				.await
			},
		))
		.await
	}

	/// Revocation hints for a single Source visible on the selected Node.
	pub(crate) async fn source_revocations(
		&self,
		actor: Actor,
		source: EntityRef,
		node: aidash_domain::nodes::NodeName,
	) -> Result<Vec<ReferenceRevocationHint>> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &self.runtime.store, &identity, async |access| {
					access.set_node(node);
					crate::apps::registry::repositories::versions::source_revocations(
						access, &source,
					)
					.await
				})
				.await
			},
		))
		.await
	}
	/// A new definition or version in the subject's Tenant, under `registry.create`.
	pub(crate) async fn registry_create(
		&self,
		actor: Actor,
		headers: HeaderMap,
		entry: Entry,
	) -> Result<crate::apps::registry::serializers::contracts::RegistryCreateResult> {
		async fn register_in(
			access: &mut Access,
			f: &Federation,
			entry: Entry,
			key: Option<Uuid>,
			script_gate: Option<&mut ScriptGate>,
		) -> Result<crate::apps::registry::serializers::contracts::RegistryCreateResult> {
			let mut scope = TenantRegistration {
				access,
				store: &f.store,
				carry_results: Vec::new(),
			};
			let entry = aidash_application::registry::register(
				&mut scope,
				&f.registry.validation(),
				entry,
				key,
				true,
				f.config.deployment.as_str(),
			)
			.await?;
			let carry_results = scope.carry_results;
			if let Some(gate) = script_gate {
				let version = EntityRef {
					id: entry.id.clone(),
					version: entry.version.clone(),
				};
				record_script_version(access, &version, gate).await?;
			}
			Ok(
				crate::apps::registry::serializers::contracts::RegistryCreateResult::new(
					entry,
					carry_results,
				),
			)
		}
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let key = headers
			.get("idempotency-key")
			.map(|value| {
				value
					.to_str()
					.ok()
					.and_then(|value| Uuid::parse_str(value).ok())
					.ok_or_else(|| Error::Invalid("Idempotency-Key must be a UUID".into()))
			})
			.transpose()?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				if entry.kind == "model"
					&& let Some(plan_service) = &f.store.plan_connections
					&& let Ok(model) = serde_json::from_value::<aidash_domain::model::ModelConfig>(
						entry.config.clone(),
					)
					&& model.uses_plan_connection()
				{
					f.registry.validation().validate_in(&entry, true)?;
					authorize_create(outside, &f.store, &identity, &entry).await?;
					let owner = aidash_application::plan_connections::Owner {
						tenant: identity.tenant.clone(),
						subject: identity.subject.clone(),
					};
					match plan_service.models(&owner).await {
						Ok(models) => {
							if let Some(reported) =
								models.iter().find(|listed| listed.slug == model.model_id)
								&& let Some(max_context_window) = reported.max_context_window
								&& model.context_window > max_context_window
							{
								return Err(Error::Invalid(format!(
									"model {} context_window ({}) exceeds the provider's reported maximum of {max_context_window}",
									model.model_id, model.context_window
								)));
							}
						}
						Err(error) => {
							tracing::debug!(
								%error,
								model_id = %model.model_id,
								"ChatGPT plan catalog unavailable during model registration; preserving manual context_window fallback"
							);
						}
					}
				}
				// Fetching and testing take minutes and reach other services, so
				// only a person who may register the version starts them.
				let mut script_gate = if entry.kind == "tool"
					&& let Ok(Some(config)) =
						aidash_domain::tool::script::ScriptToolConfig::from_tool(&entry.config)
				{
					f.registry.validation().validate_in(&entry, true)?;
					authorize_create(outside, &f.store, &identity, &entry).await?;
					let version = EntityRef {
						id: entry.id.clone(),
						version: entry.version.clone(),
					};
					Some(
						test_script_version(outside, &f.store, &identity.tenant, &version, &config)
							.await?,
					)
				} else {
					None
				};
				let mut entry = Some(entry);
				let registered = Access::scoped(outside, &f.store, &identity, async |access| {
					let has_source = crate::apps::identity::repositories::catalog_carry::has_source(
						&mut access.tx,
						&identity.tenant,
						entry.as_ref().expect("entry present"),
					)
					.await?;
					if has_source {
						return Ok(None);
					}
					register_in(
						access,
						&f,
						entry.take().expect("entry present"),
						key,
						script_gate.as_mut(),
					)
					.await
					.map(Some)
				})
				.await?;
				match registered {
					Some(result) => Ok(result),
					None => {
						// Carry rechecks the source while holding the exclusive lease.
						Access::scoped_change(
							outside,
							&f.store,
							&identity,
							&["registry.create"],
							async |access| {
								register_in(
									access,
									&f,
									entry.take().expect("entry present"),
									key,
									script_gate.as_mut(),
								)
								.await
							},
						)
						.await
					}
				}
			},
		))
		.await
	}

	pub(crate) async fn import_playbook(
		&self,
		actor: Actor,
		file: crate::apps::registry::serializers::contracts::PlaybookFile,
	) -> Result<crate::apps::registry::serializers::contracts::RegistryCreateResult> {
		use aidash_application::registry::system::agents;
		use aidash_domain::{
			playbook::{Playbook, SeatKind},
			topology::{Rule, Violation},
		};
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let f = &self.runtime;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					let playbook = Playbook::decode(&file.config.to_string())
						.map_err(Error::InvalidDocument)?;
					let violations = playbook.violations();
					if !violations.is_empty() {
						return Err(Error::InvalidDocument(violations));
					}
					let approved = catalog::list_in(access, &Search::default()).await?;
					let mut missing = Vec::new();
					for task in &playbook.tasks {
						for seat in task.seats() {
							let kind = match seat.kind {
								SeatKind::Agent => "agent",
								SeatKind::ExternalAgent => "external_agent",
								_ => continue,
							};
							let Some(reference) = seat.r#ref.as_deref() else {
								continue;
							};
							let (id, version) =
								aidash_domain::marketplace::definitions::reference_parts(reference);
							let builtin = seat.kind == SeatKind::Agent
								&& agents::IDS.contains(&id)
								&& version.is_none_or(|version| version == agents::VERSION);
							if !builtin
								&& !approved.iter().any(|entry| {
									entry.kind == kind
										&& entry.id == id && match version {
										Some(version) => entry.version == version,
										// `latest` never selects a pre-release (ADR 0199).
										None => !aidash_domain::registry::newest_stable([entry
											.version
											.as_str()])
										.is_empty(),
									}
								}) {
								missing.push(Violation::new(
									Rule::NamedEntities,
									"agent_missing",
									format!(
										"/tasks/{}/topology/participants/{}/ref",
										task.id, seat.id
									),
									format!(
										"Approve {reference} on this Node before importing the Playbook."
									),
								));
							}
						}
					}
					if !missing.is_empty() {
						return Err(Error::InvalidDocument(missing));
					}
					aidash_domain::nonempty(&file.id, "Playbook id")?;
					let entry = serde_json::from_value(serde_json::json!({
						"id":file.id, "version":file.version, "kind":aidash_domain::playbook::KIND,
						"name":file.name, "description":file.description, "config":file.config,
					}))?;
					let mut scope = TenantRegistration {
						access,
						store: &f.store,
						carry_results: Vec::new(),
					};
					let saved = aidash_application::registry::register(
						&mut scope,
						&f.registry.validation(),
						entry,
						None,
						true,
						f.config.deployment.as_str(),
					)
					.await?;
					Ok(
						crate::apps::registry::serializers::contracts::RegistryCreateResult::new(
							saved,
							scope.carry_results,
						),
					)
				})
				.await
			},
		))
		.await
	}

	/// What the MCP server at `request.endpoint` says about one tool, read for
	/// the registration form. It needs `registry.create`, because its only use
	/// is to register that tool, and stores nothing: the hint never makes an
	/// operation read-only (ADR 0078). The server is reached like a Keyless
	/// endpoint (ADR 0036), so the Tenant cannot aim it at a private address
	/// the Deployment does not permit.
	pub(crate) async fn mcp_tool_hint(
		&self,
		actor: Actor,
		request: McpToolHintRequest,
	) -> Result<McpToolHint> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					let resource = access.resource(
						"registry",
						format!(
							"tool/{}",
							aidash_domain::identity::tenant_administration::COLLECTION
						),
						serde_json::json!({"kind": "tool"}),
					);
					access.require(&resource, "registry.create").await
				})
				.await
			},
		))
		.await?;
		let read_only_hint = aidash_integrations::tools::mcp_read_only_hint(
			&f.store.provider_clients,
			&f.store.keyless,
			&request.endpoint,
			&request.tool_name,
		)
		.await
		.map_err(|error| match error {
			// The reason can name hosts and ports the caller should not probe, and
			// an address the Deployment does not permit reads like an unreachable one.
			error @ (aidash_application::Error::Upstream(_)
			| aidash_application::Error::Internal(_)
			| aidash_application::Error::Unavailable(_)
			| aidash_application::Error::ForbiddenBecause(_)) => {
				tracing::debug!(%error, "MCP tool hint unavailable");
				Error::Invalid("the MCP server could not be read".into())
			}
			other => other.into(),
		})?;
		Ok(McpToolHint { read_only_hint })
	}

	/// Fetching a public Skill snapshot needs `registry.create`, because its only
	/// use is to register it; the fixed GitHub host bounds what it reaches.
	pub(crate) async fn skill_import(
		&self,
		actor: Actor,
		request: crate::skill_import::ImportRequest,
	) -> Result<crate::skill_import::ImportResult> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					let resource = access.resource(
						"registry",
						format!(
							"skill/{}",
							aidash_domain::identity::tenant_administration::COLLECTION
						),
						serde_json::json!({"kind": "skill"}),
					);
					access.require(&resource, "registry.create").await
				})
				.await
			},
		))
		.await?;
		crate::skill_import::import(request).await
	}

	/// See [`crate::apps::registry::services::agent_plugin_import::import`].
	pub(crate) async fn agent_plugin_import(
		&self,
		actor: Actor,
		request: PluginImportRequest,
	) -> Result<AgentPluginImportResult> {
		let Actor::Subject(ref identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let source = crate::bootstrap::agent_plugin_import(&self.runtime.config, &identity.tenant)?;
		agent_plugin_import::import(&self.runtime, &source, actor, request).await
	}

	/// See [`crate::apps::registry::services::agent_plugin_import::list_tools`].
	pub(crate) async fn agent_plugin_tools(
		&self,
		actor: Actor,
		request: PluginToolsRequest,
	) -> Result<AttachListing> {
		agent_plugin_import::list_tools(&self.runtime, actor, request).await
	}

	/// Readiness facts for the Tenant Secrets this Agent version's bound tools,
	/// External services and Agent Plugin servers name (decision 5 of #310). A bound tool or
	/// External service that names no Tenant Secret needs none and has no fact.
	/// A fact never carries a value, a Fingerprint or the last four characters.
	pub(crate) async fn secret_readiness(
		&self,
		actor: Actor,
		(id, version): (String, String),
	) -> Result<Vec<Fact>> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					// Readiness is a management view of an Agent version, so it needs
					// `registry.read` but not a Catalog Approval, which admits Runs. The
					// collection decision runs before lookup, so a missing Agent is 404
					// only for a caller that may read the Registry at all.
					let collection = access.resource(
						"registry",
						format!(
							"agent/{}",
							aidash_domain::identity::tenant_administration::COLLECTION
						),
						serde_json::json!({"kind": "agent"}),
					);
					if !access.decide(&collection, "registry.read").await? {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
					let agent = SqlScope(&mut access.tx).definition(&id, &version).await?;
					if agent.kind != "agent" {
						return Err(Error::NotFound("Agent".into()));
					}
					let resource = catalog::resource(access, &agent);
					if !access.decide(&resource, "registry.read").await? {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
					let node = access.node_id.clone();
					let snapshot = crate::apps::registry::repositories::bindings::snapshot(
						&mut access.tx,
						&node,
						&agent,
						false,
						f.store.provider_credentials.is_some(),
					)
					.await?;
					let mut targets = Vec::new();
					for resolved in snapshot.definitions {
						let kind = match resolved.definition.kind.as_str() {
							"tool" => Kind::Tool,
							_ => continue,
						};
						let resource = catalog::resource(access, &resolved.definition);
						if !access.decide(&resource, "registry.read").await? {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						}
						// A bound tool that names no shared Tenant Secret
						// (none, or a personal-only one) has no readiness fact.
						let Some((tenant_secret_name, endpoint)) =
							aidash_domain::tenant_secrets::definition_shared_target(
								&resolved.definition,
							)
						else {
							continue;
						};
						targets.push(Target {
							item: format!(
								"{}@{}",
								resolved.definition.id, resolved.definition.version
							),
							kind,
							tenant_secret_name: Some(tenant_secret_name),
							endpoint: Some(endpoint),
						});
					}
					// The remote servers of the Agent's own Agent Plugins whose secret may be the shared
					// Tenant Secret; a personal-only one is checked against each person's row at dispatch.
					if let Ok(bindings) = serde_json::from_value::<
						aidash_domain::registry::bindings::AgentBindings,
					>(agent.config.clone())
					{
						for plugin in &bindings.agent_plugins {
							let Some(servers) = bindings.agent_plugin_settings.get(&plugin.name)
							else {
								continue;
							};
							for (server, settings) in servers {
								let (
									Some(secret),
									Some(aidash_domain::agent_plugin::McpServer::Remote(remote)),
								) = (&settings.secret, plugin.servers.get(server))
								else {
									continue;
								};
								if secret.owner != aidash_domain::tool::SecretOwner::Any {
									continue;
								}
								targets.push(Target {
									item: format!("{}/{server}", plugin.name.as_str()),
									kind: Kind::AgentPluginServer,
									tenant_secret_name: Some(secret.name.clone()),
									endpoint: Some(remote.url.as_str().to_owned()),
								});
							}
						}
					}
					targets.sort_by(|left, right| left.item.cmp(&right.item));
					let can_manage = tenant_secret_readiness::can_manage(access).await?;
					tenant_secret_readiness::facts(&f.store, access, can_manage, targets).await
				})
				.await
			},
		))
		.await
	}
}

use reinhardt::Response;
