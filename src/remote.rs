//! Remote addresses, and the GitHub links built from their parts.

use crate::git::CommitId;
use crate::text::Clean;

/// The one host that has links.
const GITHUB_HOST: &str = "github.com";
/// The schemes of addresses that name a host.
const HOST_SCHEMES: [&str; 6] = ["https", "http", "ssh", "git", "git+ssh", "ssh+git"];

/// Where a remote points.
#[derive(Clone, PartialEq, Eq)]
pub enum RemoteAddr {
    /// A repo on a host. The login, if the address had one, is not kept.
    Hosted {
        /// Lowercase, with the port if the address had one.
        host: String,
        /// Who the repo belongs to.
        owner: String,
        /// The repo's name, without `.git`.
        repo: String,
    },
    /// Anything not of the form host/owner/repo, such as a local path. Kept as
    /// written, so it may hold a login: print it through `label`.
    Other(String),
}

/// Written by hand, because `Other` may hold a login.
impl std::fmt::Debug for RemoteAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hosted { host, owner, repo } => f
                .debug_struct("Hosted")
                .field("host", host)
                .field("owner", owner)
                .field("repo", repo)
                .finish(),
            Self::Other(_) => f
                .debug_tuple("Other")
                .field(&self.label().as_str())
                .finish(),
        }
    }
}

impl RemoteAddr {
    /// Reads a URL, or the short SSH form `user@host:owner/repo`.
    pub fn parse(address: &str) -> Self {
        hosted(address).unwrap_or_else(|| Self::Other(address.to_owned()))
    }

    /// `owner/repo`, or the cleaned address.
    pub fn label(&self) -> Clean {
        match self {
            Self::Hosted { owner, repo, .. } => Clean::new(&format!("{owner}/{repo}")),
            Self::Other(address) => Clean::new(address),
        }
    }

    /// Whether both are the same repo on github.com, where HTTPS and SSH
    /// addresses, with any login, are known to name one repo.
    ///
    /// Equality is not enough for any other host: `me@host:a/b` is a path from
    /// the home folder of `me`, and `me@host:/a/b` one from the root, yet both
    /// parse to the same parts.
    pub fn same_github_repo(&self, other: &Self) -> bool {
        matches!(self, Self::Hosted { host, .. } if host == GITHUB_HOST) && self == other
    }

    /// The page for the repo, or for a commit in it. None unless the host is github.com.
    pub fn page(&self, commit: Option<&CommitId>) -> Option<PageUrl> {
        let Self::Hosted { host, owner, repo } = self else {
            return None;
        };
        // Checked again here, because anyone can build a `Hosted` by hand.
        if host != GITHUB_HOST || !is_name(owner) || !is_name(repo) {
            return None;
        }
        let mut url = format!("https://{GITHUB_HOST}/{owner}/{repo}");
        if let Some(commit) = commit {
            url.push_str("/commit/");
            url.push_str(commit.as_str());
        }
        Some(PageUrl(url))
    }
}

/// A https://github.com address built here, never copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageUrl(String);

impl PageUrl {
    /// The full address.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The address as a repo on a host, if it has that form.
fn hosted(address: &str) -> Option<RemoteAddr> {
    let (authority, path) = match address.split_once("://") {
        Some((scheme, rest)) => {
            if !HOST_SCHEMES.contains(&scheme) {
                return None;
            }
            // A `?` or `#` ends the host too, and then no path follows it.
            let (authority, path) = rest.split_at(rest.find(['/', '?', '#'])?);
            // Git decodes a URL before it splits it, so an encoded `/` or `@`
            // would have it connect to another host than the one read here. It
            // does not decode the short form below.
            if authority.contains('%') {
                return None;
            }
            (authority, path.strip_prefix('/')?)
        }
        // The short SSH form. A slash before the colon makes it a local path.
        None => {
            let (authority, path) = address.split_once(':')?;
            if authority.contains('/') {
                return None;
            }
            (authority, path.strip_prefix('/').unwrap_or(path))
        }
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_login, host)| host);
    let path = path.strip_suffix('/').unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    (is_host(host) && is_name(owner) && is_name(repo)).then(|| RemoteAddr::Hosted {
        host: host.to_ascii_lowercase(),
        owner: owner.to_owned(),
        repo: repo.to_owned(),
    })
}

/// Whether this can be a host, with or without a port.
fn is_host(text: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b".-_:[]".contains(&b);
    !text.is_empty() && text.bytes().all(allowed)
}

/// Whether this can be an owner or a repo, and is safe as a part of a link.
fn is_name(text: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    !matches!(text, "" | "." | "..") && text.bytes().all(allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses() {
        let hosted = |h: &str| RemoteAddr::Hosted {
            host: h.into(),
            owner: "example".into(),
            repo: "api".into(),
        };
        for same in [
            "https://github.com/example/api.git",
            "https://github.com/example/api/",
            "https://me:tok@GitHub.com/example/api",
            "git@github.com:example/api.git",
            "ssh://git@github.com/example/api",
        ] {
            assert_eq!(RemoteAddr::parse(same), hosted("github.com"), "{same}");
        }
        assert_eq!(
            RemoteAddr::parse("ssh://git@host:2222/example/api"),
            hosted("host:2222")
        );
        for other in [
            "/srv/api.git",
            "https://host/group/sub/api",
            "https://github.com/example/..",
            "https://github.com/example/a%2e",
            "file:///x/y",
        ] {
            assert_eq!(
                RemoteAddr::parse(other),
                RemoteAddr::Other(other.into()),
                "{other}"
            );
        }
    }

    #[test]
    fn builds_links_only_for_github() {
        let id = CommitId::parse(&"a".repeat(40)).unwrap();
        let api = RemoteAddr::parse("https://me:tok@github.com/example/api.git");
        assert_eq!(
            api.page(None).unwrap().as_str(),
            "https://github.com/example/api"
        );
        assert_eq!(
            api.page(Some(&id)).unwrap().as_str(),
            format!("https://github.com/example/api/commit/{}", id.as_str())
        );
        assert_eq!(api.label().as_str(), "example/api");
        assert_eq!(
            RemoteAddr::parse("git@gitlab.com:example/api").page(None),
            None
        );
        assert_eq!(
            RemoteAddr::Other("https://u:p@h/a/b/c".into())
                .label()
                .as_str(),
            "https://h/a/b/c"
        );
    }

    #[test]
    fn an_encoded_authority_is_not_read_as_a_host() {
        // Git decodes the address before it splits it, so this one connects to
        // example.com and not to github.com.
        let wrong: Vec<_> = ["ssh", "git+ssh", "ssh+git", "https"]
            .into_iter()
            .map(|scheme| format!("{scheme}://example.com%2F@github.com/example/api"))
            .map(|address| (RemoteAddr::parse(&address), address))
            .filter(|(parsed, address)| {
                *parsed != RemoteAddr::Other(address.clone())
                    || parsed.page(None).is_some()
                    || parsed.label().as_str()
                        != address.replace("example.com%2F@github.com", "***")
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_short_address_is_not_decoded() {
        // Git hands the login and host of this form to SSH as written, so an
        // encoded login does not change which host is used.
        for address in [
            "token%2Fsecret@github.com:example/api",
            "example.com%2F@github.com:example/api",
        ] {
            let parsed = RemoteAddr::parse(address);
            let page = parsed.page(None);
            assert_eq!(
                (parsed.label().as_str(), page.as_ref().map(PageUrl::as_str)),
                ("example/api", Some("https://github.com/example/api")),
                "{address}"
            );
            assert!(matches!(parsed, RemoteAddr::Hosted { .. }), "{address}");
        }
        // In the host itself a `%` is still no host.
        let address = "git@git%68ub.com:example/api";
        let parsed = RemoteAddr::parse(address);
        assert_eq!(parsed, RemoteAddr::Other(address.into()));
        assert_eq!(parsed.page(None), None);
    }

    #[test]
    fn builds_no_link_from_unchecked_names() {
        for (owner, repo) in [("..", "api"), ("example", "api?x=1"), ("example", "")] {
            let made_by_hand = RemoteAddr::Hosted {
                host: "github.com".into(),
                owner: owner.into(),
                repo: repo.into(),
            };
            assert_eq!(made_by_hand.page(None), None, "{owner}/{repo}");
        }
    }
}
