//! A response keeps flowing only while everything that let its request leave
//! still stands. Each check reads the Workspace again.
use super::*;
use crate::{
	external_operations::{Action, DispatchDecision},
	test_support::{add_person, connect, participants},
};
use aidash_domain::{
	TenantRole,
	consent::{AdvanceGrant, CallEffect},
	duties::{Definition, Delivery, EventInput},
	egress::{AllowedHosts, AnomalyRule, DailyBudget, ScopeId},
	external_operations::{ClaimHold, Payload},
	identity::Principal,
	ids::ConnectionId,
	work_claims::{Acquisition, ClaimedResource},
};
use chrono::Duration;
use serde_json::json;
use std::sync::Arc;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn scope(auth: RunAuthority) -> ScopeSettings {
	ScopeSettings {
		execution_generation: auth.generation,
		services: None,
		id: ScopeId {
			workspace_id: auth.workspace_id,
			run_id: auth.run_id,
		},
		allowed_hosts: AllowedHosts::default(),
		budget: DailyBudget {
			sent_bytes: 10,
			received_bytes: 10,
		},
		anomaly: AnomalyRule::default(),
		operator_allows_all: false,
		tunnel_limits: Default::default(),
	}
}

fn action(connection_id: ConnectionId, operation: &str, effect: CallEffect) -> Action {
	Action {
		request: None,
		connection_id,
		operation: operation.into(),
		target: "inbox".into(),
		payload: Payload {
			destination: "mail.example".into(),
			arguments: json!({"text":"hello"}),
		},
		effect,
		claim: None,
		attempt_id: None,
	}
}

/// Reserve and dispatch `action`, and admit its response.
fn admitted(state: &mut WorkspaceState, auth: RunAuthority, action: Action) -> Transfer {
	let effect = action.effect;
	let op = state.reserve_external(auth, action, NOW).unwrap();
	let DispatchDecision::Send(permit) = state.dispatch_external(auth, op.id, effect, NOW).unwrap()
	else {
		panic!("the call may leave")
	};
	Transfer::admit(state, &scope(auth), "mail", &permit, NOW).unwrap()
}

fn is_revoked(result: Result<()>) -> bool {
	matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	)
}

/// A call that a Duty sent under a consent given in advance, by an
/// Administrator who is not the Duty's Requester.
#[test]
fn a_response_under_an_advance_consent_ends_with_the_duty_or_the_consent() {
	let (mut state, _) = participants(1, NOW);
	let requester = add_person(&mut state, TenantRole::Member, NOW);
	let administrator = add_person(&mut state, TenantRole::Administrator, NOW);
	let connection_id = connect(&mut state, "mail", &["mail.example"], &["send"], NOW);
	let definition: Definition = serde_json::from_value(json!({
		"title":"Notify","goal":"Send the receipt","connection_id":connection_id,
		"roster":[{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":3}],"initial_participants":3,"trigger":{"trigger_kind":"webhook","trigger_config":{}}
	}))
	.unwrap();
	let duty = state
		.draft_duty(Principal::Person(requester), definition.clone(), NOW)
		.unwrap();
	state
		.enable_duty(requester, duty, &definition, NOW)
		.unwrap();
	let expires_at = NOW + Duration::minutes(1);
	let grant = AdvanceGrant {
		connection_id,
		destination: "mail.example".into(),
		operation: "send".into(),
		target: "inbox".into(),
		expires_at,
	};
	state
		.grant_advance_consent(administrator, duty, grant, NOW)
		.unwrap();
	let event = EventInput {
		external_event_key: "event".into(),
		payload: json!({}),
	};
	state.record_event(duty, event, None, NOW).unwrap();
	let agents = state.tasks.values().next().unwrap().agents.clone();
	let Delivery::Started(started) = state.deliver_duty(duty, &agents, None, NOW).unwrap() else {
		panic!("the event starts a Task")
	};
	let task = started.task.id;
	let run = *state.tasks[&task].runs.keys().next().unwrap();
	let auth = state
		.acquire(task, run, "worker", Duration::minutes(4), NOW)
		.unwrap();
	let send = action(connection_id, "send", CallEffect::Changes);
	let response = admitted(&mut state, auth, send);
	let scope = scope(auth);
	let before = expires_at - Duration::seconds(1);
	response.check_active(&state, &scope, before).unwrap();
	assert!(is_revoked(
		response.check_active(&state, &scope, expires_at)
	));

	type Ending = (&'static str, fn(&mut WorkspaceState));
	let endings: [Ending; 8] = [
		("the Duty was stopped", |state| {
			let duty = state.duties.duties.values().next().unwrap();
			let (id, requester) = (duty.id, duty.requester_identity_id.unwrap());
			state.stop_duty(requester, id, NOW).unwrap();
		}),
		("the Duty is gone", |state| state.duties.duties.clear()),
		("the consent was revoked", |state| {
			state.duties.advance_consents[0].revoked_at = Some(NOW);
		}),
		("the consent is gone", |state| {
			state.duties.advance_consents.clear()
		}),
		("who gave it has left", |state| {
			let giver = state.duties.advance_consents[0].granted_by;
			Arc::make_mut(&mut state.tenant_members).remove(&giver);
		}),
		("the Requester has left", |state| {
			let duty = state.duties.duties.values().next().unwrap();
			let requester = duty.requester_identity_id.unwrap();
			Arc::make_mut(&mut state.tenant_members).remove(&requester);
		}),
		("the event did not start it", |state| {
			state.duties.events[0].outcome = EventOutcome::Failed;
		}),
		("another event started it", |state| {
			for task in state.tasks.values_mut() {
				task.task.duty_event_id = None;
			}
		}),
	];
	for (name, end) in endings {
		let mut changed = state.clone();
		end(&mut changed);
		assert!(
			is_revoked(response.check_active(&changed, &scope, before)),
			"{name}"
		);
	}
	response.check_active(&state, &scope, before).unwrap();
}

/// A call made for claimed work belongs to the holder of the claim.
#[test]
fn a_response_for_claimed_work_ends_with_the_claim() {
	let (mut state, runs) = participants(1, NOW);
	let auth = runs[0];
	let connection_id = connect(&mut state, "mail", &["mail.example"], &["read"], NOW);
	let resource = ClaimedResource::new(auth.task_id, "notification", "invoice", "v1").unwrap();
	let (claim_id, Acquisition::Granted(claim_generation)) =
		state.claim_work(auth, resource, NOW).unwrap()
	else {
		panic!("nobody else holds it")
	};
	let read = Action {
		claim: Some(ClaimHold {
			claim_id,
			claim_generation,
		}),
		..action(connection_id, "read", CallEffect::KnownRead)
	};
	let response = admitted(&mut state, auth, read);
	let scope = scope(auth);
	response.check_active(&state, &scope, NOW).unwrap();
	let expired = state.tasks[&auth.task_id].claims[0].expires_at;
	assert!(is_revoked(response.check_active(&state, &scope, expired)));
	let mut released = state.clone();
	released.task_mut(auth.task_id).unwrap().claims[0].released_at = Some(NOW);
	assert!(is_revoked(response.check_active(&released, &scope, NOW)));
	state.task_mut(auth.task_id).unwrap().claims.clear();
	assert!(is_revoked(response.check_active(&state, &scope, NOW)));
}
