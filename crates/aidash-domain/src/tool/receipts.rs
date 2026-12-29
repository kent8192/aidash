//! How the error of a stored operation is read. A decoded receipt conveys no tool authority.
use crate::capabilities::errors::CapabilityError;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ReceiptError {
	Text(String),
	Structured {
		code: Option<String>,
		message: Option<String>,
	},
}

impl From<CapabilityError> for ReceiptError {
	fn from(value: CapabilityError) -> Self {
		Self::Structured {
			code: Some(value.code),
			message: Some(value.message),
		}
	}
}

impl ReceiptError {
	pub fn command_message(&self) -> String {
		match self {
			Self::Text(text) => text.clone(),
			Self::Structured { code, message } => format!(
				"{}: {}",
				code.as_deref().unwrap_or("ERROR"),
				message.as_deref().unwrap_or_default()
			),
		}
	}
}
