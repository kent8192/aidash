//! Workload-authenticated connections for transient notifications.
pub mod bus;
pub mod connection;
pub mod signals;

pub use bus::{DEFAULT_BATCH_WINDOW, SignalBus, SignalDriver, SignalRole};
pub use signals::{
	DemandChangedSignal, EnforcementCause, EnforcementSignal, MAX_SIGNAL_BYTES, NoticePriority,
	RunNewsSignal, SignalScope, WORK_QUEUE_GROUP, WakeEvent, WorkReadySignal,
};
