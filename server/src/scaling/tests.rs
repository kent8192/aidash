//! An HTTP/2 client exercises the wire format and the timer with no Worker or broker.
use super::*;
use crate::{database::test_root, testing::workspace};
use aidash_application::{ports::WorkspaceRepository, workspace_files::NewUpload};
use bytes::Bytes;
use grpc::{
	GetMetricSpecResponse, GetMetricsRequest, GetMetricsResponse, IsActiveResponse, ScaledObjectRef,
};
use http_body_util::{BodyExt, Full};
use hyper::{Request, body::Incoming, client::conn::http2::SendRequest};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message;
use tokio::{net::TcpStream, time::timeout};

async fn rpc(client: &mut SendRequest<Full<Bytes>>, name: &str, message: impl Message) -> Incoming {
	let payload = message.encode_to_vec();
	let mut data = vec![0];
	data.extend((payload.len() as u32).to_be_bytes());
	data.extend(payload);
	let request = Request::post(format!(
		"http://localhost/externalscaler.ExternalScaler/{name}"
	))
	.header("content-type", "application/grpc")
	.header("te", "trailers")
	.body(Full::new(Bytes::from(data)))
	.unwrap();
	let response = client.send_request(request).await.unwrap();
	assert_eq!(response.status(), 200);
	assert_eq!(response.headers()["content-type"], "application/grpc");
	response.into_body()
}

async fn message<T: Message + Default>(body: &mut Incoming) -> T {
	let data = body
		.frame()
		.await
		.unwrap()
		.unwrap()
		.into_data()
		.expect("a gRPC message");
	assert_eq!(data[0], 0);
	assert_eq!(
		u32::from_be_bytes(data[1..5].try_into().unwrap()) as usize,
		data.len() - 5
	);
	T::decode(&data[5..]).unwrap()
}

async fn status(mut body: Incoming, expected: &str) {
	let trailers = timeout(Duration::from_secs(5), body.frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap()
		.into_trailers()
		.expect("no false sample before an error");
	assert_eq!(trailers["grpc-status"], expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scaler_pushes_a_moved_deadline_without_a_signal_and_preserves_capacity_on_failure() {
	let (_db, store, ws, person) = workspace().await;
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let (shutdown, stop) = watch::channel(false);
	let service = tokio::spawn(serve(store.clone(), Some(listener), None, stop));
	let socket = TcpStream::connect(address).await.unwrap();
	let (mut client, connection) =
		hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
			.await
			.unwrap();
	let driving = tokio::spawn(connection);
	let object = |value: &str| {
		let mut request = ScaledObjectRef::default();
		request
			.scaler_metadata
			.insert("targetSlotsPerWorker".into(), value.into());
		request
	};
	for invalid in ["0", "-1", "1.5"] {
		status(
			rpc(&mut client, "GetMetricSpec", object(invalid)).await,
			"3",
		)
		.await;
	}
	for (request, expected) in [(ScaledObjectRef::default(), 1), (object("4"), 4)] {
		let mut spec = rpc(&mut client, "GetMetricSpec", request).await;
		let specs = message::<GetMetricSpecResponse>(&mut spec)
			.await
			.metric_specs;
		assert_eq!(specs.len(), 1);
		assert_eq!(specs[0].metric_name, "demand_slots");
		assert_eq!(specs[0].target_size, expected);
		assert_eq!(specs[0].target_size_float, expected as f64);
		status(spec, "0").await;
	}

	let upload = test_root(async |outside| {
		store
			.transact(outside, ws, |state, now| {
				state.create_upload(
					person,
					NewUpload {
						file_name: "results.txt".into(),
						media_type: "text/plain".into(),
						total_bytes: 7,
						expires_at: now + chrono::Duration::hours(1),
					},
					now,
				)
			})
			.await
			.unwrap()
	})
	.await;
	let mut stream = rpc(&mut client, "StreamIsActive", object("4")).await;
	assert!(!message::<IsActiveResponse>(&mut stream).await.result);
	let deadline = test_root(async |outside| {
		let deadline = store
			.transact(outside, ws, |state, now| {
				let due = now + chrono::Duration::milliseconds(650);
				state.files.uploads.get_mut(&upload).unwrap().expires_at = due;
				Ok(due)
			})
			.await
			.unwrap();
		assert_eq!(
			store.earliest_deadline(outside).await.unwrap(),
			Some(deadline)
		);
		deadline
	})
	.await;
	let grace =
		(deadline - chrono::Utc::now()).to_std().unwrap_or_default() + Duration::from_secs(1);
	let pushed = timeout(grace, message::<IsActiveResponse>(&mut stream))
		.await
		.unwrap();
	let elapsed = chrono::Utc::now() - deadline;
	eprintln!("deadline_to_activation_ms={}", elapsed.num_milliseconds());
	assert!(
		pushed.result
			&& elapsed >= chrono::Duration::zero()
			&& elapsed <= chrono::Duration::seconds(1),
		"{elapsed:?}"
	);
	let mut active = rpc(&mut client, "IsActive", object("4")).await;
	assert!(message::<IsActiveResponse>(&mut active).await.result);
	status(active, "0").await;
	let mut metrics = rpc(
		&mut client,
		"GetMetrics",
		GetMetricsRequest {
			scaled_object_ref: Some(object("4")),
			metric_name: "demand_slots".into(),
		},
	)
	.await;
	let values = message::<GetMetricsResponse>(&mut metrics)
		.await
		.metric_values;
	assert_eq!(values.len(), 1);
	assert_eq!(values[0].metric_name, "demand_slots");
	assert_eq!(
		(values[0].metric_value, values[0].metric_value_float),
		(1, 1.0)
	);
	status(metrics, "0").await;

	store.pool.close().await;
	status(stream, "14").await;
	status(rpc(&mut client, "IsActive", object("4")).await, "14").await;
	status(
		rpc(&mut client, "GetMetrics", GetMetricsRequest::default()).await,
		"14",
	)
	.await;
	shutdown.send_replace(true);
	service.await.unwrap().unwrap();
	drop(client);
	let _ = driving.await;
}
