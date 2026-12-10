use super::*;
use rstest::rstest;

fn limits(retained: Option<u64>, scratch: Option<u64>) -> CapacityLimits {
	CapacityLimits {
		retained_bytes: retained,
		scratch_capacity_bytes: scratch,
		..Default::default()
	}
}

#[rstest]
#[case::tenant_wins(
	limits(Some(1), Some(2)),
	limits(Some(10), Some(20)),
	None,
	limits(Some(1), Some(2))
)]
#[case::deployment_row(
	limits(None, None),
	limits(Some(10), Some(20)),
	Some(30),
	limits(Some(10), Some(20))
)]
#[case::deployment_file_last(
	limits(None, None),
	limits(None, None),
	Some(30),
	limits(None, Some(30))
)]
#[case::unset_is_no_limit(limits(None, None), limits(None, None), None, limits(None, None))]
fn a_tenant_override_comes_first_and_unset_means_no_limit(
	#[case] tenant: CapacityLimits,
	#[case] deployment: CapacityLimits,
	#[case] file: Option<u64>,
	#[case] expected: CapacityLimits,
) {
	let fallback = DeploymentCapacity {
		scratch_capacity_bytes: file,
		..Default::default()
	};
	assert_eq!(
		CapacityLimits::effective(&tenant, &deployment, &fallback),
		CapacityLimits {
			completion_attachment_files: Some(DEFAULT_COMPLETION_ATTACHMENT_FILES),
			completion_attachment_bytes: Some(DEFAULT_COMPLETION_ATTACHMENT_BYTES),
			..expected
		}
	);
}

#[rstest]
#[case(limits(Some(0), None), false)]
#[case(limits(None, Some(0)), false)]
#[case(limits(Some(i64::MAX as u64 + 1), None), false)]
#[case(limits(Some(1 << 40), Some(10 << 40)), true)]
#[case(limits(None, None), true)]
fn a_set_limit_is_positive(#[case] value: CapacityLimits, #[case] valid: bool) {
	assert_eq!(value.validate().is_ok(), valid);
}

#[rstest]
#[case(1, true)]
#[case(MAX_SEARCH_SECONDS, true)]
#[case(0, false)]
#[case(MAX_SEARCH_SECONDS + 1, false)]
fn a_search_slice_stays_inside_the_runner_call(#[case] seconds: u64, #[case] valid: bool) {
	let capacity = DeploymentCapacity {
		search_seconds: seconds,
		..Default::default()
	};
	assert_eq!(capacity.validate().is_ok(), valid);
}

#[test]
fn the_refusals_name_usage_limit_and_volume() {
	let quota = storage_quota(11, 10);
	assert!(quota.starts_with("STORAGE_QUOTA") && quota.contains("11") && quota.contains("10"));
	let full = object_storage_full("/var/lib/aidash", 95, 100, 90);
	assert!(full.starts_with("object_storage_full") && full.contains("/var/lib/aidash"));
	assert!(full.contains("95") && full.contains("90 %"));
}

#[rstest]
#[case(100, 20, 5, 90, false)]
#[case(100, 20, 11, 90, true)]
#[case(100, 10, 0, 90, false)]
#[case(100, 0, 0, 100, false)]
fn a_write_is_measured_against_the_volume_percentage(
	#[case] total: u64,
	#[case] available: u64,
	#[case] additional: u64,
	#[case] percent: u8,
	#[case] passes: bool,
) {
	assert_eq!(
		passes_percent(total, available, additional, percent),
		passes
	);
}

#[test]
fn completion_attachment_refusals_name_the_setting() {
	let limits = CapacityLimits {
		completion_attachment_files: Some(2),
		completion_attachment_bytes: Some(10),
		..Default::default()
	};
	let files = limits.check_completion_attachments(3, 0).unwrap_err();
	assert!(
		files.to_string().contains("completion_attachment_files"),
		"{files}"
	);
	let bytes = limits.check_completion_attachments(1, 11).unwrap_err();
	assert!(
		bytes.to_string().contains("completion_attachment_bytes"),
		"{bytes}"
	);
	assert!(limits.check_completion_attachments(2, 10).is_ok());
}
