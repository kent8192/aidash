use super::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
	Method, Request as HttpRequest, Response, StatusCode, body::Incoming, service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{convert::Infallible, time::Duration};

async fn handle(issuer: Arc<Issuer>, request: HttpRequest<Incoming>) -> Result<String> {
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
	loop {
		let delay = (renew - Utc::now()).to_std().unwrap_or_default();
		tokio::select! {
			biased;
			_ = tokio::time::sleep(delay) => {
				let refresh = async {
					let (chain,next) = issuer.self_issue(Workload::Server,&key).await?;
					let config = tls(&chain,&key)?;
					publish(&issuer.config.material,"tls.crt",chain.as_bytes())?;
					Ok::<_, Error>((config,next))
				}.await;
				match refresh {
					Ok((config,next)) => { acceptor=config; renew=next; }
					Err(err) => {
						tracing::warn!(%err,"Workload certificate renewal failed");
						renew=Utc::now()+chrono::TimeDelta::seconds(30);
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
									Err(Error::Forbidden|Error::Unauthorized) => (StatusCode::FORBIDDEN,String::new()),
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
