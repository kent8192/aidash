//! DI use cases and bounded disclosure under authorization leases.
use super::super::serializers::management::*;
use super::{distribution, installations, storage::*, *};
use crate::apps::{
	identity::services::tenant_secret_readiness, marketplace::repositories::app_packages,
	tenant_apps::listings,
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	dashboard_auth::BrowserOrigin,
	federation::Federation,
};
use aidash_application::tenant_secrets::readiness::{Fact, Kind, Target};
use bytes::Bytes;
use http::header;
use reinhardt::{Response, injectable};
use serde::Serialize;

#[derive(Clone)]
pub struct MarketplaceManagement {
	runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> MarketplaceManagement {
	tracing::trace!("resolving Marketplace management");
	MarketplaceManagement { runtime }
}

fn subject(actor: &Actor) -> Result<&crate::authorization::identity::SubjectIdentity> {
	match actor {
		Actor::Subject(identity) => Ok(identity),
		Actor::DeploymentAdministrator => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		)),
	}
}

/// A Tenant route acts only for a subject of the Tenant it names.
fn approving_subject(
	actor: &Actor,
	tenant: &str,
) -> Result<crate::authorization::identity::SubjectIdentity> {
	match actor {
		Actor::Subject(identity) if identity.tenant == tenant => Ok(identity.clone()),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		)),
	}
}

/// `catalog.approve` on the exact version an activation approves, decided only
/// for a revision installed in the subject's own Tenant.
async fn require_approval(
	access: &mut Access,
	revision: &aidash_domain::marketplace::Revision,
) -> Result<()> {
	if revision.tenant != access.identity.tenant {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let entry = &revision.entry;
	let resource = access.resource(
		"registry",
		format!("{}/{}@{}", entry.kind, entry.id, entry.version),
		aidash_application::authorization::catalog::attributes(entry),
	);
	access.require(&resource, "catalog.approve").await
}

fn principal(actor: &Actor) -> aidash_domain::identity::Principal {
	match actor {
		Actor::DeploymentAdministrator => {
			aidash_domain::identity::Principal::DeploymentAdministrator
		}
		Actor::Subject(identity) => aidash_domain::identity::Principal::Subject {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
		},
	}
}
fn deployment_administrator(actor: &Actor) -> Result<()> {
	aidash_application::marketplace::operations::require_deployment_administrator(&principal(actor))
		.map_err(Into::into)
}

/// Serialize and enqueue at most two MiB while every disclosure lease remains
/// held. Queue insertion is the bounded handoff point, ordered before revokers.
/// The response consumer cannot see that queue unless the transaction commits;
/// no database lease is tied to the client's unbounded network drain.
async fn finish_handoff<T: Serialize>(
	store: &crate::store::Store,
	access: &mut Access,
	result: Result<T>,
) -> Result<(
	Result<Response>,
	Option<(aidash_application::tenancy::TenancyScope, serde_json::Value)>,
)> {
	let result = async {
		let value = result?;
		let response = bounded_json(&value)?;
		if let Some(mut audit) = access.marketplace_audit.clone() {
			audit["outcome"] = serde_json::json!("allowed");
			store
				.event(&mut access.tx, None, "marketplace.audit", audit)
				.await?;
		}
		super::storage::credential_current(access).await?;
		Ok(response)
	}
	.await;
	let denial = result.as_ref().err().and_then(|error| {
		access.marketplace_audit.clone().map(|mut audit| {
			audit["outcome"] = serde_json::json!(match error {
				Error::ForbiddenBecause(_) => "denied",
				Error::Unauthorized => "unauthorized",
				Error::Conflict(_) => "conflict",
				_ => "failed",
			});
			audit
		})
	});
	let tenancy = access.tenancy()?;
	Ok((result, denial.map(|audit| (tenancy, audit))))
}

/// Commits a refusal's evidence on its own audit transaction. The refused work
/// may have ended without a confirmed rollback, which leaves the caller's token
/// unusable, so the audit does not borrow it (ADR 0234).
async fn record_denial(
	store: &crate::store::Store,
	denial: Option<(aidash_application::tenancy::TenancyScope, serde_json::Value)>,
) -> Result<()> {
	let Some((tenancy, audit)) = denial else {
		return Ok(());
	};
	let mut tx = store.pool.begin_audit(&tenancy).await?;
	if let Err(error) = store.event(&mut tx, None, "marketplace.audit", audit).await {
		return Err(tx.abandon(error).await);
	}
	tx.commit().await
}

pub(crate) async fn with_handoff_meta<T: Serialize, M>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	write: bool,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<(T, Option<M>)>,
) -> Result<(Response, Option<M>)> {
	let mut denial = None;
	let mut meta = None;
	let result = with_access(outside, store, identity, write, async |access| {
		let (result, next_meta) = match work(access).await {
			Ok((value, next_meta)) => (Ok(value), next_meta),
			Err(error) => (Err(error), None),
		};
		let (response, recorded) = finish_handoff(store, access, result).await?;
		denial = recorded;
		meta = next_meta;
		response
	})
	.await;
	record_denial(store, denial).await?;
	result.map(|response| (response, meta))
}

pub(crate) async fn with_handoff<T: Serialize>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	write: bool,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<Response> {
	let (response, _) = with_handoff_meta(outside, store, identity, write, async |access| {
		Ok((work(access).await?, None::<()>))
	})
	.await?;
	Ok(response)
}

pub(crate) async fn with_install_handoff<T: Serialize>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<Response> {
	let mut denial = None;
	let result = with_install_access(outside, store, identity, async |access| {
		let value = work(access).await;
		let (response, recorded) = finish_handoff(store, access, value).await?;
		denial = recorded;
		response
	})
	.await;
	record_denial(store, denial).await?;
	result
}

pub(crate) async fn with_locked_handoff_boxed<T: Serialize + Send + 'static>(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	lists: bool,
	work: impl for<'a> FnOnce(&'a mut Access) -> futures_util::future::BoxFuture<'a, Result<T>>
	+ Send
	+ 'static,
) -> Result<Response> {
	let work_store = store.clone();
	let denial = std::sync::Arc::new(std::sync::Mutex::new(None));
	let denial_in_work = denial.clone();
	let result = Access::scoped_boxed_with(
		&mut *outside,
		store,
		identity,
		move |access| {
			Box::pin(async move {
				if lists {
					access.lists = true;
				}
				super::storage::lock(&mut access.tx, false).await
			})
		},
		move |access| {
			Box::pin(async move {
				let value = work(access).await;
				let (response, recorded) = finish_handoff(&work_store, access, value).await?;
				*denial_in_work.lock().expect("denial lock") = recorded;
				response
			})
		},
	)
	.await;
	let recorded = denial.lock().expect("denial lock").take();
	record_denial(store, recorded).await?;
	result
}

fn bounded_json<T: Serialize>(value: &T) -> Result<Response> {
	let bytes = serde_json::to_vec(value)?;
	if bytes.len() > 2_097_152 {
		return Err(Error::Invalid(
			"response exceeds two MiB; narrow the query".into(),
		));
	}
	let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
	sender
		.try_send(Ok::<Bytes, Box<dyn std::error::Error + Send + Sync>>(
			Bytes::from(bytes),
		))
		.map_err(|_| Error::Internal("a new response channel refused its body".into()))?;
	drop(sender);
	let mut response =
		Response::ok().with_stream(Box::pin(futures_util::stream::once(async move {
			receiver.recv().await.expect("one bounded response")
		})));
	response.headers.insert(
		header::CONTENT_TYPE,
		header::HeaderValue::from_static("application/json"),
	);
	response.headers.insert(
		header::CACHE_CONTROL,
		header::HeaderValue::from_static("no-store"),
	);
	Ok(response)
}

fn next_page(response: &mut Response, offset: Option<usize>) {
	if let Some(offset) = offset {
		response
			.headers
			.insert("x-aidash-next-offset", offset.into());
	}
}

impl MarketplaceManagement {
	pub(crate) async fn browse(&self, actor: Actor, input: Browse) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, false, async |access| {
					aidash_application::marketplace::management::browse(
						&mut crate::bootstrap::marketplace_distribution_scope(access),
						&aidash_application::marketplace::management::BrowseQuery {
							q: input.q,
							kind: None,
							offset: input.offset,
							limit: input.limit,
						},
						f.store.deployment.as_str(),
					)
					.await
					.map_err(Into::into)
				})
				.await
			},
		))
		.await
	}

	pub(crate) async fn detail(&self, actor: Actor, key: String) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, false, async |access| {
					distribution::detail(access, &key, f.store.deployment.as_str()).await
				})
				.await
			},
		))
		.await
	}

	pub(crate) async fn publish(&self, actor: Actor, input: Publish) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, true, async |access| {
					distribution::publish(&f.store, access, &input).await
				})
				.await
			},
		))
		.await
	}

	pub(crate) async fn sources(&self, actor: Actor, input: SourceQuery) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		let (mut response, next) = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				with_handoff_meta(outside, &f.store, identity, false, async |access| {
					let page = aidash_application::marketplace::management::sources(
						&mut crate::bootstrap::marketplace_distribution_scope(access),
						&aidash_application::marketplace::management::SourceQuery {
							offset: input.offset,
							limit: input.limit,
						},
						f.store.deployment.as_str(),
					)
					.await?;
					Ok((page.entries, page.next_offset))
				})
				.await
			}),
		)
		.await?;
		next_page(&mut response, next);
		Ok(response)
	}

	pub(crate) async fn install(
		&self,
		actor: Actor,
		key: String,
		input: Install,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_install_handoff(outside, &f.store, identity, async |access| {
					installations::install(&f.store, access, &key, &input).await
				})
				.await
			},
		))
		.await
	}

	pub(crate) async fn share(
		&self,
		actor: Actor,
		key: String,
		input: AudienceInput,
	) -> Result<Response> {
		self.change_audience(actor, &key, None, input).await
	}

	pub(crate) async fn consent(
		&self,
		actor: Actor,
		(key, tenant): (String, String),
		input: AudienceInput,
	) -> Result<Response> {
		self.change_audience(actor, &key, Some(&tenant), input)
			.await
	}

	/// Save an audience or a consent. The events an audience change owes its
	/// recipients are written after it commits: their Tenants are not the
	/// owner's, so the owner's transaction cannot write them.
	async fn change_audience(
		&self,
		actor: Actor,
		key: &str,
		redistributor: Option<&str>,
		input: AudienceInput,
	) -> Result<Response> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let f = self.runtime.clone();
			let identity = subject(&actor)?;
			let (response, ticket) = async {
				with_handoff_meta(outside, &f.store, identity, true, async |access| {
					let shared =
						distribution::share(&f.store, access, key, redistributor, input).await?;
					distribution::prepare(access, key, shared).await
				})
				.await
			}
			.await?;
			if let Some(ticket) = ticket
				&& let Err(error) = super::deliver(outside, &f.store, &ticket).await
			{
				tracing::info!(%error, "audience committed with a pending Marketplace delivery");
			}
			Ok(response)
		}))
		.await
	}

	pub(crate) async fn read_consent(
		&self,
		actor: Actor,
		(key, tenant): (String, String),
	) -> Result<Response> {
		let f = self.runtime.clone();
		crate::authorization::policy::identifier(&tenant)?;
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, false, async |access| {
					aidash_application::marketplace::management::read_consent(
						&mut crate::bootstrap::marketplace_distribution_scope(access),
						&key,
						&tenant,
					)
					.await
					.map_err(Into::into)
				})
				.await
			},
		))
		.await
	}

	pub(crate) async fn list_installations(&self, actor: Actor) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, false, async |access| {
					aidash_application::marketplace::management::list_installations(
						&mut crate::bootstrap::marketplace_distribution_scope(access),
						f.store.deployment.as_str(),
					)
					.await
					.map_err(Into::into)
				})
				.await
			},
		))
		.await
	}

	pub(crate) async fn installation(
		&self,
		actor: Actor,
		id: String,
		query: RevisionQuery,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, false, async |access| {
					installations::view(access, &id, query.revision, f.store.deployment.as_str())
						.await
				})
				.await
			},
		))
		.await
	}

	pub(crate) async fn configure(
		&self,
		actor: Actor,
		id: String,
		input: Configure,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, true, async |access| {
					installations::configure(&f.store, access, &id, &input).await
				})
				.await
			},
		))
		.await
	}

	/// Activating an installed revision approves it in the subject's Tenant,
	/// under `catalog.approve` (ADR 0029).
	pub(crate) async fn activate(
		&self,
		actor: Actor,
		id: String,
		input: Activate,
	) -> Result<Installation> {
		let f = self.runtime.clone();
		let identity = approving_subject(&actor, &input.tenant)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped_change(
					outside,
					&f.store,
					&identity,
					&["catalog.approve"],
					async |access| {
						let revision =
							crate::apps::marketplace::repositories::installations::revision(
								&mut access.tx,
								&id,
								input.revision,
							)
							.await?;
						require_approval(access, &revision).await?;
						let enabled = input.enabled;
						let installation = aidash_application::marketplace::operations::activate(
							&mut crate::bootstrap::marketplace_tenant_activation_scope(
								&f.store,
								&mut access.tx,
								principal(&actor),
								identity.tenant.clone(),
							),
							&id,
							&aidash_application::marketplace::operations::ActivationCommand {
								tenant: input.tenant,
								revision: input.revision,
								expected_activation_revision: input.expected_activation_revision,
								expected_catalog_revision: input.expected_catalog_revision,
								enabled: input.enabled,
							},
						)
						.await?;
						crate::apps::identity::services::policies::finish_installed_model_approval(
							access,
							&revision.entry,
						)
						.await?;
						if enabled {
							let node = access.catalog_address().await?;
							crate::apps::identity::repositories::catalog_approvals::admit_agents(
								access,
								&node,
								&[revision.entry],
							)
							.await?;
						}
						Ok(installation)
					},
				)
				.await
			},
		))
		.await
	}

	pub(crate) async fn approve_set(
		&self,
		actor: Actor,
		input: aidash_application::marketplace::operations::approval_set::ApprovalSet,
	) -> Result<Vec<Installation>> {
		let f = self.runtime.clone();
		let identity = approving_subject(&actor, &input.tenant)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped_change(
					outside,
					&f.store,
					&identity,
					&["catalog.approve"],
					async |access| {
						// An absent Node keeps the existing default-Node behaviour.
						let node = match &input.node {
							Some(node) => {
								crate::apps::identity::repositories::nodes::get(
									&mut **access.tx,
									&identity.tenant,
									node.as_str(),
								)
								.await?;
								access.set_node(node.clone());
								node.clone()
							}
							None => access.catalog_address().await?.node,
						};
						let mut entries = Vec::with_capacity(input.installations.len());
						for selection in &input.installations {
							let revision =
								crate::apps::marketplace::repositories::installations::revision(
									&mut access.tx,
									&selection.installation,
									selection.revision,
								)
								.await?;
							require_approval(access, &revision).await?;
							entries.push(revision.entry);
						}
						let installations =
							aidash_application::marketplace::operations::approval_set::approve_and_activate(
								&mut crate::bootstrap::marketplace_tenant_activation_scope_at(
									&f.store,
									&mut access.tx,
									principal(&actor),
									identity.tenant.clone(),
									node.clone(),
								),
								&crate::bootstrap::registry_validation_for(&f.store),
								&input,
								f.store.deployment.as_str(),
							)
							.await?;
						for entry in &entries {
							crate::apps::identity::services::policies::finish_installed_model_approval(
								access, entry,
							)
							.await?;
						}
						crate::apps::identity::repositories::catalog_approvals::admit_agents(
							access,
							&f.config.deployment.node(node.clone()),
							&entries,
						)
						.await?;
						crate::apps::identity::services::policies::refresh_requests_on_node(
							access,
							&f.store,
							&f.config.deployment,
							&identity,
							&node,
						)
						.await?;
						Ok(installations)
					},
				)
				.await
			},
		))
		.await
	}

	pub(crate) async fn administration(
		&self,
		actor: Actor,
		browser: Option<BrowserOrigin>,
		query: AdministrationQuery,
	) -> Result<Response> {
		let f = self.runtime.clone();
		deployment_administrator(&actor)?;
		crate::authorization::policy::identifier(&query.tenant)?;
		let origin = browser.as_ref();
		let (mut response, next_offset) = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				with_deployment_administrator(outside, &f.store, origin, async |tx| {
					let page = aidash_application::marketplace::operations::administration(
						&mut crate::bootstrap::marketplace_deployment_administrator_scope(
							&f.store,
							tx,
							principal(&actor),
						),
						&aidash_application::marketplace::operations::AdministrationQuery {
							tenant: query.tenant,
							offset: query.offset,
							limit: query.limit,
						},
					)
					.await?;
					// Serialize into the bounded queue before releasing browser and Deployment Administrator leases.
					Ok((bounded_json(&page.entries)?, page.next_offset))
				})
				.await
			}),
		)
		.await?;
		next_page(&mut response, next_offset);
		Ok(response)
	}

	/// A Deployment Administrator stops one exact package version for every
	/// Tenant. A recalled Playbook (contract section 8) halts the Duties that
	/// start with it and lets running Threads continue. A recalled app is
	/// withdrawn wherever it was taken in (#1658 d35).
	pub(crate) async fn recall(
		&self,
		actor: Actor,
		browser: Option<BrowserOrigin>,
		key: String,
		input: RecallInput,
	) -> Result<Response> {
		let f = self.runtime.clone();
		deployment_administrator(&actor)?;
		let recall = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				let (recall, apps) = with_deployment_administrator(
					outside,
					&f.store,
					browser.as_ref(),
					async |tx| {
						let (by, now) = ("deployment_administrator", chrono::Utc::now());
						if let Some(app) = app_packages::published(&mut *tx, &key).await? {
							return listings::recall(tx, &key, app, &input.reason, by, now).await;
						}
						let mut scope = super::recalls::RecallScope { tx, tenant: None };
						let recall = aidash_application::marketplace::playbooks::recall(
							&mut scope,
							&key,
							&input.reason,
							by,
							now,
						)
						.await?;
						Ok((recall, vec![]))
					},
				)
				.await?;
				listings::stop_recalled(outside, &f, &apps).await;
				Ok::<_, Error>(recall)
			}),
		)
		.await?;
		Ok(Response::ok().with_json(&recall)?)
	}

	pub(crate) async fn publication_access(
		&self,
		actor: Actor,
		input: Publish,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, identity, false, async |access| {
					aidash_application::marketplace::publication::preview(
						&mut crate::bootstrap::marketplace_publication_scope(&f.store, access),
						&crate::bootstrap::registry_validation_for(&self.runtime.store),
						&distribution::command(&input),
						f.store.deployment.as_str(),
					)
					.await
					.map_err(Into::into)
				})
				.await
			},
		))
		.await
	}

	/// Readiness facts for each Secret slot a package's install plan declares
	/// (decision 5 of #310). Before the installer chooses a Tenant Secret, a
	/// slot is ready when any active Tenant Secret records the package host.
	/// The facts never carry a value, a Fingerprint or the last four characters.
	pub(crate) async fn secret_readiness(&self, actor: Actor, key: String) -> Result<Response> {
		let f = self.runtime.clone();
		let identity = subject(&actor)?.clone();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_handoff(outside, &f.store, &identity, false, async |access| {
					let detail =
						distribution::detail(access, &key, f.store.deployment.as_str()).await?;
					let can_manage = tenant_secret_readiness::can_manage(access).await?;
					let target = aidash_domain::tenant_secrets::definition_shared_target(
						&detail.manifest.entity,
					);
					// A personal-only package is satisfied by each person's own secret, so
					// it has no shared Tenant Secret to report on.
					let slots = if aidash_domain::tenant_secrets::definition_personal_only(
						&detail.manifest.entity,
					) {
						Vec::new()
					} else {
						detail.manifest.secrets
					};
					let targets: Vec<Target> = slots
						.into_iter()
						.map(|slot| {
							let endpoint = target
								.as_ref()
								.filter(|(name, _)| name == &slot)
								.map(|(_, endpoint)| endpoint.clone());
							Target {
								item: slot,
								kind: Kind::Slot,
								tenant_secret_name: None,
								endpoint,
							}
						})
						.collect::<Vec<_>>();
					let facts: Vec<Fact> =
						tenant_secret_readiness::facts(&f.store, access, can_manage, targets)
							.await?;
					Ok(facts)
				})
				.await
			},
		))
		.await
	}
}

#[cfg(test)]
mod tests;
