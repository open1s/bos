//! Versioned ACP wire types.
//!
//! Phase 1 targets ACP v1 (stable) only, so the only version module is
//! [`v1`]. A future v2 lives beside it and gets its own mapping layer: the RFC
//! forbids mixing the two lifecycles in one unversioned shape
//! (ADR-ACP-010).

pub(crate) mod v1;
