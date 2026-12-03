use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// A domain is ready when `now >= at + delay`.
#[derive(Debug, Clone, Copy)]
pub struct LastRequest {
    pub at: Instant,
    pub delay: Duration,
}

/// Keyed by registrable domain. No entry means ready.
pub type LastRequests = HashMap<String, LastRequest>;
