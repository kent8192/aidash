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
enum Inner<'a> {
	Owned(Box<Access>),
	Borrowed(&'a mut Access),
}

pub(crate) struct Lease<'a>(Inner<'a>);

impl Lease<'static> {
	pub(crate) fn from_access(access: Access) -> Self {
		Self(Inner::Owned(Box::new(access)))
	}

	pub(crate) async fn authorize(
		mut access: Access,
		thread: Uuid,
		action: &str,
		require_thread_read: bool,
	) -> Result<Self> {
		let result = Self::authorize_ref(&mut access, thread, action, require_thread_read).await;
		if let Err(error) = result {
			return access.finish(Err(error)).await;
		}
		Ok(Self(Inner::Owned(Box::new(access))))
	}

	pub async fn finish<T>(self, result: Result<T>) -> Result<T> {
		match self.0 {
			Inner::Owned(access) => (*access).finish(result).await,
			Inner::Borrowed(_) => unreachable!("borrowed Lease is settled by Access::scoped"),
		}
	}

	pub(crate) async fn into_native(self) -> Result<NativeLease> {
		match self.0 {
			Inner::Owned(access) => Ok(NativeLease(Box::new((*access).into_native()?))),
			Inner::Borrowed(_) => unreachable!("borrowed Lease cannot become owned NativeLease"),
		}
	}
}

impl<'a> Lease<'a> {
	pub(crate) fn from_borrowed(access: &'a mut Access) -> Self {
		Self(Inner::Borrowed(access))
	}

	pub async fn scoped<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		actor: Actor,
		thread: Uuid,
		action: &str,
		work: impl for<'l, 's> AsyncFnOnce(&'l mut Lease<'s>) -> Result<T>,
	) -> Result<T> {
		Self::scoped_with_thread_read(outside, store, actor, thread, action, true, work).await
	}

	pub(crate) fn scoped_message_create_boxed<'o, T: Send + 'o>(
		outside: &'o mut aidash_application::OutsideTx,
		store: &'o Store,
		actor: Actor,
		thread: Uuid,
		work: impl for<'n> FnOnce(
			&'n mut Access,
			aidash_application::outside_tx::Within<'n, 'o>,
		) -> futures_util::future::BoxFuture<'n, Result<T>>
		+ Send
		+ 'o,
	) -> futures_util::future::BoxFuture<'o, Result<T>> {
		let Actor::Subject(identity) = actor else {
			return Box::pin(async {
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				))
			});
		};
		let identity_owned = identity;
		Box::pin(async move {
			Access::scoped_boxed_mode(
				outside,
				store,
				&identity_owned,
				false,
				move |access, within| {
					Box::pin(async move {
						Self::authorize_ref(access, thread, "message.create", false).await?;
						work(access, within).await
					})
				},
			)
			.await
		})
	}

	pub async fn scoped_message_create<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		actor: Actor,
		thread: Uuid,
		work: impl for<'l, 's> AsyncFnOnce(&'l mut Lease<'s>) -> Result<T>,
	) -> Result<T> {
		Self::scoped_with_thread_read(outside, store, actor, thread, "message.create", false, work)
			.await
	}

	async fn scoped_with_thread_read<T>(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		actor: Actor,
		thread: Uuid,
		action: &str,
		require_thread_read: bool,
		work: impl for<'l, 's> AsyncFnOnce(&'l mut Lease<'s>) -> Result<T>,
	) -> Result<T> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		Access::scoped(outside, store, &identity, async |access| {
			Self::authorize_ref(access, thread, action, require_thread_read).await?;
			let mut lease = Lease(Inner::Borrowed(access));
			work(&mut lease).await
		})
		.await
	}

	async fn authorize_ref(
		access: &mut Access,
		thread: Uuid,
		action: &str,
		require_thread_read: bool,
	) -> Result<()> {
		let result: Result<()> = async {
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
			let error = if action == "thread.read" && error.is_forbidden() {
				Error::NotFound("channel unavailable".into())
			} else {
				error
			};
			return Err(error);
		}
		Ok(())
	}

	pub fn tx(&mut self) -> &mut crate::database::native::Transaction {
		&mut self.access_mut().tx
	}

	pub fn access_mut(&mut self) -> &mut Access {
		match &mut self.0 {
			Inner::Owned(access) => access,
			Inner::Borrowed(access) => access,
		}
	}

	/// The Node the check in progress gave up on, if any (#770).
	pub fn row_silence(&self) -> Option<String> {
		match &self.0 {
			Inner::Owned(access) => access.row_silence(),
			Inner::Borrowed(access) => access.row_silence(),
		}
	}

	pub fn sender(&self) -> String {
		match &self.0 {
			Inner::Owned(access) => access.identity.subject.clone(),
			Inner::Borrowed(access) => access.identity.subject.clone(),
		}
	}

	pub fn principal(&self) -> String {
		let identity = match &self.0 {
			Inner::Owned(access) => &access.identity,
			Inner::Borrowed(access) => &access.identity,
		};
		crate::registry::digest(&json!({
			"tenant": identity.tenant, "subject": identity.subject,
		}))
	}

	pub async fn visible(&mut self, message: &Message) -> Result<bool> {
		self.access_mut().message_visible(message).await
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
		let access = self.access_mut();
		access.begin_row();
		// A message asked for by id is a read of one thing, even inside a list:
		// it always asks the Node (#770).
		let lists = std::mem::replace(&mut access.lists, false);
		let visible = access.message_visible(&message).await;
		self.access_mut().lists = lists;
		if visible? {
			return Ok(message);
		}
		// A message that cannot be confirmed is not one that is not there: a
		// person who asks for this one is told which Node to wait for (#770).
		match self.access_mut().take_row_silence() {
			Some(node) => Err(Error::NodeUnreachable {
				node,
				after_effect: false,
			}),
			None => Err(Error::NotFound("message unavailable".into())),
		}
	}
}

use reinhardt::query::ColumnRef;

use crate::authorization::access::NativeAccess;
use reinhardt::db::backends::TransactionExecutor;
pub(crate) struct NativeLease(Box<NativeAccess>);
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
