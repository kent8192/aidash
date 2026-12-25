use super::*;
use crate::app_api::AidashDataKind;
use rstest::rstest;

const TASKS: DeclaredEffect = DeclaredEffect::Aidash(AidashDataKind::Tasks);
const RUNS: DeclaredEffect = DeclaredEffect::Aidash(AidashDataKind::Runs);

/// The Run works in A.
fn a() -> NodeName {
	NodeName::derived("a")
}
fn b() -> NodeName {
	NodeName::derived("b")
}
fn c() -> NodeName {
	NodeName::derived("c")
}
fn results() -> FlowDestination {
	FlowDestination::Collection { id: Uuid::nil() }
}
fn topic(topic: &str) -> FlowDestination {
	FlowDestination::Topic {
		topic: topic.into(),
	}
}
fn flow(source: NodeName, read: DeclaredEffect, destination: FlowDestination) -> ApprovedFlow {
	ApprovedFlow {
		source: FlowSource::Node(source),
		read,
		destination,
		coverage: FlowCoverage::Visible,
	}
}
/// All of it was read.
fn all(source: NodeName, read: DeclaredEffect) -> FlowRead {
	FlowRead {
		source: FlowSource::Node(source),
		read,
		complete: true,
	}
}
/// Something was withheld, or the reading stopped early.
fn part(source: NodeName, read: DeclaredEffect) -> FlowRead {
	FlowRead {
		complete: false,
		..all(source, read)
	}
}
/// Data of the Tenant itself.
fn tenant() -> FlowRead {
	FlowRead {
		source: FlowSource::Tenant,
		read: TASKS,
		complete: true,
	}
}

#[derive(Debug, PartialEq)]
enum Decided {
	Own,
	Crosses,
	Refused,
}
use Decided::{Crosses, Own, Refused};

fn decide(reads: &[FlowRead], coverage: &Coverage, flows: &[ApprovedFlow]) -> Decided {
	match permit(&a(), reads, results(), coverage, flows) {
		Ok(permit) => {
			assert_eq!(permit.destination(), &results());
			if permit.crosses_nodes() { Crosses } else { Own }
		}
		Err(_) => Refused,
	}
}

#[rstest]
#[case::nothing_read(vec![], vec![], Own)]
#[case::own_node(vec![part(a(), TASKS)], vec![], Own)]
#[case::other_node(vec![part(b(), TASKS)], vec![], Refused)]
#[case::approved(
	vec![part(a(), TASKS), part(b(), TASKS)],
	vec![flow(b(), TASKS, results())],
	Crosses
)]
#[case::one_source_not_approved(
	vec![all(b(), TASKS), all(c(), TASKS)],
	vec![flow(b(), TASKS, results())],
	Refused
)]
#[case::other_kind_of_data(vec![all(b(), RUNS)], vec![flow(b(), TASKS, results())], Refused)]
#[case::other_collection(
	vec![all(b(), TASKS)],
	vec![flow(b(), TASKS, FlowDestination::Collection { id: Uuid::max() })],
	Refused
)]
// B may go to the bell and C to the Collection: neither lets B into the Collection.
#[case::flows_never_combine(
	vec![all(b(), TASKS)],
	vec![
		flow(b(), TASKS, FlowDestination::RequesterBell),
		flow(c(), TASKS, results()),
	],
	Refused
)]
#[case::data_of_the_tenant(vec![tenant()], vec![flow(b(), TASKS, results())], Refused)]
fn an_output_needs_a_flow_for_every_other_node_behind_it(
	#[case] reads: Vec<FlowRead>,
	#[case] flows: Vec<ApprovedFlow>,
	#[case] expected: Decided,
) {
	assert_eq!(decide(&reads, &Coverage::Visible, &flows), expected);
}

#[rstest]
#[case::all_read(vec![all(a(), TASKS), all(b(), TASKS)], vec![a(), b()], Crosses)]
#[case::hidden_elsewhere(vec![all(a(), TASKS), part(b(), TASKS)], vec![a(), b()], Refused)]
#[case::hidden_in_the_own_node(vec![part(a(), TASKS), all(b(), TASKS)], vec![a(), b()], Refused)]
#[case::hidden_with_only_the_own_node(vec![part(a(), TASKS)], vec![a()], Refused)]
#[case::only_the_own_node(vec![all(a(), TASKS)], vec![a()], Own)]
#[case::a_node_never_read(vec![all(a(), TASKS)], vec![a(), b()], Refused)]
#[case::another_kind_read_there(
	vec![all(a(), TASKS), all(b(), RUNS)],
	vec![a(), b()],
	Refused
)]
#[case::nothing_read(vec![], vec![a()], Refused)]
#[case::nobody_listed_the_nodes(vec![], vec![], Refused)]
#[case::a_partial_read_beside_a_complete_one(
	vec![all(a(), TASKS), part(a(), TASKS)],
	vec![a()],
	Refused
)]
#[case::a_node_that_does_not_belong(
	vec![all(a(), TASKS), all(b(), TASKS)],
	vec![a()],
	Refused
)]
#[case::other_data_may_be_partial(vec![all(a(), TASKS), part(a(), RUNS)], vec![a()], Own)]
fn a_complete_output_needs_all_of_the_data_of_every_node(
	#[case] reads: Vec<FlowRead>,
	#[case] population: Vec<NodeName>,
	#[case] expected: Decided,
) {
	let coverage = Coverage::Complete {
		read: TASKS,
		population: population.into_iter().collect(),
	};
	let flows = [flow(b(), TASKS, results()), flow(b(), RUNS, results())];
	assert_eq!(decide(&reads, &coverage, &flows), expected);
}

#[test]
fn a_refusal_tells_nothing_about_what_is_hidden() {
	let coverage = Coverage::Complete {
		read: TASKS,
		population: [a(), b()].into(),
	};
	let flows = [flow(b(), TASKS, results())];
	for reads in [
		vec![part(b(), TASKS)],
		vec![all(c(), TASKS)],
		vec![tenant()],
	] {
		let refusal = permit(&a(), &reads, results(), &coverage, &flows)
			.unwrap_err()
			.to_string();
		for node in [a(), b(), c()] {
			assert!(!refusal.contains(node.as_str()), "{refusal}");
		}
		assert!(!refusal.contains(|c: char| c.is_ascii_digit()), "{refusal}");
	}
}

#[test]
fn a_flow_opens_one_kind_of_data_in_one_node() {
	let flows = [flow(b(), TASKS, results())];
	let may = |source, read| may_read(&a(), &source, &read, &flows);
	assert!(may(FlowSource::Node(a()), RUNS));
	assert!(may(FlowSource::Node(b()), TASKS));
	assert!(!may(FlowSource::Node(b()), RUNS));
	assert!(!may(FlowSource::Node(c()), TASKS));
	assert!(!may(FlowSource::Tenant, TASKS));
}

#[test]
fn an_output_no_flow_can_name_stays_in_the_runs_node() {
	assert!(require_own_node(&a(), &[]).is_ok());
	assert!(require_own_node(&a(), &[part(a(), TASKS)]).is_ok());
	assert!(require_own_node(&a(), &[all(a(), TASKS), all(b(), TASKS)]).is_err());
	assert!(require_own_node(&a(), &[tenant()]).is_err());
}

#[rstest]
#[case("reports.follow.1", "reports.follow.1", true)]
#[case("reports.follow.1", "reports.follow.2", false)]
#[case("reports.follow.*", "reports.follow.2", true)]
#[case("reports.follow.*", "reports.follow.", false)]
#[case("reports.follow.*", "reports.follow.2.more", false)]
#[case("reports.follow.*", "reports.followers", false)]
fn an_approved_topic_covers_itself_or_one_more_part(
	#[case] approved: &str,
	#[case] output: &str,
	#[case] covered: bool,
) {
	assert_eq!(topic(approved).covers(&topic(output)), covered);
	assert!(!topic(approved).covers(&results()));
}

#[test]
fn sources_and_targets_keep_their_text() {
	for source in [FlowSource::Tenant, FlowSource::Node(a())] {
		let text = String::from(source.clone());
		assert_eq!(FlowSource::try_from(text).unwrap(), source);
	}
	assert!(FlowSource::try_from("everywhere".to_owned()).is_err());
	for text in ["bell", "collection:measurement", "topic:reports.follow.*"] {
		assert_eq!(text.parse::<FlowTarget>().unwrap().to_string(), text);
	}
	for bad in [
		"",
		"log",
		"collection:",
		"collection:a*",
		"topic:*",
		"topic:.*",
		"topic:a.*.b",
		"topic:a b",
	] {
		assert!(bad.parse::<FlowTarget>().is_err(), "{bad}");
	}
}

#[rstest]
#[case::fine(
	r#"[{"read":["aidash:tasks"],"to":"collection:m","coverage":"complete"}]"#,
	true
)]
#[case::two_destinations(
	r#"[{"read":["aidash:tasks"],"to":"bell"},{"read":["aidash:tasks"],"to":"collection:m"}]"#,
	true
)]
#[case::one_destination_twice(
	r#"[{"read":["aidash:tasks"],"to":"bell"},{"read":["records:read"],"to":"bell"}]"#,
	false
)]
#[case::reads_nothing(r#"[{"read":[],"to":"bell"}]"#, false)]
#[case::undeclared_read(r#"[{"read":["aidash:spend"],"to":"bell"}]"#, false)]
#[case::undeclared_output(r#"[{"read":["aidash:tasks"],"to":"topic:a.b"}]"#, false)]
#[case::reads_with_a_write(r#"[{"read":["notify"],"to":"bell"}]"#, false)]
#[case::complete_records(
	r#"[{"read":["records:read"],"to":"bell","coverage":"complete"}]"#,
	false
)]
fn a_version_declares_only_flows_its_effects_allow(#[case] flows: &str, #[case] valid: bool) {
	let effects = DeclaredEffects::new([
		TASKS,
		DeclaredEffect::RecordsRead,
		DeclaredEffect::RecordsWrite,
		DeclaredEffect::Notify,
	]);
	let flows: Vec<DeclaredFlow> = serde_json::from_str(flows).unwrap();
	assert_eq!(validate_declared_flows(&flows, &effects).is_ok(), valid);
}

#[test]
fn a_version_with_flows_asks_no_model_agent_or_service() {
	let flows: Vec<DeclaredFlow> =
		serde_json::from_str(r#"[{"read":["aidash:tasks"],"to":"bell"}]"#).unwrap();
	for effect in ["model:small", "agent:triage", "external:stripe"] {
		let effects = DeclaredEffects::new([
			TASKS,
			DeclaredEffect::Notify,
			DeclaredEffect::parse(effect).unwrap(),
		]);
		assert!(validate_declared_flows(&[], &effects).is_ok());
		assert!(validate_declared_flows(&flows, &effects).is_err());
	}
}

#[rstest]
#[case(r#"[]"#, true)]
#[case(r#"{"action":"act"}"#, true)]
#[case(r#"{"action":"drop"}"#, true)]
#[case(r#"[{"kind":"found"}]"#, false)]
#[case(r#"{"action":"task","title":"B has 3 Tasks"}"#, false)]
#[case(r#"{"action":"act","note":"3"}"#, false)]
#[case(r#"{"action":"3"}"#, false)]
#[case(r#"{"value":3}"#, false)]
#[case("3", false)]
#[case(r#""3""#, false)]
fn only_an_empty_result_leaves_a_run_that_crossed(#[case] output: &str, #[case] empty: bool) {
	assert_eq!(says_nothing(&serde_json::from_str(output).unwrap()), empty);
}
