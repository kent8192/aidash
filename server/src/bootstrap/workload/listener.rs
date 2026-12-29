use super::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
	Method, Request as HttpRequest, Response, StatusCode, body::Incoming, service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{convert::Infallible, time::Duration};

async fn handle(issuer: Arc<Issuer>, request: HttpRequest<Incoming>) -> Result<String> {
	if request.method() == Method::POST && request.uri().path() == "/v1/preview" {
		let body = Limited::new(request.into_body(), 4096)
			.collect()
			.await
			.map_err(|_| Error::Unauthorized)?
			.to_bytes();
		return crate::preview::authority(&body).await;
	}
	if request.method() != Method::POST || request.uri().path() != "/v1/enrol" {
		return Err(Error::NotFound("issuer route".into()));
	}
	let (head, body) = request.into_parts();
	let token = head
		.headers
		.get(hyper::header::AUTHORIZATION)
		.and_then(|header| header.to_str().ok())
		.and_then(|value| value.strip_prefix("Bearer "))
		.ok_or(Error::Unauthorized)?;
	let body = Limited::new(body, 16384)
		.collect()
		.await
		.map_err(|_| invalid("request body"))?
		.to_bytes();
	issuer
		.enrol(token, serde_json::from_slice(&body).map_err(invalid)?)
		.await
}

pub(super) async fn serve(
	socket: tokio::net::TcpListener,
	issuer: Arc<Issuer>,
	key: KeyPair,
	mut acceptor: TlsAcceptor,
	mut renew: chrono::DateTime<Utc>,
) {
	let slots = Arc::new(tokio::sync::Semaphore::new(64));
	let mut tick = tokio::time::interval(Duration::from_secs(5));
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	let mut retry = None;
	loop {
		// allow-same-task-mux: top-level workload mTLS listener racing certificate renewal tick and TCP accept; no DB tx, provider, or Runner work
		tokio::select! {
			biased;
			_ = tick.tick() => {
				if retry.is_some_and(|time| Utc::now() < time) { continue; }
				if Utc::now() < renew && !issuer.trust_changed().await { continue; }
				let refresh = async {
					let leaf = issuer.self_issue(Workload::Server, &key).await?;
					let config = tls(&leaf.chain, &key)?;
					leaf.publish(&issuer.config.material)?;
					Ok::<_, Error>((config, leaf.schedule.renew_at))
				}.await;
				match refresh {
					Ok((config, next)) => { acceptor = config; renew = next; retry = None; }
					Err(err) => {
						tracing::warn!(%err,"Workload certificate renewal failed");
						retry = Some(Utc::now() + chrono::TimeDelta::seconds(30));
					}
				}
			}
			result = socket.accept() => {
				let Ok((stream,_)) = result else { tokio::time::sleep(Duration::from_millis(50)).await; continue };
				let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
				let tls = acceptor.clone();
				let issuer = issuer.clone();
				tokio::spawn(async move {
					let _slot = slot;
					let _ = tokio::time::timeout(Duration::from_secs(12), async {
						let stream = tls.accept(stream).await.ok()?;
						let handler=service_fn(move |request| {
							let issuer=issuer.clone();
							async move {
								let (status, body) = match handle(issuer,request).await {
									Ok(chain) => (StatusCode::OK,chain),
									Err(Error::ForbiddenBecause(_)|Error::Unauthorized) => (StatusCode::FORBIDDEN,String::new()),
									Err(Error::Invalid(_)) => (StatusCode::BAD_REQUEST,String::new()),
									Err(Error::NotFound(_)) => (StatusCode::NOT_FOUND,String::new()),
									Err(_) => (StatusCode::SERVICE_UNAVAILABLE,String::new()),
								};
								let mut response = Response::new(Full::new(Bytes::from(body)));
								*response.status_mut()=status;
								Ok::<_,Infallible>(response)
							}
						});
						hyper::server::conn::http1::Builder::new().keep_alive(false)
							.serve_connection(TokioIo::new(stream),handler).await.ok()
					}).await;
				});
			}
		}
	}
}
