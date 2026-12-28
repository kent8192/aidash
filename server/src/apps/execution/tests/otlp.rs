//! Run receiver tests once in the startup suite. SSE imports only the receiver.
#[path = "support/otlp.rs"]
mod receiver;
pub use receiver::OtlpReceiver;

#[cfg(test)]
mod tests {
	use super::OtlpReceiver;
	use opentelemetry_proto::tonic::{
		collector::metrics::v1::ExportMetricsServiceRequest,
		common::v1::{AnyValue, KeyValue, any_value::Value as AttributeValue},
		metrics::v1::{
			Gauge, Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics,
			ScopeMetrics, Sum, metric::Data, number_data_point::Value as NumberValue,
		},
	};
	use prost::Message;
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::TcpStream,
	};

	fn attribute(key: &str, value: &str) -> KeyValue {
		KeyValue {
			key: key.to_owned(),
			value: Some(AnyValue {
				value: Some(AttributeValue::StringValue(value.to_owned())),
			}),
			..Default::default()
		}
	}

	fn request() -> ExportMetricsServiceRequest {
		let gauge = Metric {
			name: "aidash_sse_reconcile_interval_seconds".to_owned(),
			data: Some(Data::Gauge(Gauge {
				data_points: vec![NumberDataPoint {
					value: Some(NumberValue::AsDouble(2.0)),
					..Default::default()
				}],
			})),
			..Default::default()
		};
		let sum = Metric {
			name: "axum_http_requests_total".to_owned(),
			data: Some(Data::Sum(Sum {
				data_points: vec![NumberDataPoint {
					attributes: vec![attribute("status", "200"), attribute("method", "GET")],
					value: Some(NumberValue::AsInt(3)),
					..Default::default()
				}],
				aggregation_temporality: 2,
				is_monotonic: true,
			})),
			..Default::default()
		};
		let histogram = Metric {
			name: "aidash_wait_seconds".to_owned(),
			data: Some(Data::Histogram(Histogram {
				data_points: vec![HistogramDataPoint {
					count: 4,
					sum: Some(1.5),
					bucket_counts: vec![1, 2, 1],
					explicit_bounds: vec![0.5, 1.0],
					..Default::default()
				}],
				aggregation_temporality: 2,
			})),
			..Default::default()
		};
		ExportMetricsServiceRequest {
			resource_metrics: vec![ResourceMetrics {
				scope_metrics: vec![ScopeMetrics {
					metrics: vec![gauge, sum, histogram],
					..Default::default()
				}],
				..Default::default()
			}],
		}
	}

	#[tokio::test]
	async fn renders_gauge_sum_and_histogram_as_prometheus_text() {
		// Arrange
		let receiver = OtlpReceiver::start();
		// Act
		receiver.ingest(&request());
		let text = receiver.render();
		// Assert
		let lines: Vec<_> = text.lines().collect();
		assert!(
			lines.contains(&"aidash_sse_reconcile_interval_seconds 2"),
			"{text}"
		);
		assert!(
			lines.contains(&"axum_http_requests_total{method=\"GET\",status=\"200\"} 3"),
			"{text}"
		);
		for expected in [
			"aidash_wait_seconds_bucket{le=\"0.5\"} 1",
			"aidash_wait_seconds_bucket{le=\"1\"} 3",
			"aidash_wait_seconds_bucket{le=\"+Inf\"} 4",
			"aidash_wait_seconds_sum 1.5",
			"aidash_wait_seconds_count 4",
		] {
			assert!(lines.contains(&expected), "{expected} missing from {text}");
		}
		assert_eq!(receiver.exports(), 1);
	}

	#[tokio::test]
	async fn later_exports_replace_the_series_value() {
		// Arrange
		let receiver = OtlpReceiver::start();
		receiver.ingest(&request());
		let mut next = request();
		let metric = &mut next.resource_metrics[0].scope_metrics[0].metrics[1];
		if let Some(Data::Sum(sum)) = &mut metric.data {
			sum.data_points[0].value = Some(NumberValue::AsInt(5));
		}
		// Act
		receiver.ingest(&next);
		// Assert
		let text = receiver.render();
		let series: Vec<_> = text
			.lines()
			.filter(|line| line.starts_with("axum_http_requests_total{"))
			.collect();
		assert_eq!(
			series,
			[r#"axum_http_requests_total{method="GET",status="200"} 5"#]
		);
	}

	#[tokio::test]
	async fn accepts_protobuf_posts_over_http_and_ignores_traces() {
		// Arrange
		let receiver = OtlpReceiver::start();
		let body = request().encode_to_vec();
		let mut stream = TcpStream::connect(receiver.address).await.unwrap();
		let post = |path: &str, body: &[u8]| {
			let mut bytes = format!(
				"POST {path} HTTP/1.1\r\nhost: localhost\r\ncontent-type: application/x-protobuf\r\ncontent-length: {}\r\n\r\n",
				body.len()
			)
			.into_bytes();
			bytes.extend_from_slice(body);
			bytes
		};
		// Act
		stream
			.write_all(&post("/v1/traces", b"ignored"))
			.await
			.unwrap();
		stream.write_all(&post("/v1/metrics", &body)).await.unwrap();
		stream.shutdown().await.unwrap();
		let mut response = Vec::new();
		stream.read_to_end(&mut response).await.unwrap();
		// Assert
		let response = String::from_utf8_lossy(&response);
		assert_eq!(response.matches("HTTP/1.1 200 OK").count(), 2, "{response}");
		assert!(
			receiver
				.render()
				.contains("aidash_sse_reconcile_interval_seconds 2")
		);
	}
}
