//! Mapping statements retain policy-before-credential locks, revision fences and control-pool revocation.
use crate::apps::identity::models::TenantAdministrator;
use crate::apps::identity::repositories::node_registrations as registrations;
use crate::apps::identity::serializers::peer::PeerMapping;
use crate::{
	Result as NativeResult,
	authorization::{Authorization, access::Access, identity::SubjectIdentity},
	database::visibility::VisibilityEpoch,
	federation::Federation,
};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	ports::authorization::peer::mappings::{MappingAccess, MappingRepository, MappingWrite},
};
use aidash_domain::identity::peer_mapping::{Mapping, PeerMappingInput};
use aidash_domain::nodes::{DeploymentId, NodeAddress, NodeName};
use aidash_domain::tenancy::TenantName;
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;
pub(crate) struct Repository<'a> {
	pub runtime: &'a Federation,
	/// The Tenant Administrator writing through its Mapping; none for a
	/// Deployment Administrator.
	pub administrator: Option<Arc<TenantAdministrator>>,
}
pub(crate) struct WriteScope<'a> {
	tx: &'a mut crate::database::native::Transaction,
	administrator: Option<Arc<TenantAdministrator>>,
	actor: String,
}
pub(crate) struct AccessScope<A = Box<Access>> {
	pub access: A,
}
pub(crate) async fn resolved_in(
	db: impl crate::database::native::Executor,
	tenant: &TenantName,
	node: &NodeName,
	source: &NodeAddress,
	subject: &str,
) -> NativeResult<Option<Mapping>> {
	use reinhardt::query::ExprTrait as _;
	let row: Option<PeerMapping> = crate::database::native::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("authorization_peer_mappings"))
			.and_where(Expr::col("tenant").eq(tenant.as_str()))
			.and_where(Expr::col("node").eq(node.as_str()))
			.and_where(Expr::col("source_node").eq(source.to_string()))
			.and_where(Expr::col("source_subject").eq(subject))
			.and_where(Expr::col("enabled").eq(true))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(db)
	.await?;
	row.map(Mapping::try_from).transpose()
}

pub(crate) async fn credential_subject_in(
	db: impl crate::database::native::Executor,
	mapping: &Mapping,
) -> NativeResult<Option<String>> {
	use reinhardt::query::ExprTrait as _;
	crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("subject"))
			.from(Alias::new("authorization_credentials"))
			.and_where(Expr::col("id").eq(Expr::value(mapping.credential_id)))
			.and_where(Expr::col("tenant").eq(mapping.tenant.as_str()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(db)
	.await
}

#[async_trait]
impl MappingRepository for Repository<'_> {
	fn deployment(&self) -> &DeploymentId {
		&self.runtime.config.deployment
	}
	fn with_write<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		scope: &'o TenancyScope,
		enabled: bool,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn MappingWrite,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			let _visibility = if enabled {
				Some(
					VisibilityEpoch::begin_for(outside, &self.runtime.store, "peer_mapping")
						.await?,
				)
			} else {
				None
			};
			let pool = if enabled {
				&self.runtime.store.pool
			} else {
				&self.runtime.store.control_pool
			};
			let administrator = self.administrator.clone();
			let actor = administrator
				.as_ref()
				.map_or("deployment_administrator".to_owned(), |administrator| {
					format!("oidc:{}", administrator.identity_id)
				});
			let checks =
				crate::authorization::identity::OriginChecks::credentials(outside, pool, scope)
					.await?;
			pool.scoped_boxed(outside, scope, move |tx, _within| {
				tx.origins = checks;
				Box::pin(async move {
					if !enabled {
						crate::transactions::authority::control(tx).await?;
					}
					let mut writer = WriteScope {
						tx,
						administrator,
						actor,
					};
					work(&mut writer, std::marker::PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
	}
	async fn resolved(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		node: &NodeName,
		source: &NodeAddress,
		subject: &str,
	) -> Result<Option<Mapping>> {
		resolved_in(
			self.runtime
				.store
				.pool
				.in_scope_with(outside, &TenancyScope::Tenant(tenant.clone())),
			tenant,
			node,
			source,
			subject,
		)
		.await
		.map_err(Into::into)
	}
	async fn credential_subject(
		&self,
		outside: &mut aidash_application::OutsideTx,
		mapping: &Mapping,
	) -> Result<Option<String>> {
		credential_subject_in(
			self.runtime
				.store
				.pool
				.in_scope_with(outside, &TenancyScope::tenant(&mapping.tenant)?),
			mapping,
		)
		.await
		.map_err(Into::into)
	}
	fn with_access<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		mapping: Mapping,
		subject: String,
		exclusive: bool,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn MappingAccess,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: mapping.credential_id,
			tenant: mapping.tenant.clone(),
			subject,
		};
		let node = mapping.node.clone();
		let store = &self.runtime.store;
		Box::pin(async move {
			Access::scoped_boxed_exclusive(
				outside,
				store,
				&identity,
				exclusive,
				move |access, within| {
					access.set_node(node);
					Box::pin(async move {
						let mut scope = AccessScope { access };
						work(&mut scope, within).await.map_err(crate::Error::from)
					})
				},
			)
			.await
			.map_err(Into::into)
		})
	}
	fn with_subject<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		tenant: TenantName,
		subject: String,
		exclusive: bool,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn MappingAccess,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let store = &self.runtime.store;
		Box::pin(async move {
			Access::scoped_boxed_subject(
				outside,
				store,
				tenant.as_str(),
				&subject,
				exclusive,
				move |access, within| {
					Box::pin(async move {
						let mut scope = AccessScope { access };
						work(&mut scope, within).await.map_err(crate::Error::from)
					})
				},
			)
			.await
			.map_err(Into::into)
		})
	}
}
#[async_trait]
impl MappingWrite for WriteScope<'_> {
	async fn policy(&mut self, tenant: &str) -> Result<()> {
		Authorization::load(&mut *self.tx, tenant)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn credential_subject(&mut self, tenant: &str, id: Uuid) -> Result<Option<String>> {
		let result: NativeResult<Option<String>> = async {
			use reinhardt::query::ExprTrait;
			crate::database::lock_order::scalar_optional(
				&mut *self.tx,
				crate::database::lock_order::LockResource::AuthorizationCredentials,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Share,
				None,
				Query::select()
					.expr(SimpleExpr::from(Expr::col(Alias::new("subject"))))
					.from(Alias::new("authorization_credentials"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_owned(),
			)
			.await
		}
		.await;
		result.map_err(Into::into)
	}
	/// A Tenant Administrator sets a Peer Mapping under `peer_mapping.update`,
	/// and enables one only to a credential it could issue itself now.
	async fn authorize(
		&mut self,
		tenant: &str,
		input: &PeerMappingInput,
		subject: &str,
	) -> Result<()> {
		if input.enabled || input.expected_revision == 0 {
			let snapshot = Authorization::load(&mut *self.tx, tenant).await?;
			let local = snapshot.bundle.subjects.get(subject).ok_or(
				aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				),
			)?;
			if local.kind != aidash_domain::policy::SubjectKind::User
				&& local.node.as_ref() != Some(&input.node)
			{
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			crate::apps::identity::repositories::nodes::require_live(
				&mut **self.tx,
				tenant,
				input.node.as_str(),
			)
			.await?;
		}
		let Some(administrator) = self.administrator.clone() else {
			return Ok(());
		};
		let result: NativeResult<()> = async {
			let snapshot = administrator.lock(&mut *self.tx, false).await?;
			administrator
				.require(
					&mut *self.tx,
					&snapshot,
					aidash_domain::identity::tenant_administration::PEER_MAPPING_UPDATE,
					&format!("{}/{}", input.source_node, input.source_subject),
					json!({"node": input.node.as_str(), "source_node": input.source_node.to_string(), "subject": subject, "tenant": tenant}),
				)
				.await?;
			if input.enabled {
				administrator
					.require_issuable(&mut *self.tx, &snapshot, subject)
					.await?;
			}
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	/// A mapped peer acts with an exportable credential only: never a
	/// Mapping's own, and never one a member issued for itself, which would
	/// let someone outside the Deployment act as that person.
	async fn enabled_registration(
		&mut self,
		tenant: &str,
		node: &NodeName,
		source: &NodeAddress,
	) -> Result<()> {
		registrations::get_locked(&mut *self.tx, tenant, node.as_str(), source, true)
			.await?
			.filter(|registration| registration.enabled)
			.map(|_| ())
			.ok_or(aidash_application::Error::Unauthorized)
	}
	async fn exportable(&mut self, tenant: &str, id: Uuid) -> Result<()> {
		let exportable: Option<i32> = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("1"))
				.from(Alias::new("authorization_credentials"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(tenant = ? AND id = ? AND issued_by <> 'dashboard-oidc' AND mapping_id IS NULL)"
						.to_owned(),
					vec![
						Expr::value(tenant.to_owned()).into(),
						Expr::value(id).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.tx)
		.await
		.map_err(aidash_application::Error::from)?;
		if exportable.is_none() {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Ok(())
	}
	async fn lock_credential(&mut self, tenant: &str, id: Uuid, subject: &str) -> Result<()> {
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: id,
			tenant: tenant.into(),
			subject: subject.into(),
		};
		identity
			.lock_with_mode(&mut *self.tx, false)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn insert(&mut self, tenant: &str, input: &PeerMappingInput) -> Result<Option<Mapping>> {
		let result: NativeResult<Option<PeerMapping>> = async {
			crate::database::native::query_as(
				&Query::insert()
					.into_table(Alias::new("authorization_peer_mappings"))
					.columns(
						[
							"tenant",
							"node",
							"source_node",
							"source_subject",
							"credential_id",
							"enabled",
							"revision",
							"actor",
						]
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(tenant.to_owned()),
						Expr::value(input.node.as_str().to_owned()),
						Expr::value(input.source_node.to_string()),
						Expr::value(input.source_subject.clone()),
						Expr::value(input.credential_id),
						Expr::value(input.enabled),
						Expr::value(1_i64),
						Expr::value(self.actor.clone()),
					])
					.on_conflict(
						OnConflict::columns(
							["tenant", "node", "source_node", "source_subject"].map(Alias::new),
						)
						.do_nothing()
						.to_owned(),
					)
					.returning_all()
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **self.tx)
			.await
		}
		.await;
		result
			.and_then(|row| row.map(Mapping::try_from).transpose())
			.map_err(Into::into)
	}
	async fn update(&mut self, tenant: &str, input: &PeerMappingInput) -> Result<Option<Mapping>> {
		let result: NativeResult<Option<PeerMapping>> = async {
			crate::database::native::query_as(
				&Query::update()
					.table(Alias::new("authorization_peer_mappings"))
					.value_expr(Alias::new("credential_id"), Expr::value(input.credential_id))
					.value_expr(Alias::new("enabled"), Expr::value(input.enabled))
					.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
					.value_expr(Alias::new("actor"), Expr::value(self.actor.clone()))
					.value_expr(Alias::new("updated_at"), Expr::cust("CLOCK_TIMESTAMP()"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant = ? AND node = ? AND source_node = ? AND source_subject = ? AND revision = ?)"
							.to_owned(),
						vec![
							Expr::value(tenant.to_owned()).into(),
							Expr::value(input.node.as_str().to_owned()).into(),
							Expr::value(input.source_node.to_string()).into(),
							Expr::value(input.source_subject.clone()).into(),
							Expr::value(input.expected_revision).into(),
						],
					))
					.returning_all()
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **self.tx)
			.await
		}
		.await;
		result
			.and_then(|row| row.map(Mapping::try_from).transpose())
			.map_err(Into::into)
	}
	async fn history(&mut self, mapping: &Mapping) -> Result<()> {
		let result: NativeResult<()> = async {
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("authorization_peer_mapping_history"))
					.columns(
						[
							"tenant",
							"node",
							"source_node",
							"source_subject",
							"credential_id",
							"enabled",
							"revision",
							"actor",
						]
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(mapping.tenant.clone()),
						Expr::value(mapping.node.as_str().to_owned()),
						Expr::value(mapping.source_node.to_string()),
						Expr::value(mapping.source_subject.clone()),
						Expr::value(mapping.credential_id),
						Expr::value(mapping.enabled),
						Expr::value(mapping.revision),
						Expr::value(self.actor.clone()),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **self.tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl<A: std::ops::DerefMut<Target = Access> + Send> MappingAccess for AccessScope<A> {
	async fn current(
		&mut self,
		tenant: &TenantName,
		node: &NodeName,
		source: &NodeAddress,
		subject: &str,
	) -> Result<Option<Mapping>> {
		if !crate::database::lock_order::gateway_found_late(
			&mut **self.access.tx,
			crate::database::lock_order::GatewayLock::PeerMapping {
				node: node.as_str().to_owned(),
				source: source.to_string(),
				subject: subject.to_owned(),
			},
		)
		.await?
		{
			return Ok(None);
		}
		resolved_in(&mut **self.access.tx, tenant, node, source, subject)
			.await
			.map_err(Into::into)
	}
	async fn registered(
		&mut self,
		tenant: &TenantName,
		node: &NodeName,
		source: &NodeAddress,
	) -> Result<bool> {
		registrations::get_locked(
			&mut *self.access.tx,
			tenant.as_str(),
			node.as_str(),
			source,
			true,
		)
		.await
		.map(|registration| registration.is_some_and(|registration| registration.enabled))
		.map_err(Into::into)
	}
	fn environment(&mut self) -> &mut Value {
		self.access.environment_mut()
	}
	fn context(&mut self) -> &mut Value {
		&mut self.access.context
	}
}
