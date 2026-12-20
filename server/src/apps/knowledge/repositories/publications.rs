//! Selected disclosure is an explicit grant; it does not confer private-bank authority.
use super::{access::Lease, candidates::human, native_memory as repository, units};
use crate::{Error, Result, database::native};
use aidash_domain::memory::*;
use chrono::Utc;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// Resolve negative lineage without admitting a withdrawn disclosure. The
/// immutable source identity remains necessary for transitive body purge.
pub(crate) async fn retained_source(lease: &mut Lease<'_>, id: Uuid) -> Result<(Uuid, i64)> {
	let row = native::query(
		&crate::database::gateway_locks::select(
			lease.tx(),
			Query::select()
				.columns(["source_id", "source_revision"].map(Alias::new))
				.from(Alias::new("memory_publications"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
			LockType::Share,
			"public.aidash_lock_publication(?)",
			vec![Expr::value(id).into()],
		)
		.await?
		.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	Ok((row.try_get("source_id")?, row.try_get("source_revision")?))
}

pub(crate) async fn source(lease: &mut Lease<'_>, id: Uuid, revision: i64) -> Result<(Uuid, i64)> {
	let row = native::query(
		&crate::database::gateway_locks::select(
			lease.tx(),
			Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("memory_publications"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
			LockType::Share,
			"public.aidash_lock_publication(?)",
			vec![Expr::value(id).into()],
		)
		.await?
		.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	if row.try_get::<i64>("revision")? != revision || row.try_get::<bool>("deleted")? {
		return Err(Error::Conflict("memory disclosure grant changed".into()));
	}
	Ok((row.try_get("source_id")?, row.try_get("source_revision")?))
}
pub(crate) async fn check(
	lease: &mut Lease<'_>,
	thread: Uuid,
	id: Uuid,
	revision: i64,
	max_visits: usize,
	visits: &mut usize,
	reader: Option<Uuid>,
) -> Result<()> {
	let row = native::query(
		&crate::database::gateway_locks::select(
			lease.tx(),
			Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("memory_publications"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
			LockType::Share,
			"public.aidash_lock_publication(?)",
			vec![Expr::value(id).into()],
		)
		.await?
		.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	if row.try_get::<i64>("revision")? != revision || row.try_get::<bool>("deleted")? {
		return Err(Error::Conflict("memory disclosure grant changed".into()));
	}
	let bank_id: Uuid = row.try_get("bank_id")?;
	let bank = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col("id").eq(Expr::value(bank_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	let destination = Bank {
		home: bank.try_get("home")?,
		tenant: bank.try_get("tenant")?,
		thread: bank.try_get("thread_id")?,
		participant: bank.try_get("participant_id")?,
	};
	if destination.thread != thread || destination.participant.is_some() {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	units::authorize(lease, &destination, "memory.read").await?;
	let source_id: Uuid = row.try_get("source_id")?;
	let source_revision: i64 = row.try_get("source_revision")?;
	let saved: crate::apps::knowledge::serializers::service::SavedAuthority =
		serde_json::from_value(row.try_get("authority")?)?;
	if let Some(credential_id) = saved.credential {
		let identity = crate::authorization::identity::SubjectIdentity {
			http_session: None,
			credential_id,
			tenant: saved.tenant,
			subject: saved.subject,
		};
		if identity.tenant != destination.tenant || !saved.subjects.contains(&identity.subject) {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if let Some(access) = lease.access() {
			let mut publisher = access.publisher_view(identity, saved.subjects).await?;
			let result = Box::pin(check_source(
				&mut Lease::Inherited(&mut publisher),
				&destination,
				source_id,
				source_revision,
				max_visits,
				visits,
				reader,
			))
			.await;
			// Preserve all peer marks for retry behavior, but only the final
			// row outcome can make this publication unconfirmed (#770).
			let row_silence = publisher.take_row_silence();
			let silent = publisher.take_peer_marks();
			drop(publisher);
			access.adopt_silent_peers(silent, row_silence).await?;
			return result;
		}
		// Deployment Administrator views use the same physical transaction too: a queued source
		// writer must never sit between the reader and a second publisher lease.
		let snapshot = identity.lock_with_mode(lease.tx(), false).await?;
		if saved
			.subjects
			.iter()
			.any(|s| !crate::authorization::identity::enabled(&snapshot, s))
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let proof = lease.proof();
		let mut access = crate::authorization::access::Access::borrow(
			lease.tx(),
			aidash_domain::nodes::deployment_of(&destination.home),
			None,
			&identity,
			snapshot,
		);
		access.audit = !proof;
		access.subjects = saved.subjects;
		access.worker();
		let result = native::borrowed(Box::pin(check_source(
			&mut Lease::Inherited(&mut access),
			&destination,
			source_id,
			source_revision,
			max_visits,
			visits,
			reader,
		)))
		.await;
		access.finish_borrow().await?;
		result
	} else {
		if saved.subject != super::access::WITHOUT_SUBJECT
			|| !saved.tenant.is_empty()
			|| !saved.subjects.is_empty()
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let mut source = if lease.proof() {
			Lease::BorrowedProofWithoutSubject(lease.tx())
		} else {
			Lease::BorrowedWithoutSubject(lease.tx())
		};
		Box::pin(check_source(
			&mut source,
			&destination,
			source_id,
			source_revision,
			max_visits,
			visits,
			reader,
		))
		.await
	}
}
async fn check_source(
	lease: &mut Lease<'_>,
	destination: &Bank,
	id: Uuid,
	revision: i64,
	max_visits: usize,
	visits: &mut usize,
	reader: Option<Uuid>,
) -> Result<()> {
	let source = units::load(lease, id, false)
		.await?
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	if source.bank.thread != destination.thread
		|| source.bank.home != destination.home
		|| source.bank.tenant != destination.tenant
		|| source.bank.participant.is_none()
		|| source.revision != revision
		|| !source.visible()
	{
		return Err(Error::Conflict("published memory source changed".into()));
	}
	units::authorize(lease, &source.bank, "memory.publish").await?;
	Box::pin(units::current_in_reader(
		lease,
		destination.thread,
		&[source.evidence()],
		max_visits,
		visits,
		reader,
	))
	.await
}

pub(crate) async fn publish(
	lease: &mut Lease<'_>,
	source: &Evidence,
	mutation: &Mutation,
	bounds: &Bounds,
) -> Result<Vec<Unit>> {
	human(lease)?;
	let Evidence::Unit { bank, id, revision } = source else {
		return Err(Error::Invalid(
			"publication requires an exact admitted unit".into(),
		));
	};
	if bank.participant.is_none()
		|| mutation.bank.participant.is_some()
		|| bank.home != mutation.bank.home
		|| bank.tenant != mutation.bank.tenant
		|| bank.thread != mutation.bank.thread
		|| mutation.changes.len() != 1
	{
		return Err(Error::Invalid(
			"publication selects one private unit into its Thread bank".into(),
		));
	}
	repository::lock_thread(lease, bank.thread, true).await?;
	units::authorize(lease, bank, "memory.publish").await?;
	units::authorize(lease, &mutation.bank, "memory.write").await?;
	units::current(
		lease,
		bank.thread,
		std::slice::from_ref(source),
		bounds.max_graph_visits,
	)
	.await?;
	let original = units::load(lease, *id, false)
		.await?
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	let destination = repository::bank_id(lease, &mutation.bank, true)
		.await?
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	let grant = mutation.operation_id;
	if let Some(existing) = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_publications"))
			.and_where(Expr::col("id").eq(Expr::value(grant)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	{
		if existing.try_get::<Uuid>("bank_id")? != destination
			|| existing.try_get::<Uuid>("source_id")? != *id
			|| existing.try_get::<i64>("source_revision")? != *revision
		{
			return Err(Error::Conflict("publication ID was reused".into()));
		}
	} else {
		let authority = lease.saved()?;
		native::query(
			&Query::insert()
				.into_table(Alias::new("memory_publications"))
				.columns(
					[
						"id",
						"bank_id",
						"source_id",
						"source_revision",
						"revision",
						"authority",
						"deleted",
						"created_at",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(grant))
						.expr(Expr::value(destination))
						.expr(Expr::value(*id))
						.expr(Expr::value(*revision))
						.expr(Expr::value(1_i64))
						.expr(Expr::value(authority))
						.expr(Expr::value(false))
						.expr(Expr::value(Utc::now()))
						.expr(crate::database::scope::tenant_of(
							"memory_banks",
							"id",
							destination,
						))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **lease.tx())
		.await?;
	}
	let mut selected = mutation.clone();
	let target = match &mut selected.changes[0] {
		Change::Add { content, .. } | Change::Correct { content, .. } => content,
		Change::Delete { .. } => {
			return Err(Error::Invalid("publication cannot delete a unit".into()));
		}
	};
	// The caller selects the unit, not arbitrary declassified replacements.
	if *target != original.content {
		return Err(Error::Conflict(
			"publication content differs from the observed source".into(),
		));
	}
	target.evidence = vec![Evidence::Publication {
		id: grant,
		revision: 1,
	}];
	target.links.clear();
	repository::mutate(lease, &selected, bounds).await
}
