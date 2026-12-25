//! Native management-process lifecycle coverage with disposable Reinhardt fixtures.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../identity/tests/deployment.rs"]
mod dashboard;
#[path = "database_roles.rs"]
mod database_roles;
#[path = "support/deployment.rs"]
mod deployment;
#[path = "startup.rs"]
mod harness;
#[path = "support/manage.rs"]
mod manage;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
#[path = "offering.rs"]
mod offering;
#[allow(unused_imports)]
use aidash_server_test_support::otlp;
#[path = "row_level_security.rs"]
mod row_level_security;
#[path = "tenancy.rs"]
mod tenancy;
#[allow(unused_imports)]
use aidash_server_test_support::tenant_roots;
