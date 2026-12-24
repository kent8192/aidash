//! Native policy queries and owned authorization transactions.
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	store::Store,
};
use aidash_application::ports::generation::policy::{GenerationPolicies, PolicySession};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	generation::policy::{Policy, Spec},
	identity::Principal,
	registry::EntityRef,
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, JoinType, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SelectStatement, SimpleExpr, TableRef,
};
use serde_json::{Value, json};

pub(crate) struct NativePolicies {
	pub store: Store,
	pub actor: Actor,
	pub principal: Principal,
}
struct Session<'a> {
	configured: bool,
	node: String,
	access: &'a mut Access,
}
impl Session<'_> {
	fn tx(&mut self) -> &mut crate::database::native::Transaction {
		&mut self.access.tx
	}
}
#[async_trait]
impl GenerationPolicies for NativePolicies {
	fn principal(&self) -> &Principal {
		&self.principal
	}
	async fn ids(&self, tenant: &str) -> aidash_application::Result<Vec<String>> {
		let ids: Vec<String> = {
			let query_bind_1 = &tenant;
			crate::database::native::query_scalar(
				&Query::select()
					.expr(SimpleExpr::from(Expr::col(Alias::new("id"))))
					.from(Alias::new("generation_policies"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.order_by_expr(SimpleExpr::from(Expr::col(Alias::new("id"))), Order::Asc)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(self.store.pool.in_scope(&TenancyScope::tenant(tenant)?))
			.await?
		};

		Ok(ids)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		scope: &'o TenancyScope,
		exclusive: bool,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn PolicySession,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<
					's,
					aidash_application::Result<()>,
				> + Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<()>> {
		// Generation Policies are Tenant settings: only a Subject manages them (#484).
		let Actor::Subject(identity) = &self.actor else {
			return Box::pin(async {
				Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				))
			});
		};
		match identity.tenancy() {
			Ok(actual) if actual == *scope => {}
			Ok(_) => {
				return Box::pin(async {
					Err(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					))
				});
			}
			Err(error) => return Box::pin(async move { Err(error.into()) }),
		}
		let store = &self.store;
		let configured = store.provider_credentials.is_some();
		let node = store.deployment.to_string();
		let fut = Access::scoped_boxed_change(
			outside,
			store,
			identity,
			exclusive.then_some(["generation.manage"].as_slice()),
			move |access, _within| {
				Box::pin(async move {
					let mut session = Session {
						configured,
						node,
						access,
					};
					work(&mut session, std::marker::PhantomData)
						.await
						.map_err(Error::from)
				})
			},
		);
		Box::pin(async move { fut.await.map_err(Into::into) })
	}
}
#[async_trait]
impl PolicySession for Session<'_> {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> aidash_application::Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let node = self.node.clone();
		let configured = self.configured;
		crate::apps::registry::repositories::bindings::preview(
			&mut **self.tx(),
			&node,
			entry,
			configured,
		)
		.await
	}
	async fn decide(&mut self, id: &str, action: &str) -> aidash_application::Result<bool> {
		let access = &mut self.access;
		access
			.decide(&crate::generation::resource(access, id), action)
			.await
			.map_err(Into::into)
	}
	async fn may_use_secret(&mut self, name: &str) -> aidash_application::Result<bool> {
		let access = &mut self.access;
		let secret = access.resource("secret", name, json!({"name": name}));
		access
			.decide(
				&secret,
				aidash_domain::identity::tenant_administration::SECRET_USE,
			)
			.await
			.map_err(Into::into)
	}
	async fn bundle(&mut self, tenant: &str) -> aidash_application::Result<Value> {
		let tx = self.tx();
		let document: Value = {
			let mut query = Query::select();
			query
				.expr(SimpleExpr::from(Expr::col(Alias::new("document"))))
				.from(Alias::new("authorization_bundles"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())));
			crate::database::lock_order::scalar_optional(
				tx.as_mut(),
				crate::database::lock_order::LockResource::AuthorizationBundles,
				vec![crate::database::lock_order::LockKey::Text(
					tenant.to_owned(),
				)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await?
		}
		.ok_or_else(|| Error::NotFound("authorization policy".into()))?;

		Ok(document)
	}
	async fn previous(
		&mut self,
		tenant: &str,
		id: &str,
		expected: i64,
	) -> aidash_application::Result<Option<Value>> {
		let tx = self.tx();
		let previous: Option<Value> = {
			let query_bind_1 = tenant;
			let query_bind_2 = id;
			let query_bind_3 = expected;
			crate::database::native::query_scalar(
				&Query::select()
					.expr(SimpleExpr::from(Expr::col(Alias::new("spec"))))
					.from(Alias::new("generation_policies"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant = ? AND id = ? AND revision = ?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?
		};

		Ok(previous)
	}
	async fn approved(
		&mut self,
		tenant: &str,
		reference: &EntityRef,
	) -> aidash_application::Result<Option<Value>> {
		if let Some(expected) =
			crate::bootstrap::system_declaration(&self.node, &reference.id, &reference.version)?
			&& crate::apps::identity::repositories::execution_settings::tool_disabled(
				&mut **self.tx(),
				tenant,
				&expected,
			)
			.await?
		{
			return Ok(None);
		}
		if aidash_application::registry::system::builtin_reference(reference) {
			let node = self.node.clone();
			let entry = crate::apps::registry::repositories::bindings::system_definition(
				&mut **self.tx(),
				&node,
				reference,
			)
			.await?;
			return Ok(Some(serde_json::to_value(entry)?));
		}
		if aidash_application::registry::system::app_tool_reference(&reference.id) {
			// A built-in app's tool needs no approval, whichever release stored it.
			let stored = crate::apps::registry::models::Definition::read_in(
				&mut **self.tx(),
				&reference.id,
				&reference.version,
			)
			.await;
			match stored {
				Ok(entry) => {
					if aidash_application::registry::system::is_builtin_app_tool(&entry) {
						return Ok(Some(serde_json::to_value(entry)?));
					}
				}
				Err(crate::Error::NotFound(_)) => {}
				Err(error) => return Err(error.into()),
			}
		}
		let tx = self.tx();
		let metadata: Option<Value> = {
			let mut query = Query::select();
			query
				.expr(SimpleExpr::from(Expr::col((
					Alias::new("r"),
					Alias::new("metadata"),
				))))
				.from_as(Alias::new("authorization_catalog"), Alias::new("c"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("registry"), Alias::new("r")),
					Expr::cust("r.tenant = c.tenant AND r.id = c.entry_id AND r.version = c.entry_version"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(c.tenant = ? AND c.entry_id = ? AND c.entry_version = ? AND c.enabled AND c.node = (SELECT n.name FROM nodes n WHERE n.tenant = c.tenant AND n.is_default))"
						.to_owned(),
					vec![
						Expr::value(tenant.to_owned()).into(),
						Expr::value(reference.id.clone()).into(),
						Expr::value(reference.version.clone()).into(),
					],
				));
			let resource = crate::database::lock_order::LockResource::AuthorizationCatalog;
			let keys = vec![crate::database::lock_order::LockKey::Text(format!(
				"{tenant}:{}:{}",
				reference.id, reference.version
			))];
			// The template's bindings may have locked later tables already.
			let behavior =
				crate::database::lock_order::late_in(tx.as_mut(), resource, &keys).await?;
			crate::database::lock_order::query_optional(
				tx.as_mut(),
				resource,
				keys,
				crate::database::lock_order::LockMode::Share,
				behavior,
				query,
				Some(&["c"]),
			)
			.await?
			.map(|row| row.try_get("metadata"))
			.transpose()?
		};

		Ok(metadata)
	}
	async fn compare_and_set(
		&mut self,
		tenant: &str,
		id: &str,
		expected: i64,
		spec: &Spec,
	) -> aidash_application::Result<Option<i64>> {
		let tx = self.tx();
		let revision: Option<i64> = if expected == 0 {
			{
				let query_bind_1 = tenant;
				let query_bind_2 = id;
				let query_bind_3 = json!(spec);
				crate::database::native::query_scalar(
					&Query::insert()
						.into_table(Alias::new("generation_policies"))
						.columns([
							Alias::new("tenant"),
							Alias::new("id"),
							Alias::new("revision"),
							Alias::new("spec"),
						])
						.from_subquery(
							Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								))
								.expr(Expr::cust("1"))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_3.to_owned()).into()],
								))
								.to_owned(),
						)
						.on_conflict(
							OnConflict::columns(["tenant", "id"])
								.do_nothing()
								.to_owned(),
						)
						.returning_exprs([SimpleExpr::from(Expr::col(Alias::new("revision")))])
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?
			}
		} else {
			{
				let query_bind_1 = tenant;
				let query_bind_2 = id;
				let query_bind_3 = expected;
				let query_bind_4 = json!(spec);
				crate::database::native::query_scalar(
					&Query::update()
						.table(Alias::new("generation_policies"))
						.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
						.value_expr(
							Alias::new("spec"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_4.to_owned()).into()],
							),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(tenant = ? AND id = ? AND revision = ?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.returning_exprs([SimpleExpr::from(Expr::col(Alias::new("revision")))])
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?
			}
		};

		Ok(revision)
	}
	async fn history(
		&mut self,
		tenant: &str,
		id: &str,
		revision: i64,
		spec: &Spec,
		actor: &str,
	) -> aidash_application::Result<()> {
		let tx = self.tx();

		{
			let query_bind_1 = tenant;
			let query_bind_2 = id;
			let query_bind_3 = revision;
			let query_bind_4 = json!(spec);
			let query_bind_5 = actor;
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("generation_policy_history"))
					.columns([
						Alias::new("tenant"),
						Alias::new("policy_id"),
						Alias::new("revision"),
						Alias::new("spec"),
						Alias::new("actor"),
					])
					.from_subquery(
						Query::select()
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							))
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							))
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_3.to_owned()).into()],
							))
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_4.to_owned()).into()],
							))
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_5.to_owned()).into()],
							))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?
		};

		Ok(())
	}
	async fn load(
		&mut self,
		tenant: &str,
		id: &str,
		exclusive: bool,
	) -> aidash_application::Result<Policy> {
		load(self.tx(), tenant, id, exclusive)
			.await
			.map_err(Into::into)
	}
}

pub(crate) async fn load(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	id: &str,
	exclusive: bool,
) -> Result<Policy> {
	let row = crate::database::lock_order::query_optional(
		tx.as_mut(),
		crate::database::lock_order::LockResource::GenerationPolicies,
		vec![crate::database::lock_order::LockKey::Text(format!(
			"{tenant}:{id}"
		))],
		if exclusive {
			crate::database::lock_order::LockMode::Update
		} else {
			crate::database::lock_order::LockMode::Share
		},
		None,
		row_of(tenant, id),
		None,
	)
	.await?;
	decode(tenant, id, row)
}

/// [`load`] without holding the row.
pub(crate) async fn read(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	id: &str,
) -> Result<Policy> {
	let row = crate::database::native::query(&row_of(tenant, id).to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **tx)
		.await?;
	decode(tenant, id, row)
}

fn row_of(tenant: &str, id: &str) -> SelectStatement {
	let mut query = Query::select();
	query
		.expr(SimpleExpr::from(Expr::col(Alias::new("revision"))))
		.expr(SimpleExpr::from(Expr::col(Alias::new("spec"))))
		.expr(SimpleExpr::from(Expr::col(Alias::new("generated_count"))))
		.expr(SimpleExpr::from(Expr::col(Alias::new(
			"allocated_embedding_calls",
		))))
		.from(Alias::new("generation_policies"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("id").eq(Expr::value(id.to_owned())));
	query
}

fn decode(tenant: &str, id: &str, row: Option<crate::database::native::Row>) -> Result<Policy> {
	let row = row.ok_or_else(|| Error::NotFound("generation policy".into()))?;
	let revision: i64 = row.try_get("revision")?;
	let spec: Value = row.try_get("spec")?;
	let generated_count: i64 = row.try_get("generated_count")?;
	let allocated_embedding_calls: i64 = row.try_get("allocated_embedding_calls")?;
	Ok(Policy {
		tenant: tenant.into(),
		id: id.into(),
		revision,
		spec: serde_json::from_value(spec)?,
		generated_count,
		allocated_embedding_calls,
	})
}
