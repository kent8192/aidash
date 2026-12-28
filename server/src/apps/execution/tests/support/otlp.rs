//! In-test OTLP/HTTP receiver for process-level metrics assertions.
//!
//! A spawned `aidash` process exports metrics with OTLP HTTP/protobuf to
//! `POST <endpoint>/v1/metrics`. This receiver keeps the latest value per
//! (metric name, attributes) and renders it as Prometheus text exposition so
//! assertions can match `name{label="value"} 1` lines. Exports are periodic, so
//! callers poll with [`OtlpReceiver::wait_until`] or take a [`OtlpReceiver::fresh`]
//! snapshot instead of reading instantly.
#![allow(dead_code)]
use flate2::read::GzDecoder;
use opentelemetry_proto::tonic::{
	collector::metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse},
	common::v1::{KeyValue, any_value::Value as AttributeValue},
	metrics::v1::{metric::Data, number_data_point::Value as NumberValue},
};
use prost::Message;
use std::{
	collections::BTreeMap,
	io::Read,
	net::SocketAddr,
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	task::JoinHandle,
};

/// The latest exported value of one (name, attributes) series.
#[derive(Clone, Debug, PartialEq)]
enum Series {
	/// Gauge value or cumulative monotonic sum.
	Number(f64),
	Histogram {
		count: u64,
		sum: f64,
		bounds: Vec<f64>,
		/// Per-bucket (non-cumulative) counts, one more than `bounds`.
		buckets: Vec<u64>,
	},
}

#[derive(Default)]
struct Store {
	/// Keyed by (metric name, rendered `k="v",...` label list sorted by key).
	series: BTreeMap<(String, String), Series>,
	/// Number of accepted `/v1/metrics` exports.
	exports: u64,
}

pub struct OtlpReceiver {
	pub(super) address: SocketAddr,
	store: Arc<Mutex<Store>>,
	task: JoinHandle<()>,
}

impl Drop for OtlpReceiver {
	fn drop(&mut self) {
		self.task.abort();
	}
}

impl OtlpReceiver {
	/// Binds `127.0.0.1:0` and serves until dropped. Must run inside a Tokio runtime.
	pub fn start() -> Self {
		// The spawned child process connects over real TCP; an in-process
		// stand-in cannot exercise its exporter.
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		listener.set_nonblocking(true).unwrap();
		let address = listener.local_addr().unwrap();
		let listener = TcpListener::from_std(listener).unwrap();
		let store = Arc::new(Mutex::new(Store::default()));
		let task = tokio::spawn(serve(listener, store.clone()));
		Self {
			address,
			store,
			task,
		}
	}

	/// Value for `OTEL_EXPORTER_OTLP_ENDPOINT`.
	pub fn endpoint(&self) -> String {
		format!("http://{}", self.address)
	}

	/// Environment that points a spawned process at this receiver with a short export period.
	pub fn environment(&self) -> [(&'static str, String); 3] {
		[
			("OTEL_EXPORTER_OTLP_ENDPOINT", self.endpoint()),
			("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf".to_owned()),
			("OTEL_METRIC_EXPORT_INTERVAL", "200".to_owned()),
		]
	}

	/// Number of metric exports received so far.
	pub fn exports(&self) -> u64 {
		self.store.lock().unwrap().exports
	}

	/// Applies one decoded export, replacing the latest value of each series.
	pub fn ingest(&self, request: &ExportMetricsServiceRequest) {
		let mut store = self.store.lock().unwrap();
		ingest(&mut store, request);
	}

	/// Latest metrics as Prometheus text exposition lines.
	pub fn render(&self) -> String {
		render(&self.store.lock().unwrap())
	}

	/// Polls until `predicate` accepts the rendered text; `Err` carries the last text on timeout.
	pub async fn wait_until(
		&self,
		predicate: impl Fn(&str) -> bool,
		timeout: Duration,
	) -> Result<String, String> {
		let deadline = tokio::time::Instant::now() + timeout;
		loop {
			let text = self.render();
			if predicate(&text) {
				return Ok(text);
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(text);
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	}

	/// A snapshot that reflects process state at call time: waits for two more
	/// exports (the first may have been collected before the call) and renders.
	pub async fn fresh(&self) -> String {
		let target = self.exports() + 2;
		let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
		while self.exports() < target {
			assert!(
				tokio::time::Instant::now() < deadline,
				"the process exported no metrics to {} within 15 s; last metrics: {}",
				self.endpoint(),
				self.render()
			);
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		self.render()
	}
}

fn attribute_text(value: &Option<AttributeValue>) -> String {
	match value {
		Some(AttributeValue::StringValue(text)) => text.clone(),
		Some(AttributeValue::IntValue(number)) => number.to_string(),
		Some(AttributeValue::BoolValue(flag)) => flag.to_string(),
		Some(AttributeValue::DoubleValue(number)) => number.to_string(),
		_ => String::new(),
	}
}

fn escape(text: &str) -> String {
	text.replace('\\', "\\\\")
		.replace('"', "\\\"")
		.replace('\n', "\\n")
}

/// Renders attributes as `k="v",k2="v2"` sorted by key.
fn labels(attributes: &[KeyValue]) -> String {
	let mut pairs: Vec<(&str, String)> = attributes
		.iter()
		.map(|pair| {
			(
				pair.key.as_str(),
				attribute_text(&pair.value.as_ref().and_then(|any| any.value.clone())),
			)
		})
		.collect();
	pairs.sort();
	pairs
		.iter()
		.map(|(key, value)| format!("{key}=\"{}\"", escape(value)))
		.collect::<Vec<_>>()
		.join(",")
}

fn ingest(store: &mut Store, request: &ExportMetricsServiceRequest) {
	store.exports += 1;
	let metrics = request
		.resource_metrics
		.iter()
		.flat_map(|resource| &resource.scope_metrics)
		.flat_map(|scope| &scope.metrics);
	for metric in metrics {
		let number_points = match &metric.data {
			Some(Data::Gauge(gauge)) => Some(&gauge.data_points),
			Some(Data::Sum(sum)) => Some(&sum.data_points),
			_ => None,
		};
		if let Some(points) = number_points {
			for point in points {
				let value = match point.value {
					Some(NumberValue::AsDouble(value)) => value,
					Some(NumberValue::AsInt(value)) => value as f64,
					None => continue,
				};
				store.series.insert(
					(metric.name.clone(), labels(&point.attributes)),
					Series::Number(value),
				);
			}
		}
		if let Some(Data::Histogram(histogram)) = &metric.data {
			for point in &histogram.data_points {
				store.series.insert(
					(metric.name.clone(), labels(&point.attributes)),
					Series::Histogram {
						count: point.count,
						sum: point.sum.unwrap_or(0.0),
						bounds: point.explicit_bounds.clone(),
						buckets: point.bucket_counts.clone(),
					},
				);
			}
		}
	}
}

fn line(name: &str, labels: &str, extra: Option<String>, value: impl std::fmt::Display) -> String {
	let all = match (labels.is_empty(), extra) {
		(true, None) => String::new(),
		(true, Some(extra)) => format!("{{{extra}}}"),
		(false, None) => format!("{{{labels}}}"),
		(false, Some(extra)) => format!("{{{labels},{extra}}}"),
	};
	format!("{name}{all} {value}")
}

fn render(store: &Store) -> String {
	let mut lines = Vec::new();
	for ((name, labels), series) in &store.series {
		match series {
			Series::Number(value) => lines.push(line(name, labels, None, value)),
			Series::Histogram {
				count,
				sum,
				bounds,
				buckets,
			} => {
				let mut cumulative = 0;
				for (index, bucket) in buckets.iter().enumerate() {
					cumulative += bucket;
					let le = bounds
						.get(index)
						.map_or("+Inf".to_owned(), |bound| bound.to_string());
					lines.push(line(
						&format!("{name}_bucket"),
						labels,
						Some(format!("le=\"{le}\"")),
						cumulative,
					));
				}
				lines.push(line(&format!("{name}_sum"), labels, None, sum));
				lines.push(line(&format!("{name}_count"), labels, None, count));
			}
		}
	}
	let mut text = lines.join("\n");
	text.push('\n');
	text
}

async fn serve(listener: TcpListener, store: Arc<Mutex<Store>>) {
	loop {
		let Ok((stream, _)) = listener.accept().await else {
			continue;
		};
		tokio::spawn(connection(stream, store.clone()));
	}
}

struct HttpRequest {
	method: String,
	path: String,
	gzip: bool,
	body: Vec<u8>,
}

async fn fill(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<()> {
	let mut chunk = [0u8; 16 * 1024];
	let read = stream.read(&mut chunk).await.ok()?;
	if read == 0 {
		return None;
	}
	buffer.extend_from_slice(&chunk[..read]);
	Some(())
}

/// Consumes one CRLF-terminated line (without the terminator).
async fn read_line(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<String> {
	loop {
		if let Some(end) = buffer.windows(2).position(|pair| pair == b"\r\n") {
			let line = String::from_utf8_lossy(&buffer[..end]).into_owned();
			buffer.drain(..end + 2);
			return Some(line);
		}
		fill(stream, buffer).await?;
	}
}

async fn read_exact(
	stream: &mut TcpStream,
	buffer: &mut Vec<u8>,
	length: usize,
) -> Option<Vec<u8>> {
	while buffer.len() < length {
		fill(stream, buffer).await?;
	}
	Some(buffer.drain(..length).collect())
}

async fn read_request(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<HttpRequest> {
	let request_line = read_line(stream, buffer).await?;
	let mut parts = request_line.split_whitespace();
	let method = parts.next()?.to_owned();
	let path = parts.next()?.to_owned();
	let mut length = 0usize;
	let mut chunked = false;
	let mut gzip = false;
	loop {
		let header = read_line(stream, buffer).await?;
		if header.is_empty() {
			break;
		}
		let (name, value) = header.split_once(':')?;
		let value = value.trim().to_ascii_lowercase();
		match name.trim().to_ascii_lowercase().as_str() {
			"content-length" => length = value.parse().ok()?,
			"transfer-encoding" => chunked = value.contains("chunked"),
			"content-encoding" => gzip = value.contains("gzip"),
			_ => {}
		}
	}
	let body = if chunked {
		let mut body = Vec::new();
		loop {
			let size_line = read_line(stream, buffer).await?;
			let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
			if size == 0 {
				// Consume optional trailers up to the blank line.
				while !read_line(stream, buffer).await?.is_empty() {}
				break;
			}
			body.extend(read_exact(stream, buffer, size).await?);
			read_exact(stream, buffer, 2).await?; // chunk-terminating CRLF
		}
		body
	} else {
		read_exact(stream, buffer, length).await?
	};
	Some(HttpRequest {
		method,
		path,
		gzip,
		body,
	})
}

async fn connection(mut stream: TcpStream, store: Arc<Mutex<Store>>) {
	let mut buffer = Vec::new();
	while let Some(request) = read_request(&mut stream, &mut buffer).await {
		let (status, body) = respond(&store, &request);
		let head = format!(
			"HTTP/1.1 {status}\r\ncontent-type: application/x-protobuf\r\ncontent-length: {}\r\n\r\n",
			body.len()
		);
		if stream.write_all(head.as_bytes()).await.is_err()
			|| stream.write_all(&body).await.is_err()
		{
			return;
		}
	}
}

fn respond(store: &Mutex<Store>, request: &HttpRequest) -> (&'static str, Vec<u8>) {
	if request.method != "POST" {
		return ("405 Method Not Allowed", Vec::new());
	}
	match request.path.as_str() {
		"/v1/metrics" => {
			let bytes = if request.gzip {
				let mut plain = Vec::new();
				if GzDecoder::new(request.body.as_slice())
					.read_to_end(&mut plain)
					.is_err()
				{
					return ("400 Bad Request", Vec::new());
				}
				plain
			} else {
				request.body.clone()
			};
			match ExportMetricsServiceRequest::decode(bytes.as_slice()) {
				Ok(decoded) => {
					ingest(&mut store.lock().unwrap(), &decoded);
					(
						"200 OK",
						ExportMetricsServiceResponse::default().encode_to_vec(),
					)
				}
				Err(_) => ("400 Bad Request", Vec::new()),
			}
		}
		// Traces and logs are accepted and ignored.
		"/v1/traces" | "/v1/logs" => ("200 OK", Vec::new()),
		_ => ("404 Not Found", Vec::new()),
	}
}
