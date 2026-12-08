//! `Link` header fields (RFC 8288): the ICE servers of RFC 9725 section 4.6 and the protocol
//! extensions of section 4.9.
//!
//! ```text
//! Link: <stun:stun.example.net>; rel="ice-server"
//! Link: <turn:turn.example.net?transport=udp>; rel="ice-server";
//!       username="user"; credential="myPassword"
//! ```

use http::HeaderMap;

/// A STUN or TURN server a WHIP / WHEP endpoint gives its client.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IceServer {
    /// The server URI (`stun:`, `stuns:`, `turn:`, `turns:`; RFC 7064, RFC 7065).
    pub url: String,
    /// The TURN username.
    pub username: Option<String>,
    /// The TURN long-term password (RFC 8489 section 9.2).
    pub credential: Option<String>,
}

impl IceServer {
    /// A server without credentials (a STUN server).
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    /// A TURN server with its username and password.
    pub fn with_credentials(
        url: impl Into<String>,
        username: impl Into<String>,
        credential: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            username: Some(username.into()),
            credential: Some(credential.into()),
        }
    }

    /// The `Link` field value: `<url>; rel="ice-server"`, then `username` and `credential` when
    /// set. RFC 9725 names only `credential-type`'s default (a password), so it is not written.
    pub fn link_value(&self) -> String {
        let mut out = Link {
            target: self.url.clone(),
            params: vec![("rel".to_owned(), crate::ICE_SERVER_REL.to_owned())],
        };
        if let Some(username) = &self.username {
            out.params.push(("username".to_owned(), username.clone()));
        }
        if let Some(credential) = &self.credential {
            out.params
                .push(("credential".to_owned(), credential.clone()));
        }
        out.value()
    }

    /// The ICE servers among `links`: those whose `rel` is `ice-server`.
    pub fn from_links(links: &[Link]) -> Vec<Self> {
        links
            .iter()
            .filter(|l| l.has_rel(crate::ICE_SERVER_REL))
            .map(|l| Self {
                url: l.target.clone(),
                username: l.param("username").map(str::to_owned),
                credential: l.param("credential").map(str::to_owned),
            })
            .collect()
    }
}

/// One link of a `Link` field: its target and its parameters, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The target URI, without the angle brackets.
    pub target: String,
    /// The parameters (`rel`, `username`, ...), names in lower case, values unquoted.
    pub params: Vec<(String, String)>,
}

impl Link {
    /// A link to `target` with relation `rel`.
    pub fn new(target: impl Into<String>, rel: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            params: vec![("rel".to_owned(), rel.into())],
        }
    }

    /// The value of parameter `name` (the first one: RFC 8288 section 3.3 ignores later `rel`s).
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Whether the link's `rel` names `relation` (a space-separated list, compared without
    /// case for registered relation types: RFC 8288 section 3.3).
    pub fn has_rel(&self, relation: &str) -> bool {
        self.param("rel").is_some_and(|rel| {
            rel.split_ascii_whitespace()
                .any(|r| r.eq_ignore_ascii_case(relation))
        })
    }

    /// The field value: `<target>; name="value"...`. A value is quoted, with `"` and `\`
    /// escaped (RFC 9110 section 5.6.4).
    pub fn value(&self) -> String {
        let mut out = format!("<{}>", self.target);
        for (name, value) in &self.params {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            out.push_str(&format!("; {name}=\"{escaped}\""));
        }
        out
    }

    /// Reads every link of every `Link` field of `headers`. Links that do not parse are
    /// skipped (a client "MUST ignore any Link target attribute with an unknown rel", RFC 9725
    /// section 4.9; one it cannot read is treated alike).
    pub fn from_headers(headers: &HeaderMap) -> Vec<Self> {
        headers
            .get_all(http::header::LINK)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(Self::parse_field)
            .collect()
    }

    /// Reads one `Link` field value: comma-separated links (RFC 8288 section 3), a comma inside
    /// `<...>` or a quoted string not separating.
    pub fn parse_field(field: &str) -> Vec<Self> {
        split_outside(field, ',')
            .into_iter()
            .filter_map(|item| Self::parse(&item))
            .collect()
    }

    /// Reads one link: `<target>` then `; name=value` or `; name="value"` parameters.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let rest = text.strip_prefix('<')?;
        let end = rest.find('>')?;
        let target = rest[..end].trim().to_owned();
        let mut params = vec![];
        for param in split_outside(&rest[end + 1..], ';') {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            let (name, value) = match param.split_once('=') {
                Some((n, v)) => (n.trim(), unquote(v.trim())?),
                None => (param, String::new()),
            };
            params.push((name.to_ascii_lowercase(), value));
        }
        Some(Self { target, params })
    }
}

/// Splits `text` at `separator` where it is outside `<...>` and outside a quoted string.
fn split_outside(text: &str, separator: char) -> Vec<String> {
    let mut out = vec![];
    let mut current = String::new();
    let (mut in_quotes, mut in_angle, mut escaped) = (false, false, false);
    for c in text.chars() {
        if in_quotes {
            current.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quotes = false;
            }
            continue;
        }
        match c {
            '"' => in_quotes = true,
            '<' => in_angle = true,
            '>' => in_angle = false,
            c if c == separator && !in_angle => {
                out.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

/// A parameter value: a quoted string with its escapes undone, or a token as it is. `None` for
/// an unterminated quoted string.
fn unquote(value: &str) -> Option<String> {
    let Some(inner) = value.strip_prefix('"') else {
        return Some(value.to_owned());
    };
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            '"' => return Some(out),
            c => out.push(c),
        }
    }
    None
}
