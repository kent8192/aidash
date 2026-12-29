use super::*;
use async_trait::async_trait;
use std::net::{IpAddr, SocketAddr};

impl Gateway {
	async fn page(&self, outside: &mut OutsideTx, host: &str, cookie: &str) -> Result<api::Page> {
		let permit = self.permit(outside, host, cookie, false).await?;
		let ws = permit.ws;
		let scope = DatabaseScope::of(ws);
		let bytes = remote::read(&self.store, outside, &permit).await?.bytes;
		// I/O can race removal of the viewer or withdrawal of the version.
		self.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				let grant = self.grant(tx, ws, host, cookie).await?;
				let now = crate::lock_workspace(tx, ws).await?;
				grant.verify_active(now)?;
				let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
				let view = grant.viewing(&state, now)?;
				let mut files = state.preview_files(grant.binding.person)?;
				Ok(api::file_page(&mut files, &view, bytes, now).await?)
			})
			.await
	}

	pub(super) async fn permit(
		&self,
		outside: &mut OutsideTx,
		host: &str,
		cookie: &str,
		activity: bool,
	) -> Result<remote::Permit> {
		let ws = self.workspace(outside, cookie).await?;
		let (proxy, stopped) = self
			.store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let grant = self.grant(tx, ws, host, cookie).await?;
				let now = crate::lock_workspace(tx, ws).await?;
				grant.verify_active(now)?;
				let (mut state, metadata) = Box::pin(crate::store::load(tx, ws)).await?;
				let view = grant.viewing(&state, now)?;
				let mut permit = remote::Permit {
					ws,
					session: view.id,
					frame_ancestor: view.frame_ancestor,
					pin: grant.binding.pin,
					run: None,
					upstream: None,
				};
				let Pin::Live(id) = grant.binding.pin else {
					grant
						.binding
						.pin
						.admit(&state, grant.binding.person, now)
						.await?;
					return Ok((Some(permit), None));
				};
				let (auth, mut p) = live::by_id(&state, id, now)?.ok_or_else(denied)?;
				if activity || p.needs_termination() {
					let before = state.clone();
					if activity {
						p.touched(now);
					}
					live::save(&mut state, auth, &p)?;
					Box::pin(crate::store::save(tx, &before, &state, metadata, now)).await?;
				}
				if !p.admits(now) {
					return Ok((None, Some(p)));
				}
				if p.port != live::pod_port()? {
					return Err(denied());
				}
				let ip = p
					.pod_host
					.as_deref()
					.and_then(|s| s.parse::<IpAddr>().ok())
					.ok_or_else(denied)?;
				permit.run = Some(auth.run_id);
				permit.upstream = Some(SocketAddr::new(ip, p.port).to_string());
				Ok((Some(permit), None))
			})
			.await?;
		if let Some(preview) = stopped {
			live::terminate(&self.store, outside, &preview).await?;
			return Err(expired());
		}
		proxy.ok_or_else(denied)
	}
}

#[async_trait]
impl api::Authority for Gateway {
	async fn exchange(&self, host: &str, ticket: &str) -> app::Result<api::Exchange> {
		Ok(database::run_owner(database::run_root(async |outside| {
			let ws = self.workspace(outside, ticket).await?;
			self.store
				.pool
				.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
					let grant = self.grant(tx, ws, host, ticket).await?;
					let now = crate::lock_workspace(tx, ws).await?;
					grant.verify_active(now)?;
					let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
					grant.exchange(tx, &state, ticket, now).await
				})
				.await
		}))
		.await?)
	}
	async fn live(
		&self,
		host: &str,
		cookie: &str,
		activity: bool,
	) -> app::Result<Option<api::Proxy>> {
		let permit = database::run_owner(database::run_root(async |outside| {
			self.permit(outside, host, cookie, activity).await
		}))
		.await?;
		let Pin::Live(id) = permit.pin else {
			return Ok(None);
		};
		Ok(Some(api::Proxy {
			preview_id: id,
			workspace_id: permit.ws,
			session: permit.session,
			frame_ancestor: permit.frame_ancestor,
			upstream: permit.upstream.ok_or_else(denied)?,
			screen_token: None,
		}))
	}
	async fn view(&self, host: &str, cookie: &str, path: &str) -> app::Result<api::Page> {
		if path != "/" {
			return Err(app::Error::NotFound("Preview".into()));
		}
		Ok(database::run_owner(database::run_root(async |outside| {
			self.page(outside, host, cookie).await
		}))
		.await?)
	}
	async fn served(&self, ws: WorkspaceId, session: Uuid, bytes: u64) -> app::Result<()> {
		Ok(database::run_owner(database::run_root(async |outside| {
			self.store
				.pool
				.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
					tickets::Grant::account(tx, ws, session, bytes).await
				})
				.await
		}))
		.await?)
	}
}
