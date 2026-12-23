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

/// Two sessions record the first zone of one person at the same time, each in
/// another Tenant they made. Only the write that was first gives its Tenant a
/// default, and a choice always beats a browser's capture.
#[rstest::rstest]
#[tokio::test]
async fn concurrent_first_zones_give_one_tenant_a_default(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	for captured in [false, true] {
		let person = d.person(&format!("zone-race-{captured}")).await;
		let mut callers = Vec::new();
		for (label, zone) in [("Left", "Asia/Tokyo"), ("Right", "Europe/Paris")] {
			let (status, created) = d
				.as_person(
					&person,
					"POST",
					"/api/tenants",
					None,
					json!({"label":label}),
				)
				.await;
			assert_eq!(status, 201, "{created}");
			let tenant = created["name"].as_str().unwrap().to_owned();
			let context = d.context(&person, &tenant).await;
			callers.push((tenant, context, zone));
		}
		let record = async |at: usize, if_unset: bool| {
			let (tenant, context, zone) = &callers[at];
			let (status, zones) = d
				.as_person(
					&person,
					"POST",
					&mine(tenant),
					Some(context),
					json!({"time_zone":zone,"if_unset":if_unset}),
				)
				.await;
			assert_eq!(status, 200, "{zones}");
		};
		tokio::join!(record(0, captured), record(1, false));
		let mut own = Vec::new();
		let mut defaults = Vec::new();
		for (tenant, context, zone) in &callers {
			let (status, zones) = d
				.as_person(&person, "GET", &mine(tenant), Some(context), Value::Null)
				.await;
			assert_eq!(status, 200, "{zones}");
			own.push(zones["own"].clone());
			if zones["tenant_default"] != "UTC" {
				assert_eq!(zones["tenant_default"], *zone);
				defaults.push(tenant);
			}
		}
		assert_eq!(defaults.len(), 1, "{own:?}");
		assert_eq!(own[0], own[1]);
		if captured {
			assert_eq!(own[0], "Europe/Paris");
		}
	}
	d.finish().await;
}
