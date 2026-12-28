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
