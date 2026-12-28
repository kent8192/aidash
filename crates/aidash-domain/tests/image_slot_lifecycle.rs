use aidash_domain::semantic::indexing::{ImageChange, ImageSlots};
use uuid::Uuid;

fn publish(id: u128) -> ImageChange {
	ImageChange::Published {
		file_id: Uuid::from_u128(id),
		path: format!("{id}.png"),
		media_type: "image/png".into(),
		size: 4,
	}
}

#[test]
fn removal_releases_a_slot_without_readmitting_an_older_limited_file() {
	let area = Uuid::from_u128(1);
	let mut slots = ImageSlots::default();
	slots.apply(area, 1, 1, &[publish(10), publish(11), publish(12)], 2);
	assert!(slots.assigned(area, Uuid::from_u128(10)));
	assert!(slots.assigned(area, Uuid::from_u128(11)));
	assert!(!slots.assigned(area, Uuid::from_u128(12)));
	slots.apply(
		area,
		1,
		2,
		&[ImageChange::Removed {
			file_id: Uuid::from_u128(10),
			path: "10.png".into(),
		}],
		2,
	);
	assert!(!slots.assigned(area, Uuid::from_u128(12)));
	slots.apply(area, 1, 3, &[publish(13)], 2);
	assert!(slots.assigned(area, Uuid::from_u128(13)));
	assert!(!slots.assigned(area, Uuid::from_u128(12)));
}

#[test]
fn a_legacy_candidate_waits_without_blocking_later_images_and_retains_manifest_order() {
	let area = Uuid::from_u128(1);
	let mut slots = ImageSlots::default();
	slots.apply(
		area,
		1,
		-1,
		&[ImageChange::LegacyCandidate {
			file_id: Uuid::from_u128(10),
			path: "unknown".into(),
			position: 0,
		}],
		1,
	);
	slots.apply(area, 1, 1, &[publish(11)], 1);
	assert!(slots.assigned(area, Uuid::from_u128(11)));
	slots.apply(
		area,
		1,
		-2,
		&[ImageChange::LegacyResolved {
			file_id: Uuid::from_u128(10),
			path: "unknown".into(),
			position: 0,
			media_type: Some("image/png".into()),
			size: 4,
		}],
		1,
	);
	assert!(slots.assigned(area, Uuid::from_u128(10)));
	assert!(!slots.assigned(area, Uuid::from_u128(11)));
}
