// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The server's key, which speaks for one answer of the Tenant Configurator and for nothing else.
use super::*;
use aidash_capability::TurnSubject;
use rstest::rstest;
use uuid::Uuid;

const CHAT: &str = "/api/v1/chat/completions";
const DISCOVERY: &str = "/api/v1/models/author/model/endpoints";
const ANSWER: Uuid = Uuid::from_u128(811);
const CONNECTION: Uuid = Uuid::from_u128(100);

pub(super) fn signed_by(signer: &InMemorySigner) -> ConfiguratorSigner {
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	ConfiguratorSigner {
		issuer: "server".into(),
		keys,
	}
}

impl Fixture {
	/// The Configurator is at an answer that `CONNECTION` pays for.
	async fn answering() -> Self {
		let f = Self::new().await;
		*f.authority.2.lock().unwrap() = Some((ANSWER, LentCredential::Connection(CONNECTION)));
		f
	}

	fn question(&self, op: Operation) -> Claims {
		Claims {
			iss: "server".into(),
			kid: self.server_signer.kid().into(),
			workspace_id: None,
			sub: TokenSubject::Configurator(TurnSubject {
				tenant_id: TENANT,
				session: Uuid::from_u128(810),
				turn: ANSWER,
				call: Uuid::new_v4(),
			}),
			max_output_tokens: Some(if op == Operation::Chat { 10 } else { 1 }),
			ops: vec![op],
			..self.claims()
		}
	}

	async fn ask(&self, claims: &Claims, method: &str, uri: &str, body: Value) -> Response {
		let body = if body.is_null() {
			Body::empty()
		} else {
			Body::from(body.to_string())
		};
		self.request_signed(claims, &self.server_signer, method, uri, body)
			.await
	}

	/// The broker refuses `response` before it reads the key or calls the provider.
	async fn assert_refused(&self, response: Response, status: u16, code: &str) {
		assert_eq!(response.status(), status, "{code}");
		assert_eq!(json_body(response).await["error"]["code"], code);
		assert_eq!(self.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(self.provider.calls.load(Ordering::SeqCst), 0);
	}
}

#[tokio::test]
async fn an_answer_spends_the_key_of_the_tenant() {
	let f = Fixture::answering().await;
	let lookup = f.question(Operation::Discovery);
	let found = f.ask(&lookup, "GET", DISCOVERY, Value::Null).await;
	assert_eq!(found.status(), 200);
	json_body(found).await;
	let question = f.question(Operation::Chat);
	let answered = f.ask(&question, "POST", CHAT, chat()).await;
	assert_eq!(answered.status(), 200);
	assert_eq!(
		json_body(answered).await["choices"][0]["message"]["content"],
		"ok"
	);

	let bearer = format!("Bearer {CANARY}");
	assert_eq!(*f.provider.bearer.lock().unwrap(), [bearer.clone(), bearer]);
	let logs = f.logs.0.lock().unwrap();
	let entries: Vec<Value> = logs
		.iter()
		.map(|entry| serde_json::from_str(entry).unwrap())
		.collect();
	assert_eq!(entries.len(), 2);
	for entry in entries {
		assert_eq!(entry["tenant_id"], TENANT.to_string());
		assert!(entry["workspace_id"].is_null());
		assert_eq!(entry["subject"]["turn"], ANSWER.to_string());
		assert_eq!(entry["credential"], CONNECTION.to_string());
	}
	assert!(!logs.concat().contains(CANARY));
}

/// The server answers "no" when the message has ended, when its person administers the Tenant no
/// more, and when the Connection is revoked. The broker cannot tell them apart and need not.
#[rstest]
#[case::nothing_is_being_answered(None)]
#[case::another_answer(Some((Uuid::from_u128(812), CONNECTION)))]
#[case::another_connection(Some((ANSWER, Uuid::from_u128(101))))]
#[tokio::test]
async fn an_answer_that_is_over_gets_no_key(#[case] going_on: Option<(Uuid, Uuid)>) {
	let f = Fixture::new().await;
	*f.authority.2.lock().unwrap() =
		going_on.map(|(answer, id)| (answer, LentCredential::Connection(id)));
	for (op, method, uri, body) in [
		(Operation::Discovery, "GET", DISCOVERY, Value::Null),
		(Operation::Chat, "POST", CHAT, chat()),
	] {
		let response = f.ask(&f.question(op), method, uri, body).await;
		f.assert_refused(response, 403, "capability_claim_violation")
			.await;
	}
}

#[tokio::test]
async fn the_end_of_an_answer_cuts_its_stream() {
	let f = Fixture::answering().await;
	let mut body = chat();
	body["stream"] = json!(true);
	let response = f
		.ask(&f.question(Operation::Chat), "POST", CHAT, body)
		.await;
	assert_eq!(response.status(), 200);
	let mut stream = response.into_body().into_data_stream();
	assert!(stream.next().await.unwrap().is_ok());
	*f.authority.2.lock().unwrap() = None;
	tokio::time::timeout(Duration::from_secs(4), f.provider.closed.notified())
		.await
		.unwrap();
	assert!(!f.provider.completed.load(Ordering::SeqCst));
	assert!(stream.next().await.unwrap().is_err());
}

#[tokio::test]
async fn neither_key_speaks_for_the_other_process() {
	let f = Fixture::answering().await;
	let body = || Body::from(chat().to_string());

	// The server's key, with a Run and with maintenance that would be good ones of the Worker's.
	for sub in [
		TokenSubject::Run(test_run()),
		TokenSubject::Maintenance {
			maintenance: aidash_capability::Maintenance::ScriptTool,
			workspace_id: WORKSPACE,
		},
	] {
		let claims = Claims {
			workspace_id: Some(WORKSPACE),
			sub,
			..f.question(Operation::Chat)
		};
		let response = f.ask(&claims, "POST", CHAT, chat()).await;
		f.assert_refused(response, 403, "capability_claim_violation")
			.await;
	}
	// It does not get further under the Worker's name.
	let claims = Claims {
		iss: "worker".into(),
		..f.question(Operation::Chat)
	};
	let response = f.ask(&claims, "POST", CHAT, chat()).await;
	f.assert_refused(response, 401, "capability_audience").await;

	// The Worker's key, with an answer that is going on.
	let claims = Claims {
		iss: "worker".into(),
		kid: f.signer.kid().into(),
		..f.question(Operation::Chat)
	};
	let response = f
		.request_signed(&claims, &f.signer, "POST", CHAT, body())
		.await;
	f.assert_refused(response, 403, "capability_claim_violation")
		.await;

	// The Worker's key under the name of the server's.
	let response = f
		.request_signed(
			&f.question(Operation::Chat),
			&InMemorySigner::new(f.server_signer.kid().into(), [7; 32]),
			"POST",
			CHAT,
			body(),
		)
		.await;
	f.assert_refused(response, 401, "capability_invalid_signature")
		.await;
}

#[tokio::test]
async fn an_answer_asks_one_question_of_the_signed_model() {
	let f = Fixture::answering().await;
	let mut both = f.question(Operation::Chat);
	both.ops.push(Operation::Discovery);
	let response = f.ask(&both, "POST", CHAT, chat()).await;
	f.assert_refused(response, 403, "capability_operation")
		.await;

	let mut another = chat();
	another["model"] = json!("other/model");
	let response = f
		.ask(&f.question(Operation::Chat), "POST", CHAT, another)
		.await;
	f.assert_refused(response, 403, "capability_model").await;
}

#[tokio::test]
async fn a_broker_without_the_servers_key_does_not_know_it() {
	let mut f = Fixture::answering().await;
	Arc::get_mut(&mut f.broker).unwrap().configurator = None;
	let response = f
		.ask(&f.question(Operation::Chat), "POST", CHAT, chat())
		.await;
	f.assert_refused(response, 401, "capability_unknown_kid")
		.await;
}

#[test]
fn a_key_of_both_processes_is_refused_at_the_start() {
	let worker = InMemorySigner::new("kms/1".into(), [7; 32]);
	let broker = || {
		let mut keys = PublicKeys::default();
		keys.insert(worker.kid().into(), worker.public_key());
		Broker::new(
			config(),
			keys,
			Arc::new(Source::default()),
			Arc::new(Logs::default()),
			Arc::new(Authority::default()),
		)
		.unwrap()
	};
	let server = InMemorySigner::new("kms/server/1".into(), [8; 32]);
	assert!(broker().with_configurator(signed_by(&server)).is_ok());
	let nameless = ConfiguratorSigner {
		issuer: " ".into(),
		..signed_by(&server)
	};
	assert!(broker().with_configurator(nameless).is_err());
	for shared in [
		InMemorySigner::new("kms/1".into(), [8; 32]),
		InMemorySigner::new("kms/server/1".into(), [7; 32]),
	] {
		assert!(broker().with_configurator(signed_by(&shared)).is_err());
	}
}
