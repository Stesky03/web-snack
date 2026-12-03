/// Body of a successful response, decoded to UTF-8.
#[derive(Debug, Clone)]
pub struct Content {
    /// Plain text when the request was for robots.txt.
    pub html: String,
}
