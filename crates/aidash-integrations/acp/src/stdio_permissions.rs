//! The permission broker of a job run under the Runner: one JSON line per
//! request on stdout, one JSON line per answer on stdin. The Runner relays the
//! requests to the Aidash server, which decides; nothing is decided here.

use std::{
	collections::HashMap,
	io::Write,
	pin::Pin,
	sync::{
		Mutex,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::json;
use tokio::sync::oneshot;

use crate::{PermissionBroker, PermissionDecision, PermissionQuery};

/// How long before the job's own deadline a request stops waiting, so the
/// rejection still reaches the harness inside the job.
const RESERVE: Duration = Duration::from_secs(30);
/// How many paths a person is shown for one request.
const MAX_LOCATIONS: usize = 16;

pub struct StdioPermissions<W> {
	output: Mutex<W>,
	pending: Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>,
	next: AtomicU64,
	deadline: Instant,
	wait: Duration,
}

#[derive(Deserialize)]
struct AnswerFrame {
	permission_answer: Answer,
}

#[derive(Deserialize)]
struct Answer {
	id: String,
	answer: String,
}

impl<W: Write + Send + 'static> StdioPermissions<W> {
	/// `wait` is the longest a person is given to answer; the job's `deadline`
	/// cuts it shorter.
	pub fn new(output: W, deadline: Instant, wait: Duration) -> Self {
		Self {
			output: Mutex::new(output),
			pending: Mutex::default(),
			next: AtomicU64::new(1),
			deadline,
			wait,
		}
	}

	/// Apply one line read from stdin. Anything but a well-formed allow of a
	/// pending request rejects that request; a line that names none is ignored.
	pub fn answer_line(&self, line: &str) {
		let Ok(frame) = serde_json::from_str::<AnswerFrame>(line) else {
			return;
		};
		let decision = if frame.permission_answer.answer == "allow_once" {
			PermissionDecision::AllowOnce
		} else {
			PermissionDecision::RejectOnce
		};
		if let Some(sender) = self
			.pending
			.lock()
			.expect("pending permissions")
			.remove(&frame.permission_answer.id)
		{
			let _ = sender.send(decision);
		}
	}

	/// The channel closed: every pending request is rejected.
	pub fn close(&self) {
		self.pending.lock().expect("pending permissions").clear();
	}

	fn request_wait(&self) -> Duration {
		self.wait.min(
			self.deadline
				.saturating_duration_since(Instant::now())
				.saturating_sub(RESERVE),
		)
	}

	async fn ask(&self, query: PermissionQuery) -> PermissionDecision {
		let wait = self.request_wait();
		if wait.is_zero() {
			return PermissionDecision::RejectOnce;
		}
		let id = format!("p{}", self.next.fetch_add(1, Ordering::Relaxed));
		let (sender, receiver) = oneshot::channel();
		self.pending
			.lock()
			.expect("pending permissions")
			.insert(id.clone(), sender);
		let frame = json!({"permission_request": {
			"id": id, "kind": query.kind, "title": query.title,
			"locations": query.locations.iter().take(MAX_LOCATIONS).collect::<Vec<_>>(),
			"wait_seconds": wait.as_secs(),
		}});
		// One write of the whole line, so a record of the history stream cannot
		// land in the middle of it.
		let written = serde_json::to_vec(&frame)
			.map_err(std::io::Error::from)
			.and_then(|mut bytes| {
				bytes.push(b'\n');
				let mut output = self.output.lock().expect("permission output");
				output.write_all(&bytes).and_then(|()| output.flush())
			});
		let decision = if written.is_ok() {
			// A timeout or a closed channel is a rejection.
			tokio::time::timeout(wait, receiver)
				.await
				.ok()
				.and_then(Result::ok)
				.unwrap_or(PermissionDecision::RejectOnce)
		} else {
			PermissionDecision::RejectOnce
		};
		self.pending
			.lock()
			.expect("pending permissions")
			.remove(&id);
		decision
	}
}

impl<W: Write + Send + 'static> PermissionBroker for StdioPermissions<W> {
	fn decide(
		&self,
		query: PermissionQuery,
	) -> Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + '_>> {
		Box::pin(self.ask(query))
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, Mutex};

	use super::*;

	#[derive(Clone, Default)]
	struct Sink(Arc<Mutex<Vec<u8>>>);

	impl Write for Sink {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(bytes);
			Ok(bytes.len())
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	fn query() -> PermissionQuery {
		PermissionQuery {
			kind: Some("execute".into()),
			title: Some("cargo build".into()),
			locations: vec!["/work/Cargo.toml".into()],
			input: Some(json!({"command": "cargo build", "token": "private input"})),
			..PermissionQuery::default()
		}
	}

	fn broker(wait: Duration) -> (Arc<StdioPermissions<Sink>>, Sink) {
		let sink = Sink::default();
		let broker = StdioPermissions::new(
			sink.clone(),
			Instant::now() + Duration::from_secs(3600),
			wait,
		);
		(Arc::new(broker), sink)
	}

	async fn first_request_id(sink: &Sink) -> String {
		loop {
			let written = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
			if let Some(line) = written.lines().next() {
				assert!(!line.contains("private input"));
				let frame: serde_json::Value = serde_json::from_str(line).unwrap();
				assert_eq!(frame["permission_request"]["kind"], "execute");
				assert_eq!(frame["permission_request"]["title"], "cargo build");
				assert_eq!(
					frame["permission_request"]["locations"],
					json!(["/work/Cargo.toml"])
				);
				return frame["permission_request"]["id"]
					.as_str()
					.unwrap()
					.to_owned();
			}
			tokio::task::yield_now().await;
		}
	}

	#[tokio::test]
	async fn an_allow_answer_allows_once() {
		let (broker, sink) = broker(Duration::from_secs(60));
		let asking = tokio::spawn({
			let broker = Arc::clone(&broker);
			async move { broker.decide(query()).await }
		});
		let id = first_request_id(&sink).await;
		broker.answer_line(&format!(
			r#"{{"permission_answer":{{"id":"{id}","answer":"allow_once"}}}}"#
		));
		assert_eq!(asking.await.unwrap(), PermissionDecision::AllowOnce);
	}

	#[tokio::test]
	async fn a_reject_answer_or_a_malformed_one_never_allows() {
		let (broker, sink) = broker(Duration::from_secs(60));
		let asking = tokio::spawn({
			let broker = Arc::clone(&broker);
			async move { broker.decide(query()).await }
		});
		let id = first_request_id(&sink).await;
		broker.answer_line("not json");
		broker.answer_line(r#"{"permission_answer":{"id":"other","answer":"allow_once"}}"#);
		broker.answer_line(&format!(
			r#"{{"permission_answer":{{"id":"{id}","answer":"allow_always"}}}}"#
		));
		assert_eq!(asking.await.unwrap(), PermissionDecision::RejectOnce);
	}

	#[tokio::test(start_paused = true)]
	async fn no_answer_in_time_rejects() {
		let (broker, _sink) = broker(Duration::from_secs(5));
		assert_eq!(broker.decide(query()).await, PermissionDecision::RejectOnce);
	}

	#[tokio::test]
	async fn a_closed_channel_rejects_the_waiting_request() {
		let (broker, sink) = broker(Duration::from_secs(60));
		let asking = tokio::spawn({
			let broker = Arc::clone(&broker);
			async move { broker.decide(query()).await }
		});
		first_request_id(&sink).await;
		broker.close();
		assert_eq!(asking.await.unwrap(), PermissionDecision::RejectOnce);
	}

	#[tokio::test]
	async fn too_little_job_time_left_rejects_without_asking() {
		let sink = Sink::default();
		let broker = StdioPermissions::new(
			sink.clone(),
			Instant::now() + Duration::from_secs(10),
			Duration::from_secs(60),
		);
		assert_eq!(broker.decide(query()).await, PermissionDecision::RejectOnce);
		assert!(sink.0.lock().unwrap().is_empty());
	}
}
