use super::*;
use aidash_domain::ForbiddenReason;
use async_trait::async_trait;
use rstest::rstest;
use serde_json::json;
struct Scope {
	live: bool,
	denied: bool,
	grant: Option<Uuid>,
	calls: Vec<&'static str>,
}
fn snapshot() -> ThreadSnapshot {
	serde_json::from_value(json!({"thread":{"id":Uuid::from_u128(2),"scratch_space_id":Uuid::from_u128(3),"node":"brave-otter-k3m9q2xa","title":"thread","created_by":"alice","revision":3,"created_at":"2026-10-04T00:00:00Z"},"tasks":[],"artifacts":[],"events":[],"messages":[]})).unwrap()
}
#[async_trait]
impl SnapshotScope for Scope {
	fn select_read_grant(&mut self, grant: Uuid) {
		self.grant = Some(grant);
		self.calls.push("read_grant");
	}
	async fn thread_snapshot(&mut self, thread: Uuid) -> Result<ThreadSnapshot> {
		assert_eq!(thread, snapshot().thread.id);
		assert_eq!(self.grant, Some(Uuid::from_u128(1)));
		self.calls.push("snapshot");
		if self.denied {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(snapshot())
		}
	}
	async fn snapshot_grant_live(&mut self, grant: Uuid) -> Result<bool> {
		assert_eq!(self.grant, Some(grant));
		self.calls.push("live");
		Ok(self.live)
	}
}
#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn complete_snapshot_read_requires_same_grant_to_remain_live_at_delivery(#[case] live: bool) {
	let mut scope = Scope {
		live,
		denied: false,
		grant: None,
		calls: vec![],
	};
	let result = read(&mut scope, Uuid::from_u128(1), Uuid::from_u128(2)).await;
	if live {
		assert_eq!(
			serde_json::to_value(result.unwrap()).unwrap(),
			serde_json::to_value(snapshot()).unwrap()
		);
	} else {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(
				ForbiddenReason::CrossNodeGrantRevoked
			))
		));
	}
	assert_eq!(scope.calls, vec!["read_grant", "snapshot", "live"]);
}
#[rstest]
#[tokio::test]
async fn snapshot_authority_denial_stops_before_any_delivery_check() {
	let mut scope = Scope {
		live: true,
		denied: true,
		grant: None,
		calls: vec![],
	};
	assert!(matches!(
		read(&mut scope, Uuid::from_u128(1), Uuid::from_u128(2)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(scope.calls, vec!["read_grant", "snapshot"]);
}
