use super::*;
use rstest::rstest;

#[rstest]
#[case(Some(0), None, false)]
#[case(None, Some(0), false)]
#[case(Some(i64::MAX as u64 + 1), None, false)]
#[case(Some(1 << 40), Some(10 << 40), true)]
#[case(None, None, true)]
fn a_set_limit_is_positive_and_an_unset_one_is_no_limit(
	#[case] retained_bytes: Option<u64>,
	#[case] scratch_capacity_bytes: Option<u64>,
	#[case] valid: bool,
) {
	let capacity = DeploymentCapacity {
		retained_bytes,
		scratch_capacity_bytes,
		..Default::default()
	};
	assert_eq!(capacity.validate().is_ok(), valid);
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
