//! Borrowed source readers keep exact Query trees, row locks and Deployment Administrator visibility adapters.
use super::access::Lease;
use crate::{Error, Result as NativeResult};
use aidash_application::{Result, ports::semantic::visibility::SemanticDisclosureScope};
use aidash_domain::{Message, policy::Resource};
use async_trait::async_trait;
use reinhardt::query::{Expr, SimpleExpr};
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct Disclosure<'a, 'scope> {
	pub lease: &'a mut Lease<'scope>,
}
#[async_trait]
impl SemanticDisclosureScope for Disclosure<'_, '_> {
	async fn unit(&mut self, id: Uuid, thread: Uuid) -> Result<Option<String>> {
		match super::units::text(self.lease, id, thread).await {
			Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) => Ok(None),
			result => result.map_err(Into::into),
		}
	}
	fn scoped(&self) -> bool {
		!matches!(
			self.lease,
			Lease::WithoutSubject(_)
				| Lease::BorrowedWithoutSubject(_)
				| Lease::ProofWithoutSubject(_)
				| Lease::BorrowedProofWithoutSubject(_)
		)
	}
	async fn deployment_administrator_visible(&mut self, thread: Uuid) -> Result<bool> {
		crate::authorization::remote::deployment_administrator::visible(self.lease.tx(), thread)
			.await
			.map_err(Into::into)
	}
	async fn thread_resource(&mut self, thread: Uuid) -> Result<Resource> {
		self.lease
			.access()
			.ok_or(Error::Forbidden)?
			.thread(thread)
			.await
			.map_err(Into::into)
	}
	fn resource(&mut self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.lease
			.access()
			.expect("scoped semantic authority")
			.resource(kind, id, attributes)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.lease
			.access()
			.ok_or(Error::Forbidden)?
			.decide(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn message(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Message>> {
		let result: NativeResult<Option<Message>> = async {
			let query_bind_1 = &id;
			let query_bind_2 = thread;
			let mut query = reinhardt::query::Query::select();
			query
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
				))
				.from(reinhardt::query::Alias::new("messages"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ? AND thread_id = ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				));
			let row = crate::database::lock_order::queries::gateway_select_optional(
				self.lease.tx(),
				query,
				crate::database::lock_order::GatewayLock::Message { id, thread }.late(),
			)
			.await?
			.map(|row| <Message as crate::database::Record>::decode(&row))
			.transpose()?;
			Ok(row)
		}
		.await;
		result.map_err(Into::into)
	}

	async fn message_visible(&mut self, row: &Message) -> Result<bool> {
		Box::pin(
			self.lease
				.access()
				.ok_or(Error::Forbidden)?
				.message_visible(row),
		)
		.await
		.map_err(Into::into)
	}
}
