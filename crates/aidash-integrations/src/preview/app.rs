//! Tenant App extensions for the Preview gateway (#1658): cookie-drop fallback,
//! `Sec-Fetch-Site` write guard, reserved `/_aidash/*` endpoints, `static/`
//! asset short-circuit, and App Pod HTTP proxying with Viewer Token injection.
use super::{
	Body, BoxError, MAX_FORWARD_BYTES, Refusal, body, confine, error_response,
	forwarded_request_header, forwarded_response_header, plain,
};
use aidash_application::preview::{
	AppChangeFeed, AppEventStream, AppNotice, AppProxyTarget, AppStaticAsset, AppUpstream,
	Authority, MAX_PAGE_BYTES,
};
use aidash_domain::{
	app_api::AidashDataKind,
	apps::{APP_EVENTS_PATH, APP_RESERVED_PREFIX},
	preview::{app_content_security_policy, landing_path_is_safe, origin},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::{BodyExt, StreamBody};
use hyper::{HeaderMap, Method, Request, Response, StatusCode, body::Frame, header};
use sha2::{Digest as _, Sha256};
use std::time::Duration;

const APP_THEME_PATH: &str = "/_aidash/theme.css";
const APP_BRIDGE_PATH: &str = "/_aidash/bridge.js";
const DATA_CHANGE_EVENT: &str = "data_change";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const STATIC_CACHE_CONTROL: &str = "private, max-age=60";
const EVENTS_RETRY_MS: u32 = 15_000;
const EVENTS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);
/// How often an open page's stream looks for changes.
const EVENTS_POLL_INTERVAL: Duration = Duration::from_secs(5);
const EVENTS_KEEPALIVE_FRAME: &[u8] = b": keepalive\n\n";
const MAX_LAST_EVENT_ID_BYTES: usize = 128;

const COOKIE_DROP_SCRIPT: &str = r#"(() => {
	"use strict";
	const isEmbedded = window.parent && window.parent !== window;
	const button = document.getElementById("aidash-open-new-tab");
	const hint = document.getElementById("aidash-standalone-hint");
	const main = document.querySelector("main");
	const rawPath = (main && main.getAttribute("data-path")) || "/";
	const path = rawPath.startsWith("/") && !rawPath.startsWith("//") && !rawPath.includes("\\") ? rawPath : "/";
	if (!isEmbedded) {
		if (button) button.hidden = true;
		if (hint) hint.hidden = false;
		return;
	}
	let targetOrigin = "*";
	if (document.referrer) {
		try {
			const ref = new URL(document.referrer);
			if ((ref.protocol === "https:" || ref.protocol === "http:") && ref.origin !== "null" && ref.origin !== window.location.origin) {
				targetOrigin = ref.origin;
			}
		} catch {
			targetOrigin = "*";
		}
	}
	function notifyParent(reason) {
		const message = targetOrigin === "*"
			? { type: "aidash:cookie-dropped", reason }
			: { type: "aidash:cookie-dropped", reason, path };
		window.parent.postMessage(message, targetOrigin);
	}
	notifyParent("detected");
	if (button) {
		button.addEventListener("click", () => {
			notifyParent("open_new_tab");
		});
	}
})();"#;

const NIGHT_OPS_THEME_CSS: &str = r#":root,
[data-theme="dark"] {
	color-scheme: dark;
	--color-base-100: #0d0f12;
	--color-base-200: #14171c;
	--color-base-300: #1b1f26;
	--color-base-content: #e7e9ec;
	--color-primary: #b5e655;
	--color-primary-content: #0d0f12;
	--color-secondary: #1b1f26;
	--color-secondary-content: #e7e9ec;
	--color-accent: #b5e655;
	--color-accent-content: #0d0f12;
	--color-neutral: #262b33;
	--color-neutral-content: #8b93a1;
	--color-info: #8b93a1;
	--color-info-content: #0d0f12;
	--color-success: #6fbf8f;
	--color-success-content: #0d0f12;
	--color-warning: #e0a54a;
	--color-warning-content: #0d0f12;
	--color-error: #e5675e;
	--color-error-content: #0d0f12;
	--radius-selector: 0.5rem;
	--radius-field: 0.5rem;
	--radius-box: 0.625rem;
	--border: 1px;
	--aidash-background: #0d0f12;
	--aidash-foreground: #e7e9ec;
	--aidash-surface: #14171c;
	--aidash-raised: #1b1f26;
	--aidash-border: #262b33;
	--aidash-border-strong: #323843;
	--aidash-muted-foreground: #8b93a1;
	--aidash-faint: #636b78;
}

[data-theme="light"] {
	color-scheme: light;
	--color-base-100: #f3f5f7;
	--color-base-200: #ffffff;
	--color-base-300: #eceff3;
	--color-base-content: #12161b;
	--color-primary: #b5e655;
	--color-primary-content: #12161b;
	--color-secondary: #eceff3;
	--color-secondary-content: #12161b;
	--color-accent: #4a7309;
	--color-accent-content: #ffffff;
	--color-neutral: #dfe3e8;
	--color-neutral-content: #556070;
	--color-info: #556070;
	--color-info-content: #ffffff;
	--color-success: #267a4b;
	--color-success-content: #ffffff;
	--color-warning: #9a5f0a;
	--color-warning-content: #ffffff;
	--color-error: #c23a32;
	--color-error-content: #ffffff;
	--radius-selector: 0.5rem;
	--radius-field: 0.5rem;
	--radius-box: 0.625rem;
	--border: 1px;
	--aidash-background: #f3f5f7;
	--aidash-foreground: #12161b;
	--aidash-surface: #ffffff;
	--aidash-raised: #eceff3;
	--aidash-border: #dfe3e8;
	--aidash-border-strong: #cdd3db;
	--aidash-muted-foreground: #556070;
	--aidash-faint: #7a8494;
}
"#;

pub(super) fn is_reserved_path(path: &str) -> bool {
	path == "/_aidash" || path.starts_with(APP_RESERVED_PREFIX)
}

pub(super) fn is_write_method(method: &Method) -> bool {
	matches!(
		*method,
		Method::POST | Method::PUT | Method::PATCH | Method::DELETE
	)
}

/// Requires a single `Sec-Fetch-Site: same-origin` header (case-insensitive trim).
pub(super) fn is_same_origin_fetch(headers: &HeaderMap) -> bool {
	let mut values = headers.get_all("sec-fetch-site").iter();
	matches!(
		(values.next(), values.next()),
		(Some(value), None)
			if value
				.to_str()
				.is_ok_and(|raw| raw.trim().eq_ignore_ascii_case("same-origin"))
	)
}

/// Detects an embedded/cross-site request context when the session cookie was dropped.
pub(super) fn is_iframe_context(headers: &HeaderMap) -> bool {
	headers
		.get("sec-fetch-dest")
		.and_then(|value| value.to_str().ok())
		.is_some_and(|value| value.trim().eq_ignore_ascii_case("iframe"))
		|| headers
			.get("sec-fetch-site")
			.and_then(|value| value.to_str().ok())
			.is_some_and(|value| value.trim().eq_ignore_ascii_case("cross-site"))
}

fn escape_html(value: &str) -> String {
	let mut out = String::with_capacity(value.len());
	for ch in value.chars() {
		match ch {
			'&' => out.push_str("&amp;"),
			'<' => out.push_str("&lt;"),
			'>' => out.push_str("&gt;"),
			'"' => out.push_str("&quot;"),
			'\'' => out.push_str("&#39;"),
			_ => out.push(ch),
		}
	}
	out
}

fn cookie_drop_safe_path(path: &str) -> &str {
	let path_only = path.split(['?', '#']).next().unwrap_or("/");
	if landing_path_is_safe(path_only) {
		path_only
	} else {
		"/"
	}
}

fn fallback_csp() -> String {
	let hash = BASE64.encode(Sha256::digest(COOKIE_DROP_SCRIPT.as_bytes()));
	format!(
		"default-src 'none'; style-src 'unsafe-inline'; script-src 'sha256-{hash}'; base-uri 'none'; form-action 'none'; object-src 'none'"
	)
}

/// Clean Night Ops HTML fallback returned with `403` when the browser drops the
/// partitioned session cookie inside an embedded frame (#1658 d30).
///
/// Never links to a bare unticketed preview origin URL; instead notifies the
/// embedding dashboard via `aidash:cookie-dropped` so it can issue a fresh
/// ticket, and shows standalone recovery guidance when opened directly.
pub(super) fn cookie_drop_fallback(_host: &str, path: &str) -> Response<Body> {
	let safe_path = escape_html(cookie_drop_safe_path(path));
	let csp = fallback_csp();
	let html = format!(
		r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Embedded session unavailable</title>
<style>
:root {{
	color-scheme: dark;
	--bg: #0d0f12;
	--surface: #14171c;
	--border: #262b33;
	--fg: #e7e9ec;
	--muted: #8b93a1;
	--primary: #b5e655;
	--primary-fg: #0d0f12;
}}
@media (prefers-color-scheme: light) {{
	:root {{
		color-scheme: light;
		--bg: #f3f5f7;
		--surface: #ffffff;
		--border: #dfe3e8;
		--fg: #12161b;
		--muted: #556070;
		--primary: #b5e655;
		--primary-fg: #12161b;
	}}
}}
* {{ box-sizing: border-box; }}
body {{
	margin: 0;
	min-height: 100vh;
	display: grid;
	place-items: center;
	padding: 24px;
	background: var(--bg);
	color: var(--fg);
	font-family: "IBM Plex Sans", ui-sans-serif, system-ui, sans-serif;
}}
main {{
	max-width: 440px;
	width: 100%;
	padding: 24px;
	border: 1px solid var(--border);
	border-radius: 10px;
	background: var(--surface);
}}
h1 {{
	margin: 0 0 8px;
	font-size: 16px;
	font-weight: 600;
}}
p {{
	margin: 0 0 20px;
	font-size: 14px;
	line-height: 1.5;
	color: var(--muted);
}}
.hint {{
	margin: 12px 0 0;
	font-size: 13px;
}}
button {{
	display: inline-block;
	padding: 8px 14px;
	border: 0;
	border-radius: 8px;
	background: var(--primary);
	color: var(--primary-fg);
	font: inherit;
	font-size: 14px;
	font-weight: 500;
	cursor: pointer;
}}
button[hidden], p[hidden] {{
	display: none;
}}
</style>
</head>
<body>
<main data-path="{safe_path}">
<h1>Browser blocked the embedded session cookie</h1>
<p>This browser did not send the embedded app cookie inside the frame. Open the app from the dashboard to continue with a fresh ticketed session.</p>
<button id="aidash-open-new-tab" type="button">Open in new tab</button>
<p id="aidash-standalone-hint" class="hint" hidden>Opened outside the dashboard. Return to Aidash and reopen this app to issue a fresh ticket.</p>
<noscript><p class="hint">Return to the Aidash dashboard to reopen this app with a fresh ticket. Direct unticketed links cannot start a session.</p></noscript>
</main>
<script>{COOKIE_DROP_SCRIPT}</script>
</body>
</html>
"#
	);
	confine(
		Response::builder()
			.status(StatusCode::FORBIDDEN)
			.header(header::CONTENT_TYPE, "text/html; charset=utf-8")
			.header(header::CACHE_CONTROL, "no-store")
			.header("content-security-policy", csp)
			.header("referrer-policy", "no-referrer")
			.header("x-content-type-options", "nosniff")
			.body(body(Bytes::from(html)))
			.unwrap(),
	)
}

fn named_sse_events() -> Vec<&'static str> {
	let mut names = Vec::with_capacity(1 + AidashDataKind::ALL.len());
	names.push(DATA_CHANGE_EVENT);
	names.extend(AidashDataKind::ALL.iter().map(|kind| kind.as_str()));
	names
}

fn bridge_script(frame_ancestor: &str) -> Option<String> {
	let ancestor = origin(frame_ancestor).ok()?;
	let ancestor_js = serde_json::to_string(&ancestor).ok()?;
	let named_events_js = serde_json::to_string(&named_sse_events()).ok()?;
	Some(format!(
		r#"(() => {{
	"use strict";
	const ALLOWED_ORIGIN = {ancestor_js};
	const EVENTS_URL = "{APP_EVENTS_PATH}";
	const NAMED_EVENTS = {named_events_js};
	const HIDDEN_CLOSE_MS = 5 * 60 * 1000;
	const state = {{ theme: null, locale: null, node: null, placementId: null }};
	let eventSource = null;
	let hiddenTimer = null;

	function closeEvents() {{
		if (hiddenTimer !== null) {{
			window.clearTimeout(hiddenTimer);
			hiddenTimer = null;
		}}
		if (eventSource !== null) {{
			eventSource.close();
			eventSource = null;
		}}
	}}

	function connectEvents() {{
		if (eventSource !== null || typeof EventSource !== "function") return;
		const source = new EventSource(EVENTS_URL);
		eventSource = source;
		const relay = (event) => {{
			const detail = {{
				event: event.type,
				data: event.data,
				lastEventId: event.lastEventId || ""
			}};
			window.dispatchEvent(new CustomEvent("aidash:event", {{ detail }}));
			if (event.type !== "ready" && event.type !== "message") {{
				const target = document.body || document.documentElement;
				if (!target) return;
				const eventName = "aidash:" + event.type;
				if (window.htmx && typeof window.htmx.trigger === "function") {{
					window.htmx.trigger(target, eventName, detail);
				}} else {{
					target.dispatchEvent(new CustomEvent(eventName, {{ bubbles: true, detail }}));
				}}
			}}
		}};
		source.addEventListener("ready", relay);
		source.addEventListener("message", relay);
		for (const eventName of NAMED_EVENTS) {{
			source.addEventListener(eventName, relay);
		}}
	}}

	window.addEventListener("message", (event) => {{
		if (event.origin !== ALLOWED_ORIGIN || event.source !== window.parent) return;
		const data = event.data;
		if (!data || typeof data !== "object" || data.type !== "aidash:context") return;
		if (data.theme === "dark" || data.theme === "light") {{
			state.theme = data.theme;
			document.documentElement.setAttribute("data-theme", data.theme);
		}}
		if (typeof data.locale === "string") {{
			state.locale = data.locale;
			document.documentElement.setAttribute("lang", data.locale);
		}}
		if (typeof data.node === "string") {{
			state.node = data.node;
		}}
		if (typeof data.placementId === "string") {{
			state.placementId = data.placementId;
		}}
		window.dispatchEvent(new CustomEvent("aidash:context", {{
			detail: {{
				theme: state.theme,
				locale: state.locale,
				node: state.node,
				placementId: state.placementId
			}}
		}}));
	}});

	function navigate(path) {{
		if (typeof path !== "string" || !path.startsWith("/") || path.startsWith("//")) return;
		window.parent.postMessage({{ type: "aidash:navigate", path }}, ALLOWED_ORIGIN);
	}}

	function open(target, id, params) {{
		if (typeof target !== "string" || typeof id !== "string" || !id) return;
		const message = {{ type: "aidash:open", target, id }};
		if (params && typeof params === "object") message.params = {{ ...params }};
		window.parent.postMessage(message, ALLOWED_ORIGIN);
	}}

	window.addEventListener("popstate", () => {{
		navigate(window.location.pathname + window.location.search + window.location.hash);
	}});

	document.addEventListener("visibilitychange", () => {{
		if (document.hidden === true) {{
			if (hiddenTimer === null) {{
				hiddenTimer = window.setTimeout(closeEvents, HIDDEN_CLOSE_MS);
			}}
		}} else {{
			if (hiddenTimer !== null) {{
				window.clearTimeout(hiddenTimer);
				hiddenTimer = null;
			}}
			connectEvents();
		}}
	}});

	window.addEventListener("pagehide", closeEvents);

	window.aidashBridge = Object.freeze({{
		getContext: () => ({{
			theme: state.theme,
			locale: state.locale,
			node: state.node,
			placementId: state.placementId
		}}),
		navigate,
		open,
		connectEvents,
		closeEvents
	}});

	if (document.hidden !== true) {{
		connectEvents();
	}}
}})();
"#
	))
}

pub(super) fn sanitize_last_event_id(raw: &str) -> Option<String> {
	let trimmed = raw.trim();
	if trimmed.is_empty()
		|| trimmed.len() > MAX_LAST_EVENT_ID_BYTES
		|| trimmed.chars().any(char::is_control)
	{
		return None;
	}
	Some(trimmed.to_owned())
}

fn app_csp_header(frame_ancestor: &str, cdn_allowlist: &[String]) -> Option<header::HeaderValue> {
	let policy = app_content_security_policy(frame_ancestor, cdn_allowlist);
	header::HeaderValue::from_str(&policy).ok()
}

fn static_asset_body(
	content_type: &'static str,
	stream: &AppEventStream,
	method: &Method,
	bytes: Bytes,
) -> Response<Body> {
	let Some(policy) = app_csp_header(&stream.frame_ancestor, &stream.cdn_allowlist) else {
		return plain(StatusCode::INTERNAL_SERVER_ERROR, "preview unavailable");
	};
	let length = bytes.len();
	let head = method == Method::HEAD;
	confine(
		Response::builder()
			.status(StatusCode::OK)
			.header(header::CONTENT_TYPE, content_type)
			.header(header::CACHE_CONTROL, STATIC_CACHE_CONTROL)
			.header(header::CONTENT_LENGTH, length.to_string())
			.header("content-security-policy", policy)
			.header("x-content-type-options", "nosniff")
			.header("referrer-policy", "no-referrer")
			.body(if head {
				body(Bytes::new())
			} else {
				body(bytes)
			})
			.unwrap(),
	)
}

/// The frames of one notice. Every change is a `data_change`; one of an Aidash
/// data kind also has a frame under that kind's name, so a page can refetch
/// only the part that shows it.
fn notice_frames(notice: &AppNotice) -> String {
	let kind = notice.kind.map(|kind| kind.as_str());
	let mut pointer = notice.pointer.clone();
	if let Some(fields) = pointer.as_object_mut() {
		fields.insert("kind".into(), kind.unwrap_or("records").into());
	}
	std::iter::once(DATA_CHANGE_EVENT)
		.chain(kind)
		.map(|event| format!("event: {event}\ndata: {pointer}\n\n"))
		.collect()
}

/// The frames that make a page refetch all it shows, in the names it may
/// listen to.
fn catch_up_frames(stream: &AppEventStream) -> String {
	std::iter::once(DATA_CHANGE_EVENT)
		.chain(stream.declared_kinds.iter().map(|kind| kind.as_str()))
		.map(|event| format!("event: {event}\ndata: {{\"catch_up\":true}}\n\n"))
		.collect()
}

/// Builds a long-lived SSE response body emitting `ready_frame` immediately and
/// `catch_up` after the first look: that look only remembers where the data
/// stands, and changes before it, such as those while the page was
/// disconnected, are told by no notice. Then come the notices of `changes`, with `: keepalive\n\n` comments while nothing
/// changes. It ends when the viewer may no longer look.
pub(super) fn app_events_stream(
	(ready_frame, catch_up): (Bytes, Bytes),
	(poll, keepalive): (Duration, Duration),
	mut changes: Box<dyn AppChangeFeed>,
) -> Body {
	let stream = async_stream::stream! {
		yield Ok::<_, BoxError>(Frame::data(ready_frame));
		if changes.next().await.is_err() {
			return;
		}
		yield Ok(Frame::data(catch_up));
		let mut quiet_since = tokio::time::Instant::now();
		loop {
			tokio::time::sleep(poll).await;
			let Ok(notices) = changes.next().await else { break };
			let frames: String = notices.iter().map(notice_frames).collect();
			if !frames.is_empty() {
				quiet_since = tokio::time::Instant::now();
				yield Ok(Frame::data(Bytes::from(frames)));
			} else if quiet_since.elapsed() >= keepalive {
				quiet_since = tokio::time::Instant::now();
				yield Ok(Frame::data(Bytes::from_static(EVENTS_KEEPALIVE_FRAME)));
			}
		}
	};
	StreamBody::new(stream).boxed_unsync()
}

fn app_events_response(
	stream: &AppEventStream,
	request_headers: &HeaderMap,
	changes: Box<dyn AppChangeFeed>,
) -> Response<Body> {
	let Some(policy) = app_csp_header(&stream.frame_ancestor, &stream.cdn_allowlist) else {
		return plain(StatusCode::INTERNAL_SERVER_ERROR, "preview unavailable");
	};
	let last_event_id = request_headers
		.get("last-event-id")
		.and_then(|value| value.to_str().ok())
		.and_then(sanitize_last_event_id);
	let kinds: Vec<&str> = stream
		.declared_kinds
		.iter()
		.map(|kind| kind.as_str())
		.collect();
	let nodes: Vec<&str> = stream
		.allowed_nodes
		.iter()
		.map(|node| node.as_str())
		.collect();
	let payload = serde_json::json!({
		"placement_id": stream.placement_id,
		"app_version_id": stream.app_version_id,
		"kinds": kinds,
		"nodes": nodes,
		"last_event_id": last_event_id,
	});
	let mut frame = format!("retry: {EVENTS_RETRY_MS}\n");
	if let Some(id) = &last_event_id {
		frame.push_str("id: ");
		frame.push_str(id);
		frame.push('\n');
	}
	frame.push_str("event: ready\ndata: ");
	frame.push_str(&payload.to_string());
	frame.push_str("\n\n");
	confine(
		Response::builder()
			.status(StatusCode::OK)
			.header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
			.header(header::CACHE_CONTROL, "no-cache")
			.header("x-accel-buffering", "no")
			.header("content-security-policy", policy)
			.header("x-content-type-options", "nosniff")
			.header("referrer-policy", "no-referrer")
			.body(app_events_stream(
				(Bytes::from(frame), Bytes::from(catch_up_frames(stream))),
				(EVENTS_POLL_INTERVAL, EVENTS_KEEPALIVE_INTERVAL),
				changes,
			))
			.unwrap(),
	)
}

/// Serves reserved `/_aidash/*` paths directly from the gateway without waking
/// or contacting the App Pod or refreshing its idle timestamp (#1658 d21, d31).
pub(super) async fn reserved_route(
	authority: &dyn Authority,
	host: &str,
	cookie: &str,
	method: &Method,
	path: &str,
	request_headers: &HeaderMap,
	admit: impl FnOnce() -> Result<(), Refusal>,
) -> Response<Body> {
	match path {
		APP_THEME_PATH | APP_BRIDGE_PATH => {
			if method != Method::GET && method != Method::HEAD {
				return plain(StatusCode::METHOD_NOT_ALLOWED, "preview forbidden");
			}
		}
		APP_EVENTS_PATH => {
			if method != Method::GET {
				return plain(StatusCode::METHOD_NOT_ALLOWED, "preview forbidden");
			}
		}
		_ => return plain(StatusCode::NOT_FOUND, "preview unavailable"),
	}
	let stream = match authority.app_events(host, cookie).await {
		Ok(Some(stream)) => stream,
		Ok(None) => return plain(StatusCode::NOT_FOUND, "preview unavailable"),
		Err(error) => return error_response(error),
	};
	if let Err(refusal) = admit() {
		return super::refused(refusal);
	}
	match path {
		APP_THEME_PATH => static_asset_body(
			"text/css; charset=utf-8",
			&stream,
			method,
			Bytes::from_static(NIGHT_OPS_THEME_CSS.as_bytes()),
		),
		APP_BRIDGE_PATH => {
			let Some(script) = bridge_script(&stream.frame_ancestor) else {
				return plain(StatusCode::FORBIDDEN, "preview forbidden");
			};
			static_asset_body(
				"text/javascript; charset=utf-8",
				&stream,
				method,
				Bytes::from(script),
			)
		}
		APP_EVENTS_PATH => match authority.app_changes(host, cookie, &stream).await {
			Ok(changes) => app_events_response(&stream, request_headers, changes),
			Err(error) => error_response(error),
		},
		_ => plain(StatusCode::NOT_FOUND, "preview unavailable"),
	}
}

fn static_etag(bytes: &[u8]) -> String {
	let digest = Sha256::digest(bytes);
	let mut out = String::with_capacity(2 + digest.len() * 2);
	out.push('"');
	for byte in digest {
		out.push(HEX_LOWER[(byte >> 4) as usize] as char);
		out.push(HEX_LOWER[(byte & 0x0f) as usize] as char);
	}
	out.push('"');
	out
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
	headers
		.get(header::IF_NONE_MATCH)
		.and_then(|value| value.to_str().ok())
		.is_some_and(|raw| {
			raw.split(',')
				.map(str::trim)
				.any(|tag| tag == "*" || tag == etag || tag.strip_prefix("W/") == Some(etag))
		})
}

/// Serves a package `static/` asset directly from the gateway without waking
/// the App Pod (#1658 d16).
pub(super) async fn serve_static_asset(
	authority: &dyn Authority,
	asset: AppStaticAsset,
	method: &Method,
	request_headers: &HeaderMap,
) -> Response<Body> {
	let head = method == Method::HEAD;
	if method != Method::GET && !head {
		return plain(StatusCode::METHOD_NOT_ALLOWED, "preview forbidden");
	}
	if asset.bytes.len() as u64 > MAX_PAGE_BYTES {
		return plain(StatusCode::PAYLOAD_TOO_LARGE, "file version too large");
	}
	let Some(policy) = app_csp_header(&asset.frame_ancestor, &asset.cdn_allowlist) else {
		return plain(StatusCode::INTERNAL_SERVER_ERROR, "preview unavailable");
	};
	let Ok(media_type) = header::HeaderValue::from_str(&asset.media_type) else {
		return plain(StatusCode::INTERNAL_SERVER_ERROR, "preview unavailable");
	};
	let etag = static_etag(&asset.bytes);
	let Ok(etag_value) = header::HeaderValue::from_str(&etag) else {
		return plain(StatusCode::INTERNAL_SERVER_ERROR, "preview unavailable");
	};
	if etag_matches(request_headers, &etag) {
		return confine(
			Response::builder()
				.status(StatusCode::NOT_MODIFIED)
				.header(header::ETAG, etag_value)
				.header(header::CACHE_CONTROL, STATIC_CACHE_CONTROL)
				.header("content-security-policy", policy)
				.header("x-content-type-options", "nosniff")
				.header("referrer-policy", "no-referrer")
				.body(body(Bytes::new()))
				.unwrap(),
		);
	}
	let served = asset.bytes.len() as u64;
	let response = confine(
		Response::builder()
			.status(StatusCode::OK)
			.header(header::CONTENT_TYPE, media_type)
			.header(header::ETAG, etag_value)
			.header(header::CACHE_CONTROL, STATIC_CACHE_CONTROL)
			.header(header::CONTENT_LENGTH, served.to_string())
			.header("content-security-policy", policy)
			.header("x-content-type-options", "nosniff")
			.header("referrer-policy", "no-referrer")
			.body(if head {
				body(Bytes::new())
			} else {
				body(Bytes::from(asset.bytes))
			})
			.unwrap(),
	);
	if !head && let Err(error) = authority.served(&asset.tenant, asset.session, served).await {
		tracing::warn!(%error, "Preview viewing session could not be recorded");
	}
	response
}

/// How long a request waits for its App Pod (#1658 d19), like a Live preview.
const POD_WAIT: Duration = Duration::from_secs(120);
const POD_POLL: Duration = Duration::from_millis(500);
/// A page that takes longer to come says so meanwhile.
const PAGE_WAIT: Duration = Duration::from_secs(2);

/// What a page says instead of the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Waiting {
	Starting,
	NoRoom,
	Failed,
	Withdrawn,
}

impl Waiting {
	fn status(self) -> StatusCode {
		match self {
			Self::Starting | Self::NoRoom => StatusCode::SERVICE_UNAVAILABLE,
			Self::Failed => StatusCode::BAD_GATEWAY,
			Self::Withdrawn => StatusCode::GONE,
		}
	}

	/// The heading and the sentence below it.
	fn text(self, japanese: bool) -> (&'static str, &'static str) {
		match (self, japanese) {
			(Self::Starting, false) => (
				"Starting the app",
				"This page opens the app as soon as it is ready.",
			),
			(Self::Starting, true) => (
				"アプリを起動しています",
				"準備ができると、このままアプリが開きます。",
			),
			(Self::NoRoom, false) => (
				"Waiting for room to start the app",
				"All other apps are in use. This page keeps trying.",
			),
			(Self::NoRoom, true) => (
				"アプリを起動する空きを待っています",
				"ほかのアプリがすべて使用中です。空くまで自動で試します。",
			),
			(Self::Failed, false) => (
				"The app does not start",
				"Your data is untouched. Ask an administrator to look at the app, then try again.",
			),
			(Self::Failed, true) => (
				"アプリを起動できません",
				"データはそのままです。管理者にアプリの確認を頼んでから、もう一度お試しください。",
			),
			(Self::Withdrawn, false) => (
				"This app was withdrawn",
				"An administrator withdrew its approval. Your data is untouched.",
			),
			(Self::Withdrawn, true) => (
				"このアプリは取り下げられました",
				"管理者が承認を取り下げました。データはそのままです。",
			),
		}
	}
}

/// Loads the page again until the app answers. After two minutes the person
/// decides whether to go on.
const WAITING_SCRIPT: &str = r#"(() => {
	"use strict";
	const key = "aidash:app-start";
	const main = document.querySelector("main");
	const again = document.getElementById("again");
	const since = () => {
		const now = Date.now();
		try {
			// The first and the last load of this page. A gap means another start.
			const [first, last] = (sessionStorage.getItem(key) || "").split(" ").map(Number);
			const start = first > 0 && now - last < 15000 ? first : now;
			sessionStorage.setItem(key, `${start} ${now}`);
			return start;
		} catch {
			return now;
		}
	};
	const stop = () => {
		main.removeAttribute("aria-busy");
		again.hidden = false;
	};
	again.addEventListener("click", () => {
		try {
			sessionStorage.removeItem(key);
		} catch {}
		location.reload();
	});
	if (!main.hasAttribute("aria-busy")) return stop();
	if (Date.now() - since() > 120000) return stop();
	setTimeout(() => location.reload(), 1500);
})();"#;

/// Whether the browser shows the answer as a page, rather than putting it into one.
fn is_navigation(method: &Method, headers: &HeaderMap) -> bool {
	*method == Method::GET
		&& !headers.contains_key("hx-request")
		&& headers
			.get("sec-fetch-dest")
			.and_then(|value| value.to_str().ok())
			.is_some_and(|dest| matches!(dest.trim(), "document" | "iframe"))
}

/// The page that stands in for an app that cannot answer now, or a short text
/// for a request that no page shows.
pub(super) fn waiting(kind: Waiting, method: &Method, headers: &HeaderMap) -> Response<Body> {
	if !is_navigation(method, headers) {
		return plain(kind.status(), kind.text(false).0);
	}
	let japanese = headers
		.get(header::ACCEPT_LANGUAGE)
		.and_then(|value| value.to_str().ok())
		.is_some_and(|value| value.trim_start().to_ascii_lowercase().starts_with("ja"));
	let (title, text) = kind.text(japanese);
	let (lang, again) = if japanese {
		("ja", "もう一度試す")
	} else {
		("en", "Try again")
	};
	let busy = if matches!(kind, Waiting::Starting | Waiting::NoRoom) {
		" aria-busy=\"true\""
	} else {
		""
	};
	let script = BASE64.encode(Sha256::digest(WAITING_SCRIPT.as_bytes()));
	let html = format!(
		r#"<!doctype html>
<html lang="{lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
:root {{ color-scheme: dark; --bg: #0d0f12; --fg: #e7e9ec; --muted: #8b93a1; --line: #323843; --accent: #b5e655; }}
@media (prefers-color-scheme: light) {{
	:root {{ color-scheme: light; --bg: #f3f5f7; --fg: #12161b; --muted: #556070; --line: #cdd3db; --accent: #4a7309; }}
}}
body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; background: var(--bg); color: var(--fg); font: 14px/1.6 "IBM Plex Sans", ui-sans-serif, system-ui, sans-serif; }}
main {{ max-width: 400px; padding: 24px; text-align: center; }}
h1 {{ margin: 0 0 6px; font-size: 16px; font-weight: 600; }}
p {{ margin: 0; color: var(--muted); }}
button {{ margin-top: 16px; padding: 7px 14px; border: 1px solid var(--line); border-radius: 8px; background: none; color: inherit; font: inherit; cursor: pointer; }}
main[aria-busy]::before {{ content: ""; display: block; width: 20px; height: 20px; margin: 0 auto 16px; border: 2px solid var(--line); border-top-color: var(--accent); border-radius: 50%; animation: turn 0.9s linear infinite; }}
@keyframes turn {{ to {{ transform: rotate(1turn); }} }}
@media (prefers-reduced-motion: reduce) {{ main[aria-busy]::before {{ animation-duration: 4s; }} }}
</style>
</head>
<body>
<main role="status"{busy}>
<h1>{title}</h1>
<p>{text}</p>
<button id="again" type="button" hidden>{again}</button>
</main>
<script>{WAITING_SCRIPT}</script>
</body>
</html>
"#
	);
	confine(
		Response::builder()
			.status(kind.status())
			.header(header::CONTENT_TYPE, "text/html; charset=utf-8")
			.header(header::CACHE_CONTROL, "no-store")
			.header(
				"content-security-policy",
				format!(
					"default-src 'none'; style-src 'unsafe-inline'; script-src 'sha256-{script}'; base-uri 'none'; form-action 'none'"
				),
			)
			.header("referrer-policy", "no-referrer")
			.header("x-content-type-options", "nosniff")
			.body(body(Bytes::from(html)))
			.unwrap(),
	)
}

/// Asks for the app until something can answer the request. A page is told soon
/// that the app is still starting; a request made by a page waits, because the
/// page would not ask again. Every round checks the viewer again.
pub(super) async fn resolve(
	authority: &dyn Authority,
	host: &str,
	cookie: &str,
	method: &Method,
	path: &str,
	headers: &HeaderMap,
) -> Result<Option<AppProxyTarget>, Box<Response<Body>>> {
	let limit = if is_navigation(method, headers) {
		PAGE_WAIT
	} else {
		POD_WAIT
	};
	let deadline = tokio::time::Instant::now() + limit;
	loop {
		let found = match authority.app(host, cookie, method.as_str(), path).await {
			Ok(found) => found,
			Err(aidash_application::Error::Conflict(code)) if code == "APP_WITHDRAWN" => {
				return Err(waiting(Waiting::Withdrawn, method, headers).into());
			}
			Err(error) => return Err(error_response(error).into()),
		};
		let Some(target) = found else {
			return Ok(None);
		};
		let kind = match &target.upstream {
			AppUpstream::Static(_) | AppUpstream::Pod { .. } => return Ok(Some(target)),
			AppUpstream::Starting => Waiting::Starting,
			AppUpstream::NoRoom => Waiting::NoRoom,
			AppUpstream::Failed => Waiting::Failed,
		};
		if kind == Waiting::Failed || tokio::time::Instant::now() >= deadline {
			return Err(waiting(kind, method, headers).into());
		}
		tokio::time::sleep(POD_POLL).await;
	}
}

/// Proxies one HTTP request to a Tenant App Pod, injecting the request-scoped
/// Viewer Token and Placement/Version headers strictly towards the Pod and
/// stripping `X-Aidash-Viewer-Token` from every response (#1658 d4, d8, d29).
pub(super) async fn app_http(
	client: &reqwest::Client,
	target: &AppProxyTarget,
	(address, viewer_token): (&str, &str),
	request: Request<hyper::body::Incoming>,
) -> Response<Body> {
	let path = request
		.uri()
		.path_and_query()
		.map(|value| value.as_str())
		.unwrap_or("/")
		.to_owned();
	let method = match reqwest::Method::from_bytes(request.method().as_str().as_bytes()) {
		Ok(method) => method,
		Err(_) => return plain(StatusCode::METHOD_NOT_ALLOWED, "preview forbidden"),
	};
	let mut forwarded = client.request(method, format!("http://{address}{path}"));
	for (name, value) in request.headers() {
		if forwarded_request_header(name.as_str())
			&& let Ok(value) = value.to_str()
		{
			forwarded = forwarded.header(name.as_str(), value);
		}
	}
	if header::HeaderValue::from_str(viewer_token).is_err() {
		return plain(StatusCode::INTERNAL_SERVER_ERROR, "preview unavailable");
	}
	forwarded = forwarded.header("x-aidash-viewer-token", viewer_token);
	let placement_id = target.placement_id.to_string();
	let app_version_id = target.app_version_id.to_string();
	forwarded = forwarded
		.header("x-aidash-placement-id", placement_id.as_str())
		.header("x-aidash-app-version", app_version_id.as_str());
	let collected = match request.into_body().collect().await {
		Ok(collected) => collected.to_bytes(),
		Err(_) => return plain(StatusCode::BAD_REQUEST, "preview forbidden"),
	};
	if collected.len() > MAX_FORWARD_BYTES {
		return plain(StatusCode::PAYLOAD_TOO_LARGE, "preview request too large");
	}
	let upstream = match forwarded.body(collected).send().await {
		Ok(upstream) => upstream,
		Err(error) => {
			tracing::warn!(error = %error.without_url(), "Tenant App upstream unreachable");
			return plain(StatusCode::BAD_GATEWAY, "preview unavailable");
		}
	};
	let Some(policy) = app_csp_header(&target.frame_ancestor, &target.cdn_allowlist) else {
		return plain(StatusCode::INTERNAL_SERVER_ERROR, "preview unavailable");
	};
	let status = upstream.status();
	let headers = upstream.headers().clone();
	let stream = upstream
		.bytes_stream()
		.map_ok(Frame::data)
		.map_err(|error| -> BoxError { std::io::Error::other(error.to_string()).into() });
	let mut builder = Response::builder().status(status);
	for (name, value) in headers.iter() {
		if forwarded_response_header(name.as_str()) {
			builder = builder.header(name.as_str(), value.as_bytes());
		}
	}
	confine(
		builder
			.header("content-security-policy", policy)
			.header("x-content-type-options", "nosniff")
			.header("referrer-policy", "no-referrer")
			.header(header::CACHE_CONTROL, "no-store")
			.body(StreamBody::new(stream).boxed_unsync())
			.unwrap(),
	)
}
