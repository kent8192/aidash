//! App-local distributed protocol E2E tests using native framework fixtures.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "fixtures.rs"]
pub(crate) mod fixtures;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
#[path = "protocol.rs"]
mod protocol;
#[allow(unused_imports)]
use aidash_server_test_support::settings;
#[allow(unused_imports)]
use aidash_server_test_support::state;
