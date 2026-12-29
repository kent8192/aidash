//! Why a call that leaves Aidash was refused, failed, or has an unknown outcome: Tenant HTTP
//! and MCP tools, connections, OAuth, Agent Plugins, External Agents, outbound reads and Web
//! requests (#2199, ADR 0258).
//!
//! The code that knows the cause builds the variant. Before anything is sent it raises
//! [`OutsideRefusal::error`]; once something was sent it answers with a receipt, which
//! [`ReceiptRefusal`](super::ReceiptRefusal) reads back. No cause is ever found by reading an
//! error's words, and words that are not Aidash's are only ever quotes with their author.
// A new variant must be given its own text or meaning, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

pub mod external_agent;
pub mod mcp;
pub mod outbound;

use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A call that leaves Aidash and was not answered with the outside service's own result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutsideRefusal {
	/// The arguments could not be read into the call.
	Arguments {
		words: String,
	},
	ArgumentsNotObject,
	UrlInvalid,
	UrlNotAllowed,
	EndpointInvalid,
	TransportUnconfigured,
	/// A header configured for a tool's server cannot be sent.
	HeaderInvalid,
	NativeToolUnknown,
	NativeProviderUnavailable,
	NoLongerReadOnly,
	OutboundPolicy,
	ConnectionRequired {
		resource: Option<String>,
	},
	/// The OAuth Connection a tool is bound to cannot be used.
	OauthConnectionUnusable {
		resource: String,
	},
	SecretRejected,
	SecretUnavailable {
		hint: Option<String>,
	},
	/// The connection store did not answer.
	ConnectionUnavailable {
		resource: Option<String>,
	},
	/// The MCP server asked for input during a call through another Node's connection.
	RemoteConnectionRefused,
	/// A call through another Node's connection failed there; no detail crosses Nodes.
	RemoteConnectionFailed,
	/// The tools of a server could not be listed through another Node.
	ListingFailed {
		cause: String,
	},
	/// The service answered a tool call with an HTTP error status.
	ServiceStatus {
		status: u16,
		body: Option<String>,
		change_may_have_started: bool,
	},
	/// The MCP server answered `tools/call` with a protocol error.
	ProtocolError {
		words: String,
	},
	ResponseTooLarge,
	StdioNotApproved,
	/// The `mcp_stdio` group was called as a tool.
	StdioGroupNotCallable,
	/// The server no longer offers the tool as the Run pinned it.
	CapabilityChanged {
		tool: String,
	},
	/// The Runner refused the MCP message before it reached the server.
	StdioRequestInvalid {
		words: String,
	},
	Mcp(mcp::McpFailure),
	WebMethodInvalid,
	WebUrlInvalid,
	WebRedirectLoop,
	WebTooManyRedirects,
	WebRedirectInvalid,
	WebStorageExceeded,
	WebOutputAreaChanged,
	/// The response arrived but keeping it failed for a cause another layer names in words.
	WebResponseNotKept {
		words: String,
	},
	OutboundUrlRefused,
	OutboundOriginDenied,
	ExternalAgent(external_agent::Admission),
	/// A Script tool's program was refused before it started.
	ScriptNotStarted {
		words: String,
	},
	/// A Script tool's program was sent and nobody knows how it ended.
	ScriptEndUnknown {
		words: String,
		read_only: bool,
	},
}

/// How a call that names its refusal in a receipt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
	/// Nothing ran.
	Refused,
	/// Known not to have succeeded, after something was sent.
	Failed,
	/// Whether the call took effect is unknown.
	Uncertain,
}

impl Ended {
	/// How a call that was sent ends: only one that may be made again is known to have
	/// failed.
	pub fn sent(replay_safe: bool) -> Self {
		if replay_safe {
			Self::Failed
		} else {
			Self::Uncertain
		}
	}

	/// How a call ends that the MCP server answered with a JSON-RPC error of `code`. Parse
	/// error, invalid request, method not found and invalid params say by definition that
	/// the request was not run; any other error may follow what the tool already did (#2199).
	pub fn protocol_error(code: Option<i64>, replay_safe: bool) -> Self {
		match code {
			Some(-32700 | -32602..=-32600) => Self::Failed,
			_ => Self::sent(replay_safe),
		}
	}

	fn status(self) -> &'static str {
		match self {
			Self::Refused => "refused",
			Self::Failed => "failed",
			Self::Uncertain => "uncertain",
		}
	}
}

impl OutsideRefusal {
	/// Whether something the call depends on did not answer before the call was sent. Every
	/// other cause is a refusal when nothing was sent.
	pub(super) fn outage(&self) -> bool {
		match self {
			Self::ConnectionUnavailable { .. } | Self::ListingFailed { .. } => true,
			Self::Arguments { .. }
			| Self::ArgumentsNotObject
			| Self::UrlInvalid
			| Self::UrlNotAllowed
			| Self::EndpointInvalid
			| Self::TransportUnconfigured
			| Self::HeaderInvalid
			| Self::NativeToolUnknown
			| Self::NativeProviderUnavailable
			| Self::NoLongerReadOnly
			| Self::OutboundPolicy
			| Self::ConnectionRequired { .. }
			| Self::OauthConnectionUnusable { .. }
			| Self::SecretRejected
			| Self::SecretUnavailable { .. }
			| Self::RemoteConnectionRefused
			| Self::RemoteConnectionFailed
			| Self::ServiceStatus { .. }
			| Self::ProtocolError { .. }
			| Self::ResponseTooLarge
			| Self::StdioNotApproved
			| Self::StdioGroupNotCallable
			| Self::CapabilityChanged { .. }
			| Self::StdioRequestInvalid { .. }
			| Self::Mcp(_)
			| Self::WebMethodInvalid
			| Self::WebUrlInvalid
			| Self::WebRedirectLoop
			| Self::WebTooManyRedirects
			| Self::WebRedirectInvalid
			| Self::WebStorageExceeded
			| Self::WebOutputAreaChanged
			| Self::WebResponseNotKept { .. }
			| Self::OutboundUrlRefused
			| Self::OutboundOriginDenied
			| Self::ExternalAgent(_)
			| Self::ScriptNotStarted { .. }
			| Self::ScriptEndUnknown { .. } => false,
		}
	}

	/// The error of a call refused before anything was sent.
	pub fn error(self) -> crate::Error {
		crate::Error::ToolRefused(Box::new(super::ReceiptRefusal::Outside(self)))
	}

	/// Name this refusal in `receipt`, beside the fields the receipt already has.
	pub fn mark(self, ended: Ended, mut receipt: Value) -> Value {
		if let Some(fields) = receipt.as_object_mut() {
			fields.insert("status".into(), ended.status().into());
			fields.insert(
				"refusal".into(),
				json!(super::ReceiptRefusal::Outside(self)),
			);
		}
		receipt
	}

	/// A receipt that holds this refusal only.
	pub fn receipt(self, ended: Ended) -> Value {
		self.mark(ended, json!({}))
	}

	/// The outside refusal `error` carries, if it carries one.
	pub fn of(error: &crate::Error) -> Option<&Self> {
		let crate::Error::ToolRefused(refusal) = error else {
			return None;
		};
		Self::named(refusal)
	}

	/// The outside refusal a typed refusal is, if it is one.
	pub fn named(refusal: &super::ReceiptRefusal) -> Option<&Self> {
		if let super::ReceiptRefusal::Outside(outside) = refusal {
			Some(outside)
		} else {
			None
		}
	}
}

impl Explain for OutsideRefusal {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		let quoting = |explanation: Explanation, author: QuoteAuthor, words: &str| {
			explanation.quoting(Quote::new(author, words))
		};
		let about = |explanation: Explanation, words: &Option<String>| match words {
			Some(words) => quoting(explanation, QuoteAuthor::Node, words),
			None => explanation,
		};
		match self {
			Self::Arguments { words } => quoting(
				Explanation::new(
					agent_code!("tool_arguments_refused"),
					statement!(
						"The arguments were refused before anything was sent; the reason is quoted here."
					),
					FailsAgain,
				),
				QuoteAuthor::InputDecoder,
				words,
			),
			Self::ArgumentsNotObject => Explanation::new(
				agent_code!("tool_arguments_not_object"),
				statement!("The tool's arguments have to be a JSON object."),
				FailsAgain,
			),
			Self::UrlInvalid => Explanation::new(
				agent_code!("tool_url_invalid"),
				statement!("The URL is not a valid URL with a host."),
				FailsAgain,
			),
			Self::UrlNotAllowed => Explanation::new(
				agent_code!("tool_url_not_allowed"),
				statement!(
					"The URL is outside the public HTTPS hosts this tool is configured for."
				),
				FailsAgain,
			),
			Self::EndpointInvalid => Explanation::new(
				agent_code!("tool_endpoint_invalid"),
				statement!("The tool's configured endpoint is not a valid URL."),
				FailsAgain,
			),
			Self::TransportUnconfigured => Explanation::new(
				agent_code!("tool_transport_unconfigured"),
				statement!("The tool's configuration has no external transport."),
				FailsAgain,
			),
			Self::HeaderInvalid => Explanation::new(
				agent_code!("tool_header_invalid"),
				statement!(
					"A header configured for the tool's server is not a valid HTTP header. Nothing was sent."
				),
				FailsAgain,
			),
			Self::NativeToolUnknown => Explanation::new(
				agent_code!("native_tool_unknown"),
				statement!(
					"The tool's configuration names a native operation that Aidash does not have."
				),
				FailsAgain,
			),
			Self::NativeProviderUnavailable => Explanation::new(
				agent_code!("native_provider_unavailable"),
				statement!("This Node does not offer the provider this tool uses."),
				FailsAgain,
			),
			Self::NoLongerReadOnly => Explanation::new(
				agent_code!("tool_no_longer_read_only"),
				statement!(
					"The preinstalled MCP tool no longer declares a read-only operation, so it was not called."
				),
				FailsAgain,
			),
			Self::OutboundPolicy => Explanation::new(
				agent_code!("outbound_policy"),
				statement!("The deployment's outbound policy refused this destination."),
				FailsAgain,
			),
			Self::ConnectionRequired { resource } => about(
				Explanation::new(
					agent_code!("connection_required"),
					statement!(
						"The call needs a connection that is not in place. A person can make it."
					),
					MaySucceed,
				),
				resource,
			),
			Self::OauthConnectionUnusable { resource } => quoting(
				Explanation::new(
					agent_code!("oauth_connection_unusable"),
					statement!(
						"The OAuth Connection this tool uses cannot be used, and nothing was sent. A person can reconnect it."
					),
					MaySucceed,
				),
				QuoteAuthor::Node,
				resource,
			),
			Self::SecretRejected => Explanation::new(
				agent_code!("secret_rejected"),
				statement!("The server refused the configured secret. Nothing was executed."),
				FailsAgain,
			),
			Self::SecretUnavailable { hint } => about(
				Explanation::new(
					agent_code!("secret_unavailable"),
					statement!(
						"The secret this call needs is missing, deleted or not permitted to reach the tool's host. Nothing was sent."
					),
					MaySucceed,
				),
				hint,
			),
			Self::ConnectionUnavailable { resource } => about(
				Explanation::new(
					agent_code!("connection_unavailable"),
					statement!(
						"The connection for this call could not be read, so nothing was sent."
					),
					MaySucceed,
				),
				resource,
			),
			Self::RemoteConnectionRefused => Explanation::new(
				agent_code!("connection_remote_refused"),
				statement!(
					"The MCP server asked for input during the call, which a call through another Node's connection cannot answer. The call did not complete."
				),
				Unknown,
			),
			Self::RemoteConnectionFailed => Explanation::new(
				agent_code!("connection_remote_failed"),
				statement!(
					"The call through another Node's connection failed there. No detail crosses Nodes."
				),
				Unknown,
			),
			Self::ListingFailed { cause } => quoting(
				Explanation::new(
					agent_code!("tool_listing_failed"),
					statement!("The server's tools could not be listed."),
					MaySucceed,
				),
				QuoteAuthor::Node,
				cause,
			),
			Self::ServiceStatus {
				status,
				body,
				change_may_have_started,
			} => {
				let status = u32::from(*status);
				let message = if *change_may_have_started {
					statement!(
						"The tool's service answered with HTTP status {status}. The change may have started.",
						status = status
					)
				} else {
					statement!(
						"The tool's service answered with HTTP status {status}.",
						status = status
					)
				};
				let explanation =
					Explanation::new(agent_code!("tool_http_status"), message, Unknown);
				match body {
					Some(body) => quoting(explanation, QuoteAuthor::Service, body),
					None => explanation,
				}
			}
			Self::ProtocolError { words } => quoting(
				Explanation::new(
					agent_code!("tool_protocol_error"),
					statement!("The MCP server answered with an error, which is quoted here."),
					Unknown,
				),
				QuoteAuthor::Service,
				words,
			),
			Self::ResponseTooLarge => Explanation::new(
				agent_code!("tool_response_too_large"),
				statement!("The response was larger than 256 KB, so it was not read."),
				Unknown,
			),
			Self::StdioNotApproved => Explanation::new(
				agent_code!("mcp_stdio_not_approved"),
				statement!(
					"The Tenant does not approve the mcp_stdio group, so the call was not sent."
				),
				MaySucceed,
			),
			Self::StdioGroupNotCallable => Explanation::new(
				agent_code!("mcp_stdio_group_not_callable"),
				statement!(
					"mcp_stdio only carries the Tenant's approval and has no call of its own. Each stdio server's tools are called by their own names."
				),
				FailsAgain,
			),
			Self::CapabilityChanged { tool } => quoting(
				Explanation::new(
					agent_code!("mcp_capability_changed"),
					statement!(
						"The MCP server no longer offers this tool as the Run pinned it, so it was not called."
					),
					FailsAgain,
				),
				QuoteAuthor::Node,
				tool,
			),
			Self::StdioRequestInvalid { words } => quoting(
				Explanation::new(
					agent_code!("mcp_request_invalid"),
					statement!(
						"The request was not a valid MCP request and was not sent; the reason is quoted here."
					),
					FailsAgain,
				),
				QuoteAuthor::Node,
				words,
			),
			Self::Mcp(failure) => failure.explain(),
			Self::WebMethodInvalid => Explanation::new(
				agent_code!("web_request_invalid_method"),
				statement!("The method is not an HTTP method. Nothing was sent."),
				FailsAgain,
			),
			Self::WebUrlInvalid => Explanation::new(
				agent_code!("web_request_invalid_url"),
				statement!("The URL could not be read. Nothing was sent."),
				FailsAgain,
			),
			Self::WebRedirectLoop => Explanation::new(
				agent_code!("web_request_redirect_loop"),
				statement!(
					"The server's redirects led back to an address already requested. Requests were sent before that."
				),
				Unknown,
			),
			Self::WebTooManyRedirects => Explanation::new(
				agent_code!("web_request_too_many_redirects"),
				statement!(
					"The server redirected more times than a Web request follows. Requests were sent before that."
				),
				Unknown,
			),
			Self::WebRedirectInvalid => Explanation::new(
				agent_code!("web_request_invalid_redirect"),
				statement!(
					"The server answered with a redirect whose address could not be read. The request was sent."
				),
				Unknown,
			),
			Self::WebStorageExceeded => Explanation::new(
				agent_code!("web_request_storage_exceeded"),
				statement!(
					"The response exceeds the Tenant's remaining storage, so it was not kept. The request was sent."
				),
				Unknown,
			),
			Self::WebOutputAreaChanged => Explanation::new(
				agent_code!("web_request_output_area_changed"),
				statement!(
					"The Run's output area changed during the request, so the response was not kept. The request was sent."
				),
				Unknown,
			),
			Self::WebResponseNotKept { words } => quoting(
				Explanation::new(
					agent_code!("web_request_response_not_kept"),
					statement!(
						"The response was not kept; the reason is quoted here. The request was sent."
					),
					Unknown,
				),
				QuoteAuthor::Node,
				words,
			),
			Self::OutboundUrlRefused => Explanation::new(
				agent_code!("outbound_url_refused"),
				statement!(
					"Outbound access takes an HTTPS URL without credentials on port 443. Nothing was sent."
				),
				FailsAgain,
			),
			Self::OutboundOriginDenied => Explanation::new(
				agent_code!("outbound_origin_denied"),
				statement!(
					"The URL's origin is not one that outbound access is configured for. Nothing was sent."
				),
				FailsAgain,
			),
			Self::ExternalAgent(refusal) => refusal.explain(),
			Self::ScriptNotStarted { words } => quoting(
				Explanation::new(
					agent_code!("script_not_started"),
					statement!("The script did not start; the reason is quoted here."),
					Unknown,
				),
				QuoteAuthor::Node,
				words,
			),
			// Another call gets another key, so only a script that changes nothing is safe
			// to call again (ADR 0106).
			Self::ScriptEndUnknown { words, read_only } => quoting(
				if *read_only {
					Explanation::new(
						agent_code!("script_end_unknown"),
						statement!(
							"How the script ended is not known. It only reads, so it can be called again."
						),
						MaySucceed,
					)
				} else {
					Explanation::new(
						agent_code!("script_end_unknown"),
						statement!(
							"How the script ended is not known, and it may have changed something."
						),
						Unknown,
					)
				},
				QuoteAuthor::Node,
				words,
			),
		}
	}
}

#[cfg(test)]
mod tests;
