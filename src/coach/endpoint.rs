//! The address and credentials of an HTTP model service. The OpenAI-compatible
//! adapter and Codex's custom provider share this type, so a service is
//! validated, redacted and audited the same way whichever path reaches it.

/// Headers the transports set themselves; configuration may not replace them.
const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "content-type",
    "accept",
    "content-length",
    "host",
];
const MAX_URL_BYTES: usize = 512;
const MAX_KEY_BYTES: usize = 4096;
const MAX_HEADERS: usize = 16;
const MAX_HEADER_VALUE_BYTES: usize = 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    base_url: String,
    api_key: Option<String>,
    headers: Vec<(String, String)>,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<hidden>"))
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Endpoint {
    /// `base_url` is the API root, such as `http://localhost:11434/v1`. An
    /// empty key means none. Header names must be plain tokens and may not
    /// replace the headers a transport sets itself.
    pub fn new<'a>(
        base_url: &str,
        api_key: Option<String>,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, &'static str> {
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        if !(base_url.starts_with("https://") || base_url.starts_with("http://"))
            || base_url.len() > MAX_URL_BYTES
            || base_url
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '"' | '\\'))
        {
            return Err("模型服务地址必须以 http:// 或 https:// 开头。");
        }
        let api_key = api_key
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
        if api_key
            .as_ref()
            .is_some_and(|key| key.len() > MAX_KEY_BYTES || key.chars().any(char::is_control))
        {
            return Err("模型服务密钥无效。");
        }
        let mut checked = Vec::new();
        for (name, value) in headers {
            let (name, value) = (name.trim(), value.trim());
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
                || RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str())
            {
                return Err("模型服务的附加请求头名称无效。");
            }
            if value.is_empty()
                || value.len() > MAX_HEADER_VALUE_BYTES
                || value.chars().any(char::is_control)
            {
                return Err("模型服务的附加请求头内容无效。");
            }
            checked.push((name.to_owned(), value.to_owned()));
        }
        if checked.len() > MAX_HEADERS {
            return Err("模型服务的附加请求头过多。");
        }
        Ok(Self {
            base_url,
            api_key,
            headers: checked,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn is_secure(&self) -> bool {
        self.base_url.starts_with("https://")
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Every secret value, for disk audits and error redaction.
    pub fn secrets(&self) -> Vec<&[u8]> {
        self.api_key
            .iter()
            .map(|key| key.as_bytes())
            .chain(self.headers.iter().map(|(_, value)| value.as_bytes()))
            .collect()
    }

    /// Distinguishes services and credentials without revealing them.
    pub fn identity(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.base_url.as_bytes());
        for secret in self.secrets() {
            hash.update([0]);
            hash.update(secret);
        }
        format!("{:x}", hash.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_keys_and_headers_are_validated_once_for_every_transport() {
        let endpoint = Endpoint::new(
            " https://gateway.example/v1/ ",
            Some("  key  ".into()),
            [("X-Gw-Key", " value ")],
        )
        .unwrap();
        assert_eq!(endpoint.base_url(), "https://gateway.example/v1");
        assert!(endpoint.is_secure());
        assert_eq!(endpoint.api_key(), Some("key"));
        assert_eq!(endpoint.headers(), [("X-Gw-Key".into(), "value".into())]);
        assert_eq!(endpoint.secrets(), [b"key".as_slice(), b"value".as_slice()]);
        assert!(Endpoint::new("http://h/v1", Some("   ".into()), [])
            .unwrap()
            .api_key()
            .is_none());
        for url in ["gateway/v1", "https://a b", "https://x\"y", "ftp://h", ""] {
            assert!(Endpoint::new(url, None, []).is_err(), "{url}");
        }
        assert!(Endpoint::new("http://h", Some("a\nb".into()), []).is_err());
        for (name, value) in [
            ("Authorization", "x"),
            ("content-type", "x"),
            ("Bad Name", "x"),
            ("", "x"),
            ("X-Ok", ""),
            ("X-Ok", "line\nbreak"),
        ] {
            assert!(
                Endpoint::new("http://h", None, [(name, value)]).is_err(),
                "{name}"
            );
        }
        let many: Vec<_> = (0..17).map(|i| format!("X-{i}")).collect();
        assert!(Endpoint::new("http://h", None, many.iter().map(|n| (n.as_str(), "v"))).is_err());
    }

    #[test]
    fn debug_output_and_identity_never_reveal_secrets() {
        let a = Endpoint::new("https://g/v1", Some("secret-one".into()), [("X-K", "hdr")]).unwrap();
        let b = Endpoint::new("https://g/v1", Some("secret-two".into()), [("X-K", "hdr")]).unwrap();
        let shown = format!("{a:?}");
        assert!(!shown.contains("secret-one") && !shown.contains("hdr") && shown.contains("X-K"));
        assert_ne!(a.identity(), b.identity());
        assert!(!a.identity().contains("secret"));
    }
}
