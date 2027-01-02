//! What has to hold for all tables at once, tried on a database in which each of two
//! Tenants has one Workspace and one row in every table.
use super::test_database::{DatabaseFixture, database, with_login};
use crate::database::{
	classification::{
		Classification::{self, GlobalIdentityOrSystem, TenantOwned},
		TABLES, Table,
	},
	fixture::PoolFixture as _,
	native::{Pool, query, query_scalar},
	policy::SCOPE_MISSING,
	scope::{DatabaseScope, SystemScan, TEST_FIXTURE},
};
use sqlx::Connection as _;
use std::collections::BTreeMap;
use uuid::Uuid;

/// PostgreSQL's refusal of a table that a login has no privilege on.
const NOT_GRANTED: &str = "42501";

/// Columns that hold one value because a foreign key ties them together, each under
/// the name of another one of them.
#[derive(Default)]
struct Ties(BTreeMap<String, String>);

impl Ties {
	/// The column that stands for all that are tied to `column`.
	fn root<'a>(&'a self, mut column: &'a str) -> &'a str {
		while let Some(next) = self.0.get(column) {
			column = next;
		}
		column
	}

	fn tie(&mut self, one: &str, other: &str) {
		let (one, other) = (self.root(one).to_owned(), self.root(other).to_owned());
		if one != other {
			self.0.insert(one, other);
		}
	}

	/// A value for `column` in the rows of Tenant `n`, as SQL.
	fn value(&self, column: &str, kind: &str, n: i64) -> String {
		let text = format!("'{} {n}'", self.root(column));
		match kind {
			"uuid" => format!("md5({text})::uuid"),
			"text" => text,
			"bytea" => format!("{text}::bytea"),
			"integer" | "bigint" => n.to_string(),
			"boolean" => "true".into(),
			"jsonb" => "'{}'".into(),
			"text[]" | "uuid[]" => "'{}'".into(),
			"timestamp with time zone" => "now()".into(),
			_ => panic!("{column}: which value has the type {kind}?"),
		}
	}
}

/// Fill the database and return the scopes of its two Workspaces. Every column gets a
/// value, so every reference that a row can hold is there and finds its row. What a
/// single value may be is another test's question: those rules are dropped here.
async fn populate(db: &DatabaseFixture) -> [DatabaseScope; 2] {
	let mut admin = sqlx::PgConnection::connect(&db.admin_url).await.unwrap();
	sqlx::raw_sql(
		"SET session_replication_role = replica; \
		 DO $$ DECLARE rule record; BEGIN \
		 FOR rule IN SELECT conrelid::regclass AS rel, conname FROM pg_constraint \
		 WHERE contype = 'c' AND conrelid <> 0 AND connamespace = 'public'::regnamespace \
		 LOOP EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', rule.rel, rule.conname); END LOOP; \
		 END $$; \
		 ALTER TABLE tenants ALTER COLUMN owner_role DROP EXPRESSION",
	)
	.execute(&mut admin)
	.await
	.unwrap();
	let columns: Vec<(String, String, String)> = sqlx::query_as(
		"SELECT c.relname::text, a.attname::text, format_type(a.atttypid, NULL) \
		 FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
		 WHERE c.relnamespace = 'public'::regnamespace AND c.relkind = 'r' \
		 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY c.relname, a.attnum",
	)
	.fetch_all(&mut admin)
	.await
	.unwrap();
	let references: Vec<(String, String)> = sqlx::query_as(
		"SELECT format('%s.%s', r.conrelid::regclass, own.attname), \
		 format('%s.%s', r.confrelid::regclass, other.attname) \
		 FROM pg_constraint r CROSS JOIN LATERAL unnest(r.conkey, r.confkey) AS k (own, other) \
		 JOIN pg_attribute own ON own.attrelid = r.conrelid AND own.attnum = k.own \
		 JOIN pg_attribute other ON other.attrelid = r.confrelid AND other.attnum = k.other \
		 WHERE r.contype = 'f' AND r.connamespace = 'public'::regnamespace",
	)
	.fetch_all(&mut admin)
	.await
	.unwrap();
	let mut ties = Ties::default();
	// The two owners' tables repeat their id under the name that the policies read.
	ties.tie("tenants.tenant_id", "tenants.id");
	ties.tie("workspaces.workspace_id", "workspaces.id");
	for (own, other) in &references {
		ties.tie(own, other);
	}
	let mut scopes = Vec::new();
	for n in 1..=2 {
		for name in owned().map(|table| table.name).chain(["identities"]) {
			let (names, values): (Vec<_>, Vec<_>) = columns
				.iter()
				.filter(|(table, ..)| table == name)
				.map(|(table, column, kind)| {
					let value = ties.value(&format!("{table}.{column}"), kind, n);
					(column.as_str(), value)
				})
				.unzip();
			sqlx::raw_sql(&format!(
				"INSERT INTO {name} ({}) VALUES ({})",
				names.join(", "),
				values.join(", ")
			))
			.execute(&mut admin)
			.await
			.unwrap_or_else(|error| panic!("{name}: {error}"));
		}
		let (tenant_id, workspace_id) = sqlx::query_as(&format!(
			"SELECT {}, {}",
			ties.value("tenants.id", "uuid", n),
			ties.value("workspaces.id", "uuid", n)
		))
		.fetch_one(&mut admin)
		.await
		.unwrap();
		scopes.push(DatabaseScope::Workspace {
			tenant_id,
			workspace_id,
		});
	}
	admin.close().await.unwrap();
	scopes.try_into().unwrap()
}

fn owned() -> impl Iterator<Item = &'static Table> {
	TABLES
		.iter()
		.filter(|table| table.classification != GlobalIdentityOrSystem)
}

/// The id under which `scope` owns rows of a tier, if it reaches that tier.
fn owner(tier: Classification, scope: &DatabaseScope) -> Option<Uuid> {
	match tier {
		TenantOwned => scope.tenant(),
		_ => scope.workspace(),
	}
}

/// The owners of all rows of `table` that `scope` shows.
async fn owners(pool: &Pool, table: &Table, scope: &DatabaseScope) -> crate::Result<Vec<Uuid>> {
	let column = match table.classification {
		TenantOwned => "tenant_id",
		_ => "workspace_id",
	};
	query_scalar(&format!(
		"SELECT {column} AS owner FROM {} ORDER BY 1",
		table.name
	))
	.scalar_all(pool.in_scope(scope))
	.await
}

/// The policies bind every login that runs our code, the owner of the schema included.
#[rstest::rstest]
#[case::server("aidash_server", &[])]
#[case::worker(
	"aidash_worker",
	&[
		"tenant_invitations", "configurator_sessions", "configurator_messages", "configurator_models",
		"tenant_inspection_usage", "tenant_audit_events"
	]
)]
#[case::owner("aidash_owner", &[])]
#[tokio::test]
async fn a_scope_shows_its_own_row_of_every_table(
	#[future] database: DatabaseFixture,
	#[case] login: &str,
	#[case] closed: &[&str],
) {
	// Arrange
	let db = database.await;
	let both = populate(&db).await;
	let pool = Pool::from(
		sqlx::postgres::PgPoolOptions::new()
			.max_connections(2)
			.connect(&with_login(&db.url, login))
			.await
			.unwrap(),
	);

	for table in owned() {
		let (name, tier) = (table.name, table.classification);
		let refused = async |scope: DatabaseScope, code: &str| {
			let error = owners(&pool, table, &scope).await.expect_err(name);
			assert!(error.has_database_code(code), "{name} {scope:?}: {error}");
		};
		if closed.contains(&name) {
			refused(both[0], NOT_GRANTED).await;
			refused(DatabaseScope::System(SystemScan::ReadyRuns), NOT_GRANTED).await;
			continue;
		}
		// Act + Assert
		refused(DatabaseScope::Global, SCOPE_MISSING).await;
		for scope in both {
			for scope in [scope, DatabaseScope::Tenant(scope.tenant().unwrap())] {
				match owner(tier, &scope) {
					Some(own) => {
						let shown = owners(&pool, table, &scope).await.unwrap();
						assert_eq!(shown, [own], "{name} {scope:?}");
					}
					None => refused(scope, SCOPE_MISSING).await,
				}
			}
		}
		let mut all = both.map(|scope| owner(tier, &scope).unwrap());
		all.sort();
		let scan = DatabaseScope::System(SystemScan::ReadyRuns);
		assert_eq!(owners(&pool, table, &scan).await.unwrap(), all, "{name}");
	}
	pool.close().await;
}

/// Deleting the row of a Tenant or of a Workspace is the whole purge: everything it
/// owns goes along, whichever way the references run, and nothing else does.
#[rstest::rstest]
#[case::tenant("tenants")]
#[case::workspace("workspaces")]
#[tokio::test]
async fn deleting_an_owner_deletes_all_it_owns_and_no_more(
	#[future] database: DatabaseFixture,
	#[case] of: &str,
) {
	// Arrange
	let db = database.await;
	let both = populate(&db).await;
	let [gone, _] = both;
	let whole_tenant = of == "tenants";
	let scope = if whole_tenant {
		DatabaseScope::Tenant(gone.tenant().unwrap())
	} else {
		gone
	};
	let pool = db.pool().await;

	// Act
	let mut tx = pool.begin(&scope).await.unwrap();
	let deleted = query(&format!("DELETE FROM {of}"))
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// Assert
	assert_eq!(deleted.rows_affected(), 1);
	for table in owned() {
		let tier = table.classification;
		let mut left = both
			.iter()
			.filter(|scope| **scope != gone || (tier == TenantOwned && !whole_tenant))
			.map(|scope| owner(tier, scope).unwrap())
			.collect::<Vec<_>>();
		left.sort();
		assert_eq!(
			owners(&pool, table, &TEST_FIXTURE).await.unwrap(),
			left,
			"{}",
			table.name
		);
	}
	pool.close().await;
}
