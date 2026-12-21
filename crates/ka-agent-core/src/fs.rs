//! Filesystem reach: where a spelled path really lands, and who may read
//! it. The `__guard` hook (`apps/ka-agent`) holds the engine's tools and
//! `@reference` expansion (`ka-agent-channels`) to the same arithmetic, so
//! a symlink or a `..` reads the same on both sides.

use std::path::{Component, Path, PathBuf};

/// Lexical normalization: resolve `.`/`..` without touching the disk.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The real path, walked the way the kernel walks it: left to right, each
/// existing component becomes what it really is (symlinks followed) before
/// a later `..` applies to it. `link/../../x` with `link -> a/b` is
/// `a/../x`, not the spelling's neighbour. A component that does not exist
/// ends the walk: the rest is appended as spelled.
pub fn resolve(path: &Path) -> PathBuf {
    let mut real = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                real.pop();
            }
            Component::Normal(name) => {
                real.push(name);
                if let Ok(canonical) = std::fs::canonicalize(&real) {
                    real = canonical;
                }
            }
            other => real.push(other.as_os_str()),
        }
    }
    real
}

/// Is `path` equal to or beneath any of `dirs`? Returns the entry it is
/// inside. Both sides go through [`resolve`]: a candidate built from a
/// symlinked spelling of the same directory (macOS `/var` → `/private/var`)
/// must match the resolved root, or a protected dir stops being protected.
pub fn inside(path: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    let path = resolve(path);
    dirs.iter().find_map(|dir| {
        let dir = resolve(dir);
        (path == dir || path.starts_with(&dir)).then_some(dir)
    })
}

/// Pseudo-filesystems no reference reads: `/proc/self/environ` holds the
/// daemon's own environment (the env secret tier), `/proc/<pid>/…`, `/sys`
/// and `/dev` the rest of the machine's.
const NEVER_READ: [&str; 3] = ["/proc", "/sys", "/dev"];

/// Why a reference that lands on a path is not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Inside a protected entry: ka-agent's own files, a deny grant,
    /// another user's tree.
    Denied(PathBuf),
    /// Outside every root the identity is confined to.
    OutsideRoots,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(dir) => write!(f, "inside {}", dir.display()),
            Self::OutsideRoots => f.write_str("outside the granted paths"),
        }
    }
}

/// Where `@path` references of one identity may read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileScope {
    /// The directory a relative reference resolves against (the session's
    /// workspace).
    pub workspace: PathBuf,
    /// When set, a reference must land inside one of these directories: a
    /// role's workspace and its `[[role.grants.path]]` allows. `None` for
    /// the operator, whose reach is the machine's minus `denied`.
    pub roots: Option<Vec<PathBuf>>,
    /// Never readable, whatever the roots say: ka-agent's own files, deny
    /// grants, other users' trees — the `__guard` read list. The
    /// pseudo-filesystems (`/proc`, `/sys`, `/dev`) are refused regardless.
    pub denied: Vec<PathBuf>,
}

impl FileScope {
    /// A scope that protects nothing beyond confining relative names to a
    /// workspace: tooling and tests with no data root to keep safe.
    pub fn workspace_only(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            roots: None,
            denied: Vec::new(),
        }
    }

    /// Where a reference spelled `rel` lands: relative to the workspace,
    /// `~`-relative, or absolute — resolved, so a symlink reads as its
    /// target.
    pub fn landing(&self, rel: &str) -> PathBuf {
        let base = crate::expand_home(rel);
        resolve(&if base.is_absolute() {
            base
        } else {
            self.workspace.join(base)
        })
    }

    /// Why a reference landing on `path` is not read (`None`: it may be).
    pub fn refusal(&self, path: &Path) -> Option<Refusal> {
        if let Some(root) = NEVER_READ.iter().find(|root| path.starts_with(root)) {
            return Some(Refusal::Denied(PathBuf::from(root)));
        }
        if let Some(dir) = inside(path, &self.denied) {
            return Some(Refusal::Denied(dir));
        }
        self.roots
            .as_ref()
            .is_some_and(|roots| inside(path, roots).is_none())
            .then_some(Refusal::OutsideRoots)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ka-fs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lexical_resolves_dotdot_without_disk() {
        assert_eq!(lexical(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
        assert_eq!(lexical(Path::new("a/./b")), PathBuf::from("a/b"));
        assert_eq!(lexical(Path::new("../x")), PathBuf::from("../x"));
    }

    #[test]
    fn inside_matches_equal_and_beneath() {
        let dir = scratch("inside");
        let secret = dir.join("secrets");
        std::fs::create_dir_all(&secret).unwrap();
        assert!(inside(&secret.join("x"), std::slice::from_ref(&secret)).is_some());
        assert!(inside(&secret, std::slice::from_ref(&secret)).is_some());
        assert!(inside(&dir.join("other"), std::slice::from_ref(&secret)).is_none());
        // a `..` that walks back in, and a not-yet-existing file under it
        assert!(inside(&secret.join("../secrets/y"), std::slice::from_ref(&secret)).is_some());
        assert!(inside(&secret.join("new/z"), &[secret]).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dotdot_after_a_symlink_applies_to_the_real_directory() {
        let dir = scratch("dotdot");
        let ka = dir.join("engine-home/.config/ka");
        std::fs::create_dir_all(&ka).unwrap();
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        let secrets = dir.join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&ka, dir.join("ws/link")).unwrap();
        // the kernel reads ws/link/../../../secrets under <dir>, however the
        // spelling is collapsed
        let spelled = dir.join("ws/link/../../../secrets/x.token");
        let landed = std::fs::canonicalize(&secrets).unwrap().join("x.token");
        assert_eq!(resolve(&spelled), landed);
        assert!(
            inside(&spelled, std::slice::from_ref(&secrets)).is_some(),
            "a `..` through a symlink must land where the kernel lands"
        );
        // a component that does not exist ends the walk
        assert_eq!(
            resolve(&dir.join("ws/missing/../notes.md")),
            std::fs::canonicalize(dir.join("ws"))
                .unwrap()
                .join("notes.md")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pseudo_filesystems_are_never_read() {
        let scope = FileScope::workspace_only("/nowhere");
        for (spelled, root) in [
            ("/proc/self/environ", "/proc"),
            ("/dev/zero", "/dev"),
            ("/sys/kernel/x", "/sys"),
        ] {
            assert_eq!(
                scope.refusal(&scope.landing(spelled)),
                Some(Refusal::Denied(PathBuf::from(root))),
                "{spelled}"
            );
        }
    }

    #[test]
    fn a_symlink_into_a_protected_dir_lands_there() {
        let dir = scratch("symlink");
        let secrets = dir.join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join("token"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secrets, dir.join("link")).unwrap();
        assert_eq!(
            inside(
                &resolve(&dir.join("link/token")),
                std::slice::from_ref(&secrets)
            ),
            Some(std::fs::canonicalize(&secrets).unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scope_confines_roles_and_protects_everyone() {
        let dir = scratch("scope");
        let ws = dir.join("ws");
        let granted = dir.join("granted");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&granted).unwrap();
        let secrets = dir.join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        let mut role = FileScope {
            roots: Some(vec![ws.clone(), granted.clone()]),
            ..FileScope::workspace_only(ws.clone())
        };
        assert_eq!(role.refusal(&role.landing("notes.md")), None);
        assert_eq!(role.refusal(&role.landing("../granted/file")), None);
        assert_eq!(
            role.refusal(&role.landing("/etc/shadow")),
            Some(Refusal::OutsideRoots)
        );
        assert_eq!(
            role.refusal(&role.landing("../ws/../secrets/token")),
            Some(Refusal::OutsideRoots)
        );
        // a deny grant inside the workspace outranks the root
        role.denied.push(ws.join("secret"));
        assert_eq!(
            role.refusal(&role.landing("secret/plan.txt")),
            Some(Refusal::Denied(
                std::fs::canonicalize(ws.join("secret")).unwrap_or_else(|_| ws.join("secret"))
            ))
        );
        assert_eq!(role.refusal(&role.landing("secret/../notes.md")), None);
        // the operator is confined by nothing but the denied list
        let operator = FileScope {
            denied: vec![secrets.clone()],
            ..FileScope::workspace_only(ws.clone())
        };
        assert_eq!(operator.refusal(&operator.landing("/etc/shadow")), None);
        assert_eq!(
            operator.refusal(&operator.landing("../secrets/token")),
            Some(Refusal::Denied(std::fs::canonicalize(&secrets).unwrap()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
