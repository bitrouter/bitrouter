//! Tests of the runtime against scripted models and tools and a journal in
//! memory.

mod checkpoint;
mod controls;
mod crash;
mod history;
mod isolation;
mod journal;
mod proxies;
mod races;
mod random;
mod recovery;
mod repeats;
mod script;
mod state;
mod tools;
mod turn;
mod vectors;
mod writer;

/// Tests report failures as errors, like the code they test.
type TestResult = Result<(), super::model::HostError>;
