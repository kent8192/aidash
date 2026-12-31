//! The standalone replica's database role can read only a small projection.
//! Use the existing issuer TLS listener for one-time handoffs and revocation.
//! Neither object keys nor Pod addresses cross that interface.
use super::*;
use crate::database::native::Row;
use crate::models::{Artifacts, TaskRuns, WorkspaceFiles};
use api::Authority;
use app::{
	coordination::CONVERSATION,
	ports::blob_store::{FencedBlobs, StorageGeneration},
};
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{AtomicTransaction, Model, execution::convert_values},
	},
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use serde::de::DeserializeOwned;
use std::sync::OnceLock;

use sha2::{Digest as _, Sha256};

static SERVER: OnceLock<Store> = OnceLock::new();
pub(crate) fn register(store: Store) {
	let _ = SERVER.set(store);
}

#[derive(Serialize, Deserialize)]
enum Command {
	Exchange {
		host: String,
		ticket: String,
	},
	Check {
		host: String,
		cookie: String,
		activity: bool,
	},
	Served {
		ws: WorkspaceId,
		session: Uuid,
		bytes: u64,
	},
}
#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Permit {
	pub ws: WorkspaceId,
	pub session: Uuid,
	pub frame_ancestor: String,
	pub pin: Pin,
	pub run: Option<RunId>,
	#[serde(skip)]
	pub upstream: Option<String>,
}

pub(crate) async fn authority(body: &[u8]) -> Result<String> {
	let store = SERVER.get().ok_or(Error::Unauthorized)?;
	let local = Gateway::configured(store.clone())?;
	answer(&local, serde_json::from_slice(body).map_err(|_| denied())?).await
}

async fn answer(local: &Gateway, command: Command) -> Result<String> {
	let answer = match command {
		Command::Exchange { host, ticket } => {
			let exchanged = local.exchange(&host, &ticket).await?;
			json!(exchanged.cookie.expose())
		}
		Command::Check {
			host,
			cookie,
			activity,
		} => {
			let permit = database::run_owner(database::run_root(async |outside| {
				local.permit(outside, &host, &cookie, activity).await
			}))
			.await?;
			json!(permit)
		}
		Command::Served { ws, session, bytes } => {
			local.served(ws, session, bytes).await?;
			Value::Null
		}
	};
	Ok(serde_json::to_string(&answer)?)
}

pub(super) struct Remote {
	pub store: Store,
	pub issuer: String,
}
pub(super) fn issuer() -> Result<String> {
	if let Ok(host) = env::var("AIDASH_ISSUER_HOST") {
		return Ok(host);
	}
	let endpoint = env::var("AIDASH_ENDPOINT").unwrap_or_default();
	if let Some(host) = reqwest::Url::parse(&endpoint)
		.ok()
		.and_then(|url| url.host_str().map(str::to_owned))
		&& let Some((release, _)) = host.split_once("-backend.")
	{
		return Ok(format!("{release}-workload-issuer"));
	}
	let mut hosts =
		env::vars().filter_map(|(k, v)| k.ends_with("_WORKLOAD_ISSUER_SERVICE_HOST").then_some(v));
	hosts
		.next()
		.filter(|_| hosts.next().is_none())
		.ok_or_else(|| Error::Invalid("Missing AIDASH_ISSUER_HOST".into()))
}

impl Remote {
	async fn call<T: DeserializeOwned>(&self, command: Command) -> Result<T> {
		let trust =
			tokio::fs::read(aidash_integrations::workload_certificate::directory().join("ca.pem"))
				.await?;
		let server = "server.workload.aidash.internal";
		let addresses = tokio::net::lookup_host((self.issuer.as_str(), 8443))
			.await?
			.collect::<Vec<_>>();
		if addresses.is_empty() {
			return Err(Error::Unavailable("Preview authority".into()));
		}
		let client = reqwest::Client::builder()
			.no_proxy()
			.https_only(true)
			.retry(reqwest::retry::never())
			.redirect(reqwest::redirect::Policy::none())
			.tls_certs_only(reqwest::Certificate::from_pem_bundle(&trust)?)
			.timeout(std::time::Duration::from_secs(10))
			.resolve_to_addrs(server, &addresses)
			.build()?;
		let response = client
			.post(format!("https://{server}:8443/v1/preview"))
			.body(serde_json::to_vec(&command)?)
			.send()
			.await?;
		if !response.status().is_success() {
			return Err(denied());
		}
		Ok(serde_json::from_slice(&response.bytes().await?)?)
	}
	async fn check(&self, host: &str, cookie: &str, activity: bool) -> Result<Permit> {
		self.call(Command::Check {
			host: host.into(),
			cookie: cookie.into(),
			activity,
		})
		.await
	}
}
pub(super) async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	permit: &Permit,
) -> Result<api::Page> {
	let ws = permit.ws;
	let (key, digest, size, media_type) = store
		.workspace_tx(outside, ws, async |tx| match permit.pin {
			Pin::File { file_id, version } => {
				let file = WorkspaceFiles::objects()
					.filter(WorkspaceFiles::field_workspace_id().eq(ws.get()))
					.filter(WorkspaceFiles::field_id().eq(file_id.get()))
					.filter(WorkspaceFiles::field_version().eq(version))
					.filter(WorkspaceFiles::field_deleted_at().is_null())
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or_else(denied)?;
				Ok((
					file.storage_key,
					file.sha256,
					file.size_bytes,
					file.media_type,
				))
			}
			Pin::Artifact(reference) => {
				let row = Artifacts::objects()
					.filter(Artifacts::field_workspace_id().eq(ws.get()))
					.filter(Artifacts::field_id().eq(reference.artifact_id.get()))
					.filter(Artifacts::field_version().eq(reference.version))
					.filter(Artifacts::field_withdrawn_at().is_null())
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or_else(denied)?;
				Ok((row.storage_key, row.sha256, row.size_bytes, row.media_type))
			}
			Pin::Live(_) => Err(denied()),
		})
		.await?;
	if !(0..=api::MAX_PAGE_BYTES as i64).contains(&size) {
		return Err(denied());
	}
	let mut fields = key.split('/');
	if fields.next() != Some(digest.as_str()) {
		return Err(denied());
	}
	let generation = fields
		.next()
		.and_then(|value| value.strip_prefix('g'))
		.and_then(|g| g.parse().ok())
		.and_then(StorageGeneration::new)
		.ok_or_else(denied)?;
	let mut bytes = vec![0u8; size as usize];
	let read = store
		.blobs
		.read_generation(
			outside,
			ws,
			digest.parse().map_err(|_| denied())?,
			generation,
			None,
			&mut std::io::Cursor::new(bytes.as_mut_slice()),
		)
		.await?;

	if read != Some(size as u64) || format!("{:x}", Sha256::digest(&bytes)) != digest {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(api::Page {
		workspace_id: ws,
		session: permit.session,
		frame_ancestor: permit.frame_ancestor.clone(),
		media_type,
		content_disposition: None,
		bytes,
	})
}

/// A browser that shows a preview asks for this with each request. What the Run said to its model
/// can be megabytes, and nothing here reads it.
async fn run_without_conversation(
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	run: RunId,
) -> Result<Option<TaskRuns>> {
	let columns = TaskRuns::field_metadata()
		.into_iter()
		.map(|field| field.db_column_name().to_owned())
		.filter(|column| column != "context_state")
		.map(Alias::new);
	// orm-query-exception: a JSON column without one path, which can be megabytes.
	let (sql, args) = Query::select()
		.columns(columns)
		.expr_as(
			Expr::cust(format!("context_state #- '{{harness,{CONVERSATION}}}'")),
			Alias::new("context_state"),
		)
		.from(Alias::new("task_runs"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.get())))
		.build(PostgresQueryBuilder);
	TransactionExecutor::fetch_optional(tx, &sql, convert_values(args))
		.await?
		.map(|row| Row::from_backend(row).into_model())
		.transpose()
}

#[async_trait::async_trait]
impl Authority for Remote {
	async fn exchange(&self, host: &str, ticket: &str) -> app::Result<api::Exchange> {
		let cookie: String = self
			.call(Command::Exchange {
				host: host.into(),
				ticket: ticket.into(),
			})
			.await?;
		Ok(api::Exchange {
			cookie: PreviewSecret::parse(cookie)?,
			max_age: preview::SESSION_SECONDS,
		})
	}
	async fn live(
		&self,
		host: &str,
		cookie: &str,
		activity: bool,
	) -> app::Result<Option<api::Proxy>> {
		let permit = self.check(host, cookie, activity).await?;
		let Pin::Live(id) = permit.pin else {
			return Ok(None);
		};
		let ws = permit.ws;
		let upstream = database::run_owner(database::run_root(async |outside| {
			self.store
				.workspace_tx(outside, ws, async |tx| {
					let run = permit.run.ok_or_else(denied)?;
					let row = run_without_conversation(tx, ws, run)
						.await?
						.ok_or_else(denied)?;
					live::upstream(row, ws, id)?.ok_or_else(denied)
				})
				.await
		}))
		.await?;
		Ok(Some(api::Proxy {
			preview_id: id,
			workspace_id: ws,
			session: permit.session,
			frame_ancestor: permit.frame_ancestor,
			upstream,
			screen_token: None,
		}))
	}
	async fn view(&self, host: &str, cookie: &str, path: &str) -> app::Result<api::Page> {
		if path != "/" {
			return Err(app::Error::NotFound("Preview".into()));
		}
		let permit = self.check(host, cookie, false).await?;
		let page = database::run_owner(database::run_root(async |outside| {
			read(&self.store, outside, &permit).await
		}))
		.await?;
		if self.check(host, cookie, false).await? != permit {
			return Err(denied().into());
		}
		Ok(page)
	}
	async fn served(&self, ws: WorkspaceId, session: Uuid, bytes: u64) -> app::Result<()> {
		Ok(self.call(Command::Served { ws, session, bytes }).await?)
	}
}
