//! Seed URLs, written by hand: one per line, `#` starts a comment line.

use std::{error::Error, fs};

use url::Url;

pub fn load(path: &str) -> Result<Vec<Url>, Box<dyn Error>> {
    parse(&fs::read_to_string(path)?)
}

fn parse(text: &str) -> Result<Vec<Url>, Box<dyn Error>> {
    let mut urls = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut url = Url::parse(line).map_err(|error| format!("seed {line}: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("seed {line}: must be http or https").into());
        }
        url.set_fragment(None);
        urls.push(url);
    }
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds() {
        let urls = parse("# note\n\n https://a.com/x#y \nhttp://b.com").unwrap();
        let urls: Vec<_> = urls.iter().map(Url::as_str).collect();
        assert_eq!(urls, ["https://a.com/x", "http://b.com/"]);
        assert!(parse("ftp://a.com").is_err());
        assert!(parse("a.com").is_err());
    }
}
