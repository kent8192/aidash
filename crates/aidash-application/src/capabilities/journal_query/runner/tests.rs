use super::*;
use async_trait::async_trait;
use std::sync::Mutex;

#[derive(Default)]
struct Transport(Mutex<Vec<(String, String, Option<Value>)>>);

#[async_trait]
impl RunnerTransport for Transport {
	async fn request(
		&self,
		_outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		self.0
			.lock()
			.unwrap()
			.push((method.into(), path.into(), body.cloned()));
		Ok(
			json!({"status":"accepted","profile":"journal_eval","operation_id":body.unwrap()["operation_id"],"termination_confirmed":false,"writer_frozen":false,"acknowledged":false}),
		)
	}
}

#[tokio::test]
async fn submits_the_exact_export_as_a_dedicated_read_only_journal_input() {
	let transport = Transport::default();
	let cell = Cell {
		operation: Uuid::new_v4(),
		area: Uuid::new_v4(),
		session: Uuid::new_v4(),
		runner_instance: "00000000-0000-0000-0000-000000000001",
		epoch: 1,
		tenant: "acme",
		code: "journal()",
		seconds: 10,
		export: b"{\"seq\":1}\n",
	};
	assert_eq!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| { submit(outside, &transport, &cell.prepare()).await }
		))
		.await
		.unwrap()["status"],
		"accepted"
	);
	let calls = transport.0.lock().unwrap();
	let request = calls[0].2.as_ref().unwrap();
	assert_eq!(request["profile"], "journal_eval");
	assert_eq!(request["input"]["path"], "journal.jsonl");
	assert_eq!(
		request["input"]["digest"],
		format!("{:x}", Sha256::digest(cell.export))
	);
	assert!(request.get("egress").is_none());
	assert_eq!(
		STANDARD
			.decode(request["chunk"]["data"].as_str().unwrap())
			.unwrap(),
		cell.export
	);
	assert_eq!(calls.len(), 1);
	assert_eq!(
		calls[0].1,
		format!("/v2/journal-eval/sessions/{}/query", cell.session)
	);
}

/// Answers `awaiting_files` until the last chunk, then `running`.
struct Chunked(Mutex<Vec<Value>>);

#[async_trait]
impl RunnerTransport for Chunked {
	async fn request(
		&self,
		_: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		let body = body.unwrap().clone();
		let size = body["input"]["size"].as_u64().unwrap();
		let end = body["chunk"].as_object().map(|chunk| {
			let data = STANDARD.decode(chunk["data"].as_str().unwrap()).unwrap();
			chunk["offset"].as_u64().unwrap() + data.len() as u64
		});
		let status = if end.is_some_and(|end| end < size) {
			"awaiting_files"
		} else {
			"running"
		};
		let operation = body["operation_id"].clone();
		self.0.lock().unwrap().push(body);
		Ok(
			json!({"status":status,"profile":"journal_eval","operation_id":operation,"termination_confirmed":false,"writer_frozen":false,"acknowledged":false}),
		)
	}
}

#[tokio::test]
async fn chunks_and_polls_reuse_one_prepared_manifest() {
	let transport = Chunked(Mutex::default());
	let export = vec![b'x'; 4194304 * 2 + 7];
	let cell = Cell {
		operation: Uuid::new_v4(),
		area: Uuid::new_v4(),
		session: Uuid::new_v4(),
		runner_instance: "00000000-0000-0000-0000-000000000001",
		epoch: 1,
		tenant: "acme",
		code: "journal()",
		seconds: 10,
		export: &export,
	};
	let prepared = cell.prepare();
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert_eq!(
				submit(outside, &transport, &prepared).await.unwrap()["status"],
				"running"
			);
			for _ in 0..3 {
				query(outside, &transport, &prepared, None).await.unwrap();
			}
		},
	))
	.await;
	let calls = transport.0.lock().unwrap();
	assert_eq!(calls.len(), 6);
	assert_eq!(
		calls
			.iter()
			.filter(|call| call.get("chunk").is_some())
			.count(),
		3
	);
	let expected = json!({"path":"journal.jsonl","size":export.len(),
		"digest":format!("{:x}", Sha256::digest(&export))});
	for call in calls.iter() {
		assert_eq!(call["input"], expected);
	}
}

#[test]
fn output_is_bounded_at_a_utf8_boundary_and_requires_a_frozen_kernel() {
	let observed = json!({"status":"completed","writer_frozen":true,"stdout":STANDARD.encode("ab🌸c"),"truncated":false});
	let result = output(&observed, 5).unwrap();
	assert_eq!(result["stdout"], "ab");
	assert_eq!(result["truncated"], true);
	assert!(output(&json!({"status":"completed","writer_frozen":false}), 100).is_err());
	let failed = json!({"status":"failed","writer_frozen":true,"stdout":STANDARD.encode("partial"),"error":{"message":"bad expression"}});
	let result = output(&failed, 100).unwrap();
	assert_eq!(result["status"], "failed");
	let refusal = &result["refusal"]["knowledge"];
	assert_eq!(refusal["reason"], "journal_cell_failed");
	assert_eq!(refusal["error"], "bad expression");
	assert_eq!(refusal["stdout"], "partial");
	let mut plain = failed;
	plain["error"] = json!("bad expression");
	assert_eq!(output(&plain, 100).unwrap(), result);
}

struct Refuses(ExecutionPodErrorCode);

#[async_trait]
impl RunnerTransport for Refuses {
	async fn request(
		&self,
		_: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		_: Option<&Value>,
	) -> Result<Value> {
		Err(Error::Runner(Box::new(
			crate::ports::capabilities::execution_pod::RunnerRefusal {
				code: self.0.clone(),
				message: "refused".into(),
				call: None,
			},
		)))
	}
}

/// Only a missing session counts as stopped. A missing route means another
/// Runner version, which may still run the kernel.
#[tokio::test]
async fn only_a_session_the_runner_does_not_know_counts_as_stopped() {
	let record = json!({"run":Uuid::from_u128(1),"runner_instance":Uuid::from_u128(2)});
	let refused = async |code| {
		let runner = Refuses(code);
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| stop(outside, &runner, Uuid::from_u128(3), &record).await,
		))
		.await
	};
	let unknown = refused(ExecutionPodErrorCode::OperationNotFound).await;
	assert!(unknown.unwrap());
	let error = refused(ExecutionPodErrorCode::RouteNotFound)
		.await
		.unwrap_err();
	assert!(!lost(&error), "{error:?}");
}

struct Replies(Value);

#[async_trait]
impl RunnerTransport for Replies {
	async fn request(
		&self,
		_: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		_: Option<&Value>,
	) -> Result<Value> {
		Ok(self.0.clone())
	}
}

/// A Runner reply this server cannot read is no fault of the Agent's input, so the call
/// must stay an error instead of a receipt that blames the input.
#[tokio::test]
async fn an_unreadable_runner_reply_does_not_blame_the_agents_input() {
	let runner = Replies(json!({}));
	let instance = Uuid::from_u128(2).to_string();
	let record = json!({"run":Uuid::from_u128(1),"runner_instance":instance});
	let cell = Cell {
		operation: Uuid::from_u128(4),
		area: Uuid::from_u128(1),
		session: Uuid::from_u128(3),
		runner_instance: &instance,
		epoch: 1,
		tenant: "acme",
		code: "journal()",
		seconds: 30,
		export: b"{}",
	};
	let (created, stopped, queried) = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			(
				create(outside, &runner, Uuid::from_u128(1), &instance)
					.await
					.unwrap_err(),
				stop(outside, &runner, Uuid::from_u128(3), &record)
					.await
					.unwrap_err(),
				query(outside, &runner, &cell.prepare(), None)
					.await
					.unwrap_err(),
			)
		},
	))
	.await;

	assert!(
		matches!(&stopped, Error::Conflict(message)
			if message == crate::capabilities::journal_query::TERMINATION_UNCONFIRMED),
		"{stopped:?}"
	);
	for error in [created, stopped, queried] {
		let settled = crate::tools::knowledge::settle_cell(true, Err(error));
		assert!(settled.is_err(), "{settled:?}");
	}
}
