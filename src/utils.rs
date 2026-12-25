//! Utility functions for working with branches.
use breezyshim::branch::{Branch, PyBranch};
use breezyshim::error::Error as BrzError;
use breezyshim::merge::{Error as MergeError, MergeType, Merger, MERGE_HOOKS};
use breezyshim::repository::Repository;
use breezyshim::tree::WorkingTree;
use breezyshim::workingtree::GenericWorkingTree;
use breezyshim::RevisionId;
use std::collections::HashMap;

/// A temporary sprout of a branch.
pub struct TempSprout {
    /// The working tree of the sprout.
    pub workingtree: GenericWorkingTree,

    /// The temporary directory that the sprout is in.
    pub tempdir: Option<tempfile::TempDir>,
}

impl TempSprout {
    /// Create a temporary sprout of a branch.
    pub fn new(
        branch: &dyn PyBranch,
        additional_colocated_branches: Option<HashMap<String, String>>,
    ) -> Result<Self, BrzError> {
        let (wt, td) = create_temp_sprout(branch, additional_colocated_branches, None, None)?;
        Ok(Self {
            workingtree: wt,
            tempdir: td,
        })
    }

    /// Create a temporary sprout of a branch in a specific directory.
    pub fn new_in(
        branch: &dyn PyBranch,
        additional_colocated_branches: Option<HashMap<String, String>>,
        dir: &std::path::Path,
    ) -> Result<Self, BrzError> {
        let (wt, tempdir) =
            create_temp_sprout(branch, additional_colocated_branches, Some(dir), None)?;
        Ok(Self {
            workingtree: wt,
            tempdir,
        })
    }

    /// Create a temporary sprout of a branch with a specific path.
    pub fn new_in_path(
        branch: &dyn PyBranch,
        additional_colocated_branches: Option<HashMap<String, String>>,
        path: &std::path::Path,
    ) -> Result<Self, BrzError> {
        let (wt, tempdir) =
            create_temp_sprout(branch, additional_colocated_branches, None, Some(path))?;
        Ok(Self {
            workingtree: wt,
            tempdir,
        })
    }

    /// Return the tree of the sprout.
    pub fn tree(&self) -> &dyn WorkingTree {
        &self.workingtree
    }
}

impl std::ops::Deref for TempSprout {
    type Target = dyn WorkingTree;

    fn deref(&self) -> &Self::Target {
        &self.workingtree
    }
}

/// Create a temporary sprout of a branch.
///
/// This attempts to fetch the least amount of history as possible.
pub fn create_temp_sprout(
    branch: &dyn PyBranch,
    additional_colocated_branches: Option<HashMap<String, String>>,
    dir: Option<&std::path::Path>,
    path: Option<&std::path::Path>,
) -> Result<(GenericWorkingTree, Option<tempfile::TempDir>), BrzError> {
    let (td, path) = if let Some(path) = path {
        // ensure that path is absolute
        assert!(path.is_absolute());
        (None, path.to_path_buf())
    } else {
        let td = if let Some(dir) = dir {
            tempfile::tempdir_in(dir).unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        let path = td.path().to_path_buf();
        (Some(td), path)
    };

    let use_stacking =
        branch.format().supports_stacking() && branch.repository().format().supports_chks();
    let to_url: url::Url = url::Url::from_directory_path(path).unwrap();

    // preserve whatever source format we have.
    let to_dir =
        branch
            .controldir()
            .sprout(to_url, Some(branch), Some(true), Some(use_stacking), None)?;

    // TODO(jelmer): Fetch these during the initial clone
    for (from_branch_name, to_branch_name) in additional_colocated_branches.unwrap_or_default() {
        let controldir = branch.controldir();
        match controldir.open_branch(Some(from_branch_name.as_str())) {
            Ok(add_branch) => {
                let local_add_branch = to_dir.create_branch(Some(to_branch_name.as_str()))?;
                add_branch.push(
                    local_add_branch.as_ref(),
                    false,
                    None,
                    Some(Box::new(|_ps| true)),
                )?;
                assert_eq!(add_branch.last_revision(), local_add_branch.last_revision());
            }
            Err(BrzError::NotBranchError(..)) | Err(BrzError::NoColocatedBranchSupport) => {
                log::debug!("Colocated branch {} not found, skipping", from_branch_name);
            }
            Err(err) => {
                log::warn!("Unable to clone branch {}: {}", from_branch_name, err);
                return Err(err);
            }
        }
    }

    let wt = to_dir.open_workingtree()?;
    Ok((wt, td))
}

/// Check if there are any merge conflicts between two branches.
pub fn merge_conflicts<B1: PyBranch, B2: PyBranch>(
    main_branch: &B1,
    other_branch: &B2,
    other_revision: Option<&RevisionId>,
) -> Result<bool, BrzError> {
    let main_lock = main_branch.lock_read()?;
    let other_repository = other_branch.repository();
    let other_repository_lock = other_repository.lock_write()?;
    let other_lock = other_branch.lock_read()?;
    let other_revision = other_revision.map_or_else(|| other_branch.last_revision(), |r| r.clone());
    let graph = other_repository.get_graph();

    if graph.is_ancestor(&main_branch.last_revision(), &other_revision)? {
        return Ok(false);
    }

    other_repository.fetch(
        &main_branch.repository(),
        Some(&main_branch.last_revision()),
    )?;

    // Reset custom merge hooks, since they could make it harder to detect
    // conflicted merges that would appear on the hosting site.
    let old_file_contents_mergers = MERGE_HOOKS.get("merge_file_content")?;
    MERGE_HOOKS.clear("merge_file_content")?;

    let conflicted = (|| -> Result<bool, BrzError> {
        let other_tree = other_repository.revision_tree(&other_revision)?;
        match Merger::from_revision_ids(
            &other_tree,
            other_branch,
            &main_branch.last_revision(),
            other_branch,
        ) {
            Ok(mut merger) => {
                merger.set_merge_type(MergeType::Merge3);
                let tree_merger = merger.make_merger()?;
                let tt = tree_merger.make_preview_transform()?;
                let conflicted = !tree_merger.cooked_conflicts()?.is_empty();
                tt.finalize()?;
                Ok(conflicted)
            }
            Err(MergeError::UnrelatedBranches) => {
                // Unrelated branches don't technically *have* to lead to
                // conflicts, but there's not a lot to be salvaged here, either.
                Ok(true)
            }
        }
    })();
    for hook in old_file_contents_mergers {
        MERGE_HOOKS.hook("merge_file_content", hook)?;
    }
    let result = conflicted?;
    std::mem::drop(other_lock);
    std::mem::drop(other_repository_lock);
    std::mem::drop(main_lock);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use breezyshim::testing::TestEnv;
    use serial_test::serial;

    #[test]
    #[serial]
    fn test_sprout() {
        let _test_env = TestEnv::new();
        let base = tempfile::tempdir().unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(
            base.path(),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();
        let revid = wt
            .build_commit()
            .message("Initial commit")
            .allow_pointless(true)
            .commit()
            .unwrap();

        let sprout = TempSprout::new(&wt.branch(), None).unwrap();

        assert_eq!(sprout.last_revision().unwrap(), revid);
        let tree = sprout.tree();
        assert_eq!(tree.last_revision().unwrap(), revid);
        std::mem::drop(sprout);
    }

    #[test]
    #[serial]
    fn test_sprout_skips_missing_colocated_branch() {
        let _test_env = TestEnv::new();
        let base = tempfile::tempdir().unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(base.path(), "git").unwrap();
        let revid = wt
            .build_commit()
            .message("Initial commit")
            .allow_pointless(true)
            .commit()
            .unwrap();
        let branch = wt.branch();
        let upstream = branch.controldir().create_branch(Some("upstream")).unwrap();
        upstream.generate_revision_history(&revid).unwrap();

        let colocated = HashMap::from([
            ("upstream".to_string(), "upstream".to_string()),
            ("vendor".to_string(), "vendor".to_string()),
        ]);
        let sprout = TempSprout::new(&branch, Some(colocated)).unwrap();

        let controldir = sprout.workingtree.branch().controldir();
        let upstream = controldir.open_branch(Some("upstream")).unwrap();
        assert_eq!(upstream.last_revision(), revid);
        assert!(matches!(
            controldir.open_branch(Some("vendor")),
            Err(BrzError::NotBranchError(..))
        ));
    }

    #[test]
    #[serial]
    fn test_sprout_in() {
        let _test_env = TestEnv::new();
        let base = tempfile::tempdir().unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(
            base.path(),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();
        let revid = wt
            .build_commit()
            .message("Initial commit")
            .allow_pointless(true)
            .commit()
            .unwrap();

        let sprout = TempSprout::new_in(&wt.branch(), None, base.path()).unwrap();

        assert_eq!(sprout.last_revision().unwrap(), revid);
        let tree = sprout.tree();
        assert_eq!(tree.last_revision().unwrap(), revid);
        std::mem::drop(sprout);
    }

    #[test]
    #[serial]
    fn test_sprout_in_path() {
        let _test_env = TestEnv::new();
        let base = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(
            base.path(),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();
        let revid = wt
            .build_commit()
            .message("Initial commit")
            .allow_pointless(true)
            .commit()
            .unwrap();

        let sprout = TempSprout::new_in_path(&wt.branch(), None, target.path()).unwrap();

        assert_eq!(sprout.last_revision().unwrap(), revid);
        let tree = sprout.tree();
        assert_eq!(tree.last_revision().unwrap(), revid);
        std::mem::drop(sprout);
    }

    #[test]
    #[serial]
    fn test_merge_conflicts_diverged() {
        use breezyshim::prelude::MutableTree;
        let _test_env = TestEnv::new();
        let base = tempfile::tempdir().unwrap();
        let main = breezyshim::controldir::create_standalone_workingtree(
            &base.path().join("main"),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();
        std::fs::write(base.path().join("main/a"), "one\n").unwrap();
        main.add(&[std::path::Path::new("a")]).unwrap();
        main.build_commit().message("Add a").commit().unwrap();

        let other_dir = main
            .controldir()
            .sprout(
                url::Url::from_directory_path(base.path().join("other")).unwrap(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let other = other_dir.open_workingtree().unwrap();

        std::fs::write(base.path().join("main/b"), "main\n").unwrap();
        main.add(&[std::path::Path::new("b")]).unwrap();
        main.build_commit().message("Add b").commit().unwrap();

        std::fs::write(base.path().join("other/c"), "other\n").unwrap();
        other.add(&[std::path::Path::new("c")]).unwrap();
        other.build_commit().message("Add c").commit().unwrap();
        assert!(!merge_conflicts(&main.branch(), &other.branch(), None).unwrap());

        std::fs::write(base.path().join("main/a"), "main\n").unwrap();
        main.build_commit().message("Change a").commit().unwrap();
        std::fs::write(base.path().join("other/a"), "other\n").unwrap();
        other.build_commit().message("Change a").commit().unwrap();
        assert!(merge_conflicts(&main.branch(), &other.branch(), None).unwrap());
    }

    #[test]
    #[serial]
    fn test_merge_conflicts_ancestor() {
        let test_env = TestEnv::new();
        let td = tempfile::tempdir().unwrap();
        let main = breezyshim::controldir::create_standalone_workingtree(
            &td.path().join("main"),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();
        main.build_commit()
            .message("Initial commit")
            .allow_pointless(true)
            .commit()
            .unwrap();
        let other_url = url::Url::from_file_path(td.path().join("other")).unwrap();
        let other = main
            .controldir()
            .sprout(other_url, None, None, None, None)
            .unwrap()
            .open_workingtree()
            .unwrap();
        other
            .build_commit()
            .message("Other commit")
            .allow_pointless(true)
            .commit()
            .unwrap();

        assert!(!merge_conflicts(&main.branch(), &other.branch(), None).unwrap());
        std::mem::drop(td);
        std::mem::drop(test_env);
    }
}
