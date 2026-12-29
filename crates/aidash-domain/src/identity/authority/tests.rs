use super::*;
use rstest::rstest;
fn now() -> DateTime<Utc> {
	DateTime::from_timestamp(1_790_000_000, 0).unwrap()
}
#[rstest]
#[case::fresh("external",Duration::minutes(14),Ok(()))]
#[case::boundary(
	"external",
	Duration::minutes(15),
	Err(DashboardStatusFailure::Unavailable)
)]
#[case::stale(
	"external",
	Duration::minutes(16),
	Err(DashboardStatusFailure::Unavailable)
)]
#[case::statusless("oidc",Duration::days(365),Ok(()))]
#[case::future("external",Duration::minutes(-1),Ok(()))]
#[case::just_inside("external",Duration::minutes(15)-Duration::nanoseconds(1),Ok(()))]
fn provider_status_preserves_the_exact_freshness_boundary(
	#[case] issuer: &str,
	#[case] age: Duration,
	#[case] expected: Result<(), DashboardStatusFailure>,
) {
	assert_eq!(
		dashboard_status(
			Some((issuer.into(), Some(now() - age), None)),
			now(),
			|issuer| issuer != "oidc"
		),
		expected
	);
}
#[rstest]
#[case::missing(None)]
#[case::unvalidated(Some(("external".into(),None,None)))]
#[case::disabled(Some(("external".into(),Some(now()),Some(now()))))]
#[case::disabled_statusless(Some(("oidc".into(),Some(now()),Some(now()))))]
fn missing_or_disabled_identity_is_denied_before_provider_freshness(
	#[case] validity: Option<IdentityValidity>,
) {
	assert_eq!(
		dashboard_status(validity, now(), |issuer| issuer != "oidc"),
		Err(DashboardStatusFailure::Forbidden)
	);
}
