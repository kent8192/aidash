use super::{Access, LockKey, LockMode, LockResource, Uuid, ensure_area_row, lock_order};
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		workspaces::repositories::topology::test_fixtures::FixtureEnv,
	},
	database::fixture::AccessFixture as _,
	egress_tests::statements::recorded as record_sql,
};
use serde_json::json;
