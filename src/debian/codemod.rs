//! Codemod runner

use crate::debian::{control_files_in_root, guess_update_changelog, try_add_changelog_entry};
use crate::CommitPending;
use breezyshim::error::Error as BrzError;
use breezyshim::tree::WorkingTree;
use breezyshim::RevisionId;
use debian_changelog::get_maintainer_from_env;
use debian_changelog::ChangeLog;
use std::collections::HashMap;
use url::Url;

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
/// A codemod command result
pub struct CommandResult {
    /// Source package name
    pub source_name: String,

    /// Result value
    pub value: Option<u32>,

    /// Unique representation of the context
    pub context: Option<serde_json::Value>,

    /// Description of the command
    pub description: String,

    /// Serialized context
    pub serialized_context: Option<String>,

    /// Tags
    pub tags: Vec<(String, Option<RevisionId>)>,

    /// Target branch URL
    pub target_branch_url: Option<Url>,

    /// Old revision
    pub old_revision: RevisionId,

    /// New revision
    pub new_revision: RevisionId,
}

impl crate::CodemodResult for CommandResult {
    fn context(&self) -> serde_json::Value {
        self.context.clone().unwrap_or_default()
    }

    fn value(&self) -> Option<u32> {
        self.value
    }

    fn target_branch_url(&self) -> Option<Url> {
        self.target_branch_url.clone()
    }

    fn description(&self) -> Option<String> {
        Some(self.description.clone())
    }

    fn tags(&self) -> Vec<(String, Option<RevisionId>)> {
        self.tags.clone()
    }
}

impl From<&CommandResult> for DetailedSuccess {
    fn from(r: &CommandResult) -> Self {
        DetailedSuccess {
            value: r.value,
            context: r.context.clone(),
            description: Some(r.description.clone()),
            serialized_context: r.serialized_context.clone(),
            tags: Some(
                r.tags
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_ref().map(|v| v.to_string())))
                    .collect(),
            ),
            target_branch_url: r.target_branch_url.clone(),
        }
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize, Default)]
struct DetailedSuccess {
    value: Option<u32>,
    context: Option<serde_json::Value>,
    description: Option<String>,
    serialized_context: Option<String>,
    tags: Option<Vec<(String, Option<String>)>>,
    #[serde(rename = "target-branch-url")]
    target_branch_url: Option<Url>,
}

#[derive(Debug)]
/// Code mod error
pub enum Error {
    /// The script made no changes
    ScriptMadeNoChanges,

    /// The script was not found
    ScriptNotFound,

    /// No changelog found
    MissingChangelog(std::path::PathBuf),

    /// Changelog parse error
    ChangelogParse(debian_changelog::ParseError),

    /// Script exited with a non-zero exit code
    ExitCode(i32),

    /// Detailed failure
    Detailed(DetailedFailure),

    /// I/O error
    Io(std::io::Error),

    /// JSON error
    Json(serde_json::Error),

    /// UTF-8 error
    Utf8(std::string::FromUtf8Error),

    /// Other error
    Other(String),
}

impl From<debian_changelog::Error> for Error {
    fn from(e: debian_changelog::Error) -> Self {
        match e {
            debian_changelog::Error::Io(e) => Error::Io(e),
            debian_changelog::Error::Parse(e) => Error::ChangelogParse(e),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::ScriptMadeNoChanges => write!(f, "Script made no changes"),
            Error::ScriptNotFound => write!(f, "Script not found"),
            Error::ExitCode(code) => write!(f, "Script exited with code {}", code),
            Error::Detailed(d) => write!(f, "Script failed: {:?}", d),
            Error::Io(e) => write!(f, "Command failed: {}", e),
            Error::Json(e) => write!(f, "JSON error: {}", e),
            Error::Utf8(e) => write!(f, "UTF-8 error: {}", e),
            Error::Other(s) => write!(f, "{}", s),
            Error::ChangelogParse(e) => write!(f, "Changelog parse error: {}", e),
            Error::MissingChangelog(p) => write!(f, "Missing changelog at {}", p.display()),
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<std::string::FromUtf8Error> for Error {
    fn from(e: std::string::FromUtf8Error) -> Self {
        Error::Utf8(e)
    }
}

impl std::error::Error for Error {}

#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
/// A detailed failure
pub struct DetailedFailure {
    /// Result code
    pub result_code: String,
    /// Description of the failure
    pub description: Option<String>,
    /// Stage at with the failure occurred
    pub stage: Option<Vec<String>>,
    /// Details about the failure
    pub details: Option<serde_json::Value>,
}

/// Source name from the first changelog entry. Errors in older entries
/// are tolerated.
fn changelog_source_name(text: Vec<u8>) -> Result<Option<String>, Error> {
    let text = String::from_utf8(text)?;
    let cl = ChangeLog::parse_relaxed(&text);
    let Some(entry) = cl.iter().next() else {
        return Ok(None);
    };
    let errors = entry.errors();
    if !errors.is_empty() {
        return Err(Error::Other(format!(
            "Changelog parse error: {}",
            errors.join("\n")
        )));
    }
    Ok(entry.package())
}

/// Run a script in a tree and commit the result.
///
/// # Arguments
///
/// - `local_tree`: Local tree to run script in
/// - `subpath`: Subpath to run script in
/// - `script`: Script to run
/// - `commit_pending`: Whether to commit pending changes
pub fn script_runner(
    local_tree: &dyn WorkingTree,
    script: &[&str],
    subpath: &std::path::Path,
    commit_pending: CommitPending,
    resume_metadata: Option<&serde_json::Value>,
    committer: Option<&str>,
    extra_env: Option<HashMap<String, String>>,
    stderr: std::process::Stdio,
    update_changelog: Option<bool>,
) -> Result<CommandResult, Error> {
    let mut env = std::env::vars().collect::<HashMap<_, _>>();

    if let Some(extra_env) = extra_env.as_ref() {
        for (k, v) in extra_env {
            env.insert(k.to_string(), v.to_string());
        }
    }

    env.insert("SVP_API".to_string(), "1".to_string());
    if let Some(committer) = committer {
        env.insert("COMMITTER".to_string(), committer.to_string());
    }

    let debian_path = if control_files_in_root(local_tree, subpath) {
        subpath.to_owned()
    } else {
        subpath.join("debian")
    };

    let update_changelog = update_changelog.unwrap_or_else(|| {
        if let Some(dch_guess) = guess_update_changelog(local_tree, &debian_path) {
            log::info!("{}", dch_guess.explanation);
            dch_guess.update_changelog
        } else {
            // Assume yes.
            true
        }
    });

    let cl_path = debian_path.join("changelog");
    let source_name = match local_tree.get_file_text(&cl_path) {
        Ok(text) => changelog_source_name(text)?,
        Err(BrzError::NoSuchFile(_)) => None,
        Err(e) => {
            return Err(Error::Other(format!("Failed to read changelog: {}", e)));
        }
    };
    if let Some(source_name) = source_name.as_ref() {
        env.insert("DEB_SOURCE".to_string(), source_name.clone());
    }

    let last_revision = local_tree.last_revision().unwrap();

    let mut orig_tags = local_tree.get_tag_dict().unwrap();

    let td = tempfile::tempdir()?;

    let result_path = td.path().join("result.json");
    env.insert(
        "SVP_RESULT".to_string(),
        result_path.to_string_lossy().to_string(),
    );
    if let Some(resume_metadata) = resume_metadata {
        let resume_path = td.path().join("resume.json");
        env.insert(
            "SVP_RESUME".to_string(),
            resume_path.to_string_lossy().to_string(),
        );
        let w = std::fs::File::create(&resume_path)?;
        serde_json::to_writer(w, &resume_metadata)?;
    }

    let mut command = std::process::Command::new(script[0]);
    command.args(&script[1..]);
    command.envs(env);
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::piped());
    command.stderr(stderr);
    command.current_dir(local_tree.abspath(subpath).unwrap());

    let ret = match command.output() {
        Ok(ret) => ret,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::ScriptNotFound);
        }
        Err(e) => {
            return Err(Error::Io(e));
        }
    };

    if !ret.status.success() {
        return Err(match crate::codemod::read_failure(&result_path)? {
            Some(failure) => Error::Detailed(failure),
            None => Error::ExitCode(ret.status.code().unwrap_or(1)),
        });
    }

    // If the changelog didn't exist earlier, then hopefully it was created
    // now.
    let source_name: String = if let Some(source_name) = source_name {
        source_name
    } else {
        match local_tree.get_file_text(&cl_path) {
            Ok(text) => match changelog_source_name(text)? {
                Some(source_name) => source_name,
                None => {
                    return Err(Error::Other(format!(
                        "Failed to read changelog: {}",
                        cl_path.display()
                    )));
                }
            },
            Err(BrzError::NoSuchFile(_)) => {
                return Err(Error::MissingChangelog(cl_path));
            }
            Err(e) => {
                return Err(Error::Other(format!("Failed to read changelog: {}", e)));
            }
        }
    };

    // Open result_path, read metadata
    let mut result: DetailedSuccess = match std::fs::read_to_string(&result_path) {
        Ok(result) => serde_json::from_str(&result)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DetailedSuccess::default(),
        Err(e) => return Err(e.into()),
    };

    if result.description.is_none() {
        result.description = Some(String::from_utf8(ret.stdout)?);
    }

    let mut new_revision = local_tree.last_revision().unwrap();
    let tags: Vec<(String, Option<RevisionId>)> = if let Some(tags) = result.tags {
        tags.into_iter()
            .map(|(n, v)| (n, v.map(|v| RevisionId::from(v.as_bytes().to_vec()))))
            .collect()
    } else {
        let mut tags = local_tree
            .get_tag_dict()
            .unwrap()
            .into_iter()
            .filter_map(|(n, v)| {
                if orig_tags.remove(n.as_str()).as_ref() != Some(&v) {
                    Some((n, Some(v)))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        tags.extend(orig_tags.into_keys().map(|n| (n, None)));
        tags
    };

    let commit_pending = match commit_pending {
        CommitPending::Yes => true,
        CommitPending::No => false,
        CommitPending::Auto => {
            // Automatically commit pending changes if the script did not
            // touch the branch
            last_revision == new_revision
        }
    };

    if commit_pending {
        let description = result.description.as_deref().unwrap();
        local_tree
            .smart_add(&[local_tree.abspath(subpath).unwrap().as_path()])
            .unwrap();
        if update_changelog && !description.trim().is_empty() && local_tree.has_changes().unwrap() {
            let maintainer = match extra_env.map(|e| get_maintainer_from_env(|k| e.get(k).cloned()))
            {
                Some(Some((name, email))) => Some((name, email)),
                _ => None,
            };

            try_add_changelog_entry(
                local_tree,
                &debian_path.join("changelog"),
                vec![description].as_slice(),
                maintainer.as_ref(),
                None,
                None,
            )?;
        }
        if description.trim().is_empty() && local_tree.has_changes().unwrap() {
            return Err(Error::Other(
                "Script left changes but gave no description to commit them with".to_string(),
            ));
        }
        let mut builder = local_tree
            .build_commit()
            .message(description)
            .allow_pointless(false);
        if let Some(committer) = committer {
            builder = builder.committer(committer);
        }
        new_revision = match builder.commit() {
            Ok(rev) => rev,
            Err(BrzError::PointlessCommit) => {
                // No changes
                last_revision.clone()
            }
            Err(e) => return Err(Error::Other(format!("Failed to commit changes: {}", e))),
        };
    }

    if new_revision == last_revision {
        return Err(Error::ScriptMadeNoChanges);
    }

    let old_revision = last_revision;
    let new_revision = local_tree.last_revision().unwrap();

    Ok(CommandResult {
        source_name,
        old_revision,
        new_revision,
        tags,
        description: result.description.unwrap(),
        value: result.value,
        context: result.context,
        serialized_context: result.serialized_context,
        target_branch_url: result.target_branch_url,
    })
}

#[cfg(test)]
mod tests {
    use breezyshim::controldir::create_standalone_workingtree;
    use breezyshim::testing::TestEnv;
    use breezyshim::tree::MutableTree;
    use breezyshim::WorkingTree;
    use serial_test::serial;

    #[test]
    #[serial]
    fn test_changelog_parse_error() {
        let _test_env = TestEnv::new();
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("t");
        let tree = create_standalone_workingtree(&d, "git").unwrap();
        std::fs::create_dir(d.join("debian")).unwrap();
        std::fs::write(
            d.join("debian/changelog"),
            "dpkg (1.3.0) unstable; urgency=low (HIGH for new source format)\n\n  * New source format.\n\n -- Joe Example <joe@example.com>  Mon, 01 Jan 1996 00:00:00 +0000\n",
        )
        .unwrap();
        tree.add(&[
            std::path::Path::new("debian"),
            std::path::Path::new("debian/changelog"),
        ])
        .unwrap();
        tree.build_commit().message("initial").commit().unwrap();

        let err = super::script_runner(
            &tree,
            &["true"],
            std::path::Path::new(""),
            crate::CommitPending::Auto,
            None,
            Some("Joe Example <joe@example.com>"),
            None,
            std::process::Stdio::null(),
            Some(true),
        )
        .unwrap_err();

        assert!(
            matches!(&err, super::Error::Other(msg) if msg.starts_with("Changelog parse error:")),
            "{err:?}"
        );
    }

    #[test]
    #[serial]
    fn test_changelog_entry_for_new_files() {
        let _test_env = TestEnv::new();
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("t");
        let tree = create_standalone_workingtree(&d, "git").unwrap();
        std::fs::create_dir(d.join("debian")).unwrap();
        std::fs::write(
            d.join("debian/changelog"),
            "foo (1.0-1) unstable; urgency=low\n\n  * Initial release.\n\n -- Joe Example <joe@example.com>  Mon, 01 Jan 1996 00:00:00 +0000\n",
        )
        .unwrap();
        tree.smart_add(&[d.as_path()]).unwrap();
        tree.build_commit().message("initial").commit().unwrap();

        super::script_runner(
            &tree,
            &["sh", "-c", "echo foo > bar; echo Add bar"],
            std::path::Path::new(""),
            crate::CommitPending::Auto,
            None,
            Some("Joe Example <joe@example.com>"),
            Some(std::collections::HashMap::from([
                ("DEBFULLNAME".to_string(), "Joe Example".to_string()),
                ("DEBEMAIL".to_string(), "joe@example.com".to_string()),
            ])),
            std::process::Stdio::null(),
            Some(true),
        )
        .unwrap();

        let changelog = std::fs::read_to_string(d.join("debian/changelog")).unwrap();
        assert!(changelog.contains("  * Add bar"), "{changelog}");
    }

    #[test]
    #[serial]
    fn test_source_name_from_changelog() {
        let _test_env = TestEnv::new();
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("t");
        let tree = create_standalone_workingtree(&d, "bzr").unwrap();
        std::fs::create_dir(d.join("debian")).unwrap();
        // The old entry has text after the urgency, which the strict parser rejects.
        std::fs::write(
            d.join("debian/changelog"),
            r#"foo (1.1-1) unstable; urgency=medium

  * New upstream release.

 -- Joe Example <joe@example.com>  Tue, 02 Jan 2024 00:00:00 +0000

bar (1.0-1) unstable; urgency=low (HIGH for new source format)

  * Initial release.

 -- Joe Example <joe@example.com>  Mon, 01 Jan 2024 00:00:00 +0000
"#,
        )
        .unwrap();
        tree.add(&[
            std::path::Path::new("debian"),
            std::path::Path::new("debian/changelog"),
        ])
        .unwrap();
        tree.build_commit().message("initial").commit().unwrap();
        let result = super::script_runner(
            &tree,
            &["sh", "-c", "echo foo > bar; echo $DEB_SOURCE, $COMMITTER"],
            std::path::Path::new(""),
            crate::CommitPending::Auto,
            None,
            Some("Joe Example <joe@example.com>"),
            None,
            std::process::Stdio::null(),
            Some(false),
        )
        .unwrap();

        assert_eq!(result.source_name, "foo");
        assert_eq!(result.description, "foo, Joe Example <joe@example.com>\n");
    }

    #[test]
    fn test_source_name_from_bad_first_entry() {
        let text = r#"foo (1.1-1) unstable; urgency=low (HIGH for new source format)

  * New upstream release.

 -- Joe Example <joe@example.com>  Tue, 02 Jan 2024 00:00:00 +0000

bar (1.0-1) unstable; urgency=medium

  * Initial release.

 -- Joe Example <joe@example.com>  Mon, 01 Jan 2024 00:00:00 +0000
"#;
        let result = super::changelog_source_name(text.as_bytes().to_vec());

        assert!(
            matches!(&result, Err(super::Error::Other(e)) if e.contains("(HIGH for new source format)")),
            "{:?}",
            result
        );
    }

    #[test]
    fn test_source_name_from_non_utf8_changelog() {
        let result = super::changelog_source_name(vec![0xff]);

        assert!(matches!(result, Err(super::Error::Utf8(_))), "{:?}", result);
    }
}
