use std::path::PathBuf;

use crate::synth_data::SynthData;

/// The little that is kept for a single URL.
#[derive(Debug, Clone)]
pub struct Page {
    /// `None`: found but not fetched yet.
    pub result: Option<PageResult>,
}

#[derive(Debug, Clone)]
pub enum PageResult {
    /// `path` is the compressed file, written before this row.
    Ok { path: PathBuf, synth_data: SynthData },
    RequestFailure,
    NetworkError,
}
