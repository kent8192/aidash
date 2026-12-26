//! Move legacy inline attachment bytes to the immutable capability store.
use crate::{Result, apps::execution::repositories::capability_objects::NewObject, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);

const COLUMNS: [&str; 5] = ["id", "tenant", "sha256", "size_bytes", "content"];

struct LegacyAttachment {
	id: Uuid,
	tenant: String,
	sha256: String,
	size_bytes: i64,
	content: Vec<u8>,
}
crate::native_record!(LegacyAttachment {
	id,
	tenant,
	sha256,
	size_bytes,
	content
});

/// The bytes are stored first, with no transaction open. The row and its object
/// then share one, which moves the row only if it still holds those bytes.
pub(crate) async fn run(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	let mut count = 0_u64;
	loop {
		let legacy = || {
			// orm-query-exception: the same statement also locks the row.
			Query::select()
				.columns(COLUMNS.map(Alias::new))
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col(Alias::new("object_id")).is_null())
				.and_where(Expr::col(Alias::new("content")).is_not_null())
				.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
				.limit(1)
				.to_owned()
		};
		let row: Option<LegacyAttachment> = store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				crate::database::native::query_as(&legacy().to_string(PostgresQueryBuilder))
					.columns(&COLUMNS)
					.fetch_optional(&mut **tx)
					.await
			})
			.await?;
		let Some(row) = row else {
			break;
		};
		if i64::try_from(row.content.len()).ok() != Some(row.size_bytes) {
			return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		let object = store
			.capabilities
			.stage_bytes(
				outside,
				&store.pool,
				&row.tenant,
				NewObject {
					area: None,
					kind: "thread_attachment",
					size: row.content.len() as u64,
					grandfather_existing: true,
				},
				&row.content,
				Some(&row.sha256),
			)
			.await?;
		let moved = store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				let mut current = legacy();
				current.and_where(Expr::col(Alias::new("id")).eq(Expr::value(row.id)));
				let current: Option<LegacyAttachment> =
					crate::database::lock_order::queries::query_optional_columns(
						&mut *tx,
						crate::database::lock_order::LockResource::ChannelAttachments,
						vec![crate::database::lock_order::LockKey::Uuid(row.id)],
						crate::database::lock_order::LockMode::Update,
						None,
						current,
						&COLUMNS,
					)
					.await?;
				// Another replica moved it, or it was deleted, meanwhile.
				if current.is_none_or(|current| current.sha256 != row.sha256) {
					return Ok(false);
				}
				let (object_id, _) = object.publish_in(tx.as_mut(), &row.tenant).await?;
				let update = Query::update()
					.table(Alias::new("channel_attachments"))
					.value(Alias::new("object_id"), object_id)
					.value(Alias::new("content"), None::<Vec<u8>>)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(row.id)))
					.to_string(PostgresQueryBuilder);
				crate::database::native::query(&update)
					.execute(&mut **tx)
					.await?;
				Ok(true)
			})
			.await?;
		if !moved {
			continue;
		}
		count += 1;
		if count.is_multiple_of(100) {
			tracing::info!(count, "migrated legacy attachments");
		}
	}
	if count > 0 {
		tracing::info!(count, "legacy attachment migration completed");
	}
	Ok(())
}
