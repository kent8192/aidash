use super::*;
use rstest::rstest;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt as _;

/// Answers each range with its offsets, and fails the read that starts at
/// `fails_at`.
struct Fixture {
	ranges: Arc<Mutex<Vec<Range<u64>>>>,
	fails_at: Option<u64>,
}

impl ReadPart for Fixture {
	fn read(&self, range: Range<u64>) -> BoxFuture<'static, Result<Vec<u8>>> {
		self.ranges.lock().unwrap().push(range.clone());
		let fails = self.fails_at == Some(range.start);
		async move {
			tokio::task::yield_now().await;
			if fails {
				return Err(Error::Unavailable("store".into()));
			}
			Ok(content(range))
		}
		.boxed()
	}
}

fn content(range: Range<u64>) -> Vec<u8> {
	range.map(|offset| (offset % 251) as u8).collect()
}

fn parts(size: u64, fails_at: Option<u64>) -> (Parts, Arc<Mutex<Vec<Range<u64>>>>) {
	let ranges = Arc::new(Mutex::new(Vec::new()));
	let first = part(&(0..size));
	let reader = Parts {
		ready: content(first.clone()).into(),
		rest: first.end..size,
		next: Box::new(Fixture {
			ranges: ranges.clone(),
			fails_at,
		}),
		reading: None,
	};
	(reader, ranges)
}

#[rstest]
#[case::empty(0, 0)]
#[case::one_part(PART_BYTES, 0)]
#[case::one_byte_more(PART_BYTES + 1, 1)]
#[case::three_parts(3 * PART_BYTES, 2)]
#[tokio::test]
async fn a_file_arrives_whole_and_in_order(#[case] size: u64, #[case] later_parts: usize) {
	let (mut reader, ranges) = parts(size, None);
	let mut bytes = Vec::new();
	reader.read_to_end(&mut bytes).await.unwrap();
	assert!(bytes == content(0..size));
	let ranges = ranges.lock().unwrap();
	assert_eq!(ranges.len(), later_parts);
	assert!(
		ranges
			.iter()
			.all(|range| range.end - range.start <= PART_BYTES)
	);
}

#[tokio::test]
async fn a_part_is_read_only_when_the_receiver_reaches_it() {
	let (mut reader, ranges) = parts(3 * PART_BYTES, None);
	let mut first = vec![0; PART_BYTES as usize];
	reader.read_exact(&mut first).await.unwrap();
	assert!(ranges.lock().unwrap().is_empty());
	reader.read_u8().await.unwrap();
	let second = PART_BYTES..2 * PART_BYTES;
	assert_eq!(*ranges.lock().unwrap(), std::slice::from_ref(&second));
}

#[tokio::test]
async fn a_failed_part_ends_the_stream() {
	let (mut reader, ranges) = parts(3 * PART_BYTES, Some(PART_BYTES));
	let mut bytes = Vec::new();
	assert!(reader.read_to_end(&mut bytes).await.is_err());
	assert_eq!(bytes.len() as u64, PART_BYTES);
	assert_eq!(reader.read(&mut [0; 8]).await.unwrap(), 0);
	assert_eq!(ranges.lock().unwrap().len(), 1);
}
