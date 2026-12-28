//! Run receiver tests once in the startup suite. SSE imports only the receiver.
pub use aidash_server_test_support::otlp::OtlpReceiver;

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
}
