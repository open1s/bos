//! Host-neutral OS services shared by every BOS crate that touches the
//! operating system: process-tree ownership, path safety, environment
//! baselines, private files and home-directory resolution.

#![warn(missing_docs)]

pub mod coord;
pub mod durable;
pub mod env;
pub mod fspriv;
pub mod home;
pub mod paths;
pub mod proc;
pub mod programs;
