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
fn an_old_profile_with_content_limits_still_starts_and_names_the_ignored_key() {
	// A profile written before #1168, with every old `ContentLimits` key.
	let old = serde_json::json!({
		"retained_bytes": 10737418240_u64,
		"limits": {"command_bytes":65536,"patch_bytes":262144,"search_matches":50,"search_bytes":32768,
			"search_seconds":5,"read_bytes":16384,"reference_files":256,"reference_bytes":10485760,
			"reference_pages":200,"reference_text_bytes":33554432,"reference_file_text_bytes":1048576,
			"share_files":64,"share_file_bytes":104857600,"share_bytes":268435456,"skill_files":1}
	});
	let profile: crate::capabilities::Profile = serde_json::from_value(old).unwrap();

	assert_eq!(
		profile.ignored_keys().as_deref(),
		Some("limits, retained_bytes")
	);
	assert!(crate::capabilities::Runtime::new(profile.clone()).is_ok());
	let written = serde_json::to_value(&profile).unwrap();
	assert!(written.get("limits").is_none(), "{written}");
	assert!(written.get("retained_bytes").is_none(), "{written}");
}

#[rstest::rstest]
fn a_current_profile_names_no_ignored_key() {
	assert_eq!(crate::capabilities::Profile::default().ignored_keys(), None);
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
