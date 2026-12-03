use std::time::{Duration, SystemTime};

use url::Url;

/// What is known about a response, usable or not.
#[derive(Debug, Clone)]
pub struct Metadata {
    pub url: Url,
    /// Address after redirects.
    pub final_url: Url,
    pub status: u16,
    pub content_type: Option<String>,
    /// Body bytes actually read.
    pub bytes: u64,
    pub elapsed: Duration,
    pub fetched_at: SystemTime,
}
