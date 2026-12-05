//! Send one captured exchange to the Aidash execution history endpoint.

use std::time::Duration;

use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use uuid::Uuid;

use crate::ExternalAgentRecord;
pub use crate::capture::CapturedHistory;

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
	#[error("ACP history requires an HTTPS Aidash origin or HTTP loopback origin")]
	InvalidOrigin,
	#[error("ACP history is too large")]
	TooLarge,
	#[error("the ACP exchange has no records")]
	Empty,
	#[error("could not deliver ACP history")]
	Transport(#[source] reqwest::Error),
	#[error("Aidash rejected ACP history with status {0}")]
	Rejected(StatusCode),
}

pub struct Reporter {
	origin: Url,
	client: Client,
}

impl Reporter {
	pub fn new(origin: Url) -> Result<Self, HistoryError> {
		let loopback = matches!(origin.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
		if (origin.scheme() != "https" && !(origin.scheme() == "http" && loopback))
			|| origin.host().is_none()
			|| !origin.username().is_empty()
			|| origin.password().is_some()
			|| origin.path() != "/"
			|| origin.query().is_some()
			|| origin.fragment().is_some()
		{
			return Err(HistoryError::InvalidOrigin);
		}
		let client = Client::builder()
			.redirect(reqwest::redirect::Policy::none())
			.no_proxy()
			.timeout(Duration::from_secs(30))
			.build()
			.map_err(|error| HistoryError::Transport(error.without_url()))?;
		Ok(Self { origin, client })
	}

	/// Complete capture before sending, including when the ACP exchange ended in
	/// an error. Reusing the exchange UUID retries the same immutable report.
	pub async fn save(
		&self,
		bearer: &str,
		run: Uuid,
		exchange: Uuid,
		history: &CapturedHistory,
	) -> Result<(), HistoryError> {
		#[derive(Serialize)]
		struct Report<'a> {
			records: &'a [&'a ExternalAgentRecord],
		}
		let url = self
			.origin
			.join(&format!(
				"/api/executions/{run}/external-agent-history/{exchange}"
			))
			.map_err(|_| HistoryError::InvalidOrigin)?;
		let request = history.report(|records| {
			self.client
				.put(url)
				.bearer_auth(bearer)
				.json(&Report { records })
		})?;
		let response = request
			.send()
			.await
			.map_err(|error| HistoryError::Transport(error.without_url()))?;
		if !response.status().is_success() {
			return Err(HistoryError::Rejected(response.status()));
		}
		Ok(())
	}
}
