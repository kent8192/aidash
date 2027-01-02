use super::*;
use serde_json::json;

#[test]
fn an_external_service_cannot_open_a_tunnel_or_select_an_insecure_destination() {
	let valid = json!({"base_url":"https://api.example.test/v1/","methods":["GET","POST"],"secret":"api-key"});
	let service: ExternalService = serde_json::from_value(valid.clone()).unwrap();
	service.validate().unwrap();
	for (key, value) in [
		("base_url", json!("http://api.example.test/")),
		("base_url", json!("https://user:password@api.example.test/")),
		("base_url", json!("https://api.example.test/?token=value")),
		("methods", json!(["CONNECT"])),
		("methods", json!(["TRACE"])),
		("methods", json!(["GET", "GET"])),
		("authentication", json!({"type":"header","name":"Host"})),
		(
			"authentication",
			json!({"type":"header","name":"x-forwarded-host"}),
		),
		(
			"authentication",
			json!({"type":"header","name":"x-aidash-correlation"}),
		),
	] {
		let mut rejected = valid.clone();
		rejected[key] = value;
		assert!(
			serde_json::from_value::<ExternalService>(rejected)
				.unwrap()
				.validate()
				.is_err()
		);
	}
	assert!(
		Limits {
			requests: 1001,
			..Limits::default()
		}
		.lower_than(Limits::default())
		.is_err()
	);
}

#[test]
fn operation_budgets_accumulate_across_requests_and_refuse_overflow() {
	let limits = Limits {
		sent_bytes: 10,
		received_bytes: 12,
		requests: 2,
	};
	let usage = Usage::default()
		.debit(limits, Debit::Request)
		.unwrap()
		.debit(limits, Debit::Sent(6))
		.unwrap()
		.debit(limits, Debit::Received(12))
		.unwrap()
		.debit(limits, Debit::Request)
		.unwrap()
		.debit(limits, Debit::Sent(4))
		.unwrap();
	assert_eq!(
		usage,
		Usage {
			sent_bytes: 10,
			received_bytes: 12,
			requests: 2
		}
	);
	for debit in [
		Debit::Sent(1),
		Debit::Received(1),
		Debit::Request,
		Debit::Sent(u64::MAX),
	] {
		assert!(
			usage
				.debit(limits, debit)
				.unwrap_err()
				.to_string()
				.contains("egress_limit_exceeded")
		);
	}
}

#[test]
fn scratch_scope_host_allowlist_respects_dns_label_boundaries() {
	let hosts = AllowedHosts {
		hosts: vec!["registry.npmjs.org".into(), "*.example.com".into()],
		allow_all: false,
	};
	for host in ["REGISTRY.NPMJS.ORG", "a.example.com", "a.b.example.com"] {
		assert!(hosts.permits(host, false), "{host}");
	}
	for host in ["example.com", "badexample.com", "example.com.evil", ""] {
		assert!(!hosts.permits(host, false), "{host}");
	}
	let all = AllowedHosts {
		hosts: vec![],
		allow_all: true,
	};
	assert!(!all.permits("other.example", false));
	assert!(all.permits("other.example", true));
	assert!(all.permits("pypi.org", false), "the operator's own list");
	assert_eq!(all, AllowedHosts::default());
	assert!(!AllowedHosts::none().permits("pypi.org", true));
}

#[test]
fn a_host_list_is_stored_in_one_spelling() {
	let listed = |hosts: &[&str]| {
		AllowedHosts {
			hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
			allow_all: false,
		}
		.normalized()
	};
	assert_eq!(
		listed(&[" API.Example.com ", "*.example.com", "api.example.com"])
			.unwrap()
			.hosts,
		["api.example.com", "*.example.com"]
	);
	assert_eq!(listed(&[]).unwrap(), AllowedHosts::none());
	let long = "a".repeat(64);
	for wrong in [
		"",
		"*",
		"*.",
		"a.*.com",
		"https://example.com",
		"example.com/path",
		"example.com:443",
		"example..com",
		"example.com.",
		"-a.example",
		"a b.example",
		"a\n.example",
		"例え.jp",
		&long,
	] {
		assert!(listed(&["example.com", wrong]).is_err(), "{wrong:?}");
	}
	let many = |count: usize| AllowedHosts {
		hosts: (0..count).map(|n| format!("h{n}.example")).collect(),
		allow_all: false,
	};
	assert!(many(MAX_ALLOWED_HOSTS).normalized().is_ok());
	assert!(many(MAX_ALLOWED_HOSTS + 1).normalized().is_err());
}

#[test]
fn the_package_sources_open_no_other_hosts() {
	let hosts = AllowedHosts::package_sources();
	for host in [
		"registry.npmjs.org",
		"PYPI.ORG",
		"static.crates.io",
		"proxy.golang.org",
		"ghcr.io",
	] {
		assert!(hosts.permits(host, false), "{host}");
	}
	for host in [
		"pypi.org.example",
		"private.example",
		"unknown.github.com",
		"localhost",
	] {
		assert!(!hosts.permits(host, true), "{host}");
	}
}

#[test]
fn takeover_or_revocation_stops_open_streams_without_resetting_the_run_budget() {
	use crate::consent::{ConnectionScope, ConnectionWorkspaceScope};
	use crate::task::{AgentRef, GoalText, NewTask, RunKind, Task};
	use crate::tenant::{TenantKind, fixtures};
	use crate::workspace::Workspace;
	use chrono::Duration;
	use uuid::Uuid;

	let now = DateTime::<Utc>::UNIX_EPOCH;
	let (task, _) = Task::start(
		NewTask {
			id: Uuid::from_u128(1).into(),
			workspace_id: Uuid::from_u128(2).into(),
			requester: Uuid::from_u128(3).into(),
			title: "Fetch data".into(),
			goal: GoalText::parse("Read an existing record").unwrap(),
			limits: Default::default(),
			duty_event_id: None,
		},
		now,
	)
	.unwrap();
	let mut run = TaskRun::ready(
		Uuid::from_u128(4).into(),
		&task,
		RunKind::Participant,
		AgentRef {
			agent_id: "reader".into(),
			agent_version: "1.0.0".into(),
		},
		now,
	);
	assert!(EgressGrant::issue(&run, &run.authority(), now).is_err());
	let lease = Duration::minutes(1);
	let first = run.acquire("first", lease, now).unwrap();
	let grant = EgressGrant::issue(&run, &first, now).unwrap();
	let tenant = fixtures::tenant(7, TenantKind::Shared, fixtures::person(3));
	let workspace = fixtures::workspace(2, &tenant);
	let sibling = fixtures::workspace(6, &tenant);
	let mut connection = ConnectionScope {
		tenant_id: tenant.id,
		workspace_scope: ConnectionWorkspaceScope::AllWorkspaces,
		connection_id: Uuid::from_u128(5).into(),
		destinations: BTreeSet::from(["api.example".into()]),
		operations: BTreeSet::from(["read".into()]),
		revoked_at: None,
	};
	let call = ExactCall::new(
		connection.connection_id,
		"api.example",
		"read",
		"items/1",
		&json!({}),
	)
	.unwrap();
	let of_the_run = connection.for_workspace(&workspace).unwrap();
	let scope = grant
		.admit_transfer(&run, &first, of_the_run, &call, now)
		.unwrap();
	let now = now + lease;
	assert!(grant.admit(&run, &first, now).is_err());
	let next = run.acquire("next", lease, now).unwrap();
	assert!(grant.admit(&run, &next, now).is_err());
	assert!(grant.admit(&run, &first, now).is_err());
	let mut renewed = EgressGrant::issue(&run, &next, now).unwrap();
	let transfer = |connection: &ConnectionScope, workspace: &Workspace| {
		let connection = connection.for_workspace(workspace)?;
		renewed.admit_transfer(&run, &next, connection, &call, now)
	};
	assert_eq!(transfer(&connection, &workspace).unwrap(), scope);
	// What a sibling Workspace may use says nothing about this Run.
	assert!(transfer(&connection, &sibling).is_err());
	connection.workspace_scope = ConnectionWorkspaceScope::SelectedWorkspaces([sibling.id].into());
	assert!(transfer(&connection, &workspace).is_err());
	connection.workspace_scope = ConnectionWorkspaceScope::AllWorkspaces;
	connection.revoked_at = Some(now);
	assert!(transfer(&connection, &workspace).is_err());
	renewed.revoked_at = Some(now);
	assert!(renewed.admit(&run, &next, now).is_err());
}

#[test]
fn scratch_scope_daily_budget_defaults_to_100_gib_per_direction() {
	assert_eq!(DailyBudget::default().sent_bytes, 100 * (1 << 30));
	assert_eq!(DailyBudget::default().received_bytes, 100 * (1 << 30));
}

#[test]
fn recorded_bytes_always_count_and_report_a_reached_limit() {
	let limits = Limits {
		sent_bytes: 10,
		received_bytes: 12,
		requests: 2,
	};
	let (usage, exhausted) = Usage::default().record(limits, Debit::Sent(9));
	assert!(!exhausted);
	// The batch that crosses the limit is still counted in full.
	let (usage, exhausted) = usage.record(limits, Debit::Sent(5));
	assert!(exhausted);
	assert_eq!(usage.sent_bytes, 14);
	// Received bytes are a separate counter; reaching it exactly is exhausted.
	let (usage, exhausted) = usage.record(limits, Debit::Received(12));
	assert!(exhausted);
	assert_eq!(usage.received_bytes, 12);
	// A debit that adds nothing never reports exhaustion.
	assert!(!usage.record(limits, Debit::Sent(0)).1);
	let (usage, _) = usage.record(limits, Debit::Received(u64::MAX));
	assert_eq!(usage.received_bytes, u64::MAX);
}
