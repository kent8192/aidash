use super::*;
use aidash_domain::ForbiddenReason;
use rstest::rstest;

fn permitting(origins: &[&str]) -> KeylessAccess {
	KeylessAccess::permitting(PermittedOrigins::parse(origins).unwrap())
}

async fn resolve(access: &KeylessAccess, endpoint: &str) -> Result<Access> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			access
				.resolve(outside, &Context::default(), endpoint, &Source::Keyless)
				.await
		},
	))
	.await
}

#[rstest]
#[case("http://127.0.0.1:11434/v1")]
#[case("http://169.254.169.254/computeMetadata/v1")]
#[case("http://[fd00::1]/v1")]
#[tokio::test]
async fn private_address_literals_are_refused_without_a_permission(#[case] endpoint: &str) {
	assert!(matches!(
		resolve(&KeylessAccess::default(), endpoint).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
}

#[tokio::test]
async fn a_permitted_private_origin_connects_directly() {
	let access = resolve(
		&permitting(&["http://127.0.0.1:11434"]),
		"http://127.0.0.1:11434/v1",
	)
	.await
	.unwrap();
	assert_eq!(access.endpoint, "http://127.0.0.1:11434/v1");
	assert_eq!(access.keyless, Some(Destination::Permitted));
}

#[tokio::test]
async fn host_names_are_left_to_the_public_only_resolver() {
	let access = resolve(&KeylessAccess::default(), "http://localhost:11434/v1")
		.await
		.unwrap();
	assert_eq!(access.keyless, Some(Destination::PublicOnly));
}

#[tokio::test]
async fn keyless_access_still_refuses_workspace_sources() {
	assert!(matches!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				permitting(&["http://127.0.0.1:11434"])
					.resolve(
						outside,
						&Context::default(),
						"http://127.0.0.1:11434/v1",
						&Source::Workspace {
							provider: "openrouter".into(),
						},
					)
					.await
			}
		))
		.await,
		Err(Error::Invalid(_))
	));
}

#[tokio::test]
async fn a_fixture_permission_reaches_every_clone() {
	let access = KeylessAccess::default();
	let runtime_copy = access.clone();
	access
		.permit_origin_of("http://127.0.0.1:11434/v1")
		.unwrap();
	let resolved = resolve(&runtime_copy, "http://127.0.0.1:11434/v1")
		.await
		.unwrap();
	assert_eq!(resolved.keyless, Some(Destination::Permitted));
	assert!(matches!(
		resolve(&runtime_copy, "http://127.0.0.1:8080/v1").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
}

#[tokio::test]
async fn keyless_data_protection_distinguishes_workspace_endpoints_from_deployment_origins() {
	use aidash_domain::data_protection::{DataProtection, Level};
	// The Workspace switch, not the level, forbids Keyless endpoints (#962).
	for level in [Level::NoRestriction, Level::ZeroDataRetention] {
		let context = Context {
			data_protection: DataProtection {
				level,
				forbid_keyless_endpoints: true,
				..Default::default()
			},
			..Default::default()
		};
		let rejected = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				KeylessAccess::default()
					.resolve(
						outside,
						&context,
						"https://model.example/v1",
						&Source::Keyless,
					)
					.await
			},
		))
		.await
		.unwrap_err();
		assert!(rejected.to_string().contains("forbids Keyless endpoints"));
		let permitted = permitting(&["http://127.0.0.1:11434"]);
		assert!(
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| {
					permitted
						.resolve(
							outside,
							&context,
							"http://127.0.0.1:11434/v1",
							&Source::Keyless,
						)
						.await
				}
			))
			.await
			.unwrap_err()
			.to_string()
			.contains("forbids Keyless endpoints")
		);
		let deployment = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				permitted
					.with_deployment_hosted(
						PermittedOrigins::parse(["http://127.0.0.1:11434"]).unwrap(),
					)
					.resolve(
						outside,
						&context,
						"http://127.0.0.1:11434/v1",
						&Source::Keyless,
					)
					.await
			},
		))
		.await
		.unwrap();
		assert_eq!(deployment.keyless, Some(Destination::Permitted));
	}
	assert!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				KeylessAccess::default()
					.resolve(
						outside,
						&Context::default(),
						"https://model.example/v1",
						&Source::Keyless,
					)
					.await
			}
		))
		.await
		.is_ok()
	);
}
