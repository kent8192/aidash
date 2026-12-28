use super::*;

#[test]
fn a_full_preview_does_not_lock_out_another() {
	let slots = Slots::with_sizes(8, 8, 2);
	let held: Vec<_> = (0..2)
		.map(|_| {
			let connection = slots.arrive().unwrap();
			slots.admit(&connection, "a.preview.test").unwrap();
			connection
		})
		.collect();
	let third = slots.arrive().unwrap();
	assert_eq!(
		slots.admit(&third, "a.preview.test"),
		Err(Refusal::PreviewFull)
	);
	let other = slots.arrive().unwrap();
	assert_eq!(slots.admit(&other, "b.preview.test"), Ok(()));
	drop(held);
	assert_eq!(slots.admit(&third, "a.preview.test"), Ok(()));
}

#[test]
fn a_connection_stays_with_the_preview_it_was_admitted_to() {
	let slots = Slots::with_sizes(8, 8, 4);
	let connection = slots.arrive().unwrap();
	slots.admit(&connection, "a.preview.test").unwrap();
	assert_eq!(
		slots.admit(&connection, "b.preview.test"),
		Err(Refusal::OtherPreview)
	);
}

#[test]
fn a_tunnel_keeps_its_slot_after_the_connection_ends() {
	let slots = Slots::with_sizes(8, 8, 1);
	let connection = slots.arrive().unwrap();
	slots.admit(&connection, "a.preview.test").unwrap();
	let tunnel = connection.tunnel().unwrap();
	drop(connection);
	let next = slots.arrive().unwrap();
	assert_eq!(
		slots.admit(&next, "a.preview.test"),
		Err(Refusal::PreviewFull)
	);
	drop(tunnel);
	assert_eq!(slots.admit(&next, "a.preview.test"), Ok(()));
}
