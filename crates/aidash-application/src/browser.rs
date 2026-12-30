//! The Agent Browser's sessions (ADR 0163, 0164). Each Run has at most one browser in its
//! Scratch Space's Execution Pod, started at the Run's first browser tool call with the Run's
//! browser credential and, for a Run acting for a person, that person's Saved Site Sign-in.
//! Calls are forwarded to it; a Browser Handover hands its screen to the person. The browser
//! ends with the Run, and its storage state is saved back for the person at the Run's end and
//! after a handover.
//!
//! A Run's session lives in this process only. If the Run resumes in another process, the next
//! call starts the browser again: the Runner answers a repeated start with the browser it has
//! and loads nothing. Nothing here logs or journals a storage state.
use crate::{
	Error, Result,
	ports::capabilities::{
		execution_pod::{
			BrowserCallRequest, BrowserCallResult, BrowserStartRequest, BrowserStarted,
			ExecutionPodError, ExecutionPodErrorCode,
		},
		pod_operations::PodContext,
	},
	site_signins::SiteSignins,
};
use aidash_domain::capabilities::faults::{PodEnd, PodFault, RuntimeGap};
use aidash_domain::{
	browser::{self, HANDOVER_REQUEST_KIND, HANDOVER_SECONDS, HANDOVER_TOOL, HandoverPrompt},
	entities::HumanRequest,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
};
use uuid::Uuid;

mod specification;
pub use specification::{PINNED_VERSION, specifications};

/// Runner codes that prove a call never reached a browser, so the call may be sent again.
const UNSENT_CODES: &[&str] = &["browser_not_started", "browser_unavailable"];
/// The text of one call's result a model gets; a page snapshot can be far larger.
const MAX_RESULT_CHARS: usize = 60_000;

/// The person a Run acts for, whose Saved Site Sign-in the browser uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActingPerson {
	pub tenant: String,
	pub person: String,
}

/// What a Run's browser needs from the Deployment, read under the Run's own authority.
#[async_trait]
pub trait BrowserHost: Send + Sync {
	/// The Execution Pod of the Run's Scratch Space with the Run's credentials. `None` when
	/// this Deployment runs none.
	async fn pod(&self, outside: &mut crate::OutsideTx) -> Result<Option<PodContext>>;
	/// The gates a bound sandbox tool passes at dispatch: capabilities admission, a writable
	/// Subnode, `tool.invoke` for the Run's principals on this browser operation, and the
	/// Sandboxed tool usage gate. A refusal is [`Error::Refused`] or [`Error::ForbiddenBecause`].
	async fn admit_call(&self, outside: &mut crate::OutsideTx, tool: &str) -> Result<()>;
	/// Refresh the Run and tool authority without admitting usage a second time.
	async fn recheck_call(&self, outside: &mut crate::OutsideTx, tool: &str) -> Result<()>;
	/// The person this Run acts for on this Node: the person at the root of its chain, for a
	/// Run with local authority. `None` for a Run delegated through Federation or without a
	/// person; such a Run never loads or saves a Saved Site Sign-in (ADR 0164).
	async fn acting_person(&self, outside: &mut crate::OutsideTx) -> Result<Option<ActingPerson>>;
	/// The Saved Site Sign-in store; `None` when this Deployment keeps none.
	fn site_signins(&self) -> Option<Arc<dyn SiteSignins>>;
	/// Ask the Run's person; the same key answers with the same request.
	async fn human_request(&self, kind: &str, prompt: &str, key: &str) -> Result<HumanRequest>;
}

/// The live browsers of every Run in this process, shared by every clone of the Store that
/// holds them.
#[derive(Default)]
pub struct BrowserSessions {
	runs: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<RunBrowser>>>>,
}

struct RunBrowser {
	host: Arc<dyn BrowserHost>,
	browser: Option<Browser>,
	/// Set by [`BrowserSessions::close`] once it has finished with this state; a caller that
	/// waited for the lock takes a fresh state instead.
	closed: bool,
}

struct Browser {
	pod: PodContext,
	person: Option<ActingPerson>,
	signins: Option<Arc<dyn SiteSignins>>,
	/// What the store holds for the person as far as this browser knows: what it loaded, then
	/// what it last saved, so a cookie a site removes since is removed from the store too.
	loaded: Option<Value>,
	started: BrowserStarted,
	/// A handover was started since the state was last saved; the person may have signed in.
	handed_over: bool,
}

impl BrowserSessions {
	/// Runs one browser tool call of `run`: a forwarded Playwright tool, or the handover.
	pub async fn invoke(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
		host: Arc<dyn BrowserHost>,
		tool: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		if !browser::is_browser_tool(tool) {
			return Err(PodFault::NotABrowserTool { name: tool.into() }.into());
		}
		let input = match input {
			Value::Null => json!({}),
			input if input.is_object() => input,
			_ => return Err(PodFault::BrowserArgumentsNotObject.into()),
		};
		if tool == HANDOVER_TOOL {
			browser::validate_reason(input["reason"].as_str().unwrap_or_default())?;
		}
		host.admit_call(outside, tool).await?;
		let mut state = self.lock(run, &host).await;
		state.host = host;
		// Waiting for a prior call or a close can outlive admission.
		if state
			.browser
			.as_ref()
			.is_none_or(|browser| browser.handed_over)
		{
			state.host.recheck_call(outside, tool).await?;
		}
		ensure_started(outside, &mut state, run, tool).await?;
		save_after_handover(outside, &mut state, run).await;
		state.host.recheck_call(outside, tool).await?;
		if tool == HANDOVER_TOOL {
			return handover(&mut state, run, &input, key).await;
		}
		let browser = state.browser.as_mut().expect("started above");
		let reply = browser
			.pod
			.runtime
			.browser_call(
				outside,
				&BrowserCallRequest {
					run_id: run.to_string(),
					tool: tool.to_owned(),
					arguments: input,
				},
			)
			.await;
		// Withhold the reply after withdrawal. A dispatched action cannot
		// become a pre-send refusal merely because its result is no longer readable.
		if state.host.recheck_call(outside, tool).await.is_err() {
			return Err(Error::upstream(
				crate::upstream::Service::Browser,
				"call tool",
				"browser authority unconfirmed after send",
			));
		}
		match reply {
			Ok(result) => Ok(call_result(result)),
			Err(ExecutionPodError::Remote { code, message, .. }) if unsent(&code) => {
				// The Pod lost the browser, so the call never ran; the next one starts it again.
				state.browser = None;
				Err(Error::ToolNotDelivered {
					message: format!("{code}: {message}"),
					retry_after: None,
				})
			}
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::InvalidRequest,
				message,
				..
			}) => Err(PodFault::BrowserRequestInvalid { words: message }.into()),
			Err(ExecutionPodError::Remote { code, message, .. }) if outcome_unknown(&code) => {
				// The Runner sent the call but lost its answer: reconciled, never resent.
				tracing::warn!(%run, tool, %code, "browser call outcome unknown");
				Err(Error::upstream(
					crate::upstream::Service::Browser,
					"call tool",
					format!("BROWSER_OUTCOME_UNKNOWN: {message}"),
				))
			}
			Err(ExecutionPodError::Remote { code, message, .. }) => {
				// The browser ran the call, so this is a `failed` receipt, not an error.
				Ok(PodEnd::BrowserError {
					code: code.to_string(),
					words: message,
				}
				.receipt(key))
			}
			Err(error) => {
				// The request may have reached the browser, so it is reconciled, never resent.
				tracing::warn!(%run, tool, %error, "browser call outcome unknown");
				Err(Error::upstream(
					crate::upstream::Service::Browser,
					"call tool",
					"the browser's answer was lost after send",
				))
			}
		}
	}

	fn run(&self, run: Uuid, host: &Arc<dyn BrowserHost>) -> Arc<tokio::sync::Mutex<RunBrowser>> {
		self.runs
			.lock()
			.expect("browser sessions lock")
			.entry(run)
			.or_insert_with(|| {
				Arc::new(tokio::sync::Mutex::new(RunBrowser {
					host: host.clone(),
					browser: None,
					closed: false,
				}))
			})
			.clone()
	}

	/// The Run's state, locked. A state that a close finished with while this caller waited
	/// is left for a fresh one.
	async fn lock(
		&self,
		run: Uuid,
		host: &Arc<dyn BrowserHost>,
	) -> tokio::sync::OwnedMutexGuard<RunBrowser> {
		loop {
			let state = self.run(run, host).lock_owned().await;
			if !state.closed {
				return state;
			}
		}
	}

	/// Stops the Run's browser and saves its storage state for the person it acted for. A stop
	/// the Runner did not confirm leaves the session in place, so a later close tries again.
	pub async fn close(&self, outside: &mut crate::OutsideTx, run: Uuid) {
		let Some(entry) = self
			.runs
			.lock()
			.expect("browser sessions lock")
			.get(&run)
			.cloned()
		else {
			return;
		};
		// The Run stays in the map until this close has finished with the Pod, so a concurrent
		// call waits for it instead of starting a browser this close then misses.
		let mut state = entry.clone().lock_owned().await;
		if state.closed {
			return;
		}
		if let Some(browser) = state.browser.as_mut() {
			match browser
				.pod
				.runtime
				.browser_stop(outside, &run.to_string())
				.await
			{
				Ok(stopped) => {
					if let Some(current) = stopped.storage_state {
						save(outside, browser, run, current).await;
					}
				}
				// Nothing to stop: the Pod lost it, or never had it.
				Err(ExecutionPodError::Remote { code, .. }) if unsent(&code) => {}
				Err(error) => {
					tracing::warn!(%run, %error, "the Runner did not confirm the browser's stop");
					return;
				}
			}
		}
		state.closed = true;
		let mut runs = self.runs.lock().expect("browser sessions lock");
		if runs
			.get(&run)
			.is_some_and(|current| Arc::ptr_eq(current, &entry))
		{
			runs.remove(&run);
		}
	}
}

fn unsent(code: &ExecutionPodErrorCode) -> bool {
	UNSENT_CODES.contains(&code.to_string().as_str())
}

/// Runner codes saying the call may have run in the browser but its answer was lost.
fn outcome_unknown(code: &ExecutionPodErrorCode) -> bool {
	matches!(code, ExecutionPodErrorCode::BrowserCallFailed)
}

fn not_delivered(cause: impl std::fmt::Display) -> Error {
	Error::ToolNotDelivered {
		message: format!("the Agent Browser is unavailable: {cause}"),
		retry_after: None,
	}
}

/// Starts the Run's browser if this process has none: finds the Pod, loads the person's Saved
/// Site Sign-in when the Run acts for one, and asks the Runner to start.
async fn ensure_started(
	outside: &mut crate::OutsideTx,
	state: &mut RunBrowser,
	run: Uuid,
	tool: &str,
) -> Result<()> {
	if state.browser.is_some() {
		return Ok(());
	}
	let pod = state
		.host
		.pod(outside)
		.await?
		.ok_or(PodFault::RuntimeUnavailable {
			gap: RuntimeGap::NoExecutionPods,
		})?;
	if pod.browser_credential.is_empty() {
		return Err(PodFault::BrowserUnavailable.into());
	}
	let person = state.host.acting_person(outside).await?;
	let signins = state.host.site_signins();
	let loaded = match (&person, &signins) {
		(Some(person), Some(signins)) => signins
			.load(outside, &person.tenant, &person.person)
			.await
			.unwrap_or_else(|error| {
				// The browser still starts, signed out.
				tracing::warn!(%run, %error, "Saved Site Sign-in not loaded");
				None
			}),
		_ => None,
	};
	pod.ensure(outside).await.map_err(|error| match error {
		ExecutionPodError::Transport(Error::Port(source))
			if source.is::<crate::recovery::DependencyWait>() =>
		{
			Error::Port(source)
		}
		other => not_delivered(other),
	})?;
	state.host.recheck_call(outside, tool).await?;
	let started = pod
		.runtime
		.browser_start(
			outside,
			&BrowserStartRequest {
				// The Runner keys commands by canonical UUID and answers a reused id with its old
				// (possibly ended) command, so every start needs a fresh one.
				operation_id: Uuid::now_v7().to_string(),
				scratch_space_id: pod.scratch_space_id().to_owned(),
				run_id: run.to_string(),
				proxy_credential: pod.browser_credential.clone(),
				storage_state: loaded.clone(),
			},
		)
		.await
		.map_err(not_delivered)?;
	state.browser = Some(Browser {
		pod,
		person,
		signins,
		loaded,
		started,
		handed_over: false,
	});
	Ok(())
}

/// A person may have signed in during a handover that has ended: keep what the browser holds.
async fn save_after_handover(outside: &mut crate::OutsideTx, state: &mut RunBrowser, run: Uuid) {
	let Some(browser) = state.browser.as_mut().filter(|browser| browser.handed_over) else {
		return;
	};
	browser.handed_over = false;
	match browser
		.pod
		.runtime
		.browser_state(outside, &run.to_string())
		.await
	{
		Ok(current) => save(outside, browser, run, current.storage_state).await,
		Err(error) => {
			tracing::warn!(%run, %error, "the browser's state was not read after a handover");
			// The next call or the Run's end tries again.
			browser.handed_over = true;
		}
	}
}

/// Saves `current` for the person the Run acts for, if any. A failure is logged without the
/// state; the Run's end saves again.
async fn save(outside: &mut crate::OutsideTx, browser: &mut Browser, run: Uuid, current: Value) {
	let (Some(person), Some(signins)) = (&browser.person, &browser.signins) else {
		return;
	};
	match signins
		.save(
			outside,
			&person.tenant,
			&person.person,
			browser.loaded.as_ref(),
			&current,
		)
		.await
	{
		// What the store holds now, so a later save removes only what the site removes later.
		Ok(()) => browser.loaded = Some(current),
		Err(error) => tracing::warn!(%run, %error, "Saved Site Sign-in not saved"),
	}
}

/// `browser_handover`: asks the Run's person to operate the browser. The request carries the
/// reason and the Pod's routing token for this Run's screen; the harness waits for the answer
/// (Continuation::Human) with a fixed deadline of [`HANDOVER_SECONDS`].
async fn handover(state: &mut RunBrowser, run: Uuid, input: &Value, key: &str) -> Result<Value> {
	let reason = input["reason"]
		.as_str()
		.unwrap_or_default()
		.trim()
		.to_owned();
	let browser = state.browser.as_mut().expect("started by the caller");
	let prompt = HandoverPrompt {
		reason,
		run_id: run.to_string(),
		scratch_space_id: browser.pod.scratch_space_id().to_owned(),
		screen_token: browser.started.handover_token.clone(),
	};
	let request = state
		.host
		.human_request(HANDOVER_REQUEST_KIND, &serde_json::to_string(&prompt)?, key)
		.await?;
	state
		.browser
		.as_mut()
		.expect("started by the caller")
		.handed_over = true;
	let answer_by = request.created_at + chrono::Duration::seconds(HANDOVER_SECONDS);
	Ok(serde_json::to_value(browser::HandoverReceipt::new(
		request.id, answer_by,
	))?)
}

/// What a model sees of a forwarded call: the text of the page, and a note where an image was.
fn call_result(result: BrowserCallResult) -> Value {
	let mut budget = MAX_RESULT_CHARS;
	let content: Vec<Value> = result
		.content
		.into_iter()
		.map(|item| match item.get("type").and_then(Value::as_str) {
			Some("image") => {
				let media = item
					.get("mimeType")
					.and_then(Value::as_str)
					.unwrap_or("image");
				json!({"type": "text", "text": format!(
					"[{media} not shown to the model; read the page with browser_snapshot]"
				)})
			}
			Some("text") => {
				let text = item.get("text").and_then(Value::as_str).unwrap_or_default();
				let kept: String = text.chars().take(budget).collect();
				let truncated = kept.chars().count() < text.chars().count();
				budget = budget.saturating_sub(kept.chars().count());
				json!({"type": "text", "text": if truncated {
					format!("{kept}\n[truncated: the page text is longer than {MAX_RESULT_CHARS} characters]")
				} else { kept }})
			}
			_ => json!({"type": "text", "text": "[content of an unsupported type omitted]"}),
		})
		.collect();
	if result.is_error {
		json!({"is_error": true, "content": content})
	} else {
		json!({"content": content})
	}
}

#[cfg(test)]
mod tests;
