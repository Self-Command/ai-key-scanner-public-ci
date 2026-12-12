//! Parallel-pipeline persistence and coordination primitives.

pub mod bootstrap;
pub mod manual;
pub mod queue;
pub mod report;
pub mod validation;
pub mod validation_worker;

pub use queue::{ClaimedJob, QueueStage, claim, defer_in_tx, fail, finish_in_tx, renew};
