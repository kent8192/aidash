use super::*;

#[test]
fn node_purge_requires_an_explicit_classification_for_added_tables() {
	// A migration must make the ownership decision, even for Deployment-wide
	// metadata. An unknown table therefore refuses the worker before erasure.
	assert!(ownership("unclassified_node_owned_records").is_err());
	for table in crate::database::classification::TABLES {
		assert!(ownership(table.name).is_ok(), "{}", table.name);
	}
}

#[test]
fn a_settlement_is_purged_from_either_side_of_its_run() {
	// The executing Node holds the Run and the Home holds the Task, so one link
	// alone would leave the rows of the other side behind.
	for table in [
		"execution_task_settlements",
		"execution_external_effect_acknowledgements",
	] {
		assert_eq!(
			ownership(table).unwrap(),
			Ownership::Either("run_id", Root::Run, "task_id", Root::Task),
			"{table}"
		);
	}
	assert_eq!(
		ownership("workspace_deliverable_lineage_events").unwrap(),
		Ownership::Link("root_task_id", Root::Task)
	);
}
