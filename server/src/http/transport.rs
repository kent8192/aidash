use super::*;
use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{Response, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{convert::Infallible, time::Duration};
use tokio::{net::TcpListener, sync::watch};

pub(crate) type Body = UnsyncBoxBody<Bytes, Infallible>;
pub(crate) type ResponseBody = Response<Body>;
pub(super) fn response(reply: Reply) -> ResponseBody {
	let mut out = Response::new(Full::new(reply.body).boxed_unsync());
	*out.status_mut() = reply.status;
	*out.headers_mut() = reply.headers;
	out.headers_mut()
		.insert("cache-control", http::HeaderValue::from_static("no-store"));
	out.headers_mut().insert(
		"x-content-type-options",
		http::HeaderValue::from_static("nosniff"),
	);
	out
}
async fn route(
	store: Store,
	request: hyper::Request<Incoming>,
	probes: bool,
) -> Result<ResponseBody> {
	let (head, body) = request.into_parts();
	if probes {
		if head.method != "GET" || !matches!(head.uri.path(), "/live" | "/ready") {
			return Err(absent());
		}
		return Ok(response(Reply::json(json!({"status":"ok"}))?));
	}
	let path = head.uri.path().to_owned();
	if path.starts_with(crate::acp::ROUTES) {
		return Ok(crate::acp::respond(store, &head, body).await);
	}
	if path.starts_with(crate::egress::ROUTES) {
		return Ok(crate::egress::respond(store, &head, body).await);
	}
	let query = reqwest::Url::parse(&format!(
		"http://localhost{}",
		head.uri.path_and_query().map_or("/", |s| s.as_str())
	))
	.map_err(|_| absent())?
	.query_pairs()
	.into_owned()
	.collect();
	let limit = if head.method == "PATCH" && path.contains("/uploads/") {
		16 * 1024 * 1024
	} else {
		8 * 1024 * 1024
	};
	let body = tokio::time::timeout(Duration::from_secs(90), Limited::new(body, limit).collect())
		.await
		.map_err(|_| Error::Invalid("request timeout".into()))?
		.map_err(|_| Error::Invalid("invalid or oversized request body".into()))?
		.to_bytes();
	let req = Request {
		method: head.method.to_string(),
		path,
		headers: head.headers,
		body,
		query,
	};
	if req.method == "GET"
		&& (req.path.ends_with("/events") || req.path.ends_with("/events/stream"))
	{
		return events::respond(store, req).await;
	}
	if configurator::streams(&req) {
		return configurator::respond(store, req).await;
	}
	if req.path == "/mcp" {
		return crate::mcp::respond(store, req).await;
	}
	let reply = database::run_owner(database::run_root(async |outside| {
		Box::pin(dispatch(&store, outside, &req)).await
	}))
	.await?;
	Ok(response(reply))
}

pub async fn serve(
	store: Store,
	listener: TcpListener,
	mut stop: watch::Receiver<bool>,
	probes: bool,
) -> Result<()> {
	let mut active = tokio::task::JoinSet::new();
	let capacity = std::sync::Arc::new(tokio::sync::Semaphore::new(256));
	loop {
		tokio::select! {
			biased;
			_=stop.changed()=>break,
			Some(result)=active.join_next()=>{if let Err(e)=result{tracing::warn!(%e,"HTTP connection aborted")}},
			accepted=listener.accept()=>{
				let (socket,_)=accepted?;
				let Ok(permit)=capacity.clone().try_acquire_owned() else{continue};
				let store=store.clone();
				let mut stop=stop.clone();
				active.spawn(async move {
					let _permit=permit;
					let service=service_fn(move |request|{
						let store=store.clone();
						async move {
							Ok::<_,Infallible>(Box::pin(route(store,request,probes)).await.unwrap_or_else(|error|{
								let err=error.http_response();
								response(Reply{status:err.status,headers:err.headers,body:err.body})
							}))
						}
					});
					let connection=hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(socket),service);
					tokio::pin!(connection);
					tokio::select!{
						_=&mut connection=>{},
						_=stop.changed()=>{
							connection.as_mut().graceful_shutdown();
							let _=tokio::time::timeout(Duration::from_secs(10),connection).await;
						}
					}
				});
			}
		}
	}
	while active.join_next().await.is_some() {}
	Ok(())
}
