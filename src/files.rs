//! Pages on disk: `<root>/<domain>/<hash of the URL>.html`.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use url::Url;

use crate::{
    content::Content,
    domain::{domain_name, hash},
};

pub struct Files {
    root: PathBuf,
}

impl Files {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Saves a page, replacing an older copy. Returns its path in the root and
    /// the bytes by which the root has grown.
    pub fn save(&self, url: &Url, content: &Content) -> io::Result<(PathBuf, u64)> {
        // Without the dots a host like ".." cannot leave the root.
        let domain = domain_name(url.host_str().unwrap_or_default()).trim_matches('.');
        let path = Path::new(domain).join(format!("{:016x}.html", hash(url.as_str())));

        fs::create_dir_all(self.root.join(domain))?;
        // A crash leaves the old copy or the new one, never half of it.
        let target = self.root.join(&path);
        let old = fs::metadata(&target).map_or(0, |file| file.len());
        let unfinished = target.with_extension("tmp");
        fs::write(&unfinished, &content.html)?;
        fs::rename(unfinished, target)?;
        // Never negative, so the counted size only grows.
        Ok((path, (content.html.len() as u64).saturating_sub(old)))
    }

    /// Total size of the files in the root. Reads every folder.
    pub fn size(&self) -> io::Result<u64> {
        if !self.root.exists() {
            return Ok(0);
        }
        let mut bytes = 0;
        for domain in fs::read_dir(&self.root)? {
            let domain = domain?;
            if !domain.file_type()?.is_dir() {
                bytes += domain.metadata()?.len();
                continue;
            }
            for file in fs::read_dir(domain.path())? {
                bytes += file?.metadata()?.len();
            }
        }
        Ok(bytes)
    }

    /// Reads back the text of a saved page.
    pub fn load(&self, path: &Path) -> io::Result<Content> {
        let html = fs::read_to_string(self.root.join(path))?;
        Ok(Content { html })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A new folder, deleted at the end of the test.
    pub struct TestFolder(pub PathBuf);

    impl TestFolder {
        pub fn new(name: &str) -> Self {
            let name = format!("web-snack-{}-{name}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn page(html: &str) -> Content {
        Content { html: html.into() }
    }

    #[test]
    fn save_and_load() {
        let folder = TestFolder::new("save");
        let files = Files::new(&folder.0);
        let url = Url::parse("https://blog.a.co.uk/x?y=1").unwrap();
        let text = "<p>perché</p>".repeat(1000);
        let (path, grown) = files.save(&url, &page(&text)).unwrap();
        assert_eq!(grown, text.len() as u64);
        assert_eq!(files.size().unwrap(), grown);
        assert!(path.starts_with("a.co.uk") && path.to_str().unwrap().ends_with(".html"));
        assert_eq!(files.load(&path).unwrap().html, text);
        assert_eq!(fs::read_to_string(folder.0.join(&path)).unwrap(), text);

        // Saving again replaces it and leaves nothing else behind.
        assert_eq!(files.save(&url, &page("new")).unwrap(), (path.clone(), 0));
        assert_eq!(files.size().unwrap(), 3);
        assert_eq!(files.load(&path).unwrap().html, "new");
        assert_eq!(fs::read_dir(folder.0.join("a.co.uk")).unwrap().count(), 1);
    }

    #[test]
    fn different_pages_have_different_files() {
        let folder = TestFolder::new("different");
        let files = Files::new(&folder.0);
        assert_eq!(files.size().unwrap(), 0);
        let save = |url| files.save(&Url::parse(url).unwrap(), &page("x")).unwrap().0;
        assert_ne!(save("http://a.com/1"), save("http://a.com/2"));
        assert_ne!(save("http://x.a.com/"), save("http://y.a.com/"));
    }

    #[test]
    fn files_stay_in_the_root() {
        let folder = TestFolder::new("root");
        let files = Files::new(folder.0.join("inside"));
        for url in ["http://../x", "http://./x", "http://[::1]/x"] {
            // Some of these may already be refused as URLs.
            let Ok(url) = Url::parse(url) else { continue };
            let (path, _) = files.save(&url, &page("x")).unwrap();
            assert!(!path.to_str().unwrap().contains(".."));
        }
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
    }
}
