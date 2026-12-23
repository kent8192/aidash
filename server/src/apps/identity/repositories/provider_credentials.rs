//! Native Tenant locks, metadata persistence, and metadata-only lifecycle events.
use super::super::{
	models::provider_credentials::{
		ProviderCredential as Record, ProviderCredentialBinding as BindingRecord,
		RunProviderCredential as Pin,
	},
	services::secret_authority::{self, Authority},
};
use crate::database::native::Transaction;
use aidash_application::{
	Error, Result,
	provider_credentials::{Repository, Scope, ScopeWork},
};
use aidash_domain::provider_credentials::{Binding, ProviderCredential, State};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;
#[derive(Clone)]
pub struct NativeRepository {
	pub pool: crate::database::native::Pool,
	pub node: String,
}
/// A scope that opened its transaction commits it. One on a caller's
/// transaction leaves that to the caller.
enum Held<'a> {
	Owned(Transaction),
	Lent(&'a mut Transaction),
}
impl AsMut<dyn TransactionExecutor> for Held<'_> {
	fn as_mut(&mut self) -> &mut (dyn TransactionExecutor + 'static) {
		match self {
			Self::Owned(tx) => tx.as_mut(),
			Self::Lent(tx) => (**tx).as_mut(),
		}
	}
}
struct NativeScope<'a> {
	tx: Held<'a>,
	tenant: String,
	/// Who changes the credentials in this scope, if a person asked for it.
	authority: Option<Authority>,
	changed: bool,
}
/// [`NativeRepository`] for one person's change: each record commits only if
/// that person may still make the change (ADR 0234).
pub(crate) struct AuthorizedRepository {
	pub native: NativeRepository,
	pub authority: Authority,
}
async fn lock(tx: &mut dyn TransactionExecutor, tenant: &str) -> crate::Result<()> {
	crate::database::lock_order::advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisoryProviderCredential,
		crate::database::lock_order::LockKey::Text(tenant.to_owned()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(tenant).into(), Expr::value(71003236_i64).into()],
		)],
	)
	.await?;
	Ok(())
}
fn contract(row: Record) -> Result<ProviderCredential> {
	Ok(serde_json::from_value(serde_json::to_value(row)?)?)
}
fn binding(row: BindingRecord) -> Result<Binding> {
	Ok(serde_json::from_value(serde_json::to_value(row)?)?)
}
impl NativeRepository {
	async fn open(&self, tenant: &str, authority: Option<Authority>) -> Result<Box<dyn Scope>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let mut tx = self.pool.begin(&scope).await?;
		if let Err(error) = lock(tx.as_mut(), tenant).await {
			return Err(tx.abandon(error).await.into());
		}
		Ok(Box::new(NativeScope {
			tx: Held::Owned(tx),
			tenant: tenant.into(),
			authority,
			changed: false,
		}))
	}
}
#[async_trait]
impl Repository for AuthorizedRepository {
	async fn begin(&self, tenant: &str) -> Result<Box<dyn Scope>> {
		self.native.open(tenant, Some(self.authority.clone())).await
	}
	async fn reconciliation_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<ProviderCredential>> {
		self.native.reconciliation_candidates(after, limit).await
	}
}
#[async_trait]
impl Repository for NativeRepository {
	async fn begin(&self, tenant: &str) -> Result<Box<dyn Scope>> {
		self.open(tenant, None).await
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		tenant: &'o str,
		work: ScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
			self.pool
				.scoped_boxed(outside, &scope, move |tx, _within| {
					Box::pin(async move {
						lock(tx.as_mut(), tenant).await?;
						let mut scope = NativeScope {
							tx: Held::Lent(tx),
							tenant: tenant.to_owned(),
							authority: None,
							changed: false,
						};
						work(&mut scope, std::marker::PhantomData)
							.await
							.map_err(crate::Error::from)
					})
				})
				.await
				.map_err(Into::into)
		})
	}
	async fn reconciliation_candidates(
		&self,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<ProviderCredential>> {
		let pool = self.pool.clone();
		let scope = aidash_application::tenancy::TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::CredentialReconcile,
		);
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					let mut query = Record::objects()
						.filter(
							Record::field_state()
								.ne("deleted")
								.or(Record::field_pinned_version().is_not_null()),
						)
						.order_by(&["id"])
						.limit(limit.clamp(
							1,
							aidash_application::provider_credentials::RECONCILIATION_BATCH_SIZE,
						));
					if let Some(id) = after {
						query = query.filter(Record::field_id().gt(id));
					}
					query
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)
						.map_err(crate::Error::from)
				})
				.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?.into_iter().map(contract).collect()
	}
}
/// Page metadata under the caller's live policy and credential lease.
/// This is a single ordered read. Mutations retain the repository's
/// exclusive Tenant lock across their read, change and lifecycle event.
pub(crate) async fn list_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	offset: usize,
	limit: usize,
) -> Result<Vec<ProviderCredential>> {
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.order_by(&["created_at", "id"])
		.offset(offset)
		.limit(limit.clamp(1, 200))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)
		.map_err(crate::Error::from)?;
	rows.into_iter().map(contract).collect()
}

#[async_trait]
impl Scope for NativeScope<'_> {
	async fn get(&mut self, id: Uuid) -> Result<ProviderCredential> {
		let rows = Record::objects()
			.filter(Record::field_tenant().eq(&self.tenant))
			.filter(Record::field_id().eq(id))
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		contract(
			rows.into_iter()
				.next()
				.ok_or_else(|| Error::NotFound("Provider Credential".into()))?,
		)
	}
	async fn list(&mut self, offset: usize, limit: usize) -> Result<Vec<ProviderCredential>> {
		list_in(self.tx.as_mut(), &self.tenant, offset, limit).await
	}
	async fn count(&mut self) -> Result<usize> {
		Ok(Record::objects()
			.filter(Record::field_tenant().eq(&self.tenant))
			.filter(Record::field_state().ne("deleted"))
			.count_with_executor(self.tx.as_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)? as usize)
	}
	async fn insert(&mut self, value: &ProviderCredential) -> Result<()> {
		self.changed = true;
		let row: Record = serde_json::from_value(serde_json::to_value(value)?)?;
		Record::objects()
			.insert_with_executor(self.tx.as_mut(), &row)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		Ok(())
	}
	async fn save(&mut self, value: &ProviderCredential, event: &str, actor: &str) -> Result<()> {
		if value.tenant != self.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		self.changed = true;
		let row: Record = serde_json::from_value(serde_json::to_value(value)?)?;
		Record::objects()
			.save_with_executor(self.tx.as_mut(), &row)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		crate::apps::execution::models::event_records::append(self.tx.as_mut(),None,event,json!({"tenant":value.tenant,"id":value.id,"provider":value.provider,"key_origin":value.key_origin,"state":value.state,"revision":value.revision,"actor":actor})).await?;
		Ok(())
	}
	async fn bindings(&mut self) -> Result<Vec<Binding>> {
		let rows = BindingRecord::objects()
			.filter(BindingRecord::field_tenant().eq(&self.tenant))
			.order_by(&["provider"])
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		rows.into_iter().map(binding).collect()
	}
	async fn bind(&mut self, value: &Binding, actor: &str) -> Result<()> {
		self.changed = true;
		let mut json = serde_json::to_value(value)?;
		json["id"] = json!(format!("{}:{}", value.tenant, value.provider.id()));
		let row: BindingRecord = serde_json::from_value(json)?;
		let existing = BindingRecord::objects()
			.filter(BindingRecord::field_id().eq(&row.id))
			.all_with_executor(self.tx.as_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		if existing.is_empty() {
			BindingRecord::objects()
				.insert_with_executor(self.tx.as_mut(), &row)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?;
		} else {
			BindingRecord::objects()
				.save_with_executor(self.tx.as_mut(), &row)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?;
		}
		crate::apps::execution::models::event_records::append(self.tx.as_mut(),None,"provider_credential_binding.updated",json!({"tenant":value.tenant,"id":value.provider.id(),"provider":value.provider,"provider_credential_id":value.provider_credential_id,"state":if value.provider_credential_id.is_some(){"bound"}else{"unbound"},"revision":value.revision,"actor":actor})).await?;
		Ok(())
	}
	async fn commit(self: Box<Self>) -> Result<()> {
		let Self {
			tx,
			authority,
			changed,
			..
		} = *self;
		match tx {
			Held::Owned(tx) => {
				Ok(secret_authority::commit(tx, authority.filter(|_| changed).as_ref()).await?)
			}
			Held::Lent(_) => Ok(()),
		}
	}
}

/// Pin all selected provider sources in the caller's admission transaction.
/// Tenant comes from local authorization, including the receiving peer mapping.
/// A peer-admitted Run arrived through Federation, so it never uses a Plan
/// Connection (ADR 0007).
pub async fn admit(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	tenant: &str,
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	configured: bool,
	floor: aidash_domain::data_protection::Floor,
	keyless: &aidash_application::provider_access::KeylessAccess,
) -> crate::Result<()> {
	let selected = selected_providers(snapshot)?;
	refuse_plans(&selected)?;
	permit_selected(tx, tenant, floor, keyless, &selected).await?;
	admit_providers(tx, run, tenant, selected.credentials, configured).await
}

/// How a path that admits a Run treats Plan Connection models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanAdmission {
	/// The owner's own admission: the grant it persists next pins the
	/// connection of its delegation-chain root.
	Deferred,
	/// Remote commands, peer and scoped receivers, and Deployment
	/// Administrator claims never use one.
	Refused,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PinRequirement {
	Required,
	DefaultThread,
	DriveOnly,
}

/// The Provider Catalog entries one admitted Binding closure calls.
pub(crate) struct Selected {
	/// Served by the Tenant's Provider Credentials.
	credentials: BTreeMap<String, PinRequirement>,
	/// Served by the Plan Connection of the Run's delegation-chain root.
	pub plans: std::collections::BTreeSet<String>,
	pub keyless: Vec<String>,
}

fn refuse_plans(selected: &Selected) -> crate::Result<()> {
	if selected.plans.is_empty() {
		Ok(())
	} else {
		Err(crate::Error::Plan(
			aidash_domain::plan_connections::Failure::NotAdmitted,
		))
	}
}

pub(crate) fn selected_providers(
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
) -> crate::Result<Selected> {
	use aidash_domain::registry::AgentConfig;
	let config = AgentConfig::from_snapshot(snapshot)?;
	// Resolve only the selected local closure that was already admitted. Live
	// Registry overrides and excluded or foreign Bindings cannot retarget a Run.
	let definition = |reference: &aidash_domain::registry::EntityRef| {
		snapshot
			.definitions
			.iter()
			.find(|entry| {
				entry.identity.registry_deployment == snapshot.agent.registry_deployment
					&& entry.identity.id == reference.id
					&& entry.identity.version == reference.version
			})
			.map(|entry| &entry.definition)
			.ok_or_else(|| {
				crate::Error::Invalid(
					"Provider source is absent from the admitted Binding closure".into(),
				)
			})
	};
	let mut definitions: Vec<_> = config.model.into_iter().collect();
	// Reference-image retrieval embeds each Run's query with Run-scoped credentials.
	definitions.extend(config.reference_embedding);
	let mut memories: Vec<_> = config.memory.into_iter().collect();
	for source in config.sources {
		let source = definition(&source)?;
		if source.config.get("schema_version").is_none() {
			let source: aidash_domain::memory::SourceConfig =
				serde_json::from_value(source.config.clone())?;
			memories.push(source.memory);
		}
	}
	for memory in memories {
		let entry = definition(&memory)?;
		if entry.config.get("schema_version").is_some() {
			continue;
		}
		let built_in_memory =
			aidash_domain::registry::bindings::memory_defaults::is_builtin_memory(entry);
		let memory: aidash_domain::memory::ProviderConfig =
			serde_json::from_value(entry.config.clone())?;
		for role in [
			memory.policy.extraction,
			memory.policy.derivation,
			memory.policy.reflection,
		] {
			if let aidash_domain::memory::RoleModel::Entry(reference) = role {
				definitions.push(reference);
			}
		}
		definitions.extend(memory.policy.embedding);
		// The built-in memory's RRF algorithm has no model or credential.
		if !built_in_memory {
			let reranker = definition(&memory.policy.reranker)?;
			if let aidash_domain::memory::RerankerConfig::Model { model } =
				serde_json::from_value(reranker.config.clone())?
			{
				definitions.push(model);
			}
		}
	}
	let mut providers = BTreeMap::new();
	let mut plans = std::collections::BTreeSet::new();
	let mut keyless = vec![];
	for (index, reference) in definitions.into_iter().enumerate() {
		let entry = definition(&reference)?;
		if entry
			.config
			.get("provider_credential")
			.is_none_or(serde_json::Value::is_null)
			&& entry
				.config
				.get("plan_connection")
				.is_none_or(serde_json::Value::is_null)
			&& let Some(endpoint) = entry
				.config
				.get("endpoint")
				.and_then(serde_json::Value::as_str)
		{
			keyless.push(endpoint.to_owned());
		}
		if let Some(provider) = entry
			.config
			.get("provider_credential")
			.and_then(serde_json::Value::as_str)
		{
			aidash_domain::provider_credentials::validate_source(
				entry.config["endpoint"].as_str().unwrap_or_default(),
				entry.config["provider"].as_str().unwrap_or_default(),
				Some(provider),
			)?;
			providers.insert(provider.to_owned(), PinRequirement::Required);
		}
		if let Some(provider) = entry
			.config
			.get("plan_connection")
			.and_then(serde_json::Value::as_str)
		{
			// Only the Agent's own model reaches the Responses API. Memory
			// extraction, reflection and reranking run as Tenant maintenance,
			// which never uses a Plan Connection (ADR 0007).
			if index != 0 {
				return Err(crate::Error::Plan(
					aidash_domain::plan_connections::Failure::NotAdmitted,
				));
			}
			aidash_domain::provider_credentials::Provider::plan(provider)?;
			plans.insert(provider.to_owned());
		}
	}
	Ok(Selected {
		credentials: providers,
		plans,
		keyless,
	})
}

pub(crate) async fn bound_credential_id(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	provider: &str,
) -> crate::Result<Uuid> {
	binding_target(tx, tenant, provider)
		.await?
		.ok_or_else(|| crate::Error::Invalid("Provider Credential binding is missing".into()))
}

async fn binding_target(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	provider: &str,
) -> crate::Result<Option<Uuid>> {
	let bindings = BindingRecord::objects()
		.filter(BindingRecord::field_tenant().eq(tenant))
		.filter(BindingRecord::field_provider().eq(provider))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(bindings
		.into_iter()
		.next()
		.and_then(|b| b.provider_credential_id))
}

async fn credential_for_provider(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	provider: &str,
	credential_id: Uuid,
) -> crate::Result<ProviderCredential> {
	let rows = Record::objects()
		.filter(Record::field_tenant().eq(tenant))
		.filter(Record::field_id().eq(credential_id))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	let row = contract(rows.into_iter().next().ok_or_else(|| {
		crate::Error::Invalid("bound Provider Credential is unavailable".into())
	})?)?;
	if row.provider.id() != provider {
		return Err(crate::Error::Invalid(
			"bound Provider Credential provider does not match".into(),
		));
	}
	Ok(row)
}

/// Check the selected inference route before recording a Duty or offering it to a peer.
pub(crate) async fn check_task_route(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	tenant: &str,
	subject: &str,
	model: &aidash_domain::model::ModelConfig,
	effort: Option<aidash_domain::model::ReasoningEffort>,
	remote: bool,
) -> crate::Result<()> {
	use aidash_domain::data_protection::Destination;
	use aidash_domain::plan_connections::Failure;
	let policy = super::data_protection::stored(tx, tenant)
		.await?
		.with_floor(store.data_protection_floor);
	if let Some(provider) = &model.provider_credential {
		policy.permits(Destination::OpenRouter)?;
		if store.provider_credentials.is_none() {
			return Err(crate::Error::Invalid(
				"Secret Store is not configured".into(),
			));
		}
		let id = bound_credential_id(tx, tenant, provider).await?;
		credential_for_provider(tx, tenant, provider, id)
			.await?
			.require_active()?;
		use aidash_domain::data_protection::Level::{SafetyRetention, ZeroDataRetention};
		if effort.is_some() || matches!(policy.level, SafetyRetention | ZeroDataRetention) {
			let source = crate::bootstrap::model_catalog(store.semantic_client.clone());
			let catalog = crate::apps::execution::services::management::OPENROUTER_CATALOG
				.get(source.as_ref(), chrono::Utc::now)
				.await
				.map_err(|_| {
					crate::Error::Invalid("OpenRouter model capabilities are unavailable".into())
				})?;
			let metadata = catalog
				.models
				.iter()
				.find(|entry| entry.id == model.model_id);
			if matches!(policy.level, SafetyRetention | ZeroDataRetention)
				&& !metadata
					.and_then(|m| m.zero_data_retention)
					.is_some_and(|routes| routes.meets(policy.level))
			{
				return Err(crate::Error::Invalid(
					"OpenRouter has no verified route meeting this Tenant's Data Protection Level"
						.into(),
				));
			}
			if let Some(effort) = effort {
				let allowed = metadata
					.and_then(|m| m.reasoning.as_ref())
					.and_then(|r| r.supported_efforts.as_ref());
				if !allowed.is_some_and(|values| {
					values
						.iter()
						.any(|v| serde_json::json!(effort) == v.as_str())
				}) {
					return Err(crate::Error::Invalid(
						"OpenRouter does not list the selected reasoning effort for this model"
							.into(),
					));
				}
			}
		}
	} else if let Some(provider) = &model.plan_connection {
		store.plan_service().map_err(Failure::from)?;
		policy.permits(Destination::PlanConnection)?;
		if remote {
			return Err(crate::Error::Plan(Failure::NotAdmitted));
		}
		let provider = aidash_domain::provider_credentials::Provider::plan(provider)?;
		let held = super::plan_connections::held(tx, tenant, subject, provider)
			.await?
			.ok_or(crate::Error::Plan(Failure::NotConnected))?;
		if !held.serves(&super::plan_connections::mapped_identities(tx, tenant, subject).await?) {
			return Err(crate::Error::Plan(Failure::NotConnected));
		}
		held.require_usable(chrono::Utc::now())
			.map_err(crate::Error::Plan)?;
	} else {
		policy.permits(store.keyless.data_protection_destination(&model.endpoint)?)?;
	}
	Ok(())
}

/// The Tenant's one Provider Credential key (390), which a credential or
/// binding change takes alone. Admissions only read what they pin, so they share
/// it and never wait for each other. A local claim takes it before the Task; a
/// peer admission already holds its credential (520) and yields to a change.
async fn lock_credentials(tx: &mut dyn TransactionExecutor, tenant: &str) -> crate::Result<()> {
	crate::database::lock_order::queries::advisory_xact_shared_late(
		tx,
		crate::database::lock_order::LockResource::AdvisoryProviderCredential,
		crate::database::lock_order::LockKey::Text(tenant.to_owned()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(tenant).into(), Expr::value(71003236_i64).into()],
		)],
	)
	.await
}

/// Take what every admission of a Run in `tenant` locks later, at its rank:
/// the Tenant row, which keeps the embedding generation, and the credential
/// key. The caller has not locked the Task or the peer admission yet.
pub(crate) async fn prelock_admission(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	configured: bool,
) -> crate::Result<()> {
	use crate::database::lock_order::LockMode;
	if tenant.is_empty() {
		return Ok(());
	}
	match super::embedding_settings::lock_tenant(tx, tenant, LockMode::KeyShare).await {
		// Such a Tenant has no embedding settings and no credential to pin.
		Err(crate::Error::NotFound(_)) => return Ok(()),
		locked => locked?,
	}
	if configured {
		lock_credentials(tx, tenant).await?;
	}
	Ok(())
}

async fn admit_providers(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	tenant: &str,
	providers: BTreeMap<String, PinRequirement>,
	configured: bool,
) -> crate::Result<()> {
	use reinhardt::query::{Alias, IntoValue, OnConflict};
	if !configured || tenant.is_empty() {
		if providers
			.values()
			.any(|source| *source == PinRequirement::Required)
		{
			let reason = if configured {
				"Provider Credential admission requires a local Tenant"
			} else {
				"Secret Store is not configured"
			};
			return Err(crate::Error::Invalid(reason.into()));
		}
		return Ok(());
	}
	if providers.is_empty() {
		return Ok(());
	}
	lock_credentials(tx, tenant).await?;
	for (provider, requirement) in providers {
		let pin = pinned_credential_id(tx, tenant, run, &provider).await?;
		let credential_id = match pin {
			Some(id) => id,
			None if requirement == PinRequirement::Required => {
				bound_credential_id(tx, tenant, &provider).await?
			}
			None => {
				let Some(id) = binding_target(tx, tenant, &provider).await? else {
					continue;
				};
				id
			}
		};
		let credential = credential_for_provider(tx, tenant, &provider, credential_id).await?;
		if pin.is_none()
			&& requirement == PinRequirement::DriveOnly
			&& credential.state == State::Revoked
		{
			continue;
		}
		credential.require_active()?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new("run_provider_credentials"))
			.columns(
				[
					"id",
					"run_id",
					"tenant",
					"provider",
					"provider_credential_id",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(format!("{run}:{provider}")),
				IntoValue::into_value(run),
				IntoValue::into_value(tenant),
				IntoValue::into_value(&provider),
				IntoValue::into_value(credential_id),
			])
			.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

pub(crate) async fn pinned_credential_id(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	provider: &str,
) -> crate::Result<Option<Uuid>> {
	let pin = Pin::objects()
		.filter(Pin::field_id().eq(format!("{run}:{provider}")))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop();
	match pin {
		Some(pin) if pin.tenant != tenant => Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		)),
		Some(pin) => Ok(Some(pin.provider_credential_id)),
		None => Ok(None),
	}
}

/// Check the account approved for this Run, including key rotations. Never
/// use a replacement binding or send credential metadata to another Node.
pub(crate) async fn delivery_credential(
	store: &crate::store::Store,
	tenant: &str,
	run: Uuid,
) -> crate::Result<Option<(Uuid, i64)>> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin(&scope).await?;
	let provider = aidash_domain::provider_credentials::Provider::Openrouter.id();
	let pin = match pinned_credential_id(tx.as_mut(), tenant, run, provider).await? {
		Some(id) => {
			let record = credential_for_provider(tx.as_mut(), tenant, provider, id).await?;
			record.require_active()?;
			Some((id, record.revision))
		}
		None => None,
	};
	tx.commit().await?;
	Ok(pin)
}

pub struct AdmittedAccess {
	pub store: crate::store::Store,
}
#[async_trait]
impl aidash_application::provider_access::ProviderAccess for AdmittedAccess {
	async fn provider_container(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
		network_policy: &serde_json::Value,
	) -> Result<String> {
		outside.assert_current_task("AdmittedAccess::provider_container");
		if context.observation.is_some() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		super::data_protection::current(outside, &self.store, context)
			.await?
			.permits(aidash_domain::data_protection::Destination::ProviderTool)?;
		let run = context
			.run
			.filter(|_| context.observation.is_none() && context.maintenance.is_none())
			.ok_or_else(|| Error::Invalid("Provider shell requires a Run".into()))?;
		self.store
			.provider_container(outside, &context.tenant, run, network_policy)
			.await
			.map_err(Into::into)
	}

	async fn data_protection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
	) -> Result<aidash_domain::data_protection::DataProtection> {
		outside.assert_current_task("AdmittedAccess::data_protection");
		super::data_protection::current(outside, &self.store, context)
			.await
			.map_err(Into::into)
	}
	async fn resolve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
		endpoint: &str,
		source: &aidash_application::provider_access::Source,
	) -> Result<aidash_application::provider_access::Access> {
		outside.assert_current_task("AdmittedAccess::resolve");
		if context.observation.is_some() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		use aidash_application::provider_access::Source;
		let policy = self
			.permit_source(outside, context, endpoint, source)
			.await?;
		if let Source::Plan { provider } = source {
			let (service, pin) = self.plan(outside, context, endpoint, provider).await?;
			// Runs record that a Plan Connection carried their content (#962).
			super::data_protection::record_plan_connection(outside, &self.store, context).await?;
			return Ok(aidash_application::provider_access::Access {
				endpoint: aidash_domain::provider_credentials::Provider::Chatgpt
					.base_url()
					.into(),
				bearer: service.bearer_with(outside, pin).await?,
				keyless: None,
			});
		}
		let Source::Tenant { provider } = source else {
			let mut context = context.clone();
			context.data_protection = policy;
			return crate::bootstrap::keyless_provider_access(&self.store)
				.resolve(outside, &context, endpoint, source)
				.await;
		};
		let mut context = context.clone();
		if context.inference.as_ref().is_some_and(|inference| {
			matches!(
				inference.operations.as_slice(),
				[aidash_application::provider_access::Operation::Discovery]
					| [aidash_application::provider_access::Operation::DecisionDiscovery]
			)
		}) {
			// Catalog reads carry no Tenant content and no body policy to race.
			context.data_protection = policy;
		} else if context.data_protection != policy {
			return Err(Error::Invalid(
				"Data Protection policy changed; retry the call".into(),
			));
		}
		let context = self.scoped(outside, &context, provider).await?;
		self.tenant()?
			.resolve(outside, &context, endpoint, source)
			.await
	}
	async fn check(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
		endpoint: &str,
		source: &aidash_application::provider_access::Source,
	) -> Result<()> {
		outside.assert_current_task("AdmittedAccess::check");
		if context.observation.is_some() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		use aidash_application::provider_access::Source;
		let policy = self
			.permit_source(outside, context, endpoint, source)
			.await?;
		if let Source::Plan { provider } = source {
			let (service, pin) = self.plan(outside, context, endpoint, provider).await?;
			return service.usable_with(outside, pin).await;
		}
		let Source::Tenant { provider } = source else {
			let mut context = context.clone();
			context.data_protection = policy;
			return crate::bootstrap::keyless_provider_access(&self.store)
				.check(outside, &context, endpoint, source)
				.await;
		};
		let context = self.scoped(outside, context, provider).await?;
		self.tenant()?
			.check(outside, &context, endpoint, source)
			.await
	}
	/// One forced refresh after OpenAI rejected the access token, or marking
	/// the owner's plan ineligible (ADR 0007).
	async fn plan_rejected(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
		disposition: aidash_domain::plan_connections::Disposition,
	) -> Result<bool> {
		outside.assert_current_task("AdmittedAccess::plan_rejected");
		use aidash_domain::plan_connections::Disposition;
		use aidash_domain::provider_credentials::Provider;
		let (service, pin) = self
			.plan(
				outside,
				context,
				Provider::Chatgpt.base_url(),
				Provider::Chatgpt.id(),
			)
			.await?;
		match disposition {
			Disposition::RefreshThenReconnect => service.refresh_rejected_with(outside, pin).await,
			Disposition::MarkIneligible => service
				.mark_ineligible_with(outside, pin)
				.await
				.map(|()| false),
			Disposition::Fail(_) | Disposition::Transient => Ok(false),
		}
	}
}
impl AdmittedAccess {
	async fn permit_source(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
		endpoint: &str,
		source: &aidash_application::provider_access::Source,
	) -> Result<aidash_domain::data_protection::DataProtection> {
		use aidash_application::provider_access::Source;
		use aidash_domain::data_protection::Destination;
		let policy = super::data_protection::current(outside, &self.store, context).await?;
		let destination = match source {
			Source::Plan { .. } => {
				self.store
					.plan_service()
					.map_err(aidash_domain::plan_connections::Failure::from)?;
				Destination::PlanConnection
			}
			Source::Tenant { .. } => Destination::OpenRouter,
			Source::Keyless => self.store.keyless.data_protection_destination(endpoint)?,
		};
		policy.permits(destination)?;
		Ok(policy)
	}

	fn tenant(&self) -> Result<aidash_application::provider_access::TenantAccess> {
		let service = self
			.store
			.provider_credentials
			.as_ref()
			.ok_or_else(|| Error::Invalid("Secret Store is not configured".into()))?;
		Ok(aidash_application::provider_access::TenantAccess {
			keyless: self.store.keyless.clone(),
			repository: service.repository.clone(),
			reader: self.store.provider_key_material_reader.clone(),
			issuer: self.store.capability_issuer.clone(),
		})
	}
	/// The Plan Connection admission pinned for the Run. A Plan Connection
	/// serves only a Run's own inference: never maintenance, and never a
	/// Decision Attempt, which uses the Tenant's OpenRouter binding (ADR 0041).
	async fn plan(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
		endpoint: &str,
		provider: &str,
	) -> Result<(
		std::sync::Arc<aidash_application::plan_connections::Service>,
		aidash_domain::plan_connections::Pin,
	)> {
		use aidash_domain::plan_connections::Failure;
		let provider = aidash_domain::provider_credentials::Provider::plan(provider)?;
		let Some(run) = context.run else {
			return Err(aidash_application::Error::Plan(Failure::NotAdmitted));
		};
		if context.maintenance.is_some() || context.is_decision() {
			return Err(aidash_application::Error::Plan(Failure::NotAdmitted));
		}
		if endpoint != provider.base_url() {
			return Err(Error::Invalid(
				"a Plan Connection serves only its Provider Catalog endpoint".into(),
			));
		}
		let service = self.store.plan_service().map_err(Failure::from)?.clone();
		let pin = super::plan_connections::pinned(
			outside,
			&self.store.control_pool,
			&context.tenant,
			run,
			provider,
		)
		.await?;
		Ok((service, pin))
	}
	/// The call scope with the Run's admitted Provider Credential pin. Runless
	/// maintenance and a Run's Decision Attempts use the Tenant's current
	/// binding, never the Run's admitted inference pin (ADR 0041).
	async fn scoped(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &aidash_application::provider_access::Context,
		provider: &str,
	) -> Result<aidash_application::provider_access::Context> {
		let Some(run) = context.run.filter(|_| !context.is_decision()) else {
			return Ok(context.clone());
		};
		let scope = aidash_application::tenancy::TenancyScope::tenant(&context.tenant)?;
		let credential_id = self
			.store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				pinned_credential_id(tx.as_mut(), &context.tenant, run, provider).await
			})
			.await?
			.ok_or_else(|| Error::ProviderUnbound {
				provider: provider.to_owned(),
			})?;
		Ok(aidash_application::provider_access::Context {
			provider_credential_id: Some(credential_id),
			..context.clone()
		})
	}
}

pub(crate) type PreloadedEmbeddingProviders = (
	Vec<aidash_application::embedding::EmbeddingRef>,
	std::collections::BTreeSet<String>,
);

/// Reads the Tenant's active and pending embedding references without locking
/// so callers can include them in an earlier sorted `Registry` (1300) lock pass.
pub(crate) async fn tenant_embedding_refs(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> crate::Result<Vec<aidash_application::embedding::EmbeddingRef>> {
	if tenant.is_empty() {
		return Ok(Vec::new());
	}
	let settings = super::embedding_settings::read(tx, tenant).await?;
	Ok(std::iter::once(settings.active)
		.chain(settings.pending)
		.collect())
}

/// Validates a locked embedding definition and returns its Provider Credential
/// provider, if any.
pub(crate) fn embedding_provider_of(
	entry: &aidash_domain::registry::Entry,
) -> crate::Result<Option<String>> {
	if entry.kind != "embedding" {
		return Err(crate::Error::Invalid(
			"choose a registered embedding definition".into(),
		));
	}
	let config: aidash_domain::semantic::EmbeddingConfig =
		serde_json::from_value(entry.config.clone())?;
	if let Some(provider) = config.provider_credential {
		aidash_domain::provider_credentials::validate_source(
			&config.endpoint,
			&config.provider,
			Some(&provider),
		)?;
		Ok(Some(provider))
	} else {
		Ok(None)
	}
}

#[allow(clippy::too_many_arguments)] // Keep preloaded embedding providers explicit so Registry (1300) is not locked late.
pub(crate) async fn admit_thread_with_preloaded(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	thread: Uuid,
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	configured: bool,
	floor: aidash_domain::data_protection::Floor,
	keyless: &aidash_application::provider_access::KeylessAccess,
	plan: PlanAdmission,
	preloaded_embedding: Option<&PreloadedEmbeddingProviders>,
) -> crate::Result<()> {
	use reinhardt::query::{Alias, ExprTrait};
	let (sql, values) = Query::select()
		.column(Alias::new("tenant"))
		.from(Alias::new("authorization_threads"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.build(PostgresQueryBuilder);
	let row = tx.fetch_optional(&sql, convert_values(values)).await?;
	let tenant = match row {
		Some(row) => row
			.get::<String>("tenant")
			.map_err(reinhardt::core::exception::Error::from)?,
		None => String::new(),
	};
	let selected = selected_providers(snapshot)?;
	permit_selected(tx, &tenant, floor, keyless, &selected).await?;
	if plan == PlanAdmission::Refused {
		refuse_plans(&selected)?;
	}
	let mut providers = selected.credentials;
	// Thread retrieval is another admitted provider consumer, even when the
	// Agent's own Model uses an environment source. Lock the index generation
	// with the Run admission so configuration cannot change while pins are made.
	if let Some(index) =
		crate::apps::knowledge::models::SemanticIndexe::locked(tx, thread, false).await?
	{
		let spec = index.configuration()?;
		let built_in = spec.embedding == aidash_application::embedding::default_embedding_config();
		if spec.enabled
			&& let Some(provider) = spec.embedding.provider_credential
		{
			if index.tenant != tenant {
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			aidash_domain::provider_credentials::validate_source(
				&spec.embedding.endpoint,
				&spec.embedding.provider,
				Some(&provider),
			)?;
			if built_in {
				// New Tenants can admit Runs before connecting the default
				// embedding provider. Searches still require an admitted pin.
				providers
					.entry(provider)
					.or_insert(PinRequirement::DefaultThread);
			} else {
				providers.insert(provider, PinRequirement::Required);
			}
		}
	}
	// Drive search embeds its query with the Tenant Embedding Model, whatever
	// the Agent's own model uses (#1476). The pending model is pinned too, so
	// search keeps working if an Embedding Switch is promoted during the Run.
	for provider in
		tenant_embedding_providers_with_preloaded(tx, &tenant, preloaded_embedding).await?
	{
		providers
			.entry(provider)
			.or_insert(PinRequirement::DriveOnly);
	}
	admit_providers(tx, run, &tenant, providers, configured).await
}

/// The Provider Credential providers of the Tenant's active and pending
/// embedding models. A model that is not registered or has no Provider
/// Credential contributes nothing.
async fn tenant_embedding_providers_with_preloaded(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	preloaded: Option<&PreloadedEmbeddingProviders>,
) -> crate::Result<std::collections::BTreeSet<String>> {
	use super::embedding_settings::lock_tenant;
	use crate::database::lock_order::LockMode;
	if tenant.is_empty() {
		return Ok(Default::default());
	}
	// Share the lock a switch takes, so the pinned models are one generation.
	match lock_tenant(tx, tenant, LockMode::KeyShare).await {
		Ok(()) => {}
		// A Tenant without a row has no embedding settings to pin; the pins
		// are optional, so this never refuses the Run.
		Err(crate::Error::NotFound(_)) => return Ok(Default::default()),
		Err(error) => return Err(error),
	}
	let refs = tenant_embedding_refs(tx, tenant).await?;
	if let Some((preloaded_refs, providers)) = preloaded {
		if &refs == preloaded_refs {
			return Ok(providers.clone());
		}
		return Err(crate::Error::Conflict(
			"tenant embedding settings changed during claim".into(),
		));
	}
	embedding_providers(tx, tenant, &refs).await
}

/// The Provider Credential providers of `refs`, whose definitions (1300) stay
/// locked. An admission with a finished Binding snapshot reads them before it
/// locks the Task.
pub(crate) async fn embedding_providers(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	refs: &[aidash_application::embedding::EmbeddingRef],
) -> crate::Result<std::collections::BTreeSet<String>> {
	use super::embedding_settings::embedding_config;
	let mut refs: Vec<_> = refs.iter().collect();
	refs.sort_by_key(|reference| format!("{}@{}", reference.id, reference.version));
	refs.dedup_by_key(|reference| format!("{}@{}", reference.id, reference.version));
	let mut providers = std::collections::BTreeSet::new();
	for reference in refs {
		match embedding_config(tx, tenant, reference).await {
			Ok(config) => {
				if let Some(provider) = config.provider_credential {
					aidash_domain::provider_credentials::validate_source(
						&config.endpoint,
						&config.provider,
						Some(&provider),
					)?;
					providers.insert(provider);
				}
			}
			Err(crate::Error::NotFound(_)) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(providers)
}

async fn permit_selected(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	floor: aidash_domain::data_protection::Floor,
	origins: &aidash_application::provider_access::KeylessAccess,
	selected: &Selected,
) -> crate::Result<()> {
	use aidash_domain::data_protection::Destination;
	let policy = super::data_protection::stored(tx, tenant)
		.await?
		.with_floor(floor);
	for endpoint in &selected.keyless {
		policy.permits(origins.data_protection_destination(endpoint)?)?;
	}
	if !selected.plans.is_empty() {
		if floor.forbid_plan_connections {
			return Err(crate::Error::Plan(
				aidash_domain::plan_connections::Unavailable::ForbiddenByDeployment.into(),
			));
		}
		policy.permits(Destination::PlanConnection)?;
	}
	Ok(())
}
