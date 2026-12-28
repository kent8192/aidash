use super::*;
use crate::nodes::NodeName;
use serde_json::json;
use std::collections::BTreeSet;
use uuid::Uuid;

#[test]
fn aidash_data_kind_round_trips_all_eight_kinds() {
	assert_eq!(AidashDataKind::ALL.len(), 8);
	for kind in AidashDataKind::ALL {
		assert_eq!(AidashDataKind::parse(kind.as_str()).unwrap(), kind);
		let encoded = serde_json::to_string(&kind).unwrap();
		let decoded: AidashDataKind = serde_json::from_str(&encoded).unwrap();
		assert_eq!(decoded, kind);
	}
	assert!(AidashDataKind::parse("messages").is_err());
	assert!(AidashDataKind::parse("memory").is_err());
	assert!(AidashDataKind::parse("audit").is_err());
}

#[test]
fn declared_effect_parses_and_rejects_invalid_entries() {
	let cases = [
		("records:read", DeclaredEffect::RecordsRead),
		("records:write", DeclaredEffect::RecordsWrite),
		("notify", DeclaredEffect::Notify),
		("events:emit", DeclaredEffect::EventsEmit),
		(
			"aidash:tasks",
			DeclaredEffect::Aidash(AidashDataKind::Tasks),
		),
		(
			"aidash:settings",
			DeclaredEffect::Aidash(AidashDataKind::Settings),
		),
		(
			"external:stripe",
			DeclaredEffect::ExternalService("stripe".to_owned()),
		),
		("model:gpt-5", DeclaredEffect::Model("gpt-5".to_owned())),
		(
			"agent:policy:triage",
			DeclaredEffect::Agent("policy:triage".to_owned()),
		),
	];
	for (raw, expected) in cases {
		let parsed = DeclaredEffect::parse(raw).unwrap();
		assert_eq!(parsed, expected);
		assert_eq!(parsed.to_string(), raw);
		let json = serde_json::to_string(&parsed).unwrap();
		assert_eq!(
			serde_json::from_str::<DeclaredEffect>(&json).unwrap(),
			parsed
		);
	}

	for bad in [
		"",
		"unknown",
		"aidash:messages",
		"aidash:",
		"external:",
		"model:bad space",
		"agent:\nfoo",
		"records:admin",
		"events:",
		"events:read",
	] {
		assert!(
			DeclaredEffect::parse(bad).is_err(),
			"expected error for {bad:?}"
		);
	}
}

#[test]
fn placement_scope_narrows_nodes_for_node_and_tenant_placements() {
	let alpha = NodeName::parse("calm-river-abcd1234").unwrap();
	let beta = NodeName::parse("bold-maple-efgh5678").unwrap();
	let gamma = NodeName::parse("warm-stone-ijkl9012").unwrap();
	let all = vec![alpha.clone(), beta.clone(), gamma.clone()];

	let node_scope = PlacementScope::Node {
		placement_id: Some(Uuid::nil()),
		node: alpha.clone(),
	};
	assert!(node_scope.allows_node(&alpha));
	assert!(!node_scope.allows_node(&beta));
	assert_eq!(node_scope.narrow_nodes(&all), vec![alpha.clone()]);

	let open_tenant = PlacementScope::Tenant {
		placement_id: None,
		allowed_nodes: None,
	};
	assert_eq!(open_tenant.narrow_nodes(&all), all);

	let narrowed_tenant = PlacementScope::Tenant {
		placement_id: Some(Uuid::now_v7()),
		allowed_nodes: Some(BTreeSet::from([alpha.clone(), gamma.clone()])),
	};
	assert!(narrowed_tenant.allows_node(&alpha));
	assert!(!narrowed_tenant.allows_node(&beta));
	assert_eq!(narrowed_tenant.narrow_nodes(&all), vec![alpha, gamma]);
}

#[test]
fn app_caller_scope_enforces_declared_effects_and_inline_script_records_only() {
	let browser = AppCallerScope::browser_session();
	assert!(browser.require_records_read().is_ok());
	assert!(browser.require_records_write().is_ok());
	assert!(browser.require_notify().is_ok());
	assert!(browser.require_events_emit().is_ok());
	for kind in AidashDataKind::ALL {
		assert!(browser.require_aidash(kind).is_ok());
	}

	let inline = AppCallerScope::inline_script(
		NodeName::parse("calm-river-abcd1234").unwrap(),
		Uuid::now_v7(),
		None,
		None,
	);
	assert!(!inline.allows_node(&NodeName::parse("bold-maple-efgh5678").unwrap()));
	assert!(inline.require_records_read().is_ok());
	assert!(inline.require_records_write().is_err());
	assert!(inline.require_notify().is_err());
	assert!(inline.require_events_emit().is_err());
	for kind in AidashDataKind::ALL {
		assert!(inline.require_aidash(kind).is_err());
	}

	// Even forged claims cannot widen an InlineScript past Records.
	let forged = AppTokenClaims {
		tenant: "acme".into(),
		subject: "alice".into(),
		caller_kind: AppCallerKind::InlineScript,
		app_version_id: None,
		app: None,
		placement: None,
		placement_settings: json!({}),
		node: None,
		declared_effects: DeclaredEffects::new([
			DeclaredEffect::RecordsWrite,
			DeclaredEffect::Aidash(AidashDataKind::Tasks),
			DeclaredEffect::Notify,
			DeclaredEffect::EventsEmit,
		]),
		run_id: Some(Uuid::now_v7()),
		run_task_id: None,
		duty_id: None,
		script_tool_version: None,
		invocation_id: None,
		exp: 4_000_000_000,
	}
	.into_scope();
	assert!(forged.require_aidash(AidashDataKind::Tasks).is_err());
	assert!(forged.require_notify().is_err());
	assert!(forged.require_events_emit().is_err());
	assert!(forged.require_records_read().is_ok());
	assert!(forged.require_records_write().is_err());

	let board = crate::registry::EntityRef {
		id: "board".into(),
		version: "1.0.0".into(),
	};
	let scoped = AppTokenClaims {
		tenant: "acme".into(),
		subject: "alice".into(),
		caller_kind: AppCallerKind::ViewerToken,
		app_version_id: Some(Uuid::now_v7()),
		app: Some(board.clone()),
		placement: Some(PlacementScope::Node {
			placement_id: Some(Uuid::now_v7()),
			node: NodeName::parse("calm-river-abcd1234").unwrap(),
		}),
		placement_settings: json!({"view": "board"}),
		node: None,
		declared_effects: DeclaredEffects::new([
			DeclaredEffect::Aidash(AidashDataKind::Tasks),
			DeclaredEffect::Notify,
		]),
		run_id: None,
		run_task_id: None,
		duty_id: None,
		script_tool_version: None,
		invocation_id: None,
		exp: 4_000_000_000,
	}
	.into_scope();
	assert!(scoped.require_aidash(AidashDataKind::Tasks).is_ok());
	assert!(scoped.require_aidash(AidashDataKind::Runs).is_err());
	assert!(scoped.require_records_read().is_err());
	assert!(scoped.require_notify().is_ok());
	assert!(
		scoped
			.require_node(&NodeName::parse("calm-river-abcd1234").unwrap())
			.is_ok()
	);
	assert!(
		scoped
			.require_node(&NodeName::parse("bold-maple-efgh5678").unwrap())
			.is_err()
	);

	// An app calls only what its own version brings; others go by approval.
	let newer = crate::registry::EntityRef {
		version: "1.1.0".into(),
		..board.clone()
	};
	assert!(scoped.require_bundled_app(Some(&board)).is_ok());
	assert!(scoped.require_bundled_app(Some(&newer)).is_err());
	assert!(scoped.require_bundled_app(None).is_err());
	assert!(browser.require_bundled_app(Some(&board)).is_ok());
}

#[test]
fn a_script_tool_reads_past_its_own_node_only_what_a_flow_names() {
	use super::flows::{ApprovedFlow, FlowCoverage, FlowDestination, FlowSource};
	const TASKS: DeclaredEffect = DeclaredEffect::Aidash(AidashDataKind::Tasks);
	const SPEND: DeclaredEffect = DeclaredEffect::Aidash(AidashDataKind::Spend);
	let own = NodeName::derived("own");
	let other = NodeName::derived("other");
	let flow = |source, read| ApprovedFlow {
		source,
		read,
		destination: FlowDestination::RequesterBell,
		coverage: FlowCoverage::Visible,
	};
	let script = |app: Option<&str>, caller_kind, data_flows| AppCallerScope {
		caller_kind,
		app: app.map(|id| crate::registry::EntityRef {
			id: id.into(),
			version: "1.0.0".into(),
		}),
		data_flows,
		..AppCallerScope::inline_script(own.clone(), Uuid::now_v7(), None, None)
	};
	let approved = vec![
		flow(FlowSource::Node(other.clone()), TASKS),
		flow(FlowSource::Tenant, SPEND),
	];

	let approved_tool = script(None, AppCallerKind::ScriptRun, approved.clone());
	assert!(approved_tool.reads_node(&own, &SPEND));
	assert!(approved_tool.require_node_read(&other, &TASKS).is_ok());
	assert!(approved_tool.require_node_read(&other, &SPEND).is_err());
	assert!(approved_tool.reads_one_node(&TASKS));
	assert!(!approved_tool.reads_one_node(&SPEND));
	// What it changes stays in its own Node.
	assert!(approved_tool.require_node(&other).is_err());

	for walled in [
		script(None, AppCallerKind::ScriptRun, vec![]),
		// A built-in app's tool is no exception.
		script(Some("aidash.reports"), AppCallerKind::ScriptRun, vec![]),
		// Code without a version has nothing anyone could approve.
		script(None, AppCallerKind::InlineScript, approved),
	] {
		assert!(walled.require_node_read(&own, &TASKS).is_ok());
		assert!(walled.require_node_read(&other, &TASKS).is_err());
		assert!(walled.reads_one_node(&SPEND));
	}
}

#[test]
fn notification_validators_accept_safe_relative_links_and_reject_unsafe_ones() {
	assert!(validate_notification_text("Ready", "Your report finished.").is_ok());
	assert!(validate_notification_text("   ", "body").is_err());
	assert!(validate_notification_text("bad\ntitle", "body").is_err());
	assert!(validate_notification_text(&"a".repeat(201), "body").is_err());
	assert!(validate_notification_text("ok", &"b".repeat(2_001)).is_err());

	assert_eq!(
		validate_notification_link("/collaboration?channel=abc#top").unwrap(),
		"/collaboration?channel=abc#top"
	);
	assert_eq!(
		validate_notification_link("/apps/reports?view=kgi").unwrap(),
		"/apps/reports?view=kgi"
	);
	for bad in [
		"",
		"https://evil.example/x",
		"javascript:alert(1)",
		"//evil.example/x",
		"/foo\\bar",
		"/foo%5cbar",
		"/foo%5Cbar",
		"/foo bar",
		"/foo:bar",
		"/foo\nbar",
	] {
		assert!(
			validate_notification_link(bad).is_err(),
			"expected error for {bad:?}"
		);
	}
}

#[test]
fn the_shipped_apps_know_every_error_code() {
	for (app, source) in [
		(
			"template",
			include_str!("../../../../apps/template/lib/app_api.ts"),
		),
		(
			"collection-view",
			include_str!("../../../../apps/builtin/collection-view/lib/app_api.ts"),
		),
		(
			"reports",
			include_str!("../../../../apps/builtin/reports/lib/app_api.ts"),
		),
	] {
		let mapping = source
			.split("function statusForErrorCode(")
			.nth(1)
			.and_then(|rest| rest.split("\n}").next())
			.unwrap();
		for code in super::AppApiErrorCode::ALL {
			assert!(
				mapping.contains(&format!("case \"{}\":", code.as_str())),
				"{app} does not map {}",
				code.as_str()
			);
		}
	}
}
