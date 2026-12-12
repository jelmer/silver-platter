//! Version control system (VCS) support.
use breezyshim::branch::GenericBranch;
use breezyshim::controldir::{open_containing_from_transport, open_from_transport};
use breezyshim::error::Error as BrzError;
use breezyshim::urlutils::{escape_utf8, unescape_utf8};
use breezyshim::{
    get_transport, join_segment_parameters, split_segment_parameters, try_split_segment_parameters,
    Branch, Transport,
};

#[derive(Debug)]
/// Errors that can occur when opening a branch.
pub enum BranchOpenError {
    /// The VCS is not supported.
    Unsupported {
        /// The URL of the branch.
        url: url::Url,
        /// A description of the error.
        description: String,
        /// The VCS that is not supported.
        vcs: Option<String>,
    },
    /// The branch is missing.
    Missing {
        /// The URL of the branch.
        url: url::Url,

        /// A description of the error.
        description: String,
    },
    /// The branch is rate limited.
    RateLimited {
        /// The URL of the branch.
        url: url::Url,

        /// A description of the error.
        description: String,

        /// The time to wait before retrying.
        retry_after: Option<f64>,
    },
    /// The branch is unavailable.
    Unavailable {
        /// The URL of the branch.
        url: url::Url,

        /// A description of the error.
        description: String,
    },
    /// The branch is temporarily unavailable.
    TemporarilyUnavailable {
        /// The URL of the branch.
        url: url::Url,

        /// A description of the error.
        description: String,
    },

    /// An error occurred.
    Other(String),
}

impl std::fmt::Display for BranchOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            BranchOpenError::Unsupported {
                url,
                description,
                vcs,
            } => write!(
                f,
                "Unsupported VCS for {}: {} ({})",
                url,
                description,
                vcs.as_deref().unwrap_or("unknown")
            ),
            BranchOpenError::Missing { url, description } => {
                write!(f, "Missing branch {}: {}", url, description)
            }
            BranchOpenError::RateLimited {
                url,
                description,
                retry_after,
            } => write!(
                f,
                "Rate limited {}: {} (retry after: {:?})",
                url, description, retry_after
            ),
            BranchOpenError::Unavailable { url, description } => {
                write!(f, "Unavailable {}: {}", url, description)
            }
            BranchOpenError::TemporarilyUnavailable { url, description } => {
                write!(f, "Temporarily unavailable {}: {}", url, description)
            }
            BranchOpenError::Other(e) => write!(f, "Error: {}", e),
        }
    }
}

impl BranchOpenError {
    /// Build a `RateLimited` error, reading the delay from the `Retry-After` header.
    fn rate_limited(
        url: url::Url,
        e: &BrzError,
        headers: &std::collections::HashMap<String, String>,
    ) -> Self {
        if let Some(retry_after) = headers.get("Retry-After") {
            match retry_after.parse::<f64>() {
                Ok(retry_after) => {
                    return Self::RateLimited {
                        url,
                        description: e.to_string(),
                        retry_after: Some(retry_after),
                    };
                }
                Err(e) => {
                    log::warn!("Unable to parse retry-after header: {}", retry_after);
                    return Self::RateLimited {
                        url,
                        description: e.to_string(),
                        retry_after: None,
                    };
                }
            }
        }
        Self::RateLimited {
            url,
            description: e.to_string(),
            retry_after: None,
        }
    }

    /// Convert a BrzError to a BranchOpenError.
    pub fn from_err(url: url::Url, e: &BrzError) -> Self {
        match e {
            BrzError::NotBranchError(e, reason) => {
                let description = if let Some(reason) = reason {
                    format!("{}: {}", e, reason)
                } else {
                    e.to_string()
                };
                Self::Missing { url, description }
            }
            BrzError::DependencyNotPresent(l, e) => Self::Unavailable {
                url,
                description: format!("missing {}: {}", l, e),
            },
            BrzError::NoColocatedBranchSupport => Self::Unsupported {
                url,
                description: "no colocated branch support".to_string(),
                vcs: None,
            },
            BrzError::Socket(e, detail) => Self::Unavailable {
                url,
                description: if let Some(detail) = detail {
                    format!("Socket error: {} ({})", e, detail)
                } else {
                    format!("Socket error: {}", e)
                },
            },
            BrzError::UnsupportedProtocol(url, extra) => Self::Unsupported {
                url: url.parse().unwrap(),
                description: if let Some(extra) = extra {
                    format!("Unsupported protocol: {}", extra)
                } else {
                    "Unsupported protocol".to_string()
                },
                vcs: None,
            },
            BrzError::ConnectionError(msg) => {
                if e.to_string()
                    .contains("Temporary failure in name resolution")
                {
                    Self::TemporarilyUnavailable {
                        url,
                        description: msg.to_string(),
                    }
                } else {
                    Self::Unavailable {
                        url,
                        description: msg.to_string(),
                    }
                }
            }
            BrzError::PermissionDenied(path, extra) => Self::Unavailable {
                url,
                description: format!(
                    "Permission denied: {}: {}",
                    path.to_string_lossy(),
                    extra.as_deref().unwrap_or("")
                ),
            },
            BrzError::InvalidURL(url, extra) => Self::Unavailable {
                url: url.parse().unwrap(),
                description: extra
                    .as_ref()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("Invalid URL: {}", url)),
            },
            BrzError::InvalidHttpResponse(_path, msg, _orig_error, headers) => {
                if msg.to_string().contains("Unexpected HTTP status 429") {
                    Self::rate_limited(url, e, headers)
                } else {
                    Self::Unavailable {
                        url,
                        description: e.to_string(),
                    }
                }
            }
            BrzError::UnexpectedHttpStatus { code, headers, .. } => match code {
                429 => Self::rate_limited(url, e, headers),
                502 | 503 | 504 => Self::TemporarilyUnavailable {
                    url,
                    description: e.to_string(),
                },
                _ => Self::Unavailable {
                    url,
                    description: e.to_string(),
                },
            },
            BrzError::TransportError(message) => Self::Unavailable {
                url,
                description: message.to_string(),
            },
            BrzError::UnusableRedirect(source, target, reason) => Self::Unavailable {
                url,
                description: format!("Unusable redirect: {} -> {}: {}", source, target, reason),
            },
            BrzError::UnsupportedVcs(vcs) => Self::Unsupported {
                url,
                description: e.to_string(),
                vcs: Some(vcs.clone()),
            },
            BrzError::UnsupportedFormat(format) => Self::Unsupported {
                url,
                description: e.to_string(),
                vcs: Some(format.clone()),
            },
            BrzError::UnknownFormat(_format) => Self::Unsupported {
                url,
                description: e.to_string(),
                vcs: None,
            },
            BrzError::RemoteGitError(msg) => Self::Unavailable {
                url,
                description: msg.to_string(),
            },
            BrzError::LineEndingError(msg) => Self::Unavailable {
                url,
                description: msg.to_string(),
            },
            BrzError::IncompleteRead(_partial, _expected) => Self::Unavailable {
                url,
                description: e.to_string(),
            },
            _ => Self::Other(e.to_string()),
        }
    }
}

/// Resolve which branch name to open.
///
/// An explicit name always takes priority; otherwise falls back to the
/// URL's own "branch" segment parameter, unescaped.
fn resolved_branch_name(
    explicit: Option<&str>,
    params: &std::collections::HashMap<String, String>,
) -> Option<String> {
    explicit
        .map(|s| s.to_string())
        .or_else(|| params.get("branch").map(|s| unescape_utf8(s)))
}

/// Work out where to open a branch for a URL whose segment parameters were split off.
///
/// Returns the URL for the transport and the branch name to open. Without an
/// explicit name, a Git `ref` parameter stays on the transport URL, where Breezy's
/// Git support reads it, as `Branch.open` does.
fn branch_location(
    url: &url::Url,
    explicit: Option<&str>,
    params: &std::collections::HashMap<String, String>,
) -> (url::Url, Option<String>) {
    match (explicit, params.get("ref")) {
        (None, Some(git_ref)) => (
            join_segment_parameters(
                url,
                std::collections::HashMap::from([("ref".to_string(), git_ref.clone())]),
            ),
            None,
        ),
        _ => (url.clone(), resolved_branch_name(explicit, params)),
    }
}

/// Open a branch from a URL.
pub fn open_branch(
    url: &url::Url,
    possible_transports: Option<&mut Vec<Transport>>,
    probers: Option<&[&dyn breezyshim::controldir::PyProber]>,
    name: Option<&str>,
) -> Result<GenericBranch, BranchOpenError> {
    let (url, params) = try_split_segment_parameters(url)
        .map_err(|e| BranchOpenError::from_err(url.clone(), &e))?;
    let (transport_url, name) = branch_location(&url, name, &params);

    let transport = get_transport(&transport_url, possible_transports)
        .map_err(|e| BranchOpenError::from_err(url.clone(), &e))?;
    let dir = open_from_transport(&transport, probers)
        .map_err(|e| BranchOpenError::from_err(url.clone(), &e))?;

    dir.open_branch(name.as_deref())
        .map(|branch| *branch)
        .map_err(|e| BranchOpenError::from_err(url.clone(), &e))
}

/// Open a branch, either at the specified URL or in a containing directory.
///
/// Return the branch and the subpath of the URL that was used to open it.
pub fn open_branch_containing(
    url: &url::Url,
    possible_transports: Option<&mut Vec<Transport>>,
    probers: Option<&[&dyn breezyshim::controldir::PyProber]>,
    name: Option<&str>,
) -> Result<(GenericBranch, String), BranchOpenError> {
    let (url, params) = try_split_segment_parameters(url)
        .map_err(|e| BranchOpenError::from_err(url.clone(), &e))?;
    let (transport_url, name) = branch_location(&url, name, &params);

    let transport = match get_transport(&transport_url, possible_transports) {
        Ok(transport) => transport,
        Err(e) => return Err(BranchOpenError::from_err(url.clone(), &e)),
    };
    let (dir, subpath) =
        open_containing_from_transport(&transport, probers).map_err(|e| match e {
            BrzError::UnknownFormat(_) => {
                unreachable!("open_containing_from_transport should not return UnknownFormat")
            }
            e => BranchOpenError::from_err(url.clone(), &e),
        })?;

    let branch = dir
        .open_branch(name.as_deref())
        .map_err(|e| BranchOpenError::from_err(url.clone(), &e))?;
    Ok((*branch, subpath))
}

/// Get the full URL for a branch.
///
/// Ideally this should just return Branch.user_url,
/// but that currently exclude the branch name
/// in some situations.
pub fn full_branch_url(branch: &dyn Branch) -> url::Url {
    match branch.name() {
        None => branch.get_user_url(),
        Some(ref name) if name.is_empty() => branch.get_user_url(),
        Some(name) => {
            let (url, mut params) = split_segment_parameters(&branch.get_user_url());
            params.insert("branch".to_string(), escape_utf8(&name, Some("")));
            join_segment_parameters(&url, params)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use url::Url;

    #[test]
    fn test_resolved_branch_name() {
        let mut params = HashMap::new();
        params.insert("branch".to_string(), "lintian-fixes/main".to_string());

        // Test branch param
        assert_eq!(
            resolved_branch_name(None, &params).as_deref(),
            Some("lintian-fixes/main")
        );

        // Test escaped branch param
        let mut escaped = HashMap::new();
        escaped.insert("branch".to_string(), "debian%2Fa%2Cb".to_string());
        assert_eq!(
            resolved_branch_name(None, &escaped).as_deref(),
            Some("debian/a,b")
        );

        // Test explicit override
        assert_eq!(
            resolved_branch_name(Some("other"), &params).as_deref(),
            Some("other")
        );

        // Test no branch param
        let empty = HashMap::new();
        assert_eq!(resolved_branch_name(None, &empty), None);
    }

    #[test]
    #[serial_test::serial]
    fn test_open_branch_git_ref() {
        use breezyshim::WorkingTree;
        let _test_env = breezyshim::testing::TestEnv::new();
        let td = tempfile::tempdir().unwrap();
        let tree = breezyshim::controldir::create_standalone_workingtree(td.path(), "git").unwrap();
        let first = tree
            .build_commit()
            .message("first")
            .allow_pointless(true)
            .commit()
            .unwrap();
        tree.branch()
            .controldir()
            .create_branch(Some("feature"))
            .unwrap()
            .generate_revision_history(&first)
            .unwrap();
        let second = tree
            .build_commit()
            .message("second")
            .allow_pointless(true)
            .commit()
            .unwrap();

        let url = Url::from_directory_path(td.path()).unwrap();
        let ref_url = Url::parse(&format!(
            "{},ref=refs%2Fheads%2Ffeature",
            url.as_str().trim_end_matches('/')
        ))
        .unwrap();

        let branch = open_branch(&ref_url, None, None, None).unwrap();
        assert_eq!(branch.name().as_deref(), Some("feature"));
        assert_eq!(branch.last_revision(), first);

        let (branch, subpath) = open_branch_containing(&ref_url, None, None, None).unwrap();
        assert_eq!(branch.name().as_deref(), Some("feature"));
        assert_eq!(subpath, "");

        // An explicit name still wins over the ref.
        let branch = open_branch(&ref_url, None, None, Some("master")).unwrap();
        assert_eq!(branch.last_revision(), second);
    }

    #[test]
    fn test_branch_open_error_display() {
        // Test Unsupported error
        let err = BranchOpenError::Unsupported {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Not supported".to_string(),
            vcs: Some("git".to_string()),
        };
        assert_eq!(
            err.to_string(),
            "Unsupported VCS for https://example.com/repo: Not supported (git)"
        );

        // Test Unsupported error with unknown VCS
        let err = BranchOpenError::Unsupported {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Not supported".to_string(),
            vcs: None,
        };
        assert_eq!(
            err.to_string(),
            "Unsupported VCS for https://example.com/repo: Not supported (unknown)"
        );

        // Test Missing error
        let err = BranchOpenError::Missing {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Branch not found".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "Missing branch https://example.com/repo: Branch not found"
        );

        // Test RateLimited error
        let err = BranchOpenError::RateLimited {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Too many requests".to_string(),
            retry_after: Some(60.0),
        };
        assert_eq!(
            err.to_string(),
            "Rate limited https://example.com/repo: Too many requests (retry after: Some(60.0))"
        );

        // Test Unavailable error
        let err = BranchOpenError::Unavailable {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Server unavailable".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "Unavailable https://example.com/repo: Server unavailable"
        );

        // Test TemporarilyUnavailable error
        let err = BranchOpenError::TemporarilyUnavailable {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Server maintenance".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "Temporarily unavailable https://example.com/repo: Server maintenance"
        );

        // Test Other error
        let err = BranchOpenError::Other("Unknown error".to_string());
        assert_eq!(err.to_string(), "Error: Unknown error");
    }

    #[test]
    fn test_branch_open_error_from_err() {
        // Test NotBranchError conversion
        let brz_err = BrzError::NotBranchError(
            "Not a branch".to_string(),
            Some("Additional info".to_string()),
        );
        let url = Url::parse("https://example.com/repo").unwrap();
        let err = BranchOpenError::from_err(url.clone(), &brz_err);
        match err {
            BranchOpenError::Missing {
                url: err_url,
                description,
            } => {
                assert_eq!(err_url, url);
                assert_eq!(description, "Not a branch: Additional info");
            }
            _ => panic!("Expected Missing error"),
        }

        // Test NotBranchError without reason
        let brz_err = BrzError::NotBranchError("Not a branch".to_string(), None);
        let err = BranchOpenError::from_err(url.clone(), &brz_err);
        match err {
            BranchOpenError::Missing {
                url: err_url,
                description,
            } => {
                assert_eq!(err_url, url);
                assert_eq!(description, "Not a branch");
            }
            _ => panic!("Expected Missing error"),
        }

        // Test ConnectionError with name resolution failure
        let brz_err = BrzError::ConnectionError("Temporary failure in name resolution".to_string());
        let err = BranchOpenError::from_err(url.clone(), &brz_err);
        match err {
            BranchOpenError::TemporarilyUnavailable {
                url: err_url,
                description,
            } => {
                assert_eq!(err_url, url);
                assert_eq!(description, "Temporary failure in name resolution");
            }
            _ => panic!("Expected TemporarilyUnavailable error"),
        }
    }

    fn unexpected_http_status(code: u16, headers: &[(&str, &str)]) -> BranchOpenError {
        let url = Url::parse("https://example.com/repo").unwrap();
        let brz_err = BrzError::UnexpectedHttpStatus {
            url: url.clone(),
            code,
            extra: None,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        BranchOpenError::from_err(url, &brz_err)
    }

    #[test]
    fn test_unexpected_http_status_429_with_retry_after() {
        match unexpected_http_status(429, &[("Retry-After", "30")]) {
            BranchOpenError::RateLimited {
                url,
                description,
                retry_after,
            } => {
                assert_eq!(url.as_str(), "https://example.com/repo");
                assert_eq!(retry_after, Some(30.0));
                assert!(description.contains("429"), "{}", description);
            }
            e => panic!("Expected RateLimited error, got {:?}", e),
        }
    }

    #[test]
    fn test_unexpected_http_status_429_without_retry_after() {
        match unexpected_http_status(429, &[]) {
            BranchOpenError::RateLimited { retry_after, .. } => assert_eq!(retry_after, None),
            e => panic!("Expected RateLimited error, got {:?}", e),
        }
    }

    #[test]
    fn test_unexpected_http_status_503() {
        match unexpected_http_status(503, &[]) {
            BranchOpenError::TemporarilyUnavailable { description, .. } => {
                assert!(description.contains("503"), "{}", description);
            }
            e => panic!("Expected TemporarilyUnavailable error, got {:?}", e),
        }
    }

    #[test]
    fn test_unexpected_http_status_502_and_504() {
        for code in [502, 504] {
            match unexpected_http_status(code, &[]) {
                BranchOpenError::TemporarilyUnavailable { .. } => {}
                e => panic!("Expected TemporarilyUnavailable error, got {:?}", e),
            }
        }
    }

    #[test]
    fn test_unexpected_http_status_other() {
        for code in [401, 500] {
            match unexpected_http_status(code, &[]) {
                BranchOpenError::Unavailable { description, .. } => {
                    assert!(description.contains(&code.to_string()), "{}", description);
                }
                e => panic!("Expected Unavailable error, got {:?}", e),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_full_branch_url_escapes_name() {
        use breezyshim::tree::WorkingTree;
        let _test_env = breezyshim::testing::TestEnv::new();
        let td = tempfile::tempdir().unwrap();
        let format = breezyshim::controldir::ControlDirFormatRegistry::new()
            .make_controldir("git")
            .unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(td.path(), &format).unwrap();
        let revid = wt.build_commit().message("x").commit().unwrap();
        let branch = wt.controldir().create_branch(Some("debian/a,b")).unwrap();
        branch.generate_revision_history(&revid).unwrap();
        let url = full_branch_url(branch.as_ref());
        assert_eq!(
            url.as_str(),
            format!(
                "{},branch=debian%2Fa%2Cb",
                Url::from_directory_path(td.path()).unwrap()
            )
        );
        let reopened = open_branch(&url, None, None, None).unwrap();
        assert_eq!(reopened.name(), Some("debian/a,b".to_string()));
    }

    #[test]
    #[serial_test::serial]
    fn test_full_branch_url_round_trip() {
        use breezyshim::tree::WorkingTree;
        let _test_env = breezyshim::testing::TestEnv::new();
        let td = tempfile::tempdir().unwrap();
        let format = breezyshim::controldir::ControlDirFormatRegistry::new()
            .make_controldir("git")
            .unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(td.path(), &format).unwrap();
        let revid = wt.build_commit().message("x").commit().unwrap();
        for (name, escaped) in [("debian/main", "debian%2Fmain"), ("a,b", "a%2Cb")] {
            let branch = wt.controldir().create_branch(Some(name)).unwrap();
            branch.generate_revision_history(&revid).unwrap();
            let url = full_branch_url(branch.as_ref());
            assert_eq!(
                url.as_str(),
                format!(
                    "{},branch={}",
                    Url::from_directory_path(td.path()).unwrap(),
                    escaped
                )
            );
            let reopened = open_branch(&url, None, None, None).unwrap();
            assert_eq!(reopened.name(), Some(name.to_string()));
            let (reopened, _) = open_branch_containing(&url, None, None, None).unwrap();
            assert_eq!(reopened.name(), Some(name.to_string()));
        }
    }
}
