//! Keep the current credential/policy lease through the conversation transaction.
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	domain::Message,
	store::Store,
};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use serde_json::json;

use uuid::Uuid;

/// The lease of a Subject. Threads are Tenant content: a Deployment
/// Administrator holds none (#484).
pub(crate) struct Lease(Box<Access>);

impl Lease {
	pub(crate) fn from_access(access: Access) -> Self {
		Self(Box::new(access))
	}
	pub async fn begin(store: &Store, actor: Actor, thread: Uuid, action: &str) -> Result<Self> {
		Self::begin_with_thread_read(store, actor, thread, action, true).await
	}

	pub async fn begin_message_create(store: &Store, actor: Actor, thread: Uuid) -> Result<Self> {
		Self::begin_with_thread_read(store, actor, thread, "message.create", false).await
	}

	async fn begin_with_thread_read(
		store: &Store,
		actor: Actor,
		thread: Uuid,
		action: &str,
		require_thread_read: bool,
	) -> Result<Self> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		let access = Access::begin(store, &identity).await?;
		Self::authorize(access, thread, action, require_thread_read).await
	}

	pub(crate) async fn authorize(
		mut access: Access,
		thread: Uuid,
		action: &str,
		require_thread_read: bool,
	) -> Result<Self> {
		let result = async {
			let resource = access.thread(thread).await?;
			if require_thread_read || action == "thread.read" {
				access.require(&resource, "thread.read").await?;
			}
			if action != "thread.read" {
				access.require(&resource, action).await?;
			}
			Ok(())
		}
		.await;
		if let Err(error) = result {
			let error = if action == "thread.read" && matches!(error, Error::Forbidden(_)) {
				Error::NotFound("channel unavailable".into())
			} else {
				error
			};
			return access.finish(Err(error)).await;
		}
		Ok(Self(Box::new(access)))
	}

	pub fn tx(&mut self) -> &mut crate::database::native::Transaction {
		&mut self.0.tx
	}

	pub fn access_mut(&mut self) -> &mut Access {
		&mut self.0
	}

	/// The Node the check in progress gave up on, if any (#770).
	pub fn row_silence(&self) -> Option<String> {
		self.0.row_silence()
	}

	pub fn sender(&self) -> String {
		self.0.identity.subject.clone()
	}

	pub fn principal(&self) -> String {
		crate::registry::digest(&json!({
			"tenant":self.0.identity.tenant, "subject":self.0.identity.subject,
		}))
	}

	pub async fn visible(&mut self, message: &Message) -> Result<bool> {
		self.0.message_visible(message).await
	}

	pub async fn message(&mut self, thread: Uuid, id: Uuid) -> Result<Message> {
		let message: Option<Message> = {
			let query_bind_1 = thread;
			let query_bind_2 = id;
			aidash_server::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("messages"))
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("thread_id"))).eq(
							reinhardt::query::SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
							reinhardt::query::SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						),
					)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **self.tx())
			.await?
		};
		let Some(message) = message else {
			return Err(Error::NotFound("message unavailable".into()));
		};
		self.0.begin_row();
		// A message asked for by id is a read of one thing, even inside a list:
		// it always asks the Node (#770).
		let lists = std::mem::replace(&mut self.0.lists, false);
		let visible = self.visible(&message).await;
		self.0.lists = lists;
		if visible? {
			return Ok(message);
		}
		// A message that cannot be confirmed is not one that is not there: a
		// person who asks for this one is told which Node to wait for (#770).
		match self.0.take_row_silence() {
			Some(node) => Err(Error::NodeUnreachable {
				node,
				after_effect: false,
			}),
			None => Err(Error::NotFound("message unavailable".into())),
		}
	}

	pub async fn finish<T>(self, result: Result<T>) -> Result<T> {
		(*self.0).finish(result).await
	}
}

use reinhardt::query::ColumnRef;

use crate::authorization::access::NativeAccess;
use reinhardt::db::backends::TransactionExecutor;
pub(crate) struct NativeLease(Box<NativeAccess>);
impl Lease {
	pub(crate) async fn into_native(self) -> Result<NativeLease> {
		Ok(NativeLease(Box::new((*self.0).into_native()?)))
	}
}
impl NativeLease {
	pub(crate) fn access_mut(&mut self) -> &mut Access {
		&mut self.0
	}
	pub(crate) fn tx(&mut self) -> &mut dyn TransactionExecutor {
		self.0.tx.as_mut()
	}
	pub(crate) async fn finish<T>(self, result: Result<T>) -> Result<T> {
		(*self.0).finish(result).await
	}
}
