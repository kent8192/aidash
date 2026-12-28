//! Original embedding lookups and ORM accounting retain both transaction boundaries.
use crate::{
	Error,
	apps::{
		execution::generation::models::{
			GenerationBudget, GenerationEmbeddingUsage, usage_reservations::EmbeddingAttempt,
		},
		identity::repositories::catalog::NativeCatalog,
	},
	authorization::access::PinnedAuthority,
	database::native::Transaction,
};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	generation::embedding::{authorize_for_search, charged},
	ports::{
		catalog::CatalogScope,
		generation::{
			embedding::{GenerationEmbeddingAuthority, GenerationEmbeddingRepository},
			publication::GenerationLive,
		},
	},
};
use aidash_domain::{
	generation::{
		embedding::{Attempt, Origin},
		policy::Spec,
		requests::Request,
	},
	registry::EntityRef,
	semantic::EmbeddingConfig,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef, Expr, Order, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use uuid::Uuid;

pub(crate) struct NativeEmbeddingAuthority<'a> {
	pub catalog: NativeCatalog<'a>,
}
#[async_trait]
impl GenerationEmbeddingAuthority for NativeEmbeddingAuthority<'_> {
	async fn requests(&mut self, node: &str) -> Result<Vec<Request>> {
		let access = &mut *self.catalog.0;
		let jobs: Vec<Request> = {
			let query_bind_1 = &access.identity.tenant;
			let query_bind_2 = node;
			let query_bind_3 = &access.subjects;
			crate::database::query_as(&Query::select()
			.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
			.from(Alias::new("generation_requests"))
			.and_where(SimpleExpr::CustomWithExpr("(tenant = ? AND (? || '/' || node || '/agents/' || agent_id || '@' || agent_version) = ANY(?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), crate::database::text_array(query_bind_3.to_owned())]))
			.order_by_expr(SimpleExpr::from(Expr::col(Alias::new("id"))), Order::Asc)
			.to_string(PostgresQueryBuilder))
	.fetch_all(&mut **access.tx)
	.await?
		};

		Ok(jobs)
	}
	async fn pinned_policy(&mut self, job: &Request) -> Result<Spec> {
		let access = &mut *self.catalog.0;
		let spec: serde_json::Value = {
			let query_bind_1 = &job.tenant;
			let query_bind_2 = &job.policy_id;
			let query_bind_3 = job.policy_revision;
			crate::database::native::query_scalar(
				&Query::select()
					.expr(SimpleExpr::from(Expr::col(Alias::new("spec"))))
					.from(Alias::new("generation_policy_history"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant = ? AND policy_id = ? AND revision = ?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **access.tx)
			.await?
		};

		serde_json::from_value(spec)
			.map_err(Error::from)
			.map_err(Into::into)
	}
	fn live(&mut self) -> &mut dyn GenerationLive {
		self
	}
	fn catalog(&mut self) -> &mut dyn CatalogScope {
		&mut self.catalog
	}
}
#[async_trait]
impl GenerationLive for NativeEmbeddingAuthority<'_> {
	fn tenant(&self) -> &str {
		&self.catalog.0.identity.tenant
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	fn root_subject(&self) -> Option<&str> {
		Some(&self.catalog.0.identity.subject)
	}
	async fn jobs(&mut self, node: &str, agent: &EntityRef) -> Result<Vec<Request>> {
		super::publication::NativeLive {
			access: &mut *self.catalog.0,
		}
		.jobs(node, agent)
		.await
	}
	async fn policy_enabled(&mut self, job: &Request) -> Result<bool> {
		super::publication::NativeLive {
			access: &mut *self.catalog.0,
		}
		.policy_enabled(job)
		.await
	}
}

/// Who a reservation was approved for, to decide it again where it charges.
pub(crate) struct Approval {
	pub authorities: Vec<PinnedAuthority>,
	pub config: EmbeddingConfig,
	pub optional: bool,
}
impl Approval {
	/// Refuse in `tx` unless every authority still approves exactly `requests`
	/// and `provider`.
	async fn require(
		&self,
		tx: &mut Transaction,
		deployment: &str,
		requests: &[Uuid],
		provider: &EntityRef,
	) -> crate::Result<()> {
		let mut approved = vec![];
		for authority in &self.authorities {
			let decided = authority
				.within(tx, |access| {
					let deployment = deployment.to_owned();
					let config = self.config.clone();
					let optional = self.optional;
					Box::pin(async move {
						authorize_for_search(
							&mut crate::bootstrap::generation_embedding_authority_scope(access),
							&deployment,
							&config,
							optional,
						)
						.await
						.map_err(Into::into)
					})
				})
				.await?;
			approved.extend(decided);
		}
		match charged(approved, deployment)? {
			Some((current, ancestors)) if current == *provider && ancestors == requests => Ok(()),
			_ => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			)),
		}
	}
}

pub(crate) struct NativeEmbeddingRepository {
	pub approval: Approval,
	pub pool: crate::database::native::Pool,
	/// The Tenant scope of the requests this repository reserves.
	pub scope: TenancyScope,
	pub node_id: String,
}
#[async_trait]
impl GenerationEmbeddingRepository for NativeEmbeddingRepository {
	fn node_id(&self) -> &str {
		&self.node_id
	}
	async fn reserve_all(
		&self,
		outside: &mut aidash_application::OutsideTx,
		requests: &[Uuid],
		attempt: &Attempt,
	) -> Result<()> {
		let (purpose, run, entry) = match attempt.origin {
			Origin::Query(run) => ("query", run, None),
			Origin::Index(entry) => ("index", None, Some(entry)),
			Origin::Reference => ("reference", None, None),
			Origin::ReferenceQuery(run) => ("reference", Some(run), None),
		};
		let usage = EmbeddingAttempt {
			id: attempt.id,
			thread: attempt.thread,
			run,
			entry,
			purpose,
			provider: &attempt.provider,
			request_bytes: attempt.request_bytes,
		};
		for authority in &self.approval.authorities {
			authority.preflight(outside).await?;
		}
		let checks = crate::authorization::identity::OriginChecks::credentials(
			outside,
			&self.pool,
			&self.scope,
		)
		.await?;
		self.pool
			.scoped_boxed(outside, &self.scope, move |tx, _within| {
				tx.origins = checks;
				Box::pin(async move {
					// The approval ended with its lease, and the caller sends to
					// the provider as soon as this commits.
					self.approval
						.require(tx, &self.node_id, requests, &attempt.provider)
						.await?;
					for request in requests {
						GenerationBudget::charge_embedding(tx.as_mut(), *request).await?;
						GenerationEmbeddingUsage::reserve(tx.as_mut(), *request, &usage).await?;
					}
					Ok(())
				})
			})
			.await
			.map_err(Into::into)
	}
	async fn report_all(
		&self,
		outside: &mut aidash_application::OutsideTx,
		requests: &[Uuid],
		attempt: Uuid,
		reported: Option<i64>,
	) -> Result<()> {
		self.pool
			.scoped_with(outside, &self.scope, async |tx| {
				for request in requests {
					if let Some(tokens) = reported {
						GenerationBudget::record_tokens(tx.as_mut(), *request, tokens).await?;
					}
					GenerationEmbeddingUsage::report(tx.as_mut(), *request, attempt, reported)
						.await?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
}
