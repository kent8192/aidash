use super::*;
use rstest::rstest;

fn refusal(error: CollectionsError) -> CollectionRefusal {
	match map_tool_error(error) {
		Stop::Refused(refusal) => refusal,
		Stop::Error(error) => panic!("not a refusal: {error}"),
	}
}
