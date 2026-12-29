//! What Aidash says about a Run's Scratch Space and the Pod its commands execute in.

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use crate::{agent_code, statement};
use chrono::{DateTime, SecondsFormat, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "pod", rename_all = "snake_case")]
pub enum PodNotice {
	/// The volume was lost and its files came back from the Run's last verified copy.
	Restored {
		saved_at: DateTime<Utc>,
		/// Whether the Run took steps after that copy, whose files are gone.
		gap: bool,
	},
	/// The volume was lost and no verified copy of it exists.
	StartedEmpty,
	/// A person threw the files away.
	Discarded {
		by: String,
		at: DateTime<Utc>,
	},
	/// What the storage reading of the volume says.
	Storage {
		words: String,
	},
	/// A command in the background ended. Its report follows.
	BackgroundExit {
		operation: Uuid,
	},
	SessionReset,
}

fn seconds(at: &DateTime<Utc>) -> String {
	at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl Notify for PodNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::Restored { saved_at, gap } => AgentNotice::new(
				agent_code!("scratch_restored"),
				if *gap {
					statement!(
						"The volume of this Run's Scratch Space was lost. Its files are those of the last verified copy, made at the time named here. This Run took further steps after that copy, and what they wrote is gone."
					)
				} else {
					statement!(
						"The volume of this Run's Scratch Space was lost. Its files came back from the last verified copy, made at the time named here. This Run took no step after that copy."
					)
				},
			)
			.quoting(named(json!({"saved_at": seconds(saved_at)}))),
			Self::StartedEmpty => AgentNotice::new(
				agent_code!("scratch_started_empty"),
				statement!(
					"The volume of this Run's Scratch Space was lost and no verified copy of it exists, so the Scratch Space is empty. Artifacts this Run published are unaffected."
				),
			),
			Self::Discarded { by, at } => AgentNotice::new(
				agent_code!("scratch_discarded"),
				statement!(
					"The files of this Run's Scratch Space were discarded and no copy exists. Who discarded them and when are named here."
				),
			)
			.quoting(named(
				json!({"discarded_by": by, "discarded_at": seconds(at)}),
			)),
			Self::Storage { words } => AgentNotice::new(
				agent_code!("scratch_storage"),
				statement!("The storage of this Run's Scratch Space has a finding, quoted here."),
			)
			.quoting(Quote::new(QuoteAuthor::Records, words)),
			Self::BackgroundExit { operation } => AgentNotice::new(
				agent_code!("background_exit"),
				statement!(
					"Background operation {operation} ended. Its report follows this notice.",
					operation = *operation
				),
			),
			Self::SessionReset => AgentNotice::new(
				agent_code!("python_session_restarted"),
				statement!(
					"The Python session restarted because the Execution Pod was replaced; earlier variables and imports are gone."
				),
			),
		}
	}
}
