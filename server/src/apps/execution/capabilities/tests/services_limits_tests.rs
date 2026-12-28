//! Unit tests for the capability profile after `ContentLimits` (#1168).

#[rstest::rstest]
#[case(1 << 30, true)]
#[case((1 << 30) + 1, false)]
fn working_quota_cannot_exceed_runner_export_ceiling(#[case] bytes: u64, #[case] valid: bool) {
	let profile = crate::capabilities::Profile {
		working_bytes: bytes,
		..Default::default()
	};
	assert_eq!(crate::capabilities::Runtime::new(profile).is_ok(), valid);
}

#[rstest::rstest]
fn a_local_write_past_the_volume_percentage_is_refused_and_names_the_volume() {
	use aidash_domain::capacity::DeploymentCapacity;
	let directory = tempfile::tempdir().unwrap();
	let runtime = crate::capabilities::Runtime::new(crate::capabilities::Profile {
		storage: directory.path().to_owned(),
		..Default::default()
	})
	.unwrap();
	// Without the Deployment's settings nothing is measured.
	assert!(runtime.check_object_volume(1).is_ok());

	// Any volume in use is past 1 %.
	let strict = runtime.clone().with_capacity(DeploymentCapacity {
		object_storage_full_percent: 1,
		..Default::default()
	});
	let refusal = strict.check_object_volume(1).unwrap_err().to_string();
	assert!(refusal.starts_with("object_storage_full"), "{refusal}");
	assert!(
		refusal.contains(&directory.path().display().to_string()),
		"{refusal}"
	);

	let full = runtime.with_capacity(DeploymentCapacity {
		object_storage_full_percent: 100,
		..Default::default()
	});
	assert!(full.check_object_volume(1).is_ok());
}
