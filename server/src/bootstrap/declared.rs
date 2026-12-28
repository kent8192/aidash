//! Benchmark rig only, not part of any pull request: what this build writes
//! over the system definitions of a Tenant when it starts. The rig compares it
//! with the definitions its live Runs pinned before it changes the build.

#[test]
#[ignore = "writes a file for the benchmark rig"]
fn declared_definitions() {
	let node = std::env::var("DECLARED_NODE").unwrap();
	let mut entries: Vec<_> = aidash_application::registry::system::pinned_declarations(
		&super::registry_validation(),
		&node,
	)
	.unwrap()
	.collect();
	entries.extend(super::builtin_app_tools(&node).unwrap().iter().cloned());
	std::fs::write(
		std::env::var("DECLARED_FILE").unwrap(),
		serde_json::to_vec(&entries).unwrap(),
	)
	.unwrap();
}
