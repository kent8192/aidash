use super::*;
use rstest::rstest;

fn refusal(error: CollectionsError) -> CollectionRefusal {
	match map_tool_error(error) {
		Stop::Refused(refusal) => refusal,
		Stop::Error(error) => panic!("not a refusal: {error}"),
	}
}

#[rstest]
#[case::missing(
	CollectionsError::not_found("Record not found"),
	CollectionRefusal::NotFound
)]
#[case::version(
	CollectionsError::version_conflict(Uuid::nil(), 1, 2),
	CollectionRefusal::VersionConflict { record: Uuid::nil(), expected: 1, actual: 2 }
)]
#[case::duplicate(
	CollectionsError::duplicate_key("twice", Some(json!({"a": 1}))),
	CollectionRefusal::DuplicateKey { message: "twice".into(), details: Some(r#"{"a":1}"#.into()) }
)]
#[case::quota(
	CollectionsError::quota_exceeded("STORAGE_QUOTA"),
	CollectionRefusal::QuotaExceeded { message: "STORAGE_QUOTA".into() }
)]
#[case::invalid(
	CollectionsError::invalid("record is not deleted"),
	CollectionRefusal::Invalid { message: "record is not deleted".into(), details: None }
)]
#[case::server_conflict(
	CollectionsError::Server(crate::Error::Conflict("busy".into())),
	CollectionRefusal::Conflict { message: "busy".into() }
)]
fn a_collection_error_names_its_refusal(
	#[case] error: CollectionsError,
	#[case] expected: CollectionRefusal,
) {
	assert_eq!(refusal(error), expected);
}

#[rstest]
#[case::domain(CollectionsError::forbidden("no grant"))]
#[case::server(CollectionsError::Server(crate::Error::ForbiddenBecause(
	aidash_domain::ForbiddenReason::PolicyDenied
)))]
fn an_authority_refusal_stays_an_error(#[case] error: CollectionsError) {
	assert!(matches!(
		map_tool_error(error),
		Stop::Error(
			aidash_application::Error::Forbidden | aidash_application::Error::ForbiddenBecause(_)
		)
	));
}
