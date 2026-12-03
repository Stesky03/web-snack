//! `.json` parameters.

use std::{error::Error, fs};

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameters {
    pub user_agent: String,
    /// Downloads at once, of all workers together. The queues hold 10 times
    /// as many URLs.
    pub downloads: usize,
    /// robots.txt addresses of one domain queued or being downloaded. Of its
    /// pages there is only one.
    pub max_pending_per_domain: usize,
    /// Minimum delay between two requests to a domain.
    pub default_delay_ms: u64,
    /// Delay before asking again for an unavailable robots.txt.
    pub unavailable_delay_ms: u64,
    /// Age at which a stored robots.txt is requested again.
    pub robots_max_age_ms: u64,
    /// A host is dropped after this many unavailable answers in a row.
    pub max_robots_tries: u32,
    pub timeout_ms: u64,
    pub max_body_bytes: u64,
    /// The crawl stops when the files folder reaches this size.
    pub max_files_bytes: u64,
    /// Delay after the first failure of a page. Doubles at each failure.
    pub retry_delay_ms: u64,
    /// A page is given up after this many failures.
    pub max_failures: u32,
    pub share: Share,
    pub weights: Weights,
}

impl Parameters {
    /// The same parameters with the share of `downloads` of one worker.
    pub fn for_worker(&self, worker: usize, workers: usize) -> Self {
        let extra = usize::from(worker < self.downloads % workers);
        let downloads = (self.downloads / workers + extra).max(1);
        Self {
            downloads,
            ..self.clone()
        }
    }

    /// Most URLs the Scheduler holds, queued or being downloaded.
    pub fn queue_limit(&self) -> usize {
        self.downloads * 10
    }
}

/// How the sites share the queue, see `LINK_GENERATOR.md`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Share {
    /// Weight of the delay of a site.
    pub delay: f64,
    /// Weight of the time of a request.
    pub response: f64,
    /// Weight of the time since the last visit. Keep it small.
    pub wait: f64,
    /// Head start of a site that is new or back from having no pages.
    pub new_bonus_ms: f64,
}

impl Default for Share {
    fn default() -> Self {
        Self { delay: 1.0, response: 1.0, wait: 0.0, new_bonus_ms: 10_000.0 }
    }
}

/// Weights of the score terms, see `SCORE.md`. Only `aging` is used so far.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    pub delay: f64,
    pub path_length: f64,
    /// Multiplier on the waiting time of a URL.
    pub aging: f64,
    pub serve_time: f64,
    pub errors: f64,
    pub content_size: f64,
}

pub fn load(path: &str) -> Result<Parameters, Box<dyn Error>> {
    let parameters: Parameters = serde_json::from_str(&fs::read_to_string(path)?)?;
    if parameters.user_agent.is_empty() {
        return Err("user_agent is empty".into());
    }
    if parameters.max_files_bytes == 0 {
        return Err("max_files_bytes must not be 0".into());
    }
    if parameters.timeout_ms == 0 || parameters.max_body_bytes == 0 {
        return Err("timeout_ms and max_body_bytes must not be 0".into());
    }
    if parameters.downloads == 0 || parameters.max_pending_per_domain == 0 {
        return Err("downloads and max_pending_per_domain must not be 0".into());
    }
    if parameters.robots_max_age_ms == 0 {
        return Err("robots_max_age_ms must not be 0".into());
    }
    if parameters.max_robots_tries == 0 {
        return Err("max_robots_tries must not be 0".into());
    }
    let share = &parameters.share;
    if [share.delay, share.response, share.wait, share.new_bonus_ms].iter().any(|w| *w < 0.0) {
        return Err("the values of share must not be negative".into());
    }
    if parameters.weights.aging < 0.0 {
        return Err("aging must not be negative".into());
    }
    Ok(parameters)
}

/// A `.json` list of strings: the blacklist and the tracking parameters.
pub fn load_list(path: &str) -> Result<Vec<String>, Box<dyn Error>> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Small values for the tests of other files.
    pub fn small() -> Parameters {
        Parameters {
            user_agent: "test".into(),
            downloads: 8,
            max_pending_per_domain: 10,
            default_delay_ms: 50,
            unavailable_delay_ms: 200,
            robots_max_age_ms: 86_400_000,
            max_robots_tries: 3,
            timeout_ms: 500,
            max_body_bytes: 10,
            max_files_bytes: 1_000_000,
            retry_delay_ms: 1000,
            max_failures: 3,
            share: Share::default(),
            weights: Weights {
                aging: 1.0,
                ..Weights::default()
            },
        }
    }

    #[test]
    fn downloads_are_shared() {
        let mut parameters = small();
        parameters.downloads = 10;
        let share = |n| (0..n).map(|i| parameters.for_worker(i, n).downloads).collect::<Vec<_>>();
        assert_eq!(share(4), [3, 3, 2, 2]);
        assert_eq!(share(1), [10]);
        assert_eq!(share(12), [1; 12]);
    }

    #[test]
    fn the_real_file_loads() {
        load("parameters.json").unwrap();
    }
}
