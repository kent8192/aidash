//! Unary requests and server streaming from KEDA's externalscaler.proto.
use super::*;
use bytes::{BufMut, Bytes, BytesMut};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::{
	HeaderMap, Request, Response,
	body::{Frame, Incoming},
	server::conn::http2,
	service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message;
use std::{collections::HashMap, convert::Infallible};

const METRIC: &str = "demand_slots";
const INVALID: u8 = 3;
const UNAVAILABLE: u8 = 14;

#[derive(Clone, Message)]
pub(super) struct ScaledObjectRef {
	#[prost(string, tag = "1")]
	name: String,
	#[prost(string, tag = "2")]
	namespace: String,
	#[prost(map = "string, string", tag = "3")]
	pub scaler_metadata: HashMap<String, String>,
}

#[derive(Clone, Message)]
pub(super) struct IsActiveResponse {
	#[prost(bool, tag = "1")]
	pub result: bool,
}

#[derive(Clone, Message)]
pub(super) struct MetricSpec {
	#[prost(string, tag = "1")]
	pub metric_name: String,
	#[prost(int64, tag = "2")]
	pub target_size: i64,
	#[prost(double, tag = "3")]
	pub target_size_float: f64,
}

#[derive(Clone, Message)]
pub(super) struct GetMetricSpecResponse {
	#[prost(message, repeated, tag = "1")]
	pub metric_specs: Vec<MetricSpec>,
}

#[derive(Clone, Message)]
pub(super) struct GetMetricsRequest {
	#[prost(message, optional, tag = "1")]
	pub scaled_object_ref: Option<ScaledObjectRef>,
	#[prost(string, tag = "2")]
	pub metric_name: String,
}

#[derive(Clone, Message)]
pub(super) struct MetricValue {
	#[prost(string, tag = "1")]
	pub metric_name: String,
	#[prost(int64, tag = "2")]
	pub metric_value: i64,
	#[prost(double, tag = "3")]
	pub metric_value_float: f64,
}

#[derive(Clone, Message)]
pub(super) struct GetMetricsResponse {
	#[prost(message, repeated, tag = "1")]
	pub metric_values: Vec<MetricValue>,
}

fn frame(message: impl Message) -> Frame<Bytes> {
	let mut buf = BytesMut::with_capacity(5 + message.encoded_len());
	buf.put_u8(0);
	buf.put_u32(message.encoded_len() as u32);
	message.encode(&mut buf).expect("BytesMut grows as needed");
	Frame::data(buf.freeze())
}

fn status(code: u8) -> Frame<Bytes> {
	let mut trailers = HeaderMap::new();
	trailers.insert("grpc-status", u16::from(code).into());
	Frame::trailers(trailers)
}

enum Method {
	Active,
	Stream,
	Spec(i64),
	Metrics,
}

async fn parse(request: Request<Incoming>) -> std::result::Result<Method, u8> {
	let (head, body) = request.into_parts();
	if head.method != hyper::Method::POST {
		return Err(INVALID);
	}
	let method = head
		.uri
		.path()
		.strip_prefix("/externalscaler.ExternalScaler/")
		.ok_or(12)?;
	let body = Limited::new(body, 1024 * 1024)
		.collect()
		.await
		.map_err(|_| INVALID)?
		.to_bytes();
	let (header, payload) = body.split_at_checked(5).ok_or(INVALID)?;
	if header[0] != 0
		|| u32::from_be_bytes(header[1..].try_into().unwrap()) as usize != payload.len()
	{
		return Err(INVALID);
	}
	let object = match method {
		"GetMetrics" => {
			let req = GetMetricsRequest::decode(payload).map_err(|_| INVALID)?;
			if !req.metric_name.is_empty() && req.metric_name != METRIC {
				return Err(INVALID);
			}
			req.scaled_object_ref.unwrap_or_default()
		}
		"GetMetricSpec" | "IsActive" | "StreamIsActive" => {
			ScaledObjectRef::decode(payload).map_err(|_| INVALID)?
		}
		_ => return Err(12),
	};
	let target = object
		.scaler_metadata
		.get("targetSlotsPerWorker")
		.map_or(Ok(1), |value| value.parse::<i64>())
		.map_err(|_| INVALID)?;
	if target <= 0 {
		return Err(INVALID);
	}
	Ok(match method {
		"IsActive" => Method::Active,
		"StreamIsActive" => Method::Stream,
		"GetMetricSpec" => Method::Spec(target),
		_ => Method::Metrics,
	})
}

async fn respond(
	request: Request<Incoming>,
	demand: Demand,
) -> std::result::Result<crate::http::ResponseBody, Infallible> {
	let method = parse(request).await;
	let frames = async_stream::stream! {
		match method {
			Err(code) => { yield Ok(status(code)); return; }
			Ok(Method::Spec(target)) => {
				yield Ok(frame(GetMetricSpecResponse { metric_specs: vec![MetricSpec {
					metric_name: METRIC.into(), target_size: target, target_size_float: target as f64,
				}]}));
			}
			Ok(method) => {
				let mut samples = demand.samples.subscribe();
				demand.request.notify_one();
				let mut previous = None;
				let mut expired_leases = 0;
				loop {
					let Ok(Some(sample)) = samples.recv().await else {
						yield Ok(status(UNAVAILABLE));
						return;
					};
					let slots = sample.demand_slots;
					if matches!(method, Method::Metrics) {
						yield Ok(frame(GetMetricsResponse { metric_values: vec![MetricValue {
							metric_name: METRIC.into(), metric_value: slots as i64, metric_value_float: slots as f64,
						}]}));
						break;
					}
					let active = slots > 0;
					// A live lease already counts as active. Wake KEDA again when
					// the Run becomes eligible for takeover at the same Slot count.
					if previous != Some(active) || sample.expired_leases > expired_leases {
						yield Ok(frame(IsActiveResponse { result: active }));
						previous = Some(active);
					}
					expired_leases = sample.expired_leases;
					if !matches!(method, Method::Stream) { break; }
				}
			}
		}
		yield Ok(status(0));
	};
	let mut response = Response::new(StreamBody::new(frames).boxed_unsync());
	response.headers_mut().insert(
		"content-type",
		hyper::header::HeaderValue::from_static("application/grpc"),
	);
	Ok(response)
}

pub(super) async fn listen(
	listener: TcpListener,
	demand: Demand,
	mut stop: watch::Receiver<bool>,
) -> Result<()> {
	let mut connections = tokio::task::JoinSet::new();
	while !*stop.borrow() {
		tokio::select! {
			_ = stop.changed() => break,
			Some(_) = connections.join_next() => {},
			accepted = listener.accept() => {
				let (socket, _) = accepted?;
				let service = demand.clone();
				connections.spawn(async move {
					let rpc = service_fn(move |req| respond(req, service.clone()));
					if let Err(error) = http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(socket), rpc).await {
						tracing::debug!(%error, "Scaler connection ended");
					}
				});
			}
		}
	}
	connections.shutdown().await;
	Ok(())
}
