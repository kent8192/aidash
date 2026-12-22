//! A person's own time zone and a Tenant's default (#1867).
use super::*;

fn mine(tenant: &str) -> String {
	format!("/api/tenants/{tenant}/time-zone/mine")
}

/// A person signed in to one Tenant through their Mapping.
struct Caller<'a> {
	d: &'a Deployment,
	person: &'a Person,
	context: &'a str,
}

impl Caller<'_> {
	async fn call(&self, method: &str, path: String, body: Value) -> (u16, Value) {
		self.d
			.as_person(self.person, method, &path, Some(self.context), body)
			.await
	}
}

#[rstest::rstest]
#[tokio::test]
async fn time_zones_follow_the_person_and_the_tenant_default(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("zone-creator").await;
	let bob = d.person("zone-member").await;
	let mut tenants = Vec::new();
	for label in ["Zones", "Second"] {
		let (status, created) = d
			.as_person(&alice, "POST", "/api/tenants", None, json!({"label":label}))
			.await;
		assert_eq!(status, 201, "{created}");
		tenants.push(created["name"].as_str().unwrap().to_owned());
	}
	let (tenant, second) = (&tenants[0], &tenants[1]);
	let alice_context = d.context(&alice, tenant).await;
	let second_context = d.context(&alice, second).await;
	let bob_context = d.admit(tenant, &bob, "bob", json!(["members"])).await;
	let alice_caller = Caller {
		d: &d,
		person: &alice,
		context: &alice_context,
	};
	let bob_caller = Caller {
		d: &d,
		person: &bob,
		context: &bob_context,
	};

	let (status, zones) = alice_caller.call("GET", mine(tenant), Value::Null).await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(
		zones,
		json!({"own":null,"tenant_default":"UTC","effective":"UTC"})
	);

	// The creator's first zone becomes the default of the Tenant they made.
	let (status, zones) = alice_caller
		.call(
			"POST",
			mine(tenant),
			json!({"time_zone":" Asia/Tokyo ","if_unset":true}),
		)
		.await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(
		zones,
		json!({"own":"Asia/Tokyo","tenant_default":"Asia/Tokyo","effective":"Asia/Tokyo"})
	);

	// A browser's capture never overrides a zone the person already has.
	let (status, zones) = alice_caller
		.call(
			"POST",
			mine(tenant),
			json!({"time_zone":"America/New_York","if_unset":true}),
		)
		.await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(zones["own"], "Asia/Tokyo");

	// A person with no zone of their own works in the Tenant's default.
	let (status, zones) = bob_caller.call("GET", mine(tenant), Value::Null).await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(
		zones,
		json!({"own":null,"tenant_default":"Asia/Tokyo","effective":"Asia/Tokyo"})
	);

	// A member's zone is theirs alone: the Tenant keeps its default.
	let (status, zones) = bob_caller
		.call("POST", mine(tenant), json!({"time_zone":"Europe/Paris"}))
		.await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(
		zones,
		json!({"own":"Europe/Paris","tenant_default":"Asia/Tokyo","effective":"Europe/Paris"})
	);

	let (status, refused) = bob_caller
		.call("POST", mine(tenant), json!({"time_zone":"Mars/Olympus"}))
		.await;
	assert_eq!(status, 400, "{refused}");

	// Only `tenant.update` sets the default.
	let tenant_path = format!("/api/tenants/{tenant}/time-zone");
	let (status, denied) = bob_caller
		.call(
			"PUT",
			tenant_path.clone(),
			json!({"time_zone":"Europe/London"}),
		)
		.await;
	assert_eq!(status, 403, "{denied}");
	let (status, refused) = alice_caller
		.call(
			"PUT",
			tenant_path.clone(),
			json!({"time_zone":"Mars/Olympus"}),
		)
		.await;
	assert_eq!(status, 400, "{refused}");
	let (status, saved) = alice_caller
		.call("PUT", tenant_path, json!({"time_zone":"Europe/London"}))
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved, json!({"name":tenant,"time_zone":"Europe/London"}));

	// Only the first zone recorded for the creator goes to a Tenant: a later
	// change leaves another Tenant they made without a default.
	let (status, zones) = d
		.as_person(
			&alice,
			"POST",
			&mine(second),
			Some(&second_context),
			json!({"time_zone":"America/New_York"}),
		)
		.await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(
		zones,
		json!({"own":"America/New_York","tenant_default":"UTC","effective":"America/New_York"})
	);
	let (status, zones) = alice_caller.call("GET", mine(tenant), Value::Null).await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(zones["tenant_default"], "Europe/London");

	let (status, _) = alice_caller.call("GET", mine("other"), Value::Null).await;
	assert_eq!(status, 403);

	// A Tenant made later starts from its creator's zone.
	let (status, created) = d
		.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Later"}),
		)
		.await;
	assert_eq!(status, 201, "{created}");
	let later = created["name"].as_str().unwrap().to_owned();
	let later_context = d.context(&alice, &later).await;
	let (status, zones) = d
		.as_person(
			&alice,
			"GET",
			&mine(&later),
			Some(&later_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(zones["tenant_default"], "America/New_York");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_personal_tenant_takes_its_owner_first_zone(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			personal_tenants: true,
			..TenancyRules::of(Offering::SelfHosted)
		},
	)
	.await;
	let carol = d.person("zone-personal").await;
	let (status, session) = d
		.as_person(&carol, "GET", "/auth/session", None, Value::Null)
		.await;
	assert_eq!(status, 200, "{session}");
	let personal = &session["mappings"][0];
	assert_eq!(personal["personal"], true, "{session}");
	let tenant = personal["tenant"].as_str().unwrap().to_owned();
	let context = d.context(&carol, &tenant).await;
	let (status, zones) = d
		.as_person(
			&carol,
			"POST",
			&mine(&tenant),
			Some(&context),
			json!({"time_zone":"Asia/Tokyo","if_unset":true}),
		)
		.await;
	assert_eq!(status, 200, "{zones}");
	assert_eq!(
		zones,
		json!({"own":"Asia/Tokyo","tenant_default":"Asia/Tokyo","effective":"Asia/Tokyo"})
	);
	d.finish().await;
}

/// Two first zones sent at once from two Tenants the person made: only the one
/// that recorded the first zone gives it to its Tenant.
#[rstest::rstest]
#[case::explicit(false, false)]
#[case::explicit_and_automatic(false, true)]
#[tokio::test]
async fn concurrent_first_zones_seed_one_tenant(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] first_if_unset: bool,
	#[case] second_if_unset: bool,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("zone-racer").await;
	let mut tenants = Vec::new();
	for label in ["First", "Second"] {
		let (status, created) = d
			.as_person(&alice, "POST", "/api/tenants", None, json!({"label":label}))
			.await;
		assert_eq!(status, 201, "{created}");
		tenants.push(created["name"].as_str().unwrap().to_owned());
	}
	let first_context = d.context(&alice, &tenants[0]).await;
	let second_context = d.context(&alice, &tenants[1]).await;

	// A share lock lets both requests read the row and stops both at the write,
	// so each has already passed any check made before it.
	let mut blocker = d
		.federation
		.store
		.pool
		.fixture_driver()
		.begin()
		.await
		.unwrap();
	let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
		.fetch_one(&mut *blocker)
		.await
		.unwrap();
	sqlx::query("SELECT 1 FROM dashboard_identities FOR SHARE")
		.execute(&mut *blocker)
		.await
		.unwrap();
	let (first_path, second_path) = (mine(&tenants[0]), mine(&tenants[1]));
	let first = d.as_person(
		&alice,
		"POST",
		&first_path,
		Some(&first_context),
		json!({"time_zone":"Asia/Tokyo","if_unset":first_if_unset}),
	);
	let second = d.as_person(
		&alice,
		"POST",
		&second_path,
		Some(&second_context),
		json!({"time_zone":"Europe/Paris","if_unset":second_if_unset}),
	);
	let release = async {
		common::wait_for_blocked(&d.federation.store.pool, pid, 2).await;
		blocker.commit().await.unwrap();
	};
	let ((first_status, first), (second_status, second), ()) = tokio::join!(first, second, release);
	assert_eq!(first_status, 200, "{first}");
	assert_eq!(second_status, 200, "{second}");

	let mut defaults = Vec::new();
	for (tenant, context) in tenants.iter().zip([&first_context, &second_context]) {
		let (status, zones) = d
			.as_person(&alice, "GET", &mine(tenant), Some(context), Value::Null)
			.await;
		assert_eq!(status, 200, "{zones}");
		defaults.push(zones["tenant_default"].as_str().unwrap().to_owned());
	}
	assert!(
		defaults == ["Asia/Tokyo", "UTC"] || defaults == ["UTC", "Europe/Paris"],
		"{defaults:?}"
	);
	d.finish().await;
}
