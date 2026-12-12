//! Intelligent review: exact change capture, structural diffs and decisions.

pub(crate) mod diff;
pub(crate) mod domain;
pub(crate) mod store;

pub(crate) use store::{ReviewRuntime, maintain};
