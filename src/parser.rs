//! Parser: finds the links of a page.

use std::collections::HashSet;

use scraper::{Html, Selector};
use url::Url;

use crate::{content::Content, links::Links};

/// The addresses in `<a href>`, in page order, each once. Filtering them is up
/// to the Link-Generator. An `href` that is not a valid address is skipped.
pub fn parse(content: &Content, url: &Url) -> Links {
    let html = Html::parse_document(&content.html);
    let hrefs = |selector| {
        let selector = Selector::parse(selector).expect("valid selector");
        let elements: Vec<_> = html.select(&selector).collect();
        elements.into_iter().filter_map(|element| element.attr("href"))
    };

    // `<base href>` replaces the address that links are relative to.
    let base = hrefs("base[href]").next().and_then(|href| url.join(href).ok());
    let base = base.as_ref().unwrap_or(url);

    let mut seen = HashSet::new();
    hrefs("a[href]")
        .filter_map(|href| base.join(href).ok())
        .filter(|link| seen.insert(link.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links(html: &str) -> Vec<String> {
        let content = Content { html: html.into() };
        let url = Url::parse("https://a.com/dir/page?x=1").unwrap();
        parse(&content, &url).into_iter().map(String::from).collect()
    }

    #[test]
    fn relative_and_absolute() {
        let html = "<a href='b'>1</a><a href=/c>2</a><A HREF='//b.com/d'>3</A>\
                    <a href='?y=2'>4</a><a href='http://c.com'>5</a>";
        assert_eq!(
            links(html),
            [
                "https://a.com/dir/b",
                "https://a.com/c",
                "https://b.com/d",
                "https://a.com/dir/page?y=2",
                "http://c.com/",
            ]
        );
    }

    #[test]
    fn base_is_respected() {
        let html = "<head><base href='/other/'><base href='/no/'></head><a href='b'>1</a>";
        assert_eq!(links(html), ["https://a.com/other/b"]);
    }

    #[test]
    fn repeated_invalid_and_missing_links() {
        let html = "<a href='/b'>1</a><a href='/b'>2</a><a href='http://['>3</a><a>4</a>\
                    <link href='/style.css'><!-- <a href='/hidden'></a> -->";
        assert_eq!(links(html), ["https://a.com/b"]);
    }

    #[test]
    fn entities_and_broken_html() {
        assert_eq!(links("<div><a href='/b?x=1&amp;y=2'><p>"), ["https://a.com/b?x=1&y=2"]);
        assert!(links("").is_empty());
        assert!(links("\u{0}<<<a href").is_empty());
    }
}
