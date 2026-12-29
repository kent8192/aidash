use aidash_domain::{Message, Task, generation::requests::Request};
use rstest::fixture;
use serde_json::json;
use uuid::Uuid;

pub(super) fn generation(id: u128) -> Request {
	let timestamp = chrono::DateTime::<chrono::Utc>::from_timestamp(1000, 0).unwrap();
	Request {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::from_u128(id),
		tenant: "tenant".into(),
		policy_id: "policy".into(),
		policy_revision: 7,
		task_id: Uuid::from_u128(2),
		home_node: String::new(),
		foreign_intent: None,
		prepared: true,
		grant_id: None,
		admission_id: None,
		thread_id: Uuid::from_u128(3),
		credential_id: Uuid::from_u128(4),
		root_subject: "alice".into(),
		subject_chain: vec!["alice".into()],
		agent_id: "agent".into(),
		agent_version: "1.0.0".into(),
		definition: json!({}),
		status: aidash_domain::generation::lifecycle::GenerationRequestStatus::Active,
		reason: "work".into(),
		depth: 1,
		quota_released: false,
		expires_at: timestamp,
		created_at: timestamp,
	}
}

#[fixture]
pub(super) fn task() -> Task {
	Task {
		id: Uuid::from_u128(1),
		thread_id: Uuid::from_u128(2),
		title: "Task".into(),
		description: String::new(),
		status: aidash_domain::TaskStatus::Open,
		goal: None,
		outcome: None,
		outcome_reason: None,
		requirements: json!({}),
		owner: None,
		created_by: "stored-task-author".into(),
		dependencies: vec![],
		parent_id: None,
		task_model: None,
		started_by_duty: None,
		revision: 0,
		created_at: chrono::Utc::now(),
	}
}

pub(super) fn message(id: u128, sender: &str) -> Message {
	Message {
		causing_event: None,
		dedup_key: None,
		trace_id: None,
		id: Uuid::from_u128(id),
		thread_id: Uuid::from_u128(2),
		sender: sender.into(),
		content: "same content".into(),
		completion: None,
		idempotency_key: None,
		created_at: chrono::Utc::now(),
		run_id: None,
	}
}
