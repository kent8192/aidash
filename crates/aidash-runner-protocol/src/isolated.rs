//! ADR 0237 isolated execution requests and receipts under /v2.
//! Submit consecutive chunks with an unchanged manifest, then omit the chunk
//! to poll a query. Empty inputs require a single zero-length chunk.
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolatedProfile {
	JournalEval,
	Document,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateJournalSession {
	pub profile: JournalProfile,
	pub run_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalProfile {
	JournalEval,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentProfile {
	Document,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSession {
	pub session_id: Uuid,
	pub run_id: Uuid,
	pub instance: Uuid,
}

/// Whether the next query can use a session. Each query runs in a sandbox of
/// its own, so a session stays live until it is stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSessionState {
	pub session_id: Uuid,
	pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopJournalSession {
	pub run_id: Uuid,
	pub instance: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalStopped {
	pub termination_confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportPath {
	#[serde(rename = "journal.jsonl")]
	Journal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentPath {
	Original,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolatedInput<P> {
	pub path: P,
	pub size: u64,
	pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputChunk {
	pub offset: u64,
	/// Standard base64, up to 4 MiB decoded.
	pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalQuery {
	pub profile: JournalProfile,
	pub run_id: Uuid,
	pub instance: Uuid,
	pub operation_id: Uuid,
	pub usage_tenant: String,
	pub epoch: NonZeroU32,
	pub seconds: NonZeroU32,
	pub code: String,
	pub input: IsolatedInput<ExportPath>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub chunk: Option<InputChunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalAck {
	pub operation_id: Uuid,
	pub result_digest: String,
}

/// The largest `output_bytes` and `disk_bytes` a [`DocumentJob`] may ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentLimits {
	pub output_bytes: u32,
	pub disk_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractAction {
	Count,
	All,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExtractMode {
	Action(ExtractAction),
	Budget(NonZeroU32),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfficeFormat {
	Docx,
	Xlsx,
	Pptx,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentAction {
	Read,
	Create,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct OutputName(String);

impl TryFrom<String> for OutputName {
	type Error = &'static str;
	fn try_from(name: String) -> Result<Self, Self::Error> {
		if name.len() <= 64
			&& name
				.as_bytes()
				.first()
				.is_some_and(u8::is_ascii_alphanumeric)
			&& name
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
		{
			Ok(Self(name))
		} else {
			Err("invalid isolated output name")
		}
	}
}

impl AsRef<str> for OutputName {
	fn as_ref(&self) -> &str {
		&self.0
	}
}

type Options = serde_json::Map<String, serde_json::Value>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DocumentOperation {
	/// ADR 0271. A disposable, networkless Fold check. Only the staged
	/// original supplies the policy and files, never the job's arguments.
	VerifyFold {},
	Extract {
		mode: ExtractMode,
	},
	Render {
		page: NonZeroU32,
		options: Options,
	},
	RenderOffice {
		page: NonZeroU32,
		options: Options,
		format: OfficeFormat,
	},
	Documents {
		action: DocumentAction,
		output: OutputName,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentJob {
	pub profile: DocumentProfile,
	pub operation_id: Uuid,
	pub usage_tenant: String,
	pub operation: DocumentOperation,
	pub input: IsolatedInput<DocumentPath>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub chunk: Option<InputChunk>,
	pub seconds: NonZeroU32,
	/// Ceiling on captured stdout and, separately, the sum of returned files.
	pub output_bytes: NonZeroU32,
	/// Maximum original size and capacity of the separate output volume.
	pub disk_bytes: NonZeroU32,
	/// Remove the Runner's record once the result is acknowledged. Only a
	/// one-shot job sets it; a Reference job keeps its record so a retried
	/// acknowledgement or cancellation still finds it.
	#[serde(default, skip_serializing_if = "is_false")]
	pub release_on_ack: bool,
}

fn is_false(value: &bool) -> bool {
	!*value
}

/// Cancel a committed document intent the Runner may never have received.
/// For an absent operation the Runner records a cancelled outcome bound to
/// this exact intent and Runner instance, so a delayed submission of the
/// same intent is answered with that outcome and never starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelDocumentJob {
	pub instance: Uuid,
	pub job: DocumentJob,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentOutput {
	pub path: OutputName,
	pub size: u64,
	pub digest: String,
	pub object_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedReceipt {
	pub profile: IsolatedProfile,
	pub operation_id: Uuid,
	pub status: String,
	pub termination_confirmed: bool,
	pub writer_frozen: bool,
	pub acknowledged: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	/// Opaque SHA-256 proof to echo when acknowledging a document.
	pub result_digest: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub truncated: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub files: Option<Vec<DocumentOutput>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub disk_wait_reason: Option<String>,
	pub error: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentChunk {
	pub data: String,
	pub offset: u64,
	pub size: u64,
	pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentAck {
	pub result_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedAcknowledged {
	pub acknowledged: bool,
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::{from_value, json, to_value};

	#[test]
	fn frozen_result_and_document_ack() {
		let proof = "a".repeat(64);
		let result = json!({"profile":"journal_eval","operation_id":Uuid::nil(),"status":"completed",
            "termination_confirmed":false,"writer_frozen":true,"acknowledged":false,
            "result_digest":proof,"stdout":"MQ==","truncated":false,"files":[],"error":null});
		let decoded = from_value::<IsolatedReceipt>(result.clone()).unwrap();
		assert_eq!(decoded.profile, IsolatedProfile::JournalEval);
		assert_eq!(to_value(decoded).unwrap(), result);
		let ack = json!({"result_digest":proof});
		assert_eq!(
			to_value(from_value::<DocumentAck>(ack.clone()).unwrap()).unwrap(),
			ack
		);
		let ack = json!({"operation_id":Uuid::nil(),"result_digest":proof});
		assert_eq!(
			to_value(from_value::<JournalAck>(ack.clone()).unwrap()).unwrap(),
			ack
		);
		// A Journal receipt always names the query it acknowledges.
		assert!(from_value::<JournalAck>(json!({"result_digest":proof})).is_err());
	}

	#[test]
	fn isolated_request_shapes() {
		let mut body = json!({"profile":"document","operation_id":Uuid::nil(),"usage_tenant":"tenant",
            "seconds":10,"output_bytes":100,"disk_bytes":2048,"operation":{"kind":"extract","mode":"count"},
            "input":{"path":"original","size":1,"digest":"a".repeat(64)},"chunk":{"offset":0,"data":"YQ=="}});
		assert_eq!(
			to_value(from_value::<DocumentJob>(body.clone()).unwrap()).unwrap(),
			body
		);
		for (key, bad) in [
			("seconds", json!(0)),
			("profile", json!("journal_eval")),
			("operation", json!({"kind":"shell"})),
			(
				"operation",
				json!({"kind":"extract","mode":"all","code":"ls"}),
			),
		] {
			let mut invalid = body.clone();
			invalid[key] = bad;
			assert!(from_value::<DocumentJob>(invalid).is_err());
		}
		let mut once = body.clone();
		once["release_on_ack"] = json!(true);
		assert!(
			from_value::<DocumentJob>(once.clone())
				.unwrap()
				.release_on_ack
		);
		assert_eq!(
			to_value(from_value::<DocumentJob>(once.clone()).unwrap()).unwrap(),
			once
		);
		let cancel = json!({"instance":Uuid::nil(),"job":body});
		assert_eq!(
			to_value(from_value::<CancelDocumentJob>(cancel.clone()).unwrap()).unwrap(),
			cancel
		);
		assert!(from_value::<CancelDocumentJob>(json!({"job":body})).is_err());
		body["input"]["path"] = json!("../original");
		assert!(from_value::<DocumentJob>(body).is_err());
		for name in ["", "..", "/tmp/a", "a/b", "a\\b", "a%2fb", "a\0b"] {
			assert!(from_value::<OutputName>(json!(name)).is_err());
		}
		let mut query = json!({"profile":"journal_eval","operation_id":Uuid::nil(),"run_id":Uuid::nil(),
            "instance":Uuid::nil(),"usage_tenant":"tenant","epoch":1,"seconds":2,"code":"journal()",
            "input":{"path":"journal.jsonl","size":0,"digest":"b".repeat(64)}});
		assert_eq!(
			to_value(from_value::<JournalQuery>(query.clone()).unwrap()).unwrap(),
			query
		);
		query["input"]["path"] = json!("original");
		assert!(from_value::<JournalQuery>(query).is_err());
	}
}
