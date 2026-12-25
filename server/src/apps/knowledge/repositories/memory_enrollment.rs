//! Durable opt-in settings, isolated by Tenant, Node and Requester.
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result, authorization::access::Access, database::native};
use aidash_domain::{
	memory::enrollment::{Payer, Selection},
	nodes::NodeName,
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use uuid::Uuid;

const TABLE: &str = "memory_learning_enrollments";

#[derive(Debug, Default)]
pub(crate) struct Enrollment {
	pub revision: i64,
	pub selection: Option<Selection>,
	pub duty: Option<Uuid>,
	pub payer: Option<Payer>,
}

pub(crate) async fn read(access: &mut Access, node: &NodeName) -> Result<Enrollment> {
	load(access, node, None).await
}

/// Managed Duties are dispatched by the memory worker.
pub(crate) async fn managed_duty(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(TABLE))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.is_some())
}

/// The insertion also closes the race between two first writes for this Requester.
pub(crate) async fn lock(access: &mut Access, node: &NodeName) -> Result<Enrollment> {
	native::query(
		&Query::insert()
			.into_table(Alias::new(TABLE))
			.columns(["id", "tenant", "node", "requester", "revision"].map(Alias::new))
			.values_panic::<_, reinhardt::query::Value>([
				Uuid::new_v4().into(),
				access.identity.tenant.clone().into(),
				node.as_str().into(),
				access.identity.subject.clone().into(),
				0_i64.into(),
			])
			.on_conflict(
				OnConflict::columns(["tenant", "node", "requester"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *access.tx)
	.await?;
	load(access, node, Some(LockMode::Update)).await
}

pub(crate) async fn read_for_dispatch(access: &mut Access, node: &NodeName) -> Result<Enrollment> {
	load(access, node, Some(LockMode::Share)).await
}

async fn load(access: &mut Access, node: &NodeName, lock: Option<LockMode>) -> Result<Enrollment> {
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new(TABLE))
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("node").eq(node.as_str()))
		.and_where(Expr::col("requester").eq(access.identity.subject.as_str()));
	let row = if let Some(mode) = lock {
		let key = LockKey::Text(format!(
			"{}\0{}\0{}",
			access.identity.tenant,
			node.as_str(),
			access.identity.subject
		));
		lock_order::query_optional(
			access.tx.as_mut(),
			LockResource::MemoryLearningEnrollments,
			vec![key],
			mode,
			None,
			query,
			None,
		)
		.await?
	} else {
		native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut *access.tx)
			.await?
	};
	let Some(row) = row else {
		if lock.is_some() {
			return Err(Error::Conflict("memory enrollment disappeared".into()));
		}
		return Ok(Enrollment::default());
	};
	Ok(Enrollment {
		revision: row.try_get("revision")?,
		selection: row.try_get("selection")?,
		duty: row.try_get("duty_id")?,
		payer: row.try_get("payer")?,
	})
}

/// Only the Requester's explicit settings change can clear an active payer pin.
pub(crate) async fn configure(
	access: &mut Access,
	node: &NodeName,
	expected_revision: i64,
	selection: Option<Selection>,
) -> Result<Enrollment> {
	if let Some(selection) = &selection {
		if selection.external_scopes.len() > 16
			|| selection
				.external_scopes
				.iter()
				.enumerate()
				.any(|(index, scope)| {
					scope.connection.is_nil() || selection.external_scopes[..index].contains(scope)
				}) {
			return Err(Error::Invalid("invalid external learning scopes".into()));
		}
		let versions = &selection.historical_drive_versions;
		if versions.len() > 16
			|| versions
				.iter()
				.enumerate()
				.any(|(index, version)| *version <= 0 || versions[..index].contains(version))
		{
			return Err(Error::Invalid("invalid historical Drive versions".into()));
		}
	}

	let current = lock(access, node).await?;
	if current.revision != expected_revision {
		return Err(Error::Conflict("memory enrollment revision changed".into()));
	}
	if current.selection == selection {
		return Ok(current);
	}
	let next = Enrollment {
		revision: current
			.revision
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("memory enrollment revision exhausted".into()))?,
		selection,
		duty: current.duty,
		payer: None,
	};
	save(access, node, current.revision, &next).await?;
	super::closing_prefixes::discard_enrollment(access, node).await?;
	Ok(next)
}

/// Attach the Duty, and only pin billing after the current prerequisites passed.
pub(crate) async fn attach(
	access: &mut Access,
	node: &NodeName,
	current: &Enrollment,
	duty: Uuid,
	payer: Option<Payer>,
) -> Result<()> {
	let chosen = current.selection.as_ref().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	if current.duty.is_some_and(|id| id != duty)
		|| payer
			.as_ref()
			.is_some_and(|payer| payer.route() != chosen.route)
		|| current
			.payer
			.as_ref()
			.is_some_and(|active| payer.as_ref() != Some(active))
	{
		return Err(Error::Conflict("memory Duty or payer changed".into()));
	}
	if current.duty == Some(duty) && payer == current.payer {
		return Ok(());
	}
	let revision = current
		.revision
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("memory enrollment revision exhausted".into()))?;
	save(
		access,
		node,
		current.revision,
		&Enrollment {
			revision,
			selection: Some(chosen.clone()),
			duty: Some(duty),
			payer,
		},
	)
	.await
}

async fn save(
	access: &mut Access,
	node: &NodeName,
	previous: i64,
	next: &Enrollment,
) -> Result<()> {
	let selection = next
		.selection
		.as_ref()
		.map(serde_json::to_value)
		.transpose()?;
	let payer = next.payer.as_ref().map(serde_json::to_value).transpose()?;
	let result = native::query(
		&Query::update()
			.table(Alias::new(TABLE))
			.value(Alias::new("revision"), Expr::value(next.revision))
			.value(Alias::new("selection"), Expr::value(selection))
			.value(Alias::new("duty_id"), Expr::value(next.duty))
			.value(Alias::new("payer"), Expr::value(payer))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("node").eq(node.as_str()))
			.and_where(Expr::col("requester").eq(access.identity.subject.as_str()))
			.and_where(Expr::col("revision").eq(previous))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *access.tx)
	.await?;
	if result.rows_affected() != 1 {
		return Err(Error::Conflict("memory enrollment revision changed".into()));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::{
		execution::test_database::{DatabaseFixture, database},
		knowledge::repositories::fixture::{administrator, bounds, reference, setup},
	};
	use crate::authorization::identity::Actor;
	use crate::database::fixture::AccessFixture as _;
	use aidash_domain::memory::{Bounds, enrollment::Route};
	use rstest::rstest;

	#[rstest]
	#[tokio::test]
	async fn enrollment_defaults_disabled_and_requires_its_current_revision(
		#[future] database: DatabaseFixture,
		bounds: Bounds,
	) {
		let database = database.await;
		let (store, _, thread) = setup(&database, bounds).await;
		let Actor::Subject(identity) = administrator(&store).await else {
			panic!("memory learning requires a Tenant person");
		};
		let mut access = Access::begin(&store, &identity).await.unwrap();
		let node = access.thread_node(thread).await.unwrap();
		let initial = read(&mut access, &node).await.unwrap();
		assert_eq!(initial.revision, 0);
		assert!(initial.selection.is_none());
		let selection = Selection {
			extraction_agent: reference("memory-learning-luna"),
			consolidation_agent: reference("memory-learning-terra"),
			route: Route::OpenRouter,
			external_scopes: vec![],
			historical_drive_versions: vec![],
		};
		let pending = configure(&mut access, &node, 0, Some(selection.clone()))
			.await
			.unwrap();
		assert_eq!(pending.revision, 1);
		assert_eq!(pending.selection.as_ref(), Some(&selection));
		assert!(pending.duty.is_none());
		assert!(pending.payer.is_none());
		assert!(matches!(
			configure(&mut access, &node, 0, None).await,
			Err(Error::Conflict(_))
		));
		let disabled = configure(&mut access, &node, pending.revision, None)
			.await
			.unwrap();
		assert!(disabled.selection.is_none());
		assert_eq!(disabled.revision, 2);
		access.finish(Ok(())).await.unwrap();
	}
}
