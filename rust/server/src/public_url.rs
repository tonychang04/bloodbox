//! The addresses of the website and of shared ports.

use std::str::FromStr;

/// The address people use to open the website, such as `https://sandboxes.example.com`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    pub(crate) https: bool,
    pub(crate) host: String,
}

impl PublicUrl {
    /// Whether nobody on the way can read what's sent there.
    pub(crate) fn is_private(&self) -> bool {
        let name = self.host.split(':').next().unwrap_or_default();
        self.https || name == "localhost" || name.ends_with(".localhost") || name == "127.0.0.1"
    }

    /// Whether this is `other` or one of its subdomains.
    pub(crate) fn is_below(&self, other: &Self) -> bool {
        let name = |url: &Self| url.host.split(':').next().unwrap_or_default().to_owned();
        format!(".{}", name(self)).ends_with(&format!(".{}", name(other)))
    }
}

impl FromStr for PublicUrl {
    type Err = &'static str;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        let problem = "must look like https://sandboxes.example.com";
        let (scheme, host) = url.split_once("://").ok_or(problem)?;
        let host = host.trim_end_matches('/').to_ascii_lowercase();
        // Browsers leave out the usual port.
        let usual_port = if scheme == "https" { ":443" } else { ":80" };
        let host = host.strip_suffix(usual_port).unwrap_or(&host).to_owned();
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b".-:".contains(&byte);
        if !matches!(scheme, "http" | "https") || host.is_empty() || !host.bytes().all(allowed) {
            return Err(problem);
        }
        let (name, port) = host.split_once(':').unwrap_or((&host, "1"));
        if name.is_empty() || !port.parse::<u16>().is_ok_and(|port| port > 0) {
            return Err(problem);
        }
        Ok(Self {
            https: scheme == "https",
            host,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_addresses_are_accepted() {
        for (url, host) in [
            ("https://box.test:443", "box.test"),
            ("http://box.test:80", "box.test"),
            ("https://box.test:8443", "box.test:8443"),
        ] {
            let parsed = url.parse::<PublicUrl>().map(|url| url.host);
            assert_eq!(parsed.as_deref(), Ok(host));
        }
        for bad in [
            "box.example.com",
            "ftp://box",
            "https://",
            "https://a/b",
            "https://a@b",
            "https://a:b",
            "https://a:0",
            "https://:443",
            "https://a:99999",
        ] {
            assert!(bad.parse::<PublicUrl>().is_err(), "{bad}");
        }
    }
}
