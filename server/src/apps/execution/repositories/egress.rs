//! External service requests from a Scratch Space (#738).
//!
//! Code in an Execution Pod sends `http://services.aidash.internal/<service>/<path>`
//! through its proxy. The Tenant and Scratch Space come from the process's
//! credential, never from the Pod; the Run it names is attribution, not a
//! boundary (ADR 0136). A service is usable when it is on the Scratch Space and
//! a Catalog Approval for the Space's Node, limited to no subjects or Agents,
//! covers one of its versions; the newest such version is used.
pub(crate) mod attachment;
use super::super::capabilities::models::egress::{RequestRecord, RunRevocation};
use crate::apps::identity::models::AuthorizationCatalog;
use crate::apps::identity::repositories::{node_deletions, tenant_deletions};
use crate::apps::workspaces::repositories::scratch;
use crate::database::native::Transaction;
use crate::registry::{EntityRef, Entry};
use crate::{Error, Result, store::Store};
use aidash_application::egress::{
	Admission, Direction, ExternalAdmission, ExternalAgentGatewayAdmission, Meter, RequestTimes,
	ScopeSettings, ServiceRefusal,
};
use aidash_application::tenancy::TenancyScope;
use aidash_application::tenant_secrets::{
	CachedRoute, CallSecret, Resolution, Resolved, RouteCache, SecretCall, SecretIdentity,
	SecretRoute,
};
use aidash_capability::tenant_secret::{Attach, Destination, SecretSubject};
use aidash_domain::egress::{
	ExternalService, SERVICE_APPROVAL_LIMITED, SERVICE_METHOD_FORBIDDEN, SERVICE_NOT_APPROVED,
	SERVICE_NOT_AVAILABLE, ScopeId,
};
use aidash_domain::external_agent::{
	CLAUDE_API_KEY_SECRET, CLAUDE_API_ORIGIN, SecretOwnerScope, TOOL,
};
use aidash_domain::scratch::ScratchState;
use async_trait::async_trait;
use chrono::Utc;
use reinhardt::db::orm::Model;
use std::sync::Arc;
use uuid::Uuid;

/// Limits a call to the API key whose owner was fixed when the job was sent. A key
/// that the person or the Tenant adds later must not take over a running job.
pub(crate) fn key_of(
	owner: SecretOwnerScope,
	subject: &str,
) -> (Option<&str>, aidash_domain::tool::SecretOwner) {
	use aidash_domain::tool::SecretOwner;
	match owner {
		SecretOwnerScope::Personal => (Some(subject), SecretOwner::Personal),
		// Without a person there is only the shared secret to find.
		SecretOwnerScope::Tenant => (None, SecretOwner::Any),
	}
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn mint_gateway_token(
	tx: &mut Transaction,
	operation: Uuid,
	run: Uuid,
	tenant: &str,
	subject: &str,
	key_owner: SecretOwnerScope,
	expires: i64,
) -> Result<String> {
	super::egress_credentials::Owner {
		kind: super::egress_credentials::EXTERNAL,
		tenant,
		space: None,
		run: Some(run),
		id: operation,
		invocation: None,
		subject: Some(subject),
		key_owner: Some(key_owner),
		expires: Some(expires),
	}
	.issue(tx)
	.await
}
pub(crate) fn resolve_gateway_origin(
	egress: Option<&crate::apps::execution::capabilities::serializers::core::EgressSettings>,
	env_endpoint: Option<&str>,
	tenant: &str,
) -> aidash_application::Result<String> {
	let configured = egress
		.and_then(|cfg| cfg.tenant_endpoints.get(tenant).or(cfg.endpoint.as_ref()))
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
		.or_else(|| {
			env_endpoint
				.map(|value| value.trim().to_owned())
				.filter(|value| !value.is_empty())
		})
		.or_else(|| {
			egress.filter(|cfg| cfg.in_process).map(|cfg| {
				if cfg.listen.ip().is_unspecified() {
					format!("http://127.0.0.1:{}", cfg.listen.port())
				} else {
					format!("http://{}", cfg.listen)
				}
			})
		})
		.ok_or_else(|| {
			aidash_application::Error::Invalid("external_agent_gateway_unavailable".into())
		})?;
	let url = reqwest::Url::parse(&configured).map_err(|_| {
		aidash_application::Error::Invalid("external_agent_gateway_unavailable".into())
	})?;
	if !matches!(url.scheme(), "http" | "https")
		|| url.host_str().is_none()
		|| !url.username().is_empty()
		|| url.password().is_some()
	{
		return Err(aidash_application::Error::Invalid(
			"external_agent_gateway_unavailable".into(),
		));
	}
	Ok(url.origin().ascii_serialization())
}

/// Resolves the trimmed cluster-internal Egress Gateway origin (`http://<host>:<port>`).
pub(crate) fn external_agent_gateway_origin(
	store: &Store,
	tenant: &str,
) -> aidash_application::Result<String> {
	let env_endpoint = std::env::var("AIDASH_EGRESS_GATEWAY_ENDPOINT").ok();
	resolve_gateway_origin(
		store.capabilities.0.egress.as_ref(),
		env_endpoint.as_deref(),
		tenant,
	)
}

pub(crate) fn claude_secret_call(operation_id: Uuid, tenant: &str) -> SecretCall {
	SecretCall {
		destination: Destination {
			origin: CLAUDE_API_ORIGIN.to_owned(),
			path_prefix: "/".to_owned(),
		},
		methods: vec![
			"GET".to_owned(),
			"POST".to_owned(),
			"PUT".to_owned(),
			"DELETE".to_owned(),
		],
		attach: Attach::Header {
			name: "x-api-key".to_owned(),
		},
		subject: SecretSubject::Operation {
			operation: operation_id,
			tenant: tenant.to_owned(),
		},
		max_response_bytes: None,
	}
}

async fn require_active_external_agent_operation(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	operation_id: Uuid,
	tenant: &str,
	subject: Option<&str>,
) -> aidash_application::Result<String> {
	use crate::apps::execution::capabilities::models::CoreOperations;
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			if tenant_deletions::is_deleted(&mut **tx, tenant).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			let row = CoreOperations::objects()
				.filter(CoreOperations::field_id().eq(operation_id))
				.filter(CoreOperations::field_tenant().eq(tenant.to_owned()))
				.filter(CoreOperations::field_kind().eq(TOOL.to_owned()))
				.filter(CoreOperations::field_state().eq("running".to_owned()))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			if subject.is_some_and(|expected| row.principal != expected) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			// External Agent credentials identify the operation, not a Scratch Space.
			use reinhardt::query::{
				Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
			};
			let query = Query::select()
				.column(Alias::new("node"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(row.run_id)))
				.to_string(PostgresQueryBuilder);
			let node: String = crate::database::native::query(&query)
				.fetch_optional(&mut **tx)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?
				.try_get("node")?;
			require_writable(tx, tenant, &node).await?;
			if revoked(tx, tenant, row.run_id).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			Ok(node)
		})
		.await
		.map_err(Into::into)
}

/// Admits one request on `/v3/external-agent-gateway/{operation_id}` by verifying
/// its stored token digest, confirming the operation is active (`running`), and minting a
/// fresh Tenant Secret route (or direct value fallback when no broker is configured).
pub(crate) async fn admit_external_agent_gateway(
	store: &Store,
	operation_id: Uuid,
	token: &str,
	method: &str,
	_path: &str,
) -> aidash_application::Result<ExternalAgentGatewayAdmission> {
	admit_agent_call(store, operation_id, token, method, async |_, _| Ok(None)).await
}

async fn admit_agent_call<'a>(
	store: &'a Store,
	operation_id: Uuid,
	token: &str,
	method: &str,
	separate_home: impl AsyncFnOnce(&str, &str) -> Result<Option<&'a Store>>,
) -> aidash_application::Result<ExternalAgentGatewayAdmission> {
	let (credential, key_owner, node) = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async |outside| {
			let credential = super::egress_credentials::lookup(outside, store, token).await?;
			if credential.kind != super::egress_credentials::EXTERNAL
				|| credential.owner_id != operation_id
			{
				return Err(aidash_application::Error::Unauthorized);
			}
			let tenant = credential.tenant.clone();
			let subject = credential
				.subject
				.as_deref()
				.ok_or(aidash_application::Error::Unauthorized)?;
			let _exp = credential
				.expires
				.ok_or(aidash_application::Error::Unauthorized)?;
			let key_owner: SecretOwnerScope = credential
				.key_owner
				.clone()
				.and_then(|owner| serde_json::from_value(owner.into()).ok())
				.ok_or(aidash_application::Error::Unauthorized)?;
			if !matches!(method, "GET" | "POST" | "PUT" | "DELETE") {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				));
			}
			let node = require_active_external_agent_operation(
				outside,
				store,
				operation_id,
				&tenant,
				Some(subject),
			)
			.await?;
			Ok((credential, key_owner, node))
		}),
	)
	.await?;
	let tenant = credential.tenant;
	let subject = credential
		.subject
		.ok_or(aidash_application::Error::Unauthorized)?;
	let exp = credential
		.expires
		.ok_or(aidash_application::Error::Unauthorized)?;
	if store.server_attaches_secrets() {
		return Ok(ExternalAgentGatewayAdmission {
			operation_id,
			tenant,
			expires_at: chrono::DateTime::from_timestamp(exp, 0).ok_or(Error::Internal(
				"the External Agent token expiry is out of range".into(),
			))?,
			destination: store.keyless.destination(CLAUDE_API_ORIGIN)?,
			credential: None,
			attach: Attach::Header {
				name: "x-api-key".into(),
			},
			route: None,
		});
	}
	let tenant_secrets = separate_home(&tenant, &node)
		.await?
		.unwrap_or(store)
		.tenant_secrets
		.as_ref()
		.ok_or_else(|| aidash_application::Error::Invalid("secret_unavailable".into()))?;
	let call = claude_secret_call(operation_id, &tenant);
	let (person, owner) = key_of(key_owner, &subject);
	let resolved = tenant_secrets
		.call_secret_for(
			&tenant,
			person,
			CLAUDE_API_KEY_SECRET,
			owner,
			CLAUDE_API_ORIGIN,
			call,
		)
		.await?;
	let (credential, attach, route) = match resolved {
		CallSecret::Brokered { source, .. } => {
			let route = source.route().await?;
			(
				None,
				Attach::Header {
					name: "x-api-key".to_owned(),
				},
				Some(route),
			)
		}
		CallSecret::Value { value, attach, .. } => (Some(value), attach, None),
		_ => {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
	};
	let destination = store.keyless.destination(CLAUDE_API_ORIGIN)?;
	let expires_at = chrono::DateTime::from_timestamp(exp, 0).unwrap_or_else(Utc::now);
	Ok(ExternalAgentGatewayAdmission {
		operation_id,
		tenant,
		destination,
		expires_at,
		credential,
		attach,
		route,
	})
}

pub(crate) async fn external_agent_gateway_active(
	store: &Store,
	operation_id: Uuid,
	tenant: &str,
) -> aidash_application::Result<()> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			require_active_external_agent_operation(outside, store, operation_id, tenant, None)
				.await
				.map(|_| ())
		},
	))
	.await
}

/// Whether one External service may be used from a Scratch Space now.
pub(crate) enum Usability {
	Usable(Box<Entry>),
	Refused(&'static str),
}

/// The newest version of `service` that a Catalog Approval on `node` covers
/// for everyone. An approval limited to certain subjects or Agents does not
/// count: code in a shared Execution Pod can claim another Run (#738).
pub(crate) async fn usable_version(
	tx: &mut Transaction,
	tenant: &str,
	node: &str,
	service: &str,
	exact: Option<&str>,
) -> Result<Usability> {
	let approvals = AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
		.filter(AuthorizationCatalog::field_node().eq(node.to_owned()))
		.filter(AuthorizationCatalog::field_entry_key().eq(service.to_owned()))
		.filter(AuthorizationCatalog::field_enabled().eq(true))
		.all_with_executor(&mut **tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	let mut open = Vec::new();
	let mut limited = false;
	for approval in approvals {
		let restricted = approval
			.restriction
			.as_ref()
			.is_some_and(|value| !value.0.is_null());
		if restricted {
			limited = true;
		} else {
			open.push(approval.entry_version);
		}
	}
	let versions = match exact {
		Some(pin) => open
			.iter()
			.filter(|v| v.as_str() == pin)
			.map(String::as_str)
			.collect(),
		None => aidash_domain::registry::newest_stable(open.iter().map(String::as_str)),
	};
	for version in versions {
		let reference = EntityRef {
			id: service.to_owned(),
			version: version.to_owned(),
		};
		let entry = match crate::apps::identity::repositories::catalog_approvals::definition(
			tx, &reference,
		)
		.await
		{
			Ok(entry) => entry,
			Err(aidash_application::Error::NotFound(_)) => continue,
			Err(error) => return Err(error.into()),
		};
		if entry.kind != "external_service" {
			continue;
		}
		// A recalled Marketplace version is not used, as for a new Run.
		if crate::apps::registry::repositories::marketplace_recalls::check(&mut **tx, &entry)
			.await
			.is_err()
		{
			continue;
		}
		return Ok(Usability::Usable(Box::new(entry)));
	}
	Ok(Usability::Refused(if limited {
		SERVICE_APPROVAL_LIMITED
	} else {
		SERVICE_NOT_APPROVED
	}))
}

/// What the Scratch Space behind a scope allows now: refused when it is not
/// Active, or its Tenant or Node is deleted.
async fn space_services(
	tx: &mut Transaction,
	scope: &ScopeId,
) -> Result<std::collections::BTreeSet<String>> {
	let space = scratch::read(&mut **tx, &scope.tenant, scope.scratch_space)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if space.state != ScratchState::Active
		|| space.node.as_str() != scope.node
		|| tenant_deletions::is_deleted(&mut **tx, &scope.tenant).await?
		|| !node_deletions::current_of(&mut **tx, &scope.tenant, vec![scope.node.clone()])
			.await?
			.is_empty()
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	require_writable(tx, &scope.tenant, &scope.node).await?;
	Ok(space.settings.external_services)
}

/// Recheck before every outside effect, including attachment and metering.
async fn require_writable(tx: &mut Transaction, tenant: &str, node: &str) -> Result<()> {
	use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let sql = Query::select()
		.expr(Expr::cust_with_values(
			"public.aidash_node_writable(?, ?)",
			[Expr::value(tenant), Expr::value(node)],
		))
		.to_string(PostgresQueryBuilder);
	if !crate::database::native::query_scalar::<bool>(&sql)
		.scalar_one(&mut **tx)
		.await?
	{
		return Err(Error::Unavailable(
			"Node is fenced or Tenant home is silent".into(),
		));
	}
	Ok(())
}

async fn revoked(tx: &mut Transaction, tenant: &str, run: Uuid) -> Result<bool> {
	Ok(!RunRevocation::objects()
		.filter(RunRevocation::field_tenant().eq(tenant.to_owned()))
		.filter(RunRevocation::field_run_id().eq(run))
		.all_with_executor(&mut **tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.is_empty())
}

/// The services of the Scratch Space that are usable now, by id.
async fn available(
	tx: &mut Transaction,
	scope: &ScopeId,
	services: &std::collections::BTreeSet<String>,
) -> Result<Vec<String>> {
	let mut usable = Vec::new();
	for service in services {
		if let Usability::Usable(_) =
			usable_version(tx, &scope.tenant, &scope.node, service, None).await?
		{
			usable.push(service.clone());
		}
	}
	Ok(usable)
}

/// Broker routes and Tenant Secret values for External service requests.
#[derive(Clone)]
pub(crate) struct ServiceSecrets {
	store: Store,
	/// Broker routes live for less than their token, keyed by Scratch Space and
	/// service version, so that a newly approved version never reuses a route
	/// minted for an older one's address (ADR 0095).
	routes: Arc<RouteCache>,
}
impl ServiceSecrets {
	pub fn new(store: Store) -> Self {
		Self {
			store,
			routes: Arc::default(),
		}
	}

	async fn brokered_route(
		&self,
		tenant_secrets: &aidash_application::tenant_secrets::Service,
		scope: &ScopeId,
		name: &str,
		key: &str,
		definition: &ExternalService,
	) -> Result<(SecretRoute, SecretIdentity)> {
		if let Some(cached) = self.routes.get(scope.scratch_space, key) {
			return Ok((
				SecretRoute {
					base: cached.base,
					token: cached.token,
				},
				cached.secret,
			));
		}
		let base = reqwest::Url::parse(&definition.base_url).map_err(|_| {
			Error::Internal("a registered service has an unreadable base URL".into())
		})?;
		let destination = Destination {
			origin: base.origin().ascii_serialization(),
			path_prefix: aidash_application::tenant_secrets::path_directory(base.path()).to_owned(),
		};
		let attach = match &definition.authentication {
			aidash_domain::egress::Authentication::Bearer => Attach::Bearer,
			aidash_domain::egress::Authentication::Header { name } => {
				Attach::Header { name: name.clone() }
			}
		};
		let call = SecretCall {
			destination,
			methods: definition.methods.clone(),
			attach,
			subject: SecretSubject::ScratchSpace {
				tenant: scope.tenant.clone(),
				node: scope.node.clone(),
				space: scope.scratch_space,
			},
			max_response_bytes: None,
		};
		let resolution: Resolution = tenant_secrets
			.resolve_with_secret(&scope.tenant, name, &definition.base_url, Some(call))
			.await
			.map_err(|error| match error {
				// The repairable code stays; any other resolution or signing
				// fault is a Deployment Administrator fault (ADR 0095).
				aidash_application::Error::Invalid(message)
					if message == aidash_domain::tenant_secrets::UNAVAILABLE =>
				{
					aidash_application::Error::Invalid(message)
				}
				aidash_application::Error::Invalid(_)
				| aidash_application::Error::Upstream(_)
				| aidash_application::Error::Internal(_)
				| aidash_application::Error::Unavailable(_) => {
					aidash_application::Error::Invalid("broker_unavailable".into())
				}
				other => other,
			})?;
		let Resolved::Brokered(route) = resolution.resolved else {
			return Err(Error::Invalid(
				"this call path cannot use the Tenant Secret broker".into(),
			));
		};
		let secret = resolution
			.secret
			.ok_or_else(|| Error::Invalid("secret_unavailable".into()))?;
		self.routes.insert(
			scope.scratch_space,
			key,
			CachedRoute {
				base: route.base.clone(),
				token: route.token.clone(),
				secret: secret.clone(),
			},
		);
		Ok((route, secret))
	}

	async fn connection_owner(
		&self,
		tx: &mut Transaction,
		scope: &ScopeId,
		run: Uuid,
	) -> Result<aidash_application::oauth_connections::Owner> {
		// Use the admission transaction for Run and grant reads. Concurrent
		// admissions must not wait for another slot in the execution pool.
		use crate::apps::identity::models::{AuthorizationBundle, AuthorizationExecution};
		let run = crate::apps::execution::models::Run::read_in(&mut **tx, run, None)
			.await?
			.filter(|r| r.is_local(self.store.deployment.as_str()) && r.node.as_str() == scope.node)
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			))?;
		let grant = AuthorizationExecution::objects()
			.filter(AuthorizationExecution::field_run_id().eq(run.id))
			.filter(AuthorizationExecution::field_tenant().eq(scope.tenant.clone()))
			.all_with_executor(&mut **tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		let policy = AuthorizationBundle::lock_snapshot(&mut **tx, &scope.tenant, false).await?;
		if !crate::apps::identity::repositories::approval_preferences::is_person(
			&policy.bundle,
			&grant.root_subject,
		) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		Ok(aidash_application::oauth_connections::Owner {
			tenant: scope.tenant.clone(),
			subject: grant.root_subject,
		})
	}

	async fn connection_material(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &ScopeId,
		owner: &aidash_application::oauth_connections::Owner,
		resource: &str,
		definition: &ExternalService,
	) -> Result<(Option<secrecy::SecretString>, Option<SecretRoute>)> {
		let oauth = self
			.store
			.oauth_connections
			.as_ref()
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		if oauth.calls.is_some() {
			let call = SecretCall {
				destination: aidash_application::tenant_secrets::endpoint_destination(
					&definition.base_url,
				)?,
				methods: definition.methods.clone(),
				attach: Attach::Bearer,
				subject: SecretSubject::ScratchSpace {
					tenant: scope.tenant.clone(),
					node: scope.node.clone(),
					space: scope.scratch_space,
				},
				max_response_bytes: None,
			};
			return Ok((
				None,
				Some(oauth.brokered_route(outside, owner, resource, call).await?),
			));
		}
		Ok((
			Some(
				oauth
					.space_bearer(outside, owner, resource, scope.scratch_space)
					.await?
					.access_token,
			),
			None,
		))
	}

	async fn material(
		&self,
		scope: &ScopeId,
		key: &str,
		definition: &ExternalService,
	) -> Result<(
		Option<secrecy::SecretString>,
		Option<SecretRoute>,
		Option<SecretIdentity>,
	)> {
		let Some(name) = definition.secret.as_deref() else {
			return Ok((None, None, None));
		};
		let tenant_secrets = self
			.store
			.tenant_secrets
			.as_ref()
			.ok_or_else(|| Error::Invalid("secret_unavailable".into()))?;
		if tenant_secrets.calls.is_some() {
			let (route, secret) = self
				.brokered_route(tenant_secrets, scope, name, key, definition)
				.await?;
			return Ok((None, Some(route), Some(secret)));
		}
		let resolution = tenant_secrets
			.resolve_with_secret(&scope.tenant, name, &definition.base_url, None)
			.await?;
		match resolution.resolved {
			Resolved::Value(value) => Ok((Some(value), None, resolution.secret)),
			Resolved::Brokered(_) => Err(Error::Invalid(
				"this call path cannot use the Tenant Secret broker".into(),
			)),
		}
	}

	/// Admits one request from `scope` to `service` and writes its request
	/// record. OAuth reads the Run to resolve its owner without locking it. A revoked
	/// Run is refused, and so is a scope whose daily allowance or the
	/// service's daily share is spent (`egress_budget_exhausted`).
	pub(crate) async fn admit(
		&self,
		scope: &ScopeSettings,
		service: &str,
		method: &str,
		path: &str,
		query_digest: &str,
	) -> Result<ExternalAdmission> {
		if path.len() > 4096 || query_digest.len() != 64 {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		// Preparation commands have no Run and get no External service.
		let run = scope.run_id.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let store = &self.store;
		let tenant = TenancyScope::tenant(&scope.id.tenant)?;
		enum AdmitPlan {
			Refused(ServiceRefusal),
			Reconnect(String),
			Ready {
				entry: Box<Entry>,
				definition: ExternalService,
				destination: aidash_domain::keyless::Destination,
				oauth_owner: Option<aidash_application::oauth_connections::Owner>,
			},
		}
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				let plan = store
					.pool
					.scoped_with(outside, &tenant, async |tx| {
						if revoked(tx, &scope.id.tenant, run).await? {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							));
						}
						let services = space_services(tx, &scope.id).await?;
						let refusal = |code, available| {
							Ok(AdmitPlan::Refused(ServiceRefusal { code, available }))
						};
						if !services.contains(service) {
							let available = available(tx, &scope.id, &services).await?;
							return refusal(SERVICE_NOT_AVAILABLE, available);
						}
						let entry = match usable_version(
							tx,
							&scope.id.tenant,
							&scope.id.node,
							service,
							None,
						)
						.await?
						{
							Usability::Usable(entry) => entry,
							Usability::Refused(code) => {
								let available = available(tx, &scope.id, &services).await?;
								return refusal(code, available);
							}
						};
						let definition = aidash_domain::egress::definition(&entry)?;
						if !definition.methods.iter().any(|allowed| allowed == method) {
							return refusal(SERVICE_METHOD_FORBIDDEN, Vec::new());
						}
						let destination = store.keyless.destination(&definition.base_url)?;
						if destination == aidash_domain::keyless::Destination::Forbidden {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::PolicyDenied,
							));
						}
						check_service_limits(store, &definition)?;
						super::scope_egress::check_budget(
							tx,
							scope,
							definition.limits.map(|limits| (service, limits)),
						)
						.await?;
						let oauth_owner = match &definition.oauth_connection {
							Some(resource) if !store.server_attaches_secrets() => {
								match self.connection_owner(tx, &scope.id, run).await {
									Ok(owner) => Some(owner),
									Err(error) if needs_connection(&error) => {
										return Ok(AdmitPlan::Reconnect(resource.clone()));
									}
									Err(error) => return Err(error),
								}
							}
							_ => None,
						};
						Ok(AdmitPlan::Ready {
							entry,
							definition,
							destination,
							oauth_owner,
						})
					})
					.await?;
				let (entry, definition, destination, oauth_owner) = match plan {
					AdmitPlan::Refused(refusal) => return Ok(ExternalAdmission::Refused(refusal)),
					AdmitPlan::Reconnect(resource) => {
						return Ok(ExternalAdmission::Reconnect { resource });
					}
					AdmitPlan::Ready {
						entry,
						definition,
						destination,
						oauth_owner,
					} => (entry, definition, destination, oauth_owner),
				};
				let key = format!("{service}@{}", entry.version);
				let (credential, route, secret) = if store.server_attaches_secrets() {
					(None, None, None)
				} else if let Some(resource) = &definition.oauth_connection {
					let owner = oauth_owner.as_ref().ok_or(Error::ForbiddenBecause(
						aidash_domain::forbidden::ForbiddenReason::PolicyDenied,
					))?;
					match self
						.connection_material(outside, &scope.id, owner, resource, &definition)
						.await
					{
						Ok((token, route)) => (token, route, None),
						// Only a missing, refused or lapsed connection asks the person to
						// reconnect; a database or broker outage stays an error.
						Err(error) if needs_connection(&error) => {
							return Ok(ExternalAdmission::Reconnect {
								resource: resource.clone(),
							});
						}
						Err(error) => return Err(error),
					}
				} else {
					self.material(&scope.id, &key, &definition).await?
				};
				let expected_version = entry.version.clone();
				store
					.pool
					.scoped_with(outside, &tenant, async |tx| {
						if revoked(tx, &scope.id.tenant, run).await? {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							));
						}
						let services = space_services(tx, &scope.id).await?;
						let refusal = |code, available| {
							Ok(ExternalAdmission::Refused(ServiceRefusal {
								code,
								available,
							}))
						};
						if !services.contains(service) {
							let available = available(tx, &scope.id, &services).await?;
							return refusal(SERVICE_NOT_AVAILABLE, available);
						}
						let current = match usable_version(
							tx,
							&scope.id.tenant,
							&scope.id.node,
							service,
							None,
						)
						.await?
						{
							Usability::Usable(entry) => entry,
							Usability::Refused(code) => {
								let available = available(tx, &scope.id, &services).await?;
								return refusal(code, available);
							}
						};
						if current.version != expected_version {
							return Err(Error::Conflict(
								"external service version changed during admission".into(),
							));
						}
						// Re-check daily allowance and service share in the transaction
						// that writes the request record; rolling back leaves no record.
						super::scope_egress::check_budget(
							tx,
							scope,
							definition.limits.map(|limits| (service, limits)),
						)
						.await?;
						// The credential belongs to the person the Run acted for when it
						// was read. They must still be that person.
						if let (Some(owner), Some(resource)) =
							(&oauth_owner, &definition.oauth_connection)
						{
							match self.connection_owner(tx, &scope.id, run).await {
								Ok(current) if current == *owner => {}
								Ok(_) => {
									return Ok(ExternalAdmission::Reconnect {
										resource: resource.clone(),
									});
								}
								Err(error) if needs_connection(&error) => {
									return Ok(ExternalAdmission::Reconnect {
										resource: resource.clone(),
									});
								}
								Err(error) => return Err(error),
							}
						}

						let id = Uuid::now_v7();
						let created_at = Utc::now();
						let expires_at = created_at
							+ chrono::Duration::from_std(scope.tunnel_limits.max_lifetime)
								.unwrap_or_else(|_| chrono::Duration::days(1));
						let attach = store.server_attaches_secrets()
							&& (definition.secret.is_some()
								|| definition.oauth_connection.is_some());
						let record = RequestRecord::build()
							.id(id)
							.tenant(scope.id.tenant.clone())
							.run_id(run)
							.via("pod".to_owned())
							.service(service.to_owned())
							.service_version(Some(current.version.clone()))
							.attachment_deadline(attach.then_some(expires_at))
							.method(method.to_owned())
							.path(path.to_owned())
							.query_digest(query_digest.to_owned())
							.status(0)
							.sent_bytes(0)
							.received_bytes(0)
							.scope_charged_sent(0)
							.scope_charged_received(0)
							.duration_ms(0)
							.admission_ms(None)
							.settle_ms(None)
							.error(None)
							.secret_id(secret.as_ref().map(|secret| secret.id))
							.secret_version(secret.as_ref().map(|secret| secret.version.clone()))
							.secret_host(secret_host(secret.as_ref(), &definition))
							.created_at(created_at)
							.finish();
						RequestRecord::objects()
							.insert_with_executor(&mut **tx, &record)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
						Ok(ExternalAdmission::Admitted(Box::new(Admission {
							destination,
							request: id,
							service: service.to_owned(),
							definition,
							expires_at,
							credential,
							route,
							meter: Arc::new(ServiceMeter {
								store: store.clone(),
								scope: scope.id.clone(),
								run,
								request: id,
								service: EntityRef {
									id: service.to_owned(),
									version: current.version,
								},
							}),
						})))
					})
					.await
			},
		))
		.await
	}
}

/// Whether the person has to connect again: the connection is missing, refused
/// or lapsed. A database or broker outage is not that.
fn needs_connection(error: &Error) -> bool {
	match error {
		Error::ForbiddenBecause(_) | Error::NotFound(_) => true,
		Error::Invalid(message) => message == aidash_domain::oauth_connections::CONNECTION_REQUIRED,
		_ => false,
	}
}

/// Registration checks limits against the Deployment maximums (ADR 0054).
/// Check again when using a version because those maximums can be lowered.
pub(crate) fn check_service_limits(
	store: &Store,
	definition: &ExternalService,
) -> aidash_domain::Result<()> {
	let ceilings = store
		.capabilities
		.0
		.egress
		.as_ref()
		.map(|egress| egress.limits)
		.unwrap_or_default();
	if let Some(limits) = definition.limits {
		limits.lower_than(ceilings)?;
	}
	Ok(())
}

/// The host a request record names for a Tenant Secret, never its value. A
/// service without a Tenant Secret leaves it null.
fn secret_host(secret: Option<&SecretIdentity>, definition: &ExternalService) -> Option<String> {
	secret.and_then(|_| {
		reqwest::Url::parse(&definition.base_url)
			.ok()
			.and_then(|url| url.host_str().map(str::to_owned))
	})
}

/// Records one request's bytes and rechecks, while it runs, that it may still
/// go on (#738): its Run is not revoked, its Scratch Space is Active and keeps
/// the service, and the admitted version is still approved for everyone on the
/// Space's Node. Scope budgets are charged by `ScopedMeter`, not here.
pub(crate) struct ServiceMeter {
	store: Store,
	scope: ScopeId,
	run: Uuid,
	request: Uuid,
	/// The admitted version; a newer approval does not move a running request.
	service: EntityRef,
}

impl ServiceMeter {
	async fn still_usable(&self, tx: &mut Transaction) -> Result<()> {
		if revoked(tx, &self.scope.tenant, self.run).await? {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		if !space_services(tx, &self.scope)
			.await?
			.contains(&self.service.id)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		let approvals = AuthorizationCatalog::objects()
			.filter(AuthorizationCatalog::field_tenant().eq(self.scope.tenant.clone()))
			.filter(AuthorizationCatalog::field_node().eq(self.scope.node.clone()))
			.filter(AuthorizationCatalog::field_entry_key().eq(self.service.id.clone()))
			.filter(AuthorizationCatalog::field_entry_version().eq(self.service.version.clone()))
			.filter(AuthorizationCatalog::field_enabled().eq(true))
			.all_with_executor(&mut **tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		let open = approvals.iter().any(|approval| {
			approval
				.restriction
				.as_ref()
				.is_none_or(|value| value.0.is_null())
		});
		if !open {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		Ok(())
	}

	/// Adds forwarded bytes to the request record, then rechecks, in one
	/// transaction, so that a store failure leaves nothing half committed for
	/// the gateway's retry to count twice.
	async fn record_and_recheck(
		&self,
		direction: Direction,
		bytes: i64,
		cumulative: bool,
	) -> Result<Result<()>> {
		let scope = TenancyScope::tenant(&self.scope.tenant)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						use reinhardt::query::ExprTrait as _;
						let mut query = reinhardt::query::Query::select();
						query
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(reinhardt::query::Alias::new(RequestRecord::table_name()))
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(self.request)),
							);
						let mut record = crate::database::lock_order::query_optional(
							tx.as_mut(),
							crate::database::lock_order::LockResource::EgressRequests,
							vec![crate::database::lock_order::LockKey::Uuid(self.request)],
							crate::database::lock_order::LockMode::Update,
							None,
							query,
							None,
						)
						.await?
						.map(|row| {
							serde_json::from_value::<RequestRecord>(
								reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner())
									.data,
							)
						})
						.transpose()?
						.ok_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						))?;
						let counter = match direction {
							Direction::Sent => &mut record.sent_bytes,
							Direction::Received => &mut record.received_bytes,
						};
						*counter = if cumulative {
							(*counter).max(bytes)
						} else {
							counter.saturating_add(bytes)
						};
						RequestRecord::objects()
							.save_with_executor(&mut **tx, &record)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
						// A refusal is a decision about bytes already forwarded: they stay.
						match self.still_usable(tx).await {
							Ok(()) => Ok(Ok(())),
							Err(error @ Error::ForbiddenBecause(_)) => Ok(Err(error)),
							Err(error) => Err(error),
						}
					})
					.await
			},
		))
		.await
	}
}

/// Clamps a counter to its signed column.
fn column(value: u64) -> i64 {
	value.min(i64::MAX as u64) as i64
}

#[async_trait]
impl Meter for ServiceMeter {
	async fn check_active(&self) -> aidash_application::Result<()> {
		// One transaction, so that the gateway's one-second budget for a
		// check covers all of it.
		let scope = TenancyScope::tenant(&self.scope.tenant)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.store
					.pool
					.scoped_with(outside, &scope, async |tx| self.still_usable(tx).await)
					.await
			},
		))
		.await
		.map_err(Into::into)
	}
	async fn charge(&self, direction: Direction, bytes: usize) -> aidash_application::Result<()> {
		let bytes = i64::try_from(bytes).map_err(|_| {
			aidash_application::Error::Internal("the metered byte count is out of range".into())
		})?;
		// The bytes already crossed the gateway, so they are recorded whatever
		// the recheck decides.
		self.record_and_recheck(direction, bytes, false)
			.await
			.map_err(aidash_application::Error::from)?
			.map_err(aidash_application::Error::from)
	}
	async fn charge_cumulative(
		&self,
		direction: Direction,
		_: usize,
		cumulative: u64,
	) -> aidash_application::Result<()> {
		let cumulative = i64::try_from(cumulative).map_err(|_| {
			aidash_application::Error::Internal("the metered byte count is out of range".into())
		})?;
		self.record_and_recheck(direction, cumulative, true)
			.await
			.map_err(aidash_application::Error::from)?
			.map_err(aidash_application::Error::from)
	}

	async fn finish(
		&self,
		status: u16,
		times: RequestTimes,
		error: Option<&str>,
	) -> aidash_application::Result<()> {
		// Finishing records must remain possible after a refusal.
		let scope = TenancyScope::tenant(&self.scope.tenant)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						use reinhardt::query::ExprTrait as _;
						let mut query = reinhardt::query::Query::select();
						query
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(reinhardt::query::Alias::new(RequestRecord::table_name()))
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(self.request)),
							);
						let Some(mut record) = crate::database::lock_order::query_optional(
							tx.as_mut(),
							crate::database::lock_order::LockResource::EgressRequests,
							vec![crate::database::lock_order::LockKey::Uuid(self.request)],
							crate::database::lock_order::LockMode::Update,
							None,
							query,
							None,
						)
						.await?
						.map(|row| {
							serde_json::from_value::<RequestRecord>(
								reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner())
									.data,
							)
						})
						.transpose()?
						else {
							return Ok(());
						};
						record.attachment_deadline = None;
						record.status = i32::from(status);
						record.duration_ms = column(times.duration_ms);
						record.admission_ms = Some(column(times.admission_ms));
						record.settle_ms = Some(column(times.settle_ms));
						record.error = error.map(str::to_owned);
						RequestRecord::objects()
							.save_with_executor(&mut **tx, &record)
							.await
							.map_err(reinhardt::core::exception::Error::from)?;
						Ok(())
					})
					.await
			},
		))
		.await
		.map_err(Into::into)
	}
}

/// The newest approved version for each service, or the approval refusal code.
pub(crate) async fn usable_services(
	tx: &mut Transaction,
	tenant: &str,
	node: &str,
	services: &std::collections::BTreeSet<String>,
) -> Result<Vec<(String, std::result::Result<Entry, &'static str>)>> {
	let mut out = Vec::new();
	for service in services {
		let usable = match usable_version(tx, tenant, node, service, None).await? {
			Usability::Usable(entry) => Ok(*entry),
			Usability::Refused(reason) => Err(reason),
		};
		out.push((service.clone(), usable));
	}
	Ok(out)
}

#[cfg(test)]
mod external_agent_gateway_tests {
	#[test]
	fn gateway_origin_resolves_endpoint_env_and_in_process_consistently() {
		use super::resolve_gateway_origin;
		use crate::apps::execution::capabilities::serializers::core::EgressSettings;
		let mut settings: EgressSettings = serde_json::from_value(serde_json::json!({
			"listen": "0.0.0.0:8950",
			"in_process": false,
			"endpoint": "http://10.96.0.5:8950/",
			"tenant_endpoints": { "dedicated-co": "http://10.96.0.9:8950/" }
		}))
		.unwrap();
		assert_eq!(
			resolve_gateway_origin(Some(&settings), None, "acme").unwrap(),
			"http://10.96.0.5:8950"
		);
		assert_eq!(
			resolve_gateway_origin(Some(&settings), None, "dedicated-co").unwrap(),
			"http://10.96.0.9:8950"
		);
		settings.endpoint = None;
		assert_eq!(
			resolve_gateway_origin(Some(&settings), Some("http://10.96.0.7:8950/"), "acme")
				.unwrap(),
			"http://10.96.0.7:8950"
		);
		assert!(resolve_gateway_origin(Some(&settings), None, "acme").is_err());
		settings.in_process = true;
		assert_eq!(
			resolve_gateway_origin(Some(&settings), None, "acme").unwrap(),
			"http://127.0.0.1:8950"
		);
	}
}
