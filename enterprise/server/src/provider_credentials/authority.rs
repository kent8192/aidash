// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The broker rechecks a signed Run subject before forwarding traffic, even
//! on a cache hit. The Workspace transaction supplies the authoritative clock.

use aidash_application::{OutsideTx, egress::credentials_match, ports::WorkspaceRepository};
use aidash_capability::RunSubject;
use aidash_domain::{ForbiddenReason, RunAuthority};
use aidash_server::{
	Error, Result, Store,
	http::{Reply, Request},
};
use http::{StatusCode, header::AUTHORIZATION};

pub async fn run_active(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
	let expected =
		std::env::var("AIDASH_BROKER_AUTHORITY_TOKEN").map_err(|_| Error::Unauthorized)?;
	check_run(store, outside, req, &expected).await
}

async fn check_run(
	store: &impl WorkspaceRepository,
	outside: &mut OutsideTx,
	req: &Request,
	expected: &str,
) -> Result<Reply> {
	let token = req
		.header("authorization")
		.and_then(|value| value.strip_prefix("Bearer "))
		.ok_or(Error::Unauthorized)?;
	if expected.is_empty()
		|| expected.trim() != expected
		|| req.headers.get_all(AUTHORIZATION).iter().count() != 1
		|| !credentials_match(expected, token)
	{
		return Err(Error::Unauthorized);
	}
	let invalid = || Error::Invalid("invalid broker Run subject".into());
	let subject: RunSubject = serde_json::from_slice(&req.body).map_err(|_| invalid())?;
	active(store, outside, subject).await?;
	Ok(Reply::empty(StatusCode::NO_CONTENT))
}

pub(super) async fn active(
	store: &impl WorkspaceRepository,
	outside: &mut OutsideTx,
	subject: RunSubject,
) -> Result<()> {
	let invalid = || Error::Invalid("invalid broker Run subject".into());
	if subject.workspace_id.is_nil()
		|| subject.task_id.is_nil()
		|| subject.run_id.is_nil()
		|| subject.call.is_nil()
		|| subject.execution_generation <= 0
	{
		return Err(invalid());
	}
	let auth = RunAuthority {
		workspace_id: subject.workspace_id.into(),
		task_id: subject.task_id.into(),
		run_id: subject.run_id.into(),
		generation: subject
			.execution_generation
			.try_into()
			.map_err(|_| invalid())?,
	};
	store
		.transact(outside, auth.workspace_id, |state, now| {
			let run = state.admit(auth, now)?;
			if !state
				.task(auth.task_id)?
				.grants
				.iter()
				.any(|grant| grant.admit(run, &auth, now).is_ok())
			{
				return Err(aidash_application::Error::ForbiddenBecause(
					ForbiddenReason::AuthorityChanged,
				));
			}
			Ok(())
		})
		.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::test_support::{MemoryRepository, participants};
	use aidash_server::database::test_root;
	use chrono::{Duration, Utc};
	use http::HeaderValue;
	use uuid::Uuid;

	fn request(run: RunSubject) -> Request {
		let mut req = Request {
			method: "POST".into(),
			path: "/internal/broker/run-active".into(),
			headers: Default::default(),
			body: serde_json::to_vec(&run).unwrap().into(),
			query: Default::default(),
		};
		req.headers
			.insert(AUTHORIZATION, HeaderValue::from_static("Bearer fixture"));
		req
	}

	#[tokio::test]
	async fn only_the_authenticated_broker_can_check_a_live_grant() {
		let now = Utc::now();
		let (mut state, active) = participants(1, now);
		let auth = active[0];
		let subject = RunSubject {
			workspace_id: auth.workspace_id.get(),
			task_id: auth.task_id.get(),
			run_id: auth.run_id.get(),
			execution_generation: auth.generation.get(),
			call: Uuid::new_v4(),
		};
		let repo = MemoryRepository::new(state.clone());
		test_root(async |outside| {
			let mut req = request(subject);
			let answer = check_run(&repo, outside, &req, "fixture").await.unwrap();
			assert_eq!(answer.status, StatusCode::NO_CONTENT);
			assert!(answer.body.is_empty());
			for other in [
				RunSubject {
					workspace_id: Uuid::new_v4(),
					..subject
				},
				RunSubject {
					task_id: Uuid::new_v4(),
					..subject
				},
				RunSubject {
					run_id: Uuid::new_v4(),
					..subject
				},
				RunSubject {
					execution_generation: subject.execution_generation + 1,
					..subject
				},
				RunSubject {
					call: Uuid::nil(),
					..subject
				},
			] {
				assert!(
					check_run(&repo, outside, &request(other), "fixture")
						.await
						.is_err()
				);
			}
			for expected in ["", "fixture ", "other"] {
				assert!(matches!(
					check_run(&repo, outside, &req, expected).await,
					Err(Error::Unauthorized)
				));
			}
			req.headers
				.append(AUTHORIZATION, HeaderValue::from_static("Bearer fixture"));
			assert!(matches!(
				check_run(&repo, outside, &req, "fixture").await,
				Err(Error::Unauthorized)
			));
			req.headers.clear();
			assert!(matches!(
				check_run(&repo, outside, &req, "fixture").await,
				Err(Error::Unauthorized)
			));
			let req = request(subject);
			repo.set_time(now + Duration::hours(2));
			assert!(check_run(&repo, outside, &req, "fixture").await.is_err());
			state.tasks.get_mut(&auth.task_id).unwrap().grants[0].revoked_at = Some(now);
			let revoked = MemoryRepository::new(state);
			assert!(matches!(
				check_run(&revoked, outside, &req, "fixture").await,
				Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
			));
		})
		.await;
	}
}
