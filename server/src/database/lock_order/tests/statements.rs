//! ADR 0256: the lock a statement records must agree with PostgreSQL, including
//! a declined try-lock, a conflict that wrote nothing and an out-of-order read.
use crate::database::{
	Record,
	limits::{current_setting, set_local},
	lock_order::{
		LockKey, LockMode, LockResource, NonBlocking, below_high_water, is_created, late,
		not_held_in, queries,
	},
	native::{self, Row},
	test_database::{DatabaseFixture, database},
};
use crate::{Error, Result};
use reinhardt::query::{
	Alias, Expr, ExprTrait, InsertStatement, OnConflict, Order, Query, SelectStatement,
};
use rstest::rstest;
use uuid::Uuid;

const PEOPLE: LockResource = LockResource::Identities;
const MIGRATION: LockResource = LockResource::AdvisoryMigration;

fn advisory(id: i64) -> Vec<reinhardt::query::SimpleExpr> {
	vec![Expr::value(id).into()]
}

#[rstest]
#[tokio::test]
async fn a_failed_try_lock_grants_no_rights_and_transaction_end_releases_shared_locks(
	#[future] database: DatabaseFixture,
) -> Result<()> {
	let db = database.await;
	let mut reader = db.begin_fixture().await;
	let mut contender = db.begin_fixture().await;
	let key = LockKey::Int(311);
	queries::advisory_xact_shared(reader.as_mut(), MIGRATION, key.clone(), advisory(311)).await?;
	assert!(
		!queries::try_advisory_xact(contender.as_mut(), MIGRATION, key.clone(), advisory(311))
			.await?
	);
	assert_eq!(
		not_held_in(
			contender.as_mut(),
			MIGRATION,
			vec![key.clone()],
			LockMode::Share
		)
		.await?,
		vec![key.clone()]
	);
	assert!(
		queries::try_advisory_xact_shared(
			contender.as_mut(),
			MIGRATION,
			key.clone(),
			advisory(311)
		)
		.await?
	);
	assert!(
		not_held_in(
			contender.as_mut(),
			MIGRATION,
			vec![key.clone()],
			LockMode::Share
		)
		.await?
		.is_empty()
	);
	contender.commit().await?;
	reader.rollback().await?;
	let mut writer = db.begin_fixture().await;
	assert!(queries::try_advisory_xact(writer.as_mut(), MIGRATION, key, advisory(311)).await?);
	writer.rollback().await
}

#[rstest]
#[tokio::test]
async fn late_advisory_locks_restore_the_timeout_and_refuse_a_wait(
	#[future] database: DatabaseFixture,
) -> Result<()> {
	let db = database.await;
	let mut writer = db.begin_fixture().await;
	queries::advisory_xact(writer.as_mut(), MIGRATION, LockKey::Int(1), advisory(1)).await?;
	let mut tx = db.begin_fixture().await;
	set_local(tx.as_mut(), "lock_timeout", "8s".into()).await?;
	queries::advisory_xact_late(tx.as_mut(), MIGRATION, LockKey::Int(4), advisory(4)).await?;
	queries::advisory_xact_shared_late(tx.as_mut(), MIGRATION, LockKey::Int(3), advisory(3))
		.await?;
	queries::advisory_xact_late(tx.as_mut(), MIGRATION, LockKey::Int(2), advisory(2)).await?;
	assert_eq!(current_setting(tx.as_mut(), "lock_timeout").await?, "8s");
	let refused = tokio::time::timeout(
		std::time::Duration::from_secs(4),
		queries::advisory_xact_shared_late(tx.as_mut(), MIGRATION, LockKey::Int(1), advisory(1)),
	)
	.await
	.expect("late reader must not wait for the session timeout");
	assert!(refused.unwrap_err().has_database_code("55P03"));
	tx.rollback().await?;
	writer.commit().await
}

fn person(insert: &mut InsertStatement, id: Uuid, name: &str) {
	insert
		.columns(["id", "issuer", "subject"])
		.values_expr(vec![
			Expr::value(id).into(),
			Expr::value("https://identity.test").into(),
			Expr::value(name.to_owned()).into(),
		])
		.unwrap();
}

fn people(columns: &[&str], ids: &[Uuid]) -> SelectStatement {
	let mut rows = Query::select();
	for column in columns {
		rows.column(Alias::new(*column));
	}
	rows.from(PEOPLE.name())
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.order_by("id", Order::Asc);
	rows
}

#[derive(Debug, PartialEq, serde::Deserialize)]
struct Person {
	id: Uuid,
	subject: String,
	display_name: Option<String>,
}

impl Record for Person {
	fn decode(row: &Row) -> Result<Self> {
		Ok(Self {
			id: row.try_get("id")?,
			subject: row.try_get("subject")?,
			display_name: row.try_get("display_name")?,
		})
	}
}

impl native::Decode for Person {
	fn decode(row: &Row, _: &[&str]) -> Result<Self> {
		<Self as Record>::decode(row)
	}
}
impl native::Named for Person {}

const COLUMNS: &[&str] = &["id", "subject", "display_name"];

async fn seed(db: &DatabaseFixture) -> Result<[Uuid; 3]> {
	let mut tx = db.begin_fixture().await;
	let ids = [1, 2, 3].map(Uuid::from_u128);
	for (id, name) in ids.into_iter().zip(["Ada", "Lin", "Eve"]).rev() {
		let inserted =
			queries::execute_fresh_row(tx.as_mut(), PEOPLE, LockKey::Uuid(id), None, |insert| {
				person(insert, id, name);
			})
			.await?;
		assert_eq!(inserted, 1);
	}
	tx.commit().await?;
	Ok(ids)
}

#[rstest]
#[tokio::test]
async fn a_conflict_is_not_a_fresh_insert_and_rollback_revokes_creation(
	#[future] database: DatabaseFixture,
) -> Result<()> {
	let db = database.await;
	let [id, _, _] = seed(&db).await?;
	let mut tx = db.begin_fixture().await;
	let key = LockKey::Uuid(id);
	let duplicate = |insert: &mut InsertStatement| {
		person(insert, id, "collision");
		insert.on_conflict(OnConflict::column("id").do_nothing());
	};
	assert_eq!(
		queries::execute_checked_insert_for(tx.as_mut(), PEOPLE, key.clone(), duplicate).await?,
		0
	);
	assert!(!is_created(&mut tx, PEOPLE, &key));
	let row = queries::execute_fresh_row_returning_optional(
		tx.as_mut(),
		PEOPLE,
		key.clone(),
		None,
		|insert| {
			duplicate(insert);
			insert.returning_col("id");
		},
	)
	.await?;
	assert!(row.is_none());
	assert_eq!(
		not_held_in(tx.as_mut(), PEOPLE, vec![key.clone()], LockMode::KeyShare).await?,
		vec![key]
	);

	tx.savepoint("new_people").await?;
	let fresh = Uuid::new_v4();
	let row = queries::execute_fresh_row_returning_optional(
		tx.as_mut(),
		PEOPLE,
		LockKey::Uuid(fresh),
		None,
		|insert| {
			person(insert, fresh, "new");
			insert.returning_col("id");
		},
	)
	.await?
	.unwrap();
	assert_eq!(row.try_get::<Uuid>("id")?, fresh);
	assert!(is_created(&mut tx, PEOPLE, &LockKey::Uuid(fresh)));
	tx.rollback_to_savepoint("new_people").await?;
	assert!(!is_created(&mut tx, PEOPLE, &LockKey::Uuid(fresh)));
	let absent = late::scalar_optional::<String>(
		tx.as_mut(),
		PEOPLE,
		vec![LockKey::Uuid(fresh)],
		LockMode::Share,
		people(&["subject"], &[fresh]),
	)
	.await?;
	assert_eq!(absent, None);
	tx.rollback().await
}

#[rstest]
#[tokio::test]
async fn an_ordered_update_only_changes_and_locks_the_matching_set(
	#[future] database: DatabaseFixture,
) -> Result<()> {
	let db = database.await;
	let ids @ [first, middle, last] = seed(&db).await?;
	let mut tx = db.begin_fixture().await;
	let changed = queries::execute_ordered_update_ids(
		tx.as_mut(),
		PEOPLE,
		LockMode::Update,
		|select| {
			select.and_where(Expr::col("id").ne(Expr::value(middle)));
		},
		|update| {
			update.value("display_name", "selected");
		},
	)
	.await?;
	assert_eq!(changed, [first, last]);
	assert_eq!(
		not_held_in(
			tx.as_mut(),
			PEOPLE,
			ids.map(LockKey::Uuid).to_vec(),
			LockMode::Update
		)
		.await?,
		vec![LockKey::Uuid(middle)]
	);
	assert!(below_high_water(
		&mut tx,
		PEOPLE,
		Some(&LockKey::Uuid(middle))
	));

	let mut other = db.begin_fixture().await;
	let open = queries::scalar_all::<Uuid>(
		other.as_mut(),
		PEOPLE,
		vec![LockKey::All],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		people(&["id"], &ids),
	)
	.await?;
	assert_eq!(open, [middle]);
	other.rollback().await?;
	let rows: Vec<Person> = late::query_all_models(
		tx.as_mut(),
		PEOPLE,
		vec![LockKey::All],
		LockMode::Share,
		people(COLUMNS, &ids),
		Some("id"),
	)
	.await?;
	assert_eq!(
		rows.iter()
			.map(|p| p.display_name.as_deref())
			.collect::<Vec<_>>(),
		[Some("selected"), None, Some("selected")]
	);
	let count = queries::execute_ordered_update(
		tx.as_mut(),
		PEOPLE,
		LockMode::Update,
		|select| {
			select.and_where(Expr::col("subject").eq("absent"));
		},
		|_| panic!("must not issue a write for an empty selection"),
	)
	.await?;
	assert_eq!(count, 0);
	tx.commit().await
}

#[rstest]
#[tokio::test]
async fn late_reads_keep_their_projection_and_cannot_wait_for_an_earlier_row(
	#[future] database: DatabaseFixture,
) -> Result<()> {
	let db = database.await;
	let [first, middle, last] = seed(&db).await?;
	let mut holder = db.begin_fixture().await;
	let locked = late::query_one(
		holder.as_mut(),
		PEOPLE,
		vec![LockKey::Uuid(first)],
		LockMode::Update,
		people(COLUMNS, &[first]),
	)
	.await?;
	assert_eq!(locked.try_get::<String>("subject")?, "Ada");

	let mut tx = db.begin_fixture().await;
	let name: String = late::scalar_one(
		tx.as_mut(),
		PEOPLE,
		vec![LockKey::Uuid(last)],
		LockMode::Share,
		people(&["subject"], &[last]),
	)
	.await?;
	assert_eq!(name, "Eve");
	let earlier = || vec![LockKey::Uuid(middle)];
	let selected = || people(COLUMNS, &[middle]);
	let person: Person =
		late::query_optional_model(tx.as_mut(), PEOPLE, earlier(), LockMode::Share, selected())
			.await?
			.unwrap();
	assert_eq!(
		person,
		Person {
			id: middle,
			subject: "Lin".into(),
			display_name: None
		}
	);
	let tuple: (String, Uuid) = queries::query_one_columns(
		tx.as_mut(),
		PEOPLE,
		earlier(),
		LockMode::Share,
		None,
		selected(),
		&["subject", "id"],
	)
	.await?;
	assert_eq!(tuple, ("Lin".into(), middle));
	let bad_columns = queries::query_optional_columns::<(String, Uuid)>(
		tx.as_mut(),
		PEOPLE,
		earlier(),
		LockMode::Share,
		None,
		selected(),
		&["subject"],
	)
	.await;
	assert!(matches!(bad_columns, Err(Error::Invalid(_))));
	let row: Person =
		late::query_one_record(tx.as_mut(), PEOPLE, earlier(), LockMode::Share, selected()).await?;
	assert_eq!(row, person);

	let refused = tokio::time::timeout(
		std::time::Duration::from_secs(4),
		late::query_optional(
			tx.as_mut(),
			PEOPLE,
			vec![LockKey::Uuid(first)],
			LockMode::Share,
			people(COLUMNS, &[first]),
		),
	)
	.await
	.expect("late read cannot wait");
	assert!(refused.err().unwrap().has_database_code("55P03"));
	tx.rollback().await?;
	holder.rollback().await
}

#[rstest]
#[tokio::test]
async fn returning_and_affected_counts_do_not_grant_locks_for_missing_rows(
	#[future] database: DatabaseFixture,
) -> Result<()> {
	let db = database.await;
	let [first, middle, last] = seed(&db).await?;
	let mut tx = db.begin_fixture().await;
	let absent = Uuid::from_u128(8);
	let keys = || vec![LockKey::Uuid(absent)];
	let changed = queries::execute_update_for(tx.as_mut(), PEOPLE, keys(), true, |update| {
		update
			.value("display_name", "nobody")
			.and_where(Expr::col("id").eq(Expr::value(absent)));
	})
	.await?;
	assert_eq!(changed, 0);
	let missing = queries::execute_update_returning_optional(
		tx.as_mut(),
		PEOPLE,
		keys(),
		LockMode::Update,
		|update| {
			update
				.value("display_name", "nobody")
				.and_where(Expr::col("id").eq(Expr::value(absent)))
				.returning(["id"]);
		},
	)
	.await?;
	assert!(missing.is_none());
	assert_eq!(
		queries::execute_delete_for(tx.as_mut(), PEOPLE, keys(), true, |delete| {
			delete.and_where(Expr::col("id").eq(Expr::value(absent)));
		})
		.await?,
		0
	);
	assert_eq!(
		not_held_in(tx.as_mut(), PEOPLE, keys(), LockMode::KeyShare).await?,
		keys()
	);

	let updated = queries::execute_update_returning_optional(
		tx.as_mut(),
		PEOPLE,
		vec![LockKey::Uuid(middle)],
		LockMode::NoKeyUpdate,
		|update| {
			update
				.value("display_name", "new")
				.and_where(Expr::col("id").eq(Expr::value(middle)))
				.returning(["display_name"]);
		},
	)
	.await?
	.unwrap();
	assert_eq!(updated.try_get::<String>("display_name")?, "new");
	let timeout = current_setting(tx.as_mut(), "lock_timeout").await?;
	let changed: Person = queries::execute_row_update(tx.as_mut(), PEOPLE, first, |update| {
		update
			.value("display_name", "earlier")
			.and_where(Expr::col("id").eq(Expr::value(first)));
	})
	.await?
	.unwrap();
	assert_eq!(changed.id, first);
	assert_eq!(changed.display_name.as_deref(), Some("earlier"));
	assert_eq!(current_setting(tx.as_mut(), "lock_timeout").await?, timeout);
	assert_eq!(
		queries::execute_delete_for(
			tx.as_mut(),
			PEOPLE,
			vec![LockKey::Uuid(last)],
			true,
			|delete| {
				delete.and_where(Expr::col("id").eq(Expr::value(last)));
			}
		)
		.await?,
		1
	);
	tx.commit().await?;

	let mut check = db.begin_fixture().await;
	let rows: Vec<Person> = late::query_all_as(
		check.as_mut(),
		PEOPLE,
		vec![LockKey::All],
		LockMode::Share,
		people(COLUMNS, &[first, middle, last]),
		Some("id"),
	)
	.await?;
	assert_eq!(
		rows.iter()
			.map(|p| (p.id, p.display_name.as_deref()))
			.collect::<Vec<_>>(),
		[(first, Some("earlier")), (middle, Some("new"))]
	);
	let removed = queries::query_optional_record::<Person>(
		check.as_mut(),
		PEOPLE,
		vec![LockKey::Uuid(last)],
		LockMode::Share,
		None,
		people(COLUMNS, &[last]),
	)
	.await?;
	assert_eq!(removed, None);
	check.rollback().await
}

#[rstest]
#[tokio::test]
async fn insert_in_reverse_key_order_preserves_the_timeout_and_data(
	#[future] database: DatabaseFixture,
) -> Result<()> {
	let db = database.await;
	let mut tx = db.begin_fixture().await;
	let [low, high] = [1, 2].map(Uuid::from_u128);
	set_local(tx.as_mut(), "lock_timeout", "2s".into()).await?;
	assert_eq!(
		queries::execute_insert_for_mode(
			tx.as_mut(),
			PEOPLE,
			vec![LockKey::Uuid(high)],
			LockMode::Update,
			true,
			|insert| person(insert, high, "second")
		)
		.await?,
		1
	);
	assert_eq!(
		queries::execute_insert_late(
			tx.as_mut(),
			PEOPLE,
			LockKey::Uuid(low),
			LockMode::Update,
			|insert| person(insert, low, "first")
		)
		.await?,
		1
	);
	assert_eq!(current_setting(tx.as_mut(), "lock_timeout").await?, "2s");
	let rows: Vec<Person> = queries::query_all_record(
		tx.as_mut(),
		PEOPLE,
		vec![LockKey::Uuid(low), LockKey::Uuid(high)],
		LockMode::Share,
		None,
		people(COLUMNS, &[low, high]),
	)
	.await?;
	assert_eq!(
		rows.iter().map(|p| p.subject.as_str()).collect::<Vec<_>>(),
		["first", "second"]
	);
	let invalid = queries::execute_insert_for_mode(
		tx.as_mut(),
		MIGRATION,
		vec![LockKey::Int(1)],
		LockMode::Update,
		true,
		|_| panic!("an advisory lock is not a table"),
	)
	.await;
	assert!(matches!(invalid, Err(Error::LockOrderViolation)));
	tx.rollback().await
}
