//! Node Registrations: which Nodes of other Tenants a Tenant's Node accepts
//! (#241). Tenant Administrators decide with `node_registration.update`, and a
//! Deployment Administrator may too. Registering a Node of another Deployment
//! pins the key that Deployment publishes.
use crate::apps::identity::models::{
	AdministrationActor, AdministrationEvent, TenantAdministrator,
};
use crate::apps::identity::oidc::BrowserOrigin;
use crate::apps::identity::repositories::node_registrations as records;
use crate::apps::identity::serializers::node_registrations::{
	RegistrationInput, RegistrationRecord, RegistrationRevision, ToolListsInput,
};
use crate::apps::identity::serializers::peer::{HistoryPage, MappingPage};
use crate::apps::identity::services::tenant_administration::TenantAdministrations;
use crate::authorization::identity::Actor;
use crate::database::visibility::VisibilityEpoch;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::identity::tenant_administration as rules;
use aidash_domain::nodes::{
	NodeAddress, NodeName,
	registration::{Counterpart, NodeRegistration, Requested},
};
use aidash_domain::policy::{Decision, Evaluation};
use aidash_integrations::federation::directory::HttpDirectory;
use serde_json::json;

mod tool_asks;

#[derive(Clone)]
pub struct NodeRegistrations {
	runtime: Federation,
}

#[reinhardt::injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> NodeRegistrations {
	NodeRegistrations { runtime }
}

/// The resource a Node Registration is decided as: the registered Node's address.
fn attributes(node: &str, source: &NodeAddress) -> serde_json::Value {
	json!({"node": node, "source_node": source.to_string(), "source_deployment": source.deployment.as_str()})
}

/// Holds the registration of `source` at `node` for a write, and decides
/// `action` on it. The audit cursor ranks after every row (ADR 0256): appending
/// the decision before the registration is held would wait for an admission that
/// holds the registration and waits for the cursor. The caller appends the
/// returned decision after its last write.
async fn hold_and_decide(
	tx: &mut reinhardt::db::orm::AtomicTransaction,
	administrator: &TenantAdministrator,
	action: &str,
	node: &NodeName,
	source: &NodeAddress,
) -> Result<(Evaluation, Decision)> {
	let snapshot = administrator.lock_policy(tx, false).await?;
	records::hold(tx, administrator.tenant(), node.as_str(), source).await?;
	let snapshot = administrator.hold(tx, snapshot).await?;
	administrator.authorize(
		&snapshot,
		action,
		&source.to_string(),
		attributes(node.as_str(), source),
	)
}

impl NodeRegistrations {
	fn administrations(&self) -> TenantAdministrations {
		TenantAdministrations {
			runtime: self.runtime.clone(),
		}
	}

	pub(crate) async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		page: MappingPage,
	) -> Result<Vec<RegistrationRecord>> {
		crate::http::validate(&page)?;
		let node = NodeName::parse(&node)?;
		let f = self.runtime.clone();
		let rows = self
			.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					f.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							let snapshot = administrator.lock(tx, false).await?;
							administrator
								.require(
									tx,
									&snapshot,
									rules::NODE_REGISTRATION_READ,
									node.as_str(),
									json!({"node": node.as_str()}),
								)
								.await?;
							require_node(tx, &tenant, &node).await?;
							records::list(
								tx,
								&tenant,
								node.as_str(),
								page.offset as u64,
								page.limit as u64,
							)
							.await
						})
						.await
				},
			)
			.await?;
		Ok(rows.into_iter().map(Into::into).collect())
	}

	pub(crate) async fn history(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		page: HistoryPage,
	) -> Result<Vec<RegistrationRevision>> {
		crate::http::validate(&page)?;
		let node = NodeName::parse(&node)?;
		let f = self.runtime.clone();
		let rows = self
			.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					f.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							let snapshot = administrator.lock(tx, false).await?;
							administrator
								.require(
									tx,
									&snapshot,
									rules::NODE_REGISTRATION_READ,
									node.as_str(),
									json!({"node": node.as_str()}),
								)
								.await?;
							require_node(tx, &tenant, &node).await?;
							records::history(
								tx,
								&tenant,
								node.as_str(),
								page.after,
								page.limit as u64,
							)
							.await
						})
						.await
				},
			)
			.await?;
		Ok(rows
			.into_iter()
			.map(|(sequence, registration)| RegistrationRevision {
				sequence,
				registration: registration.into(),
			})
			.collect())
	}

	/// Registers, or replaces, one Node at `node`. The other Deployment is asked
	/// for its identity outside any transaction, after the caller's authority
	/// is known and before it is checked again with the write.
	pub(crate) async fn set(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		input: RegistrationInput,
	) -> Result<RegistrationRecord> {
		let node = NodeName::parse(&node)?;
		let requested = input.requested(&self.runtime.config.deployment, &node)?;
		let f = self.runtime.clone();
		let stored = self
			.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					f.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							let snapshot = administrator.lock(tx, false).await?;
							administrator
								.require(
									tx,
									&snapshot,
									rules::NODE_REGISTRATION_UPDATE,
									&input.source_node.to_string(),
									attributes(node.as_str(), &input.source_node),
								)
								.await?;
							require_node(tx, &tenant, &node).await
						})
						.await?;
					let (counterpart, preserve_keys) = self
						.counterpart(outside, &tenant, &node, &input, &requested)
						.await?;
					// The decision below is audited as an authority write, which exempts
					// this transaction from the table's atomic write guard. A Visibility
					// Epoch checks the write against the gate and returns 503 if an Atomic
					// Transaction is pending. Begin it after fetching the counterpart.
					let _visibility =
						VisibilityEpoch::begin_for(outside, &f.store, "registration").await?;
					f.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							let audit = hold_and_decide(
								tx,
								administrator,
								rules::NODE_REGISTRATION_UPDATE,
								&node,
								&input.source_node,
							)
							.await?;
							let stored = write(
								tx,
								&records::Write {
									tenant: &tenant,
									node: node.as_str(),
									source_node: &input.source_node,
									counterpart: &counterpart,
									dashboard_origin: input.dashboard_origin.as_deref(),
									atomic_transactions: input.atomic_transactions,
									enabled: input.enabled,
									actor: &format!("oidc:{}", administrator.identity_id),
									preserve_keys,
								},
								input.expected_revision,
								&AdministrationActor::TenantAdministrator(administrator.clone()),
							)
							.await?;
							administrator.append(tx, vec![audit]).await?;
							Ok(stored)
						})
						.await
				},
			)
			.await?;
		Ok(stored.into())
	}

	/// Replaces the Federation Tool Request, Allowance and Block of the registration at
	/// `node` of `source_node` (ADR 0139). Decided by `node.federation_tools.manage`;
	/// a stale revision, or a missing registration, answers 409 as `set` does.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub(crate) async fn set_tool_lists(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		source_node: String,
		input: ToolListsInput,
	) -> Result<RegistrationRecord> {
		let node = NodeName::parse(&node)?;
		// The address holds `/` and `:`, so a client sends it percent-encoded.
		let source_node = percent_encoding::percent_decode_str(&source_node)
			.decode_utf8()
			.map_err(|_| {
				Error::Invalid("a Node address is aidash://<deployment>/<node name>".into())
			})?;
		let source_node = NodeAddress::parse(&source_node)?;
		input.checked()?;
		let f = self.runtime.clone();
		let stored = self
			.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					// Check this list change against pending Atomic Transactions.
					let _visibility =
						VisibilityEpoch::begin_for(outside, &f.store, "registration").await?;
					f.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							let audit = hold_and_decide(
								tx,
								administrator,
								rules::NODE_FEDERATION_TOOLS_MANAGE,
								&node,
								&source_node,
							)
							.await?;
							require_node(tx, &tenant, &node).await?;
							let stored = records::update_tool_lists(
								tx,
								&tenant,
								node.as_str(),
								&source_node,
								(&input.request, &input.allowance, &input.block),
								&format!("oidc:{}", administrator.identity_id),
								input.revision,
							)
							.await?
							.ok_or_else(|| {
								Error::Conflict("node registration revision changed".into())
							})?;
							records::append_history(tx, &stored).await?;
							AdministrationActor::TenantAdministrator(administrator.clone())
								.record(
									tx,
									AdministrationEvent {
										action: rules::NODE_FEDERATION_TOOLS_MANAGE,
										identity: None,
										registration: None,
										mapping: None,
										tenant: Some(&tenant),
										subject: None,
										invitation: None,
									},
								)
								.await?;
							administrator.append(tx, vec![audit]).await?;
							Ok(stored)
						})
						.await
				},
			)
			.await?;
		Ok(stored.into())
	}

	/// The tools the registered Node `source_node` offers `node` to request (ADR 0139), asked
	/// of its `scoped/tools/discover` as the requesting person. Only a holder of
	/// `node.federation_tools.manage` sees the answer, since it is what a Request is chosen from.
	pub(crate) async fn remote_tools(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		source_node: String,
	) -> Result<aidash_domain::federation::tool_lists::ToolDiscovery> {
		let node = NodeName::parse(&node)?;
		let source_node = percent_encoding::percent_decode_str(&source_node)
			.decode_utf8()
			.map_err(|_| {
				Error::Invalid("a Node address is aidash://<deployment>/<node name>".into())
			})?;
		let source_node = NodeAddress::parse(&source_node)?;
		let f = self.runtime.clone();
		let subject = self
			.administrations()
			.run(
				outside,
				actor,
				origin,
				&tenant,
				async |outside, administrator| {
					f.store
						.pool
						.atomic_with(outside, &administrator.scope()?, async |tx| {
							let snapshot = administrator.lock(tx, false).await?;
							administrator
								.require(
									tx,
									&snapshot,
									rules::NODE_FEDERATION_TOOLS_MANAGE,
									&source_node.to_string(),
									attributes(node.as_str(), &source_node),
								)
								.await?;
							require_node(tx, &tenant, &node).await?;
							Ok(())
						})
						.await?;
					Ok(administrator.identity.subject.clone())
				},
			)
			.await?;
		let sender = aidash_domain::federation::route::Sender {
			tenant: aidash_domain::tenancy::TenantName::new(tenant)?,
			node: Some(node),
			subject: Some(subject),
		};
		self.runtime
			.request(
				&sender,
				&source_node.to_string(),
				reqwest::Method::POST,
				"/scoped/tools/discover",
				Some(&json!({})),
			)
			.await
	}

	/// What the registration pins: nothing for a Node of this Deployment, the
	/// key the other Deployment publishes otherwise, or what the registration
	/// already pins when the request only disables it.
	async fn counterpart(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		node: &NodeName,
		input: &RegistrationInput,
		requested: &Requested,
	) -> Result<(Counterpart, bool)> {
		let f = &self.runtime;
		match requested {
			Requested::Keep => f
				.store
				.pool
				.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
					require_node(tx, tenant, node).await?;
					records::get(tx, tenant, node.as_str(), &input.source_node).await
				})
				.await?
				.map(|current| (current.counterpart, true))
				.ok_or_else(|| Error::NotFound("node registration not found".into())),
			Requested::SameDeployment => {
				let holder = f
					.store
					.pool
					.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
						require_node(tx, tenant, node).await?;
						records::name_tenant(tx, input.source_node.node.as_str()).await
					})
					.await?;
				match holder.as_deref() {
					None => Err(Error::Unprocessable(
						"no Node of this Deployment has that name".into(),
					)),
					Some(holder) if holder == tenant => Err(Error::Unprocessable(
						"that Node belongs to this Tenant; its policy decides within the Tenant"
							.into(),
					)),
					Some(_) => Ok((Counterpart::SameDeployment, false)),
				}
			}
			Requested::OtherDeployment { endpoint, key_id } => {
				// Changing what the registration allows leaves its pin alone, and
				// must not depend on the other Deployment answering.
				let current = f
					.store
					.pool
					.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
						require_node(tx, tenant, node).await?;
						records::get(tx, tenant, node.as_str(), &input.source_node).await
					})
					.await?;
				if let Some(Counterpart::OtherDeployment {
					endpoint: pinned,
					key,
				}) = current.map(|current| current.counterpart)
				{
					if key.key_id != *key_id {
						return Err(Error::Conflict(
							"use independent key confirmation to replace an existing pin".into(),
						));
					}
					if pinned == *endpoint {
						// This is an authorization-only edit. The repeated pin is
						// not a crypto precondition; preserve any manual or normal
						// key change that wins before the authorization UPDATE.
						return Ok((
							Counterpart::OtherDeployment {
								endpoint: pinned,
								key,
							},
							true,
						));
					}
				}
				let key = aidash_application::federation::registrations::pin(
					&HttpDirectory::new(f.store.keyless.clone())?,
					&input.source_node.deployment,
					endpoint,
					key_id,
				)
				.await?;
				Ok((
					Counterpart::OtherDeployment {
						endpoint: endpoint.clone(),
						key,
					},
					false,
				))
			}
		}
	}
}

async fn require_node(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	node: &NodeName,
) -> Result<()> {
	super::remote::deployment_administrator::tenant(tx, tenant).await?;
	crate::apps::identity::repositories::nodes::get(tx, tenant, node.as_str())
		.await
		.map(|_| ())
}

/// Writes the registration and its revision, and records the change.
async fn write(
	tx: &mut reinhardt::db::orm::AtomicTransaction,
	row: &records::Write<'_>,
	expected_revision: i64,
	by: &AdministrationActor,
) -> Result<NodeRegistration> {
	// A disabling write keeps the dashboard origin the receiving Node already
	// pinned; otherwise the request names it.
	let current = if row.enabled {
		None
	} else {
		records::get(tx, row.tenant, row.node, row.source_node).await?
	};
	let row = &records::Write {
		dashboard_origin: current
			.as_ref()
			.and_then(|current| current.dashboard_origin.as_deref())
			.or(row.dashboard_origin),
		..*row
	};
	let stored = if expected_revision == 0 {
		records::insert(tx, row).await?
	} else {
		records::update(tx, row, expected_revision).await?
	}
	.ok_or_else(|| Error::Conflict("node registration revision changed".into()))?;
	records::append_history(tx, &stored).await?;
	by.record(
		tx,
		AdministrationEvent {
			action: rules::NODE_REGISTRATION_UPDATE,
			identity: None,
			registration: None,
			mapping: None,
			tenant: Some(row.tenant),
			subject: None,
			invitation: None,
		},
	)
	.await?;
	Ok(stored)
}
