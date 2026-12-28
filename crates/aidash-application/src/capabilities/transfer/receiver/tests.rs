use super::*;
use aidash_domain::capabilities::operations::MountedFile;
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// A scope that knows only what its Tenant storage has left.
struct Storage(Option<u64>);

#[async_trait::async_trait]
impl ReceiverScope for Storage {
	fn credential(&self) -> Uuid {
		Uuid::nil()
	}
	async fn record(&mut self, _: Uuid) -> Result<Record> {
		unreachable!("advertising reads no record")
	}
	async fn insert(&mut self, _: Uuid, _: Value, _: DateTime<Utc>) -> Result<Record> {
		unreachable!("advertising writes nothing")
	}
	async fn update(&mut self, _: &mut Record) -> Result<()> {
		unreachable!("advertising writes nothing")
	}
	async fn reserve(&mut self, _: i64) -> Result<()> {
		unreachable!("advertising reserves nothing")
	}
	async fn free_bytes(&mut self) -> Result<Option<u64>> {
		Ok(self.0)
	}
	async fn lock_conversion(&mut self) -> Result<()> {
		unreachable!("advertising takes no lock")
	}
	async fn put_staging(&mut self, _: &[u8]) -> Result<(Uuid, String)> {
		unreachable!("advertising stages nothing")
	}
	async fn read_file(&mut self, _: &MountedFile) -> Result<Vec<u8>> {
		unreachable!("advertising reads no file")
	}
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()> {
		result
	}
}

#[tokio::test]
async fn the_receiver_advertises_what_its_storage_has_left_and_nothing_without_a_limit() {
	// #1168 decision 11: the sender sees it; the receiver's own refusal is the check.
	let reply = json!({"protocol":"file-transfer/1","state":"staging"});
	let limited = advertised(&mut Storage(Some(4096)), reply.clone())
		.await
		.unwrap();
	assert_eq!(limited["free_bytes"], 4096);
	let unlimited = advertised(&mut Storage(None), reply).await.unwrap();
	assert!(unlimited.get("free_bytes").is_none(), "{unlimited}");
}
