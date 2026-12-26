//! Core tool wire formats. A decoded receipt conveys no tool authority.
use crate::{
	capabilities::errors::CapabilityError, drive::refusal::DriveRefusal,
	goal::evidence::PublishFailure,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RefusalReceipt {
	Blocked {
		operation_id: String,
		error: CapabilityError,
	},
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum ReceiptError {
	Text(String),
	Structured {
		code: Option<String>,
		kind: Option<String>,
		message: Option<String>,
		/// The words a typed error was refused with.
		#[serde(default)]
		quotes: Vec<QuotedWords>,
	},
}

#[derive(Deserialize)]
pub struct QuotedWords {
	text: Option<String>,
}

impl From<CapabilityError> for ReceiptError {
	fn from(value: CapabilityError) -> Self {
		Self::Structured {
			code: Some(value.code),
			kind: None,
			message: Some(value.message),
			quotes: Vec::new(),
		}
	}
}

impl ReceiptError {
	pub fn command_message(&self) -> String {
		match self {
			Self::Text(text) => text.clone(),
			Self::Structured { code, message, .. } => format!(
				"{}: {}",
				code.as_deref().unwrap_or("ERROR"),
				message.as_deref().unwrap_or_default()
			),
		}
	}
}

#[derive(Deserialize)]
pub struct PublishCall {
	pub destination: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PublishJobReceipt {
	Pending {
		job_id: Uuid,
		estimated_seconds: u64,
	},
	Failed {
		job_id: Uuid,
		error: String,
		error_code: String,
	},
}

/// Job failures are collected from the durable job by the evidence repository.
/// Only a refusal before job creation belongs in the Run's own history. A tool's receipt
/// names the job beside the refusal; the typed result of that receipt names it by the
/// refusal's code alone.
#[derive(Deserialize)]
pub struct PublishReceipt {
	job_id: Option<Uuid>,
	error: Option<ReceiptError>,
}

impl PublishReceipt {
	pub fn immediate_failure(self) -> Option<PublishFailure> {
		if self.job_id.is_some() {
			return None;
		}
		let (code, message) = match self.error? {
			ReceiptError::Text(text) => (None, Some(text)),
			ReceiptError::Structured {
				code,
				kind,
				message,
				quotes,
			} => {
				let quoted = quotes.into_iter().next().and_then(|quote| quote.text);
				(code.or(kind), quoted.or(message))
			}
		};
		if code
			.as_deref()
			.is_some_and(DriveRefusal::is_publication_job_code)
		{
			return None;
		}
		Some(PublishFailure {
			code: code.unwrap_or_else(|| "drive_publish_failed".into()),
			message: message
				.as_deref()
				.unwrap_or("Drive publication failed")
				.chars()
				.take(300)
				.collect(),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn a_failed_job_receipt_is_not_an_immediate_refusal() {
		let receipt = json!(PublishJobReceipt::Failed {
			job_id: Uuid::nil(),
			error: "stale".into(),
			error_code: "conflict".into(),
		});
		let decoded: PublishReceipt = serde_json::from_value(receipt).unwrap();
		assert!(decoded.immediate_failure().is_none());
	}

	#[test]
	fn a_typed_refusal_keeps_the_words_it_quotes() {
		let receipt = json!({"status": "rejected", "error": {
			"code": "conflict", "message": "general", "quotes": [{"text": "stale"}]
		}});
		let decoded: PublishReceipt = serde_json::from_value(receipt).unwrap();
		assert_eq!(decoded.immediate_failure().unwrap().message, "stale");
	}

	#[test]
	fn a_refusal_before_the_job_is_an_immediate_failure() {
		let receipt = json!({"error": {"code": "conflict", "message": "stale"}});
		let decoded: PublishReceipt = serde_json::from_value(receipt).unwrap();
		let failure = decoded.immediate_failure().unwrap();
		assert_eq!(
			(failure.code.as_str(), failure.message.as_str()),
			("conflict", "stale")
		);
	}
}
