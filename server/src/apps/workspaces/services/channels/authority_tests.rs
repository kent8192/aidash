//! Exercise the same attachment service the HTTP route calls, including
//! credential checks, policy locks, real PNG decoding and durable publication.
use super::*;
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	authorization::Authorization,
	database::native,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;

#[path = "../../../execution/tests/support/tus.rs"]
mod tus;

const PNG: &[u8] = include_bytes!("../../../execution/tests/support/media/pixel.png");
const WAIT: Duration = Duration::from_secs(10);

struct Paused<'a> {
	request: std::pin::Pin<Box<dyn Future<Output = Result<ChannelAttachment>> + 'a>>,
	resume: std::sync::mpsc::Sender<()>,
	done: oneshot::Receiver<()>,
}

impl Paused<'_> {
	async fn resume(self) -> Result<ChannelAttachment> {
		self.resume.send(()).unwrap();
		self.done.await.unwrap();
		self.request.await
	}
}

struct Upload {
	channels: Channels,
	thread: Uuid,
	id: Uuid,
	authorization: Authorization,
}

impl Upload {
	async fn new(db: &DatabaseFixture, bytes: &[u8]) -> Self {
		let context =
			reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
		let settings = crate::egress_tests::settings::settings_for(&db.url);
		let mut runtime = crate::bootstrap::initialize(&context, &settings, db.connection.clone())
			.await
			.unwrap();
		let mut profile = (*runtime.store.capabilities.0).clone();
		profile.storage = db.recovery_directory.path().join("png-objects");
		runtime.store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
		context.set_singleton(runtime.clone());
		let scope = crate::tenant_roots::tenant_scope(&runtime.store, "acme").await;
		let token = crate::tenant_roots::subject_credential(&runtime.store, "acme", "alice").await;
		let authorization = Authorization {
			pool: runtime.store.pool.clone(),
		};
		let actor = authorization.authenticate(&token).await.unwrap();
		let thread = runtime
			.store
			.create_thread(&scope, "alice", "Private PNG")
			.await
			.unwrap()
			.id;
		let router = crate::routes()
			.with_di_context(Arc::new(context))
			.into_server();
		let server = reinhardt::test::fixtures::server::test_server_guard(router).await;
		let client = reinhardt::test::api_client_from_url(&server.url);
		client
			.set_header("Authorization", &format!("Bearer {token}"))
			.await
			.unwrap();
		let id = tus::tus_upload(&client, "private.png", "image/png", bytes)
			.await
			.parse()
			.unwrap();
		Self {
			channels: Channels { runtime, actor },
			thread,
			id,
			authorization,
		}
	}

	async fn attach(&self) -> Result<ChannelAttachment> {
		self.channels
			.attach_upload(
				self.thread,
				ChannelAttachmentFromUpload {
					upload_id: self.id,
					description: Some("private image".into()),
				},
			)
			.await
	}

	async fn pause(&self) -> Paused<'_> {
		let (started, entered) = oneshot::channel();
		let (resume, wait) = std::sync::mpsc::channel();
		let (finished, done) = oneshot::channel();
		let mut request = Box::pin(attachments::DECODE_PAUSE.scope(
			std::cell::Cell::new(Some(Box::new(move || {
				started.send(()).unwrap();
				wait.recv_timeout(WAIT + WAIT).expect("resume decoder");
				finished
			}))),
			self.attach(),
		));
		tokio::select! {
			early = &mut request => panic!("attachment did not reach the decoder: {early:?}"),
			entered = tokio::time::timeout(WAIT, entered) => entered.unwrap().unwrap(),
		}
		Paused {
			request,
			resume,
			done,
		}
	}

	async fn assert_unpublished(&self, db: &DatabaseFixture) {
		let mut tx = db.begin_fixture().await;
		let upload = Query::select()
			.column(Alias::new("claim"))
			.from(Alias::new("core_tus_uploads"))
			.and_where(Expr::col("id").eq(Expr::value(self.id)))
			.to_string(PostgresQueryBuilder);
		let claim: Option<String> = native::query_scalar(&upload)
			.scalar_one(&mut *tx)
			.await
			.unwrap();
		assert_eq!(claim, None);
		let attachments = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col("thread_id").eq(Expr::value(self.thread)))
			.to_string(PostgresQueryBuilder);
		assert!(
			native::query(&attachments)
				.fetch_all(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		tx.commit().await.unwrap();
	}
}

#[rstest::rstest]
#[tokio::test]
async fn png_decode_allows_credential_revocation_without_publishing(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let Actor::Subject(identity) = &upload.channels.actor else {
		unreachable!()
	};
	let paused = upload.pause().await;
	let revoked = tokio::time::timeout(
		WAIT,
		upload
			.authorization
			.revoke_credential("acme", identity.credential_id),
	)
	.await;
	let result = paused.resume().await;
	revoked
		.expect("the Authority Change must commit while the decoder is paused")
		.unwrap();
	assert!(
		matches!(
			result,
			Err(Error::CredentialUnauthorized(
				crate::error::CredentialReason::Revoked
			))
		),
		"{result:?}"
	);
	upload.assert_unpublished(&db).await;
}
