use super::*;
use sha2::Digest as _;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// A Runner that stages the original, settles at once and serves outputs in
/// parts of `part` bytes. Each operation answers by its command.
struct Runner {
	count: Value,
	summary: Value,
	outputs: BTreeMap<&'static str, Vec<u8>>,
	part: usize,
	/// The status the extraction (not the count) ends with.
	status: &'static str,
	/// Whether the staging of the original is refused.
	refuse_inputs: bool,
	/// Whether the Runner has no record of any operation.
	absent: bool,
	calls: Mutex<Vec<String>>,
	staged: Mutex<Vec<u8>>,
	commands: Mutex<BTreeMap<String, Value>>,
}

impl Runner {
	fn new(summary: Value, outputs: &[(&'static str, Vec<u8>)]) -> Self {
		Self {
			count: json!({"state":"counted","units":2}),
			summary,
			outputs: outputs.iter().cloned().collect(),
			part: 3,
			status: "completed",
			refuse_inputs: false,
			absent: false,
			calls: Mutex::default(),
			staged: Mutex::default(),
			commands: Mutex::default(),
		}
	}
	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
	fn digest(bytes: &[u8]) -> String {
		format!("{:x}", sha2::Sha256::digest(bytes))
	}
}

#[async_trait]
impl RunnerTransport for Runner {
	async fn request(
		&self,
		_outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		self.calls.lock().unwrap().push(format!("{method} {path}"));
		assert!(path.starts_with("/v2/document-jobs"));
		if path.ends_with("/limits") {
			return Ok(json!({"output_bytes":8388608,"disk_bytes":16777216}));
		}
		if path == JOBS {
			let body = body.unwrap();
			assert_eq!(body["usage_tenant"], "acme");
			assert_eq!(body["input"]["path"], "original");
			assert!(body.get("code").is_none());
			self.commands
				.lock()
				.unwrap()
				.insert(body["operation_id"].as_str().unwrap().into(), body.clone());
			if self.refuse_inputs {
				return Err(Error::Runner(Box::new(
					crate::ports::capabilities::execution_pod::RunnerRefusal {
						code: aidash_runner_protocol::ExecutionPodErrorCode::RunnerDiskFull,
						message: "the Runner state volume /state would be 91.00% used (limit 90%)"
							.into(),
						call: None,
					},
				)));
			}
			let data = STANDARD
				.decode(body["chunk"]["data"].as_str().unwrap())
				.unwrap();
			let end = body["chunk"]["offset"].as_u64().unwrap() + data.len() as u64;
			self.staged.lock().unwrap().extend(data);
			return Ok(
				json!({"profile":"document","operation_id":body["operation_id"],"status":if end==body["input"]["size"].as_u64().unwrap(){"running"}else{"awaiting_files"},"writer_frozen":false,"acknowledged":false,"termination_confirmed":false}),
			);
		}
		if self.absent {
			assert!(
				method == "GET" || path.ends_with("/cancel"),
				"{method} {path}"
			);
			return Ok(json!({"status":"absent"}));
		}
		if path.ends_with("/ack") {
			assert_eq!(body.unwrap()["result_digest"], "proof");
			return Ok(json!({"acknowledged":true}));
		}
		if path.ends_with("/cancel") {
			return Ok(
				json!({"profile":"document","operation_id":path.split('/').nth(3),"writer_frozen":false,"acknowledged":false,"result_digest":"proof","status":"cancelled","termination_confirmed":true}),
			);
		}
		if let Some((path, offset)) = path.split_once("?offset=") {
			let object = path.rsplit('/').next().unwrap();
			let bytes = &self.outputs[object];
			let offset: usize = offset.parse().unwrap();
			let end = (offset + self.part).min(bytes.len());
			return Ok(
				json!({"offset":offset,"size":bytes.len(),"digest":Self::digest(bytes),"data":STANDARD.encode(&bytes[offset..end])}),
			);
		}
		let operation = path.rsplit('/').next().unwrap();
		let command = self.commands.lock().unwrap()[operation].clone();
		let (summary, status) = if command["operation"]["mode"] == "count" {
			(&self.count, "completed")
		} else {
			(&self.summary, self.status)
		};
		let files = self
			.outputs
			.keys()
			.filter_map(|&name| {
				self.outputs.get(name).map(|bytes| {
					let digest = Self::digest(bytes);
					json!({"path":name,"size":bytes.len(),"object_id":digest,"digest":digest})
				})
			})
			.collect::<Vec<_>>();
		Ok(
			json!({"profile":"document","operation_id":operation,"writer_frozen":status=="completed","acknowledged":false,"result_digest":"proof","status":status,"termination_confirmed":true,
			"error":summary["error"],
			"stdout":STANDARD.encode(summary.to_string()),"truncated":false,"files":files}),
		)
	}
}

struct Bytes(Vec<u8>);

#[async_trait]
impl OriginalSource for Bytes {
	async fn read_part(&mut self, _: &mut crate::OutsideTx, offset: u64) -> Result<Vec<u8>> {
		let offset = offset as usize;
		Ok(self.0[offset..(offset + 4).min(self.0.len())].to_vec())
	}
}

fn original(bytes: &[u8]) -> Original {
	Original {
		size: bytes.len() as u64,
		digest: Runner::digest(bytes),
	}
}

#[tokio::test(start_paused = true)]
async fn an_extraction_is_counted_first_and_given_30_s_a_page_then_streamed_and_released() {
	// Arrange
	let text = "[Page 1]\nfirst\n\x0c[Page 2: no text]\n\n"
		.as_bytes()
		.to_vec();
	let outline = br#"[{"title":"Chapter 1","page":1}]"#.to_vec();
	let runner = Runner::new(
		json!({"state":"ready","output":"extracted.txt","outline":"outline.json","bytes":text.len(),
			"page_count":2,"pages_without_text":[2],"skipped_pages":[]}),
		&[("extracted.txt", text.clone()), ("outline.json", outline)],
	);
	let document = b"%PDF-1.7 a small original".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};
	let mut sink = Collected::default();

	// Act
	let extracted = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			extract_once(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
				&mut sink,
			)
			.await
		},
	))
	.await
	.unwrap();

	// Assert
	assert!(extracted.text);
	assert_eq!(extracted.summary.pages_without_text, vec![2]);
	assert_eq!(
		extracted.bookmarks,
		vec![rules::Bookmark {
			title: "Chapter 1".into(),
			page: Some(1)
		}]
	);
	assert_eq!(extracted.bookmarks_omitted, None);
	assert_eq!(sink.bytes, text);
	// The original was staged twice: once to count, once to extract.
	assert_eq!(
		*runner.staged.lock().unwrap(),
		[document.clone(), document].concat()
	);
	let commands = runner.commands.lock().unwrap().clone();
	let extraction = commands
		.values()
		.find(|body| body["operation"]["mode"] == 150)
		.unwrap();
	assert_eq!(extraction["seconds"], 120 + 2 * 30);
	let calls = runner.calls();
	assert_eq!(
		calls.iter().filter(|call| call.ends_with("/ack")).count(),
		2
	);
	assert!(calls.last().unwrap().ends_with("/ack"));
}

#[tokio::test(start_paused = true)]
async fn a_held_extraction_keeps_its_text_on_the_runner_until_it_is_streamed() {
	let text = b"[Page 1]\nbody\n".to_vec();
	let runner = Runner::new(
		json!({"state":"ready","output":"extracted.txt","bytes":text.len(),"page_count":1}),
		&[("extracted.txt", text.clone())],
	);
	let document = b"%PDF-1.7".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};
	let held = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			extract_held(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(held.text_bytes(), Some(text.len() as u64));
	assert!(!runner.calls().iter().any(|call| call.contains("/files/")));
	let mut sink = Collected::default();
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| stream_text(outside, &shot, &held, &mut sink).await,
	))
	.await
	.unwrap();
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| release(outside, &shot, &held).await,
	))
	.await;
	assert_eq!(sink.bytes, text);
}

#[tokio::test(start_paused = true)]
async fn a_document_the_count_cannot_open_settles_without_an_extraction() {
	let mut runner = Runner::new(json!({}), &[]);
	runner.count = json!({"state":"encrypted","units":null});
	let document = b"%PDF-1.7".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};
	let held = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			extract_held(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(held.extracted.summary.state, "encrypted");
	assert_eq!(runner.commands.lock().unwrap().len(), 1);
}

#[rstest::rstest]
#[case::failed("failed")]
#[case::cancelled("cancelled")]
#[case::uncertain("uncertain")]
#[tokio::test(start_paused = true)]
async fn an_operation_the_runner_ended_is_retried_not_settled_as_unreadable(
	#[case] status: &'static str,
) {
	// Arrange
	let mut runner = Runner::new(json!({"state":"ready","page_count":1}), &[]);
	runner.status = status;
	let document = b"%PDF-1.7".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};

	// Act
	let error = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			extract_held(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
			)
			.await
		},
	))
	.await
	.unwrap_err();

	// Assert
	assert!(
		matches!(&error, Error::Conflict(message) if message.starts_with("RUNTIME_UNAVAILABLE")),
		"{error:?}"
	);
	assert!(runner.calls().last().unwrap().ends_with("/ack"));
}

#[tokio::test(start_paused = true)]
async fn an_operation_given_up_on_is_cancelled_and_acknowledged() {
	// Arrange
	let mut runner = Runner::new(json!({}), &[]);
	runner.refuse_inputs = true;
	let document = b"%PDF-1.7".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};

	// Act
	let error = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			extract_held(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
			)
			.await
		},
	))
	.await
	.unwrap_err();

	// Assert
	assert_eq!(
		error.runner_code(),
		Some(&aidash_runner_protocol::ExecutionPodErrorCode::RunnerDiskFull)
	);
	let calls = runner.calls();
	let tail = &calls[calls.len() - 2..];
	assert!(tail[0].ends_with("/cancel"), "{calls:?}");
	assert!(tail[1].ends_with("/ack"), "{calls:?}");
}

#[rstest::rstest]
#[case::refused_before_it_was_created(true)]
#[case::lost_after_it_started(false)]
#[tokio::test(start_paused = true)]
async fn a_cancel_of_an_operation_the_runner_does_not_know_is_the_last_call(#[case] refused: bool) {
	// Arrange
	let mut runner = Runner::new(json!({}), &[]);
	runner.refuse_inputs = refused;
	runner.absent = true;
	let document = b"%PDF-1.7".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};

	// Act
	let error = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			extract_held(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
			)
			.await
		},
	))
	.await
	.unwrap_err();

	// Assert: a lost operation is retried, not settled as an unreadable document.
	if refused {
		assert_eq!(
			error.runner_code(),
			Some(&aidash_runner_protocol::ExecutionPodErrorCode::RunnerDiskFull)
		);
	} else {
		assert!(
			matches!(&error, Error::Conflict(message) if message.starts_with("RUNTIME_UNAVAILABLE")),
			"{error:?}"
		);
	}
	let calls = runner.calls();
	let commands = runner.commands.lock().unwrap();
	let sent = commands.keys().next().unwrap();
	assert_eq!(calls.last().unwrap(), &format!("POST {JOBS}/{sent}/cancel"));
	let cancels = calls.iter().filter(|call| call.ends_with("/cancel"));
	assert_eq!(cancels.count(), 1, "{calls:?}");
	assert!(
		!calls.iter().any(|call| call.ends_with("/ack")),
		"{calls:?}"
	);
}

#[tokio::test(start_paused = true)]
async fn a_page_outside_the_document_is_refused_by_name_and_still_acknowledged() {
	let runner = Runner::new(json!({"state":"page_out_of_range","page_count":4}), &[]);
	let document = b"%PDF-1.7".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};
	let error = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			render_once(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
				&rules::PageTarget::new(Some(9), Default::default(), false).unwrap(),
				&mut Collected::default(),
			)
			.await
		},
	))
	.await
	.unwrap_err();
	assert!(
		matches!(&error, Error::Invalid(message) if message == "PAGE_OUT_OF_RANGE: the document has 4 pages"),
		"{error:?}"
	);
	assert!(runner.calls().last().unwrap().ends_with("/ack"));
}

#[tokio::test(start_paused = true)]
async fn a_page_image_is_fetched_whole_and_checked_against_its_digest() {
	let png = b"\x89PNG\r\n\x1a\nimage bytes".to_vec();
	let runner = Runner::new(
		json!({"state":"ready","output":"page.png","bytes":png.len(),"page_count":4}),
		&[("page.png", png.clone())],
	);
	let document = b"%PDF-1.7".to_vec();
	let shot = OneShot {
		transport: &runner,
		tenant: "acme",
	};
	let mut sink = Collected::default();
	let summary = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			render_once(
				outside,
				&shot,
				&mut Bytes(document.clone()),
				&original(&document),
				&rules::PageTarget::new(Some(2), Default::default(), false).unwrap(),
				&mut sink,
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(summary.page_count, Some(4));
	assert_eq!(sink.bytes, png);
	assert_eq!(sink.digest.unwrap(), Runner::digest(&png));
	let commands = runner.commands.lock().unwrap().clone();
	assert_eq!(commands.values().next().unwrap()["seconds"], 150);
}

#[tokio::test]
async fn a_changed_output_is_refused() {
	let mut sink = Collected::default();
	sink.begin(3).await.unwrap();
	sink.write(b"abc").await.unwrap();
	assert!(matches!(
		sink.finish(&"0".repeat(64)).await,
		Err(Error::Conflict(message)) if message == "EXTRACTION_OUTPUT_CHANGED"
	));
}

#[tokio::test(start_paused = true)]
async fn failed_renders_report_the_deadline_or_bounded_runner_cause_and_acknowledge() {
	for expired in [true, false] {
		let mut runner = Runner::new(
			json!({"error":{"code":if expired {"DEADLINE_EXPIRED"} else {"COMMAND_FAILED"},
				"message":format!("{}missing glyph", "broken font ".repeat(500))}}),
			&[],
		);
		runner.status = "failed";
		let document = b"%PDF-1.7".to_vec();
		let shot = OneShot {
			transport: &runner,
			tenant: "acme",
		};
		let error = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				render_once(
					outside,
					&shot,
					&mut Bytes(document.clone()),
					&original(&document),
					&rules::PageTarget::new(Some(1), Default::default(), false).unwrap(),
					&mut Collected::default(),
				)
				.await
			},
		))
		.await
		.unwrap_err();
		if expired {
			assert!(
				matches!(error, Error::Invalid(ref message) if message.starts_with("PAGE_TIMEOUT:")),
				"{error:?}"
			);
		} else {
			assert!(
				matches!(error, Error::Conflict(ref message) if message.starts_with("PAGE_IMAGE_FAILED: COMMAND_FAILED: ") && message.ends_with("missing glyph") && message.len() < 600),
				"{error:?}"
			);
		}
		assert!(runner.calls().last().unwrap().ends_with("/ack"));
	}
}

#[tokio::test(start_paused = true)]
async fn fold_check_stages_the_union_and_acknowledges_even_a_failed_check() {
	for (exit_code, expected) in [
		(0, None),
		(
			7,
			Some("Fold Verification exited with 7. Diagnostic output (untrusted): mismatch"),
		),
	] {
		let runner = Runner::new(json!({"exit_code":exit_code,"output":"mismatch"}), &[]);
		let shot = OneShot {
			transport: &runner,
			tenant: "acme",
		};
		let mut bundle = FoldBundle::new("cmp a b").unwrap();
		bundle.add("a", b"1\n").unwrap();
		bundle.add("b", b"2").unwrap();
		let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| bundle.verify(outside, &shot, 30).await,
		))
		.await
		.unwrap();
		assert_eq!(result.as_ref().map(|f| f.diagnostic.as_str()), expected);
		assert_eq!(
			runner.staged.lock().unwrap().as_slice(),
			b"\"cmp a b\"\n[\"a\",2]\n1\n[\"b\",1]\n2"
		);
		let commands = runner.commands.lock().unwrap();
		let (id, job) = commands.first_key_value().unwrap();
		assert_eq!(job["operation"], json!({"kind":"verify_fold"}));
		assert_eq!(job["release_on_ack"], true);
		assert_eq!(
			runner.calls().last(),
			Some(&format!("POST /v2/document-jobs/{id}/ack"))
		);
	}
}
