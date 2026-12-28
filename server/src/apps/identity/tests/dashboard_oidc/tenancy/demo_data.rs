//! Demo Reservations (#432, ADR 0079): the first External Identity that signs
//! in with a reserved verified email address is mapped, and loading maps an
//! identity that already exists, over PostgreSQL.
use super::*;
use aidash_domain::identity::dashboard::SignIn;
use aidash_domain::identity::tenant_administration::add_user_subject;
use aidash_server::apps::identity::models::DemoReservation;
use aidash_server::database::test_root;
use std::collections::BTreeSet;

const GOOGLE: &str = "https://accounts.google.com";

fn rules(personal_tenants: bool) -> TenancyRules {
	TenancyRules {
		personal_tenants,
		..TenancyRules::of(Offering::SelfHosted)
	}
}

impl Deployment {
	/// A Tenant a Deployment Administrator creates, with a user subject in the
	/// `members` group: what loading Demo data leaves before the people step.
	async fn demo_tenant(&self, label: &str, subject: &str) -> String {
		let (status, created) = self
			.as_deployment_administrator("POST", "/api/tenants", json!({"label":label}))
			.await;
		assert_eq!(status, 201, "{created}");
		let tenant = created["name"].as_str().unwrap().to_owned();
		let authorization = aidash_server::authorization::Authorization {
			pool: self.federation.store.pool.clone(),
		};
		let current = aidash_server::database::test_root(async |outside| {
			authorization.snapshot(outside, &tenant).await
		})
		.await
		.unwrap();
		let mut bundle = current.bundle.clone();
		add_user_subject(
			&mut bundle,
			subject,
			&BTreeSet::from(["members".to_owned()]),
		)
		.unwrap();
		authorization
			.replace(
				&tenant,
				current.revision,
				bundle,
				"deployment_administrator",
			)
			.await
			.unwrap();
		tenant
	}

	/// The people step for one person.
	async fn provide(&self, tenant: &str, email: &str, subject: &str) {
		test_root(async |outside| {
			DemoReservation::provide(
				outside,
				&self.federation.store.pool,
				self.federation.config.dashboard_policy().as_ref(),
				tenant,
				email,
				subject,
			)
			.await
		})
		.await
		.unwrap();
	}

	/// A sign-in of a new External Identity, as the dashboard admits it.
	async fn sign_in_as(&self, subject: &str, email: Option<&str>) -> Uuid {
		let account = test_root(async |outside| {
			aidash_server::authorization::sign_in::admit(
				outside,
				&self.federation,
				&SignIn {
					issuer: GOOGLE.into(),
					subject: subject.into(),
					auth_time: chrono::Utc::now(),
					verified_email: email.map(str::to_owned),
					display_name: None,
				},
			)
			.await
		})
		.await
		.unwrap();
		account.id
	}

	async fn mappings(&self, identity: Uuid, tenant: &str) -> i64 {
		self.count(&format!(
			"SELECT count(*) FROM dashboard_mappings WHERE identity_id = '{identity}' AND tenant = '{tenant}' AND enabled"
		))
		.await
	}

	/// Who spent the Reservation of `email` in `tenant`: `None` while unspent.
	async fn spent_by(&self, tenant: &str, email: &str) -> Option<Uuid> {
		sqlx::query_scalar(
			"SELECT spent_by FROM demo_reservations WHERE tenant = $1 AND email = $2",
		)
		.bind(tenant)
		.bind(email)
		.fetch_one(self.federation.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	async fn personal_tenants(&self, identity: Uuid) -> i64 {
		self.count(&format!(
			"SELECT count(*) FROM personal_tenants WHERE identity_id = '{identity}'"
		))
		.await
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_reserved_email_signing_in_is_mapped_and_spends_the_reservation(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(true), true).await;
	let tenant = d.demo_tenant("Acme Research", "dana").await;
	d.provide(&tenant, "Dana@Example.com", "dana").await;
	assert_eq!(d.spent_by(&tenant, "dana@example.com").await, None);

	let identity = d.sign_in_as("dana-google", Some("DANA@example.com")).await;

	assert_eq!(d.mappings(identity, &tenant).await, 1);
	assert_eq!(
		d.spent_by(&tenant, "dana@example.com").await,
		Some(identity)
	);
	// The Reservation adds only the Mapping: the Personal Tenant follows the
	// Tenancy Rules as before.
	assert_eq!(d.personal_tenants(identity).await, 1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_administration_history WHERE action = 'demo_reservation.fulfil' \
			 AND actor_kind = 'demo_data' AND identity_id = '{identity}' AND tenant = '{tenant}' AND subject = 'dana'"
		))
		.await,
		1
	);
	// A later sign-in of the same identity adds nothing.
	d.sign_in_as("dana-google", Some("dana@example.com")).await;
	assert_eq!(d.mappings(identity, &tenant).await, 1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_mappings WHERE tenant = '{tenant}'"
		))
		.await,
		1
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_second_external_identity_with_the_same_email_gets_nothing(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let tenant = d.demo_tenant("Acme Research", "dana").await;
	d.provide(&tenant, "dana@example.com", "dana").await;

	let first = d.sign_in_as("dana-google", Some("dana@example.com")).await;
	let second = d
		.sign_in_as("dana-password", Some("dana@example.com"))
		.await;

	assert_eq!(d.mappings(first, &tenant).await, 1);
	assert_eq!(d.mappings(second, &tenant).await, 0);
	assert_eq!(d.spent_by(&tenant, "dana@example.com").await, Some(first));
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_deployment_that_does_not_load_demo_data_fulfils_nothing(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let tenant = d.demo_tenant("Acme Research", "dana").await;
	d.provide(&tenant, "dana@example.com", "dana").await;

	let identity = d.sign_in_as("dana-google", Some("dana@example.com")).await;

	assert_eq!(d.mappings(identity, &tenant).await, 0);
	assert_eq!(d.spent_by(&tenant, "dana@example.com").await, None);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_sign_in_without_a_verified_email_fulfils_nothing(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let tenant = d.demo_tenant("Acme Research", "dana").await;
	d.provide(&tenant, "dana@example.com", "dana").await;

	let identity = d.sign_in_as("dana-google", None).await;

	assert_eq!(d.mappings(identity, &tenant).await, 0);
	assert_eq!(d.spent_by(&tenant, "dana@example.com").await, None);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_identity_that_exists_before_the_load_is_mapped_at_load_time(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let tenant = d.demo_tenant("Acme Research", "alex").await;
	// `person` holds alex@example.com and signed in before any load.
	let alex = d.person("alex").await;

	d.provide(&tenant, "alex@example.com", "alex").await;

	assert_eq!(d.mappings(alex.identity, &tenant).await, 1);
	assert_eq!(
		d.spent_by(&tenant, "alex@example.com").await,
		Some(alex.identity)
	);
	// Loading again changes nothing.
	d.provide(&tenant, "alex@example.com", "alex").await;
	assert_eq!(d.mappings(alex.identity, &tenant).await, 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_address_more_than_one_identity_holds_stays_reserved_at_load_time(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let tenant = d.demo_tenant("Acme Research", "dana").await;
	let first = d.sign_in_as("dana-google", Some("dana@example.com")).await;
	let second = d
		.sign_in_as("dana-password", Some("dana@example.com"))
		.await;

	d.provide(&tenant, "dana@example.com", "dana").await;

	assert_eq!(d.mappings(first, &tenant).await, 0);
	assert_eq!(d.mappings(second, &tenant).await, 0);
	assert_eq!(d.spent_by(&tenant, "dana@example.com").await, None);
	// The next sign-in of either spends it.
	d.sign_in_as("dana-password", Some("dana@example.com"))
		.await;
	assert_eq!(d.mappings(second, &tenant).await, 1);
	assert_eq!(d.spent_by(&tenant, "dana@example.com").await, Some(second));
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn reservations_in_two_demo_tenants_are_both_fulfilled(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let acme = d.demo_tenant("Acme Research", "dana").await;
	let globex = d.demo_tenant("Globex", "dana-globex").await;
	d.provide(&acme, "dana@example.com", "dana").await;
	d.provide(&globex, "dana@example.com", "dana-globex").await;

	let identity = d.sign_in_as("dana-google", Some("dana@example.com")).await;

	assert_eq!(d.mappings(identity, &acme).await, 1);
	assert_eq!(d.mappings(identity, &globex).await, 1);
	assert_eq!(d.spent_by(&acme, "dana@example.com").await, Some(identity));
	assert_eq!(
		d.spent_by(&globex, "dana@example.com").await,
		Some(identity)
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_reservation_that_cannot_be_spent_never_blocks_the_sign_in(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let acme = d.demo_tenant("Acme Research", "dana").await;
	let globex = d.demo_tenant("Globex", "dana-globex").await;
	// The first Reservation names a subject its Tenant no longer has.
	d.provide(&acme, "dana@example.com", "ghost").await;
	d.provide(&globex, "dana@example.com", "dana-globex").await;

	let identity = d.sign_in_as("dana-google", Some("dana@example.com")).await;

	assert_eq!(d.mappings(identity, &acme).await, 0);
	assert_eq!(d.spent_by(&acme, "dana@example.com").await, None);
	assert_eq!(d.mappings(identity, &globex).await, 1);
	assert_eq!(
		d.spent_by(&globex, "dana@example.com").await,
		Some(identity)
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_reserves_both_roles_and_reruns_idempotently(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let first = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"dana@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	let second = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"dana@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(first.tenant, second.tenant);
	assert!(first.created);
	assert!(!second.created);
	let snapshot = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization { pool: pool.clone() }
			.snapshot(outside, &first.tenant)
			.await
	})
	.await
	.unwrap();
	assert!(
		aidash_domain::identity::tenancy::has_unconditional_administrator(
			&snapshot.bundle,
			["owner"]
		)
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM tenants WHERE name = '{}' AND created_by_kind = 'host_access'",
			first.tenant
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM nodes WHERE tenant = '{}' AND created_by_kind = 'host_access'",
			first.tenant
		))
		.await,
		1
	);
	assert_eq!(d.spent_by(&first.tenant, "dana@example.com").await, None);
	assert_eq!(d.count("SELECT count(*) FROM bootstrap_deployment_administrator_reservations WHERE email = 'dana@example.com' AND issuer = 'host_access'").await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM demo_reservations WHERE tenant = '{}' AND email = 'dana@example.com' AND subject = 'owner' AND source = 'host_access'", first.tenant)).await, 1);
	let identity = d
		.sign_in_as("dana-bootstrap", Some("DANA@example.com"))
		.await;
	assert_eq!(d.mappings(identity, &first.tenant).await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{identity}' AND enabled")).await, 1);
	assert_eq!(
		d.count("SELECT count(*) FROM bootstrap_deployment_administrator_reservations")
			.await,
		0
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_administration_history WHERE actor_kind = 'host_access' AND identity_id = '{identity}' AND action = 'deployment_administrator.grant'")).await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_administration_history WHERE actor_kind = 'host_access' AND identity_id = '{identity}' AND action = 'demo_reservation.fulfil'")).await, 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_grants_an_existing_identity_immediately(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let identity = d
		.sign_in_as("existing-bootstrap", Some("existing@example.com"))
		.await;
	let result = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"existing@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(d.mappings(identity, &result.tenant).await, 1);
	let again = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"existing@example.com",
			&result.tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(again.tenant_administrator, "already mapped");
	assert_eq!(again.deployment_administrator, "already granted");
	assert_eq!(d.mappings(identity, &result.tenant).await, 1);
	let db = d.federation.store.pool.fixture_driver();
	sqlx::query(
		"UPDATE dashboard_mappings SET enabled = false WHERE identity_id = $1 AND tenant = $2",
	)
	.bind(identity)
	.bind(&result.tenant)
	.execute(db)
	.await
	.unwrap();
	sqlx::query(
		"UPDATE dashboard_deployment_administrator_grants SET enabled = false WHERE identity_id = $1",
	)
	.bind(identity)
	.execute(db)
	.await
	.unwrap();
	let recovered = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"existing@example.com",
			&result.tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(recovered.tenant_administrator, "mapped");
	assert_eq!(recovered.deployment_administrator, "granted");
	assert_eq!(d.mappings(identity, &result.tenant).await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{identity}' AND enabled")).await, 1);
	assert_eq!(
		d.count("SELECT count(*) FROM bootstrap_deployment_administrator_reservations")
			.await,
		0
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_reuses_name_and_refuses_ambiguous_labels(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let a = d.demo_tenant("Duplicate", "member-a").await;
	let b = d.demo_tenant("Duplicate", "member-b").await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let error = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"admin@example.com",
			"Duplicate",
		)
		.await
	})
	.await
	.unwrap_err()
	.to_string();
	assert!(error.contains(&a));
	assert!(error.contains(&b));
	let by_name = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"admin@example.com",
			&a,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(by_name.tenant, a);
	assert!(!by_name.created);
	d.finish().await;
}

struct BoundIssuer(String);
impl aidash_application::ports::authorization::dashboard::Issuers for BoundIssuer {
	fn admitted(&self) -> Vec<String> {
		vec![GOOGLE.to_owned()]
	}
	fn restriction(&self, issuer: &str) -> Option<String> {
		(issuer == GOOGLE).then(|| self.0.clone())
	}
	fn restricted_issuer(&self, tenant: &str) -> Option<String> {
		(tenant == self.0).then(|| GOOGLE.to_owned())
	}
}

#[rstest::rstest]
#[tokio::test]
async fn demo_reservation_never_maps_a_tenant_bound_issuer(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let tenant = d.demo_tenant("Bound", "dana").await;
	let identity = d
		.sign_in_as("bound-person", Some("bound@example.com"))
		.await;
	let policy = aidash_application::ports::authorization::dashboard::AccountPolicy {
		issuers: std::sync::Arc::new(BoundIssuer(tenant.clone())),
		authority: None,
		personal_tenants: false,
		demo_data: true,
	};
	test_root(async |outside| {
		DemoReservation::provide(
			outside,
			&d.federation.store.pool,
			Some(&policy),
			&tenant,
			"bound@example.com",
			"dana",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(d.mappings(identity, &tenant).await, 0);
	assert_eq!(d.spent_by(&tenant, "bound@example.com").await, None);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_tenant_bound_issuer_never_claims_the_deployment_administrator_reservation(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::identity::models::BootstrapDeploymentAdministratorReservation;
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let other = d.demo_tenant("Other", "member").await;
	let result = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			&d.federation.config,
			"ops@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(result.deployment_administrator, "reserved");
	// An identity whose issuer is bound to another Tenant signs in with the
	// reserved address.
	let bound = d.sign_in_as("bound-ops", None).await;
	let policy = aidash_application::ports::authorization::dashboard::AccountPolicy {
		issuers: std::sync::Arc::new(BoundIssuer(other)),
		authority: None,
		personal_tenants: false,
		demo_data: false,
	};
	test_root(async |outside| {
		BootstrapDeploymentAdministratorReservation::consume(
			outside,
			pool,
			Some(&policy),
			"ops@example.com",
			bound,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{bound}' AND enabled")).await, 0);
	assert_eq!(
		d.count("SELECT count(*) FROM bootstrap_deployment_administrator_reservations WHERE email = 'ops@example.com'")
			.await,
		1
	);
	// The reservation still waits for an identity that may hold the role.
	let free = d.sign_in_as("free-ops", Some("ops@example.com")).await;
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{free}' AND enabled")).await, 1);
	assert_eq!(
		d.count("SELECT count(*) FROM bootstrap_deployment_administrator_reservations")
			.await,
		0
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_deployment_administrator_reservation_follows_the_tenant_reservation_holder(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::identity::models::BootstrapDeploymentAdministratorReservation;
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let policy = d.federation.config.dashboard_policy();
	let a = d.sign_in_as("split-first", Some("split@example.com")).await;
	let b = d
		.sign_in_as("split-second", Some("split@example.com"))
		.await;
	let result = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			&d.federation.config,
			"split@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(result.deployment_administrator, "reserved");
	// Identity A wins the Tenant reservation, as a concurrent sign-in can
	// before B reaches the Deployment Administrator reservation.
	sqlx::query(
		"UPDATE demo_reservations SET spent_at = clock_timestamp(), spent_by = $1 WHERE email = 'split@example.com' AND source = 'host_access'",
	)
	.bind(a)
	.execute(pool.fixture_driver())
	.await
	.unwrap();
	test_root(async |outside| {
		BootstrapDeploymentAdministratorReservation::consume(
			outside,
			pool,
			policy.as_ref(),
			"split@example.com",
			b,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{b}' AND enabled")).await, 0);
	test_root(async |outside| {
		BootstrapDeploymentAdministratorReservation::consume(
			outside,
			pool,
			policy.as_ref(),
			"split@example.com",
			a,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{a}' AND enabled")).await, 1);
	assert_eq!(
		d.count("SELECT count(*) FROM bootstrap_deployment_administrator_reservations")
			.await,
		0
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_coexists_with_an_existing_demo_reservation(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), true).await;
	let tenant = d.demo_tenant("Demo", "alex").await;
	let identity = d.sign_in_as("alex-demo", Some("alex@example.com")).await;
	d.provide(&tenant, "alex@example.com", "alex").await;
	let result = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"alex@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(result.tenant, tenant);
	assert_eq!(d.mappings(identity, &tenant).await, 2);
	assert_eq!(d.count(&format!("SELECT count(*) FROM demo_reservations WHERE tenant = '{tenant}' AND email = 'alex@example.com' AND spent_by = '{identity}'")).await, 2);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{identity}' AND enabled")).await, 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_with_ambiguous_email_waits_for_the_next_sign_in(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let a = d
		.sign_in_as("shared-first", Some("shared@example.com"))
		.await;
	let b = d
		.sign_in_as("shared-second", Some("shared@example.com"))
		.await;
	let result = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"shared@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(result.tenant_administrator, "reserved");
	assert_eq!(result.deployment_administrator, "reserved");
	assert_eq!(d.mappings(a, &result.tenant).await, 0);
	assert_eq!(d.mappings(b, &result.tenant).await, 0);
	d.sign_in_as("shared-second", Some("shared@example.com"))
		.await;
	assert_eq!(d.mappings(b, &result.tenant).await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{b}' AND enabled")).await, 1);
	d.sign_in_as("shared-first", Some("shared@example.com"))
		.await;
	let again = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"shared@example.com",
			&result.tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(again.tenant_administrator, "already mapped");
	assert_eq!(again.deployment_administrator, "already granted");
	assert_eq!(d.mappings(a, &result.tenant).await, 0);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{a}' AND enabled")).await, 0);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_bootstrap_reuses_one_tenant_and_reservations(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let (a, b) = tokio::join!(
		async {
			tokio::spawn({
				let (pool, config) = (pool.clone(), config.clone());
				async move {
					test_root(async |outside| {
						aidash_server::apps::identity::services::bootstrap_command::bootstrap(
							outside,
							&pool,
							&config,
							"race@example.com",
							"Race",
						)
						.await
					})
					.await
				}
			})
			.await
			.unwrap()
		},
		test_root(async |outside| {
			aidash_server::apps::identity::services::bootstrap_command::bootstrap(
				outside,
				pool,
				config,
				"race@example.com",
				"Race",
			)
			.await
		}),
	);
	let a = a.unwrap();
	let b = b.unwrap();
	assert_eq!(a.tenant, b.tenant);
	assert_eq!(
		d.count("SELECT count(*) FROM tenants WHERE label = 'Race'")
			.await,
		1
	);
	assert_eq!(d.count("SELECT count(*) FROM bootstrap_deployment_administrator_reservations WHERE email = 'race@example.com'").await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM demo_reservations WHERE tenant = '{}' AND email = 'race@example.com' AND source = 'host_access'", a.tenant)).await, 1);
	d.finish().await;
}

impl Deployment {
	async fn change_policy(
		&self,
		tenant: &str,
		change: impl FnOnce(&mut aidash_domain::policy::PolicyBundle),
	) {
		let authorization = aidash_server::authorization::Authorization {
			pool: self.federation.store.pool.clone(),
		};
		let mut snapshot = aidash_server::database::test_root(async |outside| {
			authorization.snapshot(outside, tenant).await
		})
		.await
		.unwrap();
		change(&mut snapshot.bundle);
		authorization
			.replace(
				tenant,
				snapshot.revision,
				snapshot.bundle,
				"deployment_administrator",
			)
			.await
			.unwrap();
	}

	/// Changes subject `name` of `tenant`'s policy, as a Tenant Administrator
	/// replacing the policy would.
	async fn change_subject(
		&self,
		tenant: &str,
		name: &str,
		change: impl FnOnce(&mut aidash_domain::policy::Subject),
	) {
		self.change_policy(tenant, |bundle| {
			change(bundle.subjects.get_mut(name).unwrap())
		})
		.await;
	}

	async fn subject(&self, tenant: &str, name: &str) -> Option<aidash_domain::policy::Subject> {
		aidash_server::database::test_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: self.federation.store.pool.clone(),
			}
			.snapshot(outside, tenant)
			.await
		})
		.await
		.unwrap()
		.bundle
		.subjects
		.get(name)
		.cloned()
	}
}

/// #966: an unusable `owner` is never restored. The address gets a
/// `host-administrator` subject, and the other identities still mapped to
/// `owner` stay without authority.
#[rstest::rstest]
#[tokio::test]
async fn bootstrap_recovers_a_tenant_whose_owner_is_disabled(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[values(true, false)] assignable: bool,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let first = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"first@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	let tenant = first.tenant;
	assert_eq!(first.subject, "owner");
	let earlier = d.sign_in_as("first-owner", Some("first@example.com")).await;
	assert_eq!(d.mappings(earlier, &tenant).await, 1);
	d.change_policy(&tenant, |bundle| {
		bundle.subjects.get_mut("owner").unwrap().enabled = false;
		bundle.groups.get_mut("administrators").unwrap().assignable = assignable;
	})
	.await;

	let second = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"second@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(second.subject, "host-administrator");
	assert_eq!(second.tenant_administrator, "reserved");
	assert_eq!(second.deployment_administrator, "reserved");
	assert!(!d.subject(&tenant, "owner").await.unwrap().enabled);
	// The earlier identity's Mapping to `owner` is left as it was.
	assert_eq!(d.mappings(earlier, &tenant).await, 1);

	let again = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"second@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(again.subject, "host-administrator");
	assert_eq!(again.tenant_administrator, "already reserved");
	assert!(d.subject(&tenant, "host-administrator-2").await.is_none());

	let identity = d
		.sign_in_as("second-admin", Some("second@example.com"))
		.await;
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_mappings WHERE identity_id = '{identity}' AND tenant = '{tenant}' AND subject = 'host-administrator' AND enabled")).await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{identity}' AND enabled")).await, 1);
	assert!(!d.subject(&tenant, "owner").await.unwrap().enabled);
	d.finish().await;
}

/// #1170: a whole-policy replacement that dropped `administrators` and what
/// allows it is repaired, and the address is mapped as Tenant Administrator.
#[rstest::rstest]
#[tokio::test]
async fn bootstrap_repairs_a_policy_without_administrators(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_domain::identity::tenancy::{
		has_administrator_group, has_unconditional_administrator,
	};
	use aidash_server::apps::identity::services::bootstrap_command::bootstrap;
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let tenant = d.demo_tenant("Integration", "worker").await;
	d.change_policy(&tenant, |bundle| {
		bundle
			.subjects
			.retain(|_, subject| !subject.groups.contains("administrators"));
		bundle.groups.remove("administrators");
		bundle
			.policies
			.retain(|policy| policy.id != "administrators");
	})
	.await;
	let identity = d
		.sign_in_as("integrator", Some("integrator@example.com"))
		.await;

	let outcome = test_root(async |outside| {
		bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"integrator@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap();

	assert_eq!(outcome.tenant_administrator, "mapped");
	assert_eq!(outcome.deployment_administrator, "granted");
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_mappings WHERE identity_id = '{identity}' AND tenant = '{tenant}' AND subject = '{}' AND enabled", outcome.subject)).await, 1);
	let bundle = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: d.federation.store.pool.clone(),
		}
		.snapshot(outside, &tenant)
		.await
	})
	.await
	.unwrap()
	.bundle;
	assert!(bundle.groups["administrators"].assignable);
	assert!(has_unconditional_administrator(
		&bundle,
		[outcome.subject.as_str()]
	));
	assert!(has_administrator_group(&bundle));
	// `members` is never restored, and the integration's own subject stays.
	assert!(bundle.subjects.contains_key("worker"));
	d.finish().await;
}

/// #1170: a deny is the Tenant's choice. Bootstrap refuses the Tenant without
/// changing its policy, and still grants Deployment Administrator.
#[rstest::rstest]
#[tokio::test]
async fn bootstrap_refused_by_a_deny_still_grants_deployment_administrator(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_domain::policy::{Effect, Policy, ResourceSelector, SubjectSelector};
	use aidash_server::apps::identity::services::bootstrap_command::bootstrap;
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let tenant = d.demo_tenant("Denied", "worker").await;
	d.change_policy(&tenant, |bundle| {
		bundle.policies.push(Policy {
			id: "no-policy-writers".into(),
			effect: Effect::Deny,
			subjects: SubjectSelector {
				groups: ["administrators".to_owned()].into(),
				..Default::default()
			},
			actions: ["policy.update".to_owned()].into(),
			resources: ResourceSelector {
				kinds: ["*".to_owned()].into(),
				ids: BTreeSet::new(),
			},
			condition: None,
		});
	})
	.await;
	let before = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: d.federation.store.pool.clone(),
		}
		.snapshot(outside, &tenant)
		.await
	})
	.await
	.unwrap()
	.revision;
	let identity = d.sign_in_as("denied", Some("denied@example.com")).await;

	let error = test_root(async |outside| {
		bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"denied@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap_err()
	.to_string();

	assert!(error.contains("denies subject"), "{error}");
	assert!(
		error.contains("Deployment Administrator: granted"),
		"{error}"
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{identity}' AND enabled")).await, 1);
	assert_eq!(d.mappings(identity, &tenant).await, 0);
	let after = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: d.federation.store.pool.clone(),
		}
		.snapshot(outside, &tenant)
		.await
	})
	.await
	.unwrap();
	assert_eq!(after.revision, before);
	assert!(
		after
			.bundle
			.policies
			.iter()
			.all(|policy| policy.id != "administrators-2")
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_keeps_a_removed_administrator_subject_dormant(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::identity::services::bootstrap_command::bootstrap;
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let former = d.sign_in_as("former", Some("former@example.com")).await;
	let tenant = d.demo_tenant("Existing", "owner").await;
	d.change_subject(&tenant, "owner", |owner| owner.enabled = false)
		.await;
	let first = test_root(async |outside| {
		bootstrap(outside, pool, config, "former@example.com", &tenant).await
	})
	.await
	.unwrap();
	assert_eq!(first.subject, "host-administrator");
	assert_eq!(d.mappings(former, &tenant).await, 1);
	d.change_policy(&tenant, |bundle| {
		bundle.subjects.remove(&first.subject);
	})
	.await;

	let second = test_root(async |outside| {
		bootstrap(outside, pool, config, "replacement@example.com", &tenant).await
	})
	.await
	.unwrap();
	assert_eq!(second.subject, "host-administrator-2");
	assert!(d.subject(&tenant, &first.subject).await.is_none());
	assert_eq!(d.mappings(former, &tenant).await, 1);
	d.finish().await;
}

/// #966: an address whose subject became unusable moves to the next free
/// `host-administrator` subject; its old Mapping is left alone.
#[rstest::rstest]
#[tokio::test]
async fn bootstrap_moves_a_mapped_address_off_an_unusable_subject(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let identity = d.sign_in_as("moving", Some("moving@example.com")).await;
	let first = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"moving@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap();
	let tenant = first.tenant;
	d.change_subject(&tenant, "owner", |owner| {
		owner.groups.remove("administrators");
	})
	.await;
	let moved = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"moving@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(moved.subject, "host-administrator");
	assert_eq!(moved.tenant_administrator, "mapped");
	assert_eq!(d.mappings(identity, &tenant).await, 2);
	assert_eq!(
		d.spent_by(&tenant, "moving@example.com").await,
		Some(identity)
	);

	d.change_subject(&tenant, "host-administrator", |subject| {
		subject.enabled = false;
	})
	.await;
	let next = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"moving@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(next.subject, "host-administrator-2");
	assert_eq!(next.tenant_administrator, "mapped");
	assert!(
		!d.subject(&tenant, "host-administrator")
			.await
			.unwrap()
			.enabled
	);
	assert_eq!(d.mappings(identity, &tenant).await, 3);
	d.finish().await;
}

/// #966: Deployment Administrator is Deployment-wide, so Bootstrap grants it
/// even when the Tenant cannot be recovered, and still reports the Tenant.
#[rstest::rstest]
#[tokio::test]
async fn bootstrap_grants_deployment_administrator_when_the_tenant_is_deleted(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let tenant = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"keeper@example.com",
			"default",
		)
		.await
	})
	.await
	.unwrap()
	.tenant;
	sqlx::query(
		"INSERT INTO tenant_deletions \
		 (id, tenant, deleted_at, deleted_by_kind, purge_after, purge_failures) \
		 VALUES ($1, $2, now(), 'deployment_administrator', now() + interval '1 day', 0)",
	)
	.bind(Uuid::new_v4())
	.bind(&tenant)
	.execute(pool.fixture_driver())
	.await
	.unwrap();
	let identity = d.sign_in_as("rescuer", Some("rescuer@example.com")).await;

	let error = test_root(async |outside| {
		aidash_server::apps::identity::services::bootstrap_command::bootstrap(
			outside,
			pool,
			config,
			"rescuer@example.com",
			&tenant,
		)
		.await
	})
	.await
	.unwrap_err()
	.to_string();

	assert!(error.contains("Tenant is deleted"), "{error}");
	assert!(
		error.contains("Deployment Administrator: granted"),
		"{error}"
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{identity}' AND enabled")).await, 1);
	assert_eq!(d.mappings(identity, &tenant).await, 0);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_grants_deployment_administrator_with_an_invalid_tenant_selector(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::identity::services::bootstrap_command::bootstrap;
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let identity = d.sign_in_as("rescuer", Some("rescuer@example.com")).await;
	let error = test_root(async |outside| {
		bootstrap(
			outside,
			&d.federation.store.pool,
			&d.federation.config,
			"rescuer@example.com",
			"   ",
		)
		.await
	})
	.await
	.unwrap_err()
	.to_string();
	assert!(error.contains("label needs 1 to 64 characters"), "{error}");
	assert!(
		error.contains("Deployment Administrator: granted"),
		"{error}"
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{identity}' AND enabled")).await, 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn bootstrap_fallback_waits_for_a_concurrent_host_access_reservation_spend(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::identity::services::bootstrap_command::bootstrap;
	const EMAIL: &str = "race@example.com";
	let d = Deployment::with_demo_data(runtime, rules(false), false).await;
	let pool = &d.federation.store.pool;
	let config = &d.federation.config;
	let tenant =
		test_root(async |outside| bootstrap(outside, pool, config, EMAIL, "initial").await)
			.await
			.unwrap()
			.tenant;
	let first = d.sign_in_as("first", None).await;
	let second = d.sign_in_as("second", None).await;
	d.demo_tenant("Ambiguous", "admin").await;
	d.demo_tenant("Ambiguous", "admin").await;
	let fixture = pool.fixture_driver();
	// Only the first identity is visible as an address holder when fallback starts.
	sqlx::query("UPDATE dashboard_identities SET verified_email = $1 WHERE id = $2")
		.bind(EMAIL)
		.bind(first)
		.execute(fixture)
		.await
		.unwrap();
	let mut spending = d
		.federation
		.store
		.pool
		.begin_elsewhere(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
		.scalar_one(spending.as_mut())
		.await
		.unwrap();
	aidash_server::database::lock_order::advisory_xact(
		spending.as_mut(),
		aidash_server::database::lock_order::LockResource::AdvisoryBootstrapEmail,
		aidash_server::database::lock_order::LockKey::Text(EMAIL.to_owned()),
		vec![reinhardt::query::SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![
				reinhardt::query::Expr::value(EMAIL).into(),
				reinhardt::query::Expr::value(892_895_i64).into(),
			],
		)],
	)
	.await
	.unwrap();
	// Commit the competing spend while fallback is waiting to grant, after
	// an unlocked read would already have picked the first identity.
	aidash_server::database::native::query(
		"UPDATE demo_reservations SET spent_at = now(), spent_by = $1 WHERE tenant = $2 AND email = $3",
	)
	.bind(second)
	.bind(&tenant)
	.bind(EMAIL)
	.execute(&mut *spending)
	.await
	.unwrap();

	let call =
		test_root(async |outside| bootstrap(outside, pool, config, EMAIL, "Ambiguous").await);
	let release_after_wait = async {
		tokio::time::timeout(std::time::Duration::from_secs(10), async {
			loop {
				let waiting: bool = sqlx::query_scalar(
					"SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid)))",
				)
				.bind(pid)
				.fetch_one(fixture)
				.await
				.unwrap();
				if waiting {
					break;
				}
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap();
		spending.commit().await.unwrap();
	};
	let (result, ()) = tokio::join!(call, release_after_wait);
	let error = result.unwrap_err().to_string();
	assert!(error.contains("multiple Tenants"), "{error}");
	assert!(
		error.contains("Deployment Administrator: already reserved"),
		"{error}"
	);
	assert_eq!(d.spent_by(&tenant, EMAIL).await, Some(second));
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_deployment_administrator_grants WHERE identity_id = '{first}' AND enabled")).await, 0);
	d.finish().await;
}
