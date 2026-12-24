//! Filesystem reach: where a spelled path really lands, and who may read
//! it. The `__guard` hook (`apps/ka-agent`) holds the engine's tools and
//! `@reference` expansion (`ka-agent-channels`) to the same arithmetic, so
//! a symlink or a `..` reads the same on both sides.

use std::fs::File;
use std::io;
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

/// What [`open_target`] opened: a regular file held by its descriptor, or
/// a directory held to be listed.
#[derive(Debug)]
pub enum Opened {
    File { file: File, real: PathBuf },
    Dir(Dir),
}

/// A directory held open, with the place it really is ([`real_path_of`]).
#[derive(Debug)]
pub struct Dir {
    _held: Option<File>,
    /// Where the open directory is.
    pub real: PathBuf,
    list_at: PathBuf,
}

impl Dir {
    /// Open the directory at `path` (a link to one is followed) and locate
    /// the open descriptor.
    pub fn open(path: &Path) -> io::Result<Self> {
        open_dir(path)
    }

    /// The entries of the open directory: on Linux through the descriptor
    /// itself, so the listing is of the directory that was located,
    /// whatever its spelling names by then.
    pub fn entries(&self) -> io::Result<std::fs::ReadDir> {
        std::fs::read_dir(&self.list_at)
    }

    /// A directory held open, located at `real`.
    #[cfg(not(windows))]
    fn held(file: File, real: PathBuf) -> Self {
        #[cfg(target_os = "linux")]
        let list_at = {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
        };
        #[cfg(not(target_os = "linux"))]
        let list_at = real.clone();
        Self {
            _held: Some(file),
            real,
            list_at,
        }
    }
}

/// Open what `path` names — a file to read, a directory to list — and say
/// where the open descriptor really is ([`real_path_of`]). A caller that
/// holds that location to its rule reads what it checked: a link swapped
/// between the check and the read changes nothing. What is neither a
/// regular file nor a directory (a fifo, a socket, a device) is not opened
/// and answers `NotFound`.
pub fn open_target(path: &Path) -> io::Result<Opened> {
    // Linux reads the kind off the descriptor: a name that leads through
    // another process's root is not probed.
    #[cfg(not(target_os = "linux"))]
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => return Dir::open(path).map(Opened::Dir),
        Ok(m) if !m.is_file() => {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not a file"));
        }
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    let file = open_for_read(path)?;
    let real = real_path_of(&file, path)?;
    let kind = file.metadata()?;
    // (Windows answers a directory before the open, by its spelling)
    #[cfg(not(windows))]
    if kind.is_dir() {
        return Ok(Opened::Dir(Dir::held(file, real)));
    }
    if !kind.is_file() {
        // swapped for something else under the check
        return Err(io::Error::new(io::ErrorKind::NotFound, "not a file"));
    }
    Ok(Opened::File { file, real })
}

#[cfg(not(windows))]
fn open_dir(path: &Path) -> io::Result<Dir> {
    let file = open_for_read(path)?;
    let real = real_path_of(&file, path)?;
    if !file.metadata()?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "not a directory"));
    }
    Ok(Dir::held(file, real))
}

#[cfg(windows)]
fn open_dir(path: &Path) -> io::Result<Dir> {
    // Windows hands out no descriptor for a directory: the spelling is
    // resolved and listed as it stands.
    let real = resolve(path);
    if !real.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "not a directory"));
    }
    Ok(Dir {
        _held: None,
        list_at: real.clone(),
        real,
    })
}

/// Open `path` to read or to list. Linux goes through `openat2` with
/// `RESOLVE_NO_MAGICLINKS`: the kernel refuses another process's `root`,
/// `cwd` or descriptors under `/proc` instead of following them into its
/// mount namespace — a link swapped in after the paper walk included —
/// and `O_PATH` resolves the name without opening what it names. The kind
/// is then read off the descriptor, and only a regular file or a
/// directory is reopened, through the descriptor itself. A kernel without
/// `openat2` gets the plain open.
#[cfg(target_os = "linux")]
fn open_for_read(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
    use std::os::fd::AsRawFd;
    let named = match openat2(
        rustix::fs::CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_MAGICLINKS,
    ) {
        Ok(named) => named,
        // no `openat2` on this kernel, or a filter that lets none through
        Err(rustix::io::Errno::NOSYS | rustix::io::Errno::PERM) => return plain_open(path),
        Err(e) => return Err(e.into()),
    };
    KERNEL_REFUSES_MAGIC_LINKS.store(true, std::sync::atomic::Ordering::Relaxed);
    // the pseudo-filesystems read the processes and the machine wherever
    // they are mounted: a second procfs inside the workspace is the first
    if PSEUDO_FILESYSTEMS.contains(&(rustix::fs::fstatfs(&named)?.f_type as u64)) {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    let kind = rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&named)?.st_mode);
    if !(kind.is_file() || kind.is_dir()) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "not a file"));
    }
    plain_open(Path::new(&format!("/proc/self/fd/{}", named.as_raw_fd()))).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            io::Error::other("no /proc to reopen through")
        } else {
            e
        }
    })
}

/// procfs and sysfs, by the kernel's own numbers.
#[cfg(target_os = "linux")]
const PSEUDO_FILESYSTEMS: [u64; 2] = [rustix::fs::PROC_SUPER_MAGIC as u64, 0x6265_6572];

/// Whether `e` says its target lives on a pseudo-filesystem — `procfs`,
/// `sysfs` — wherever it is mounted.
pub fn on_pseudo_filesystem(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied && e.raw_os_error().is_none()
}

#[cfg(not(target_os = "linux"))]
fn open_for_read(path: &Path) -> io::Result<File> {
    plain_open(path)
}

fn plain_open(path: &Path) -> io::Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    // A fifo swapped in under the spelling must not park the caller.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const NONBLOCK: i32 = 0o4000;
        opts.custom_flags(NONBLOCK);
    }
    opts.open(path)
}

/// A file's identity on a Unix filesystem.
#[cfg(unix)]
fn file_id(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

/// Whether the kernel refused magic links on the way to the open files:
/// set by `open_for_read` once `openat2` answered.
#[cfg(target_os = "linux")]
static KERNEL_REFUSES_MAGIC_LINKS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Where the open descriptor really is. Linux reads it from
/// `/proc/self/fd`: the kernel answered in this namespace, since it
/// refused every magic link on the way, so a file removed meanwhile is
/// where it was. A kernel without `openat2` followed what it was given,
/// and the path it reports may be another mount namespace's: there the
/// path must open here, to the very file that was opened. The other
/// Unixes have no such name for a descriptor: the spelling is resolved
/// again and must name the file that was opened. Windows has neither,
/// and answers the resolved spelling alone.
#[cfg(target_os = "linux")]
fn real_path_of(file: &File, _spelled: &Path) -> io::Result<PathBuf> {
    use std::sync::atomic::Ordering;
    if !KERNEL_REFUSES_MAGIC_LINKS.load(Ordering::Relaxed) {
        return verified(file);
    }
    let target = located(file)?;
    let text = target.to_string_lossy();
    // removed while open: where it was; a name that merely ends like the
    // kernel's suffix for a removed file: itself
    Ok(
        if text.ends_with(" (deleted)") && std::fs::symlink_metadata(&target).is_err() {
            PathBuf::from(text.trim_end_matches(" (deleted)"))
        } else {
            target
        },
    )
}

/// The kernel's path for the open descriptor.
#[cfg(target_os = "linux")]
fn located(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|e| io::Error::other(format!("where the open file is: {e}")))
}

/// The descriptor's path, once it names here the file that was opened —
/// read again when the file moves under the reading.
#[cfg(target_os = "linux")]
fn verified(file: &File) -> io::Result<PathBuf> {
    let opened = file_id(&file.metadata()?);
    for _ in 0..3 {
        let target = located(file)?;
        let trimmed = PathBuf::from(target.to_string_lossy().trim_end_matches(" (deleted)"));
        for candidate in [trimmed, target] {
            let named = plain_open(&candidate)
                .ok()
                .and_then(|named| named.metadata().ok());
            if named.as_ref().is_some_and(|m| file_id(m) == opened) {
                return Ok(candidate);
            }
        }
    }
    Err(io::Error::other(
        "the open file is not where the kernel says it is",
    ))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn real_path_of(file: &File, spelled: &Path) -> io::Result<PathBuf> {
    let real = resolve(spelled);
    let opened = file_id(&file.metadata()?);
    match std::fs::metadata(&real) {
        Ok(named) if file_id(&named) == opened => Ok(real),
        // the spelling names another file now, or none: nothing vouches
        // for what was opened
        _ => Err(io::Error::other("the path changed while it was opened")),
    }
}

#[cfg(windows)]
fn real_path_of(_file: &File, spelled: &Path) -> io::Result<PathBuf> {
    Ok(resolve(spelled))
}

/// Whether resolving `path` goes under `/proc`: spelled there, or reached
/// through a link that leads there. Nothing under `/proc` is touched to
/// tell — the links are read and followed on paper. Another process's
/// `root`, `cwd` or descriptors under `/proc` lead into its mount
/// namespace, where the outside may be bound inside a workspace and a
/// filesystem that never answers waits for a reader.
pub fn links_into_proc(path: &Path) -> io::Result<bool> {
    fn under_proc(path: &Path) -> bool {
        let mut components = path.components();
        matches!(components.next(), Some(Component::RootDir))
            && matches!(components.next(), Some(Component::Normal(name)) if name == "proc")
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    // the components still to walk, the next one last, each as a path of its own
    fn pieces(path: &Path) -> Vec<PathBuf> {
        let mut todo: Vec<PathBuf> = path
            .components()
            .map(|c| PathBuf::from(c.as_os_str()))
            .collect();
        todo.reverse();
        todo
    }
    let mut todo = pieces(&absolute);
    let (mut cur, mut hops) = (PathBuf::new(), 0usize);
    while let Some(piece) = todo.pop() {
        match piece.components().next() {
            Some(Component::CurDir) => continue,
            Some(Component::ParentDir) => {
                cur.pop();
            }
            Some(other) => {
                cur.push(other.as_os_str());
                if under_proc(&cur) {
                    return Ok(true);
                }
                let linked = match std::fs::symlink_metadata(&cur) {
                    Ok(m) => m.file_type().is_symlink(),
                    // nothing below a missing component; what cannot be
                    // inspected is the opener's to report
                    Err(_) => return Ok(false),
                };
                if !linked {
                    continue;
                }
                hops += 1;
                if hops > 40 {
                    return Err(io::Error::other("too many symbolic links"));
                }
                let target = std::fs::read_link(&cur)?;
                let next = if target.is_absolute() {
                    target
                } else {
                    cur.parent().unwrap_or(Path::new("")).join(target)
                };
                let rest = PathBuf::from_iter(todo.iter().rev());
                todo = pieces(&next.join(rest));
                cur.clear();
            }
            None => continue,
        }
    }
    Ok(false)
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

    /// The path a reference spelled `rel` names, before anything is
    /// resolved: relative to the workspace, `~`-relative, or absolute.
    pub fn spelling(&self, rel: &str) -> PathBuf {
        let base = crate::expand_home(rel);
        if base.is_absolute() {
            base
        } else {
            self.workspace.join(base)
        }
    }

    /// Where a reference spelled `rel` lands: its spelling resolved, so a
    /// symlink reads as its target.
    pub fn landing(&self, rel: &str) -> PathBuf {
        resolve(&self.spelling(rel))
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

    /// Open what a reference spelled `rel` names — a file to read, a
    /// directory to list — and only where this scope may read it. The
    /// landing is refused before anything is opened, and what is opened
    /// is checked again by where its descriptor really is: a link swapped
    /// after the first check reads nothing. A path that goes under
    /// `/proc` — spelled there, or through a link that leads there — is
    /// never touched: another process's `root`, `cwd` or descriptors lead
    /// into its mount namespace. `@reference` expansion and the image
    /// input a turn attaches both read through this one walk.
    pub fn open_reference(&self, rel: &str) -> Result<Opened, OpenRefusal> {
        let spelled = self.spelling(rel);
        if spelled.components().count() > REF_MAX_COMPONENTS {
            return Err(OpenRefusal::NotFound);
        }
        if links_into_proc(&spelled).unwrap_or(false) {
            return Err(OpenRefusal::Refused(Refusal::Denied(PathBuf::from(
                "/proc",
            ))));
        }
        let path = resolve(&spelled);
        if let Some(why) = self.refusal(&path) {
            return Err(OpenRefusal::Refused(why));
        }
        let opened = match open_target(&path) {
            Ok(opened) => opened,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(OpenRefusal::NotFound);
            }
            Err(e) if on_pseudo_filesystem(&e) => {
                return Err(OpenRefusal::Refused(Refusal::Denied(PathBuf::from(
                    "/proc",
                ))));
            }
            Err(_) => return Err(OpenRefusal::Unreadable),
        };
        let real = match &opened {
            Opened::File { real, .. } => real,
            Opened::Dir(dir) => &dir.real,
        };
        if let Some(why) = self.refusal(real) {
            return Err(OpenRefusal::Refused(why));
        }
        Ok(opened)
    }
}

/// The most path components one reference may spell. A deeper tree is
/// nobody's to read through a message, and resolving one costs its depth
/// squared.
const REF_MAX_COMPONENTS: usize = 64;

/// Why [`FileScope::open_reference`] opened nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenRefusal {
    /// Nothing is there of that name — or the spelling is too deep to be
    /// anybody's.
    NotFound,
    /// There, but not opened: not a regular file or a directory, or the
    /// open itself failed.
    Unreadable,
    /// Outside what the scope may read.
    Refused(Refusal),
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

    #[test]
    fn a_reference_is_opened_only_where_the_scope_may_read_it() {
        let dir = scratch("open-ref");
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("note.txt"), "x").unwrap();
        let outside = dir.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        let role = FileScope {
            roots: Some(vec![ws.clone()]),
            ..FileScope::workspace_only(ws.clone())
        };
        // inside: held by its descriptor, located where it really is
        let opened = role.open_reference("note.txt").unwrap();
        let Opened::File { real, .. } = opened else {
            panic!("a file, not a directory");
        };
        assert_eq!(real, std::fs::canonicalize(ws.join("note.txt")).unwrap());
        assert!(matches!(role.open_reference("."), Ok(Opened::Dir(_))));
        // refused before the open, with the scope's own reason
        assert_eq!(
            role.open_reference("../outside.txt").err(),
            Some(OpenRefusal::Refused(Refusal::OutsideRoots))
        );
        assert_eq!(
            role.open_reference("/proc/self/environ").err(),
            Some(OpenRefusal::Refused(Refusal::Denied(PathBuf::from(
                "/proc"
            ))))
        );
        let mut denied = role.clone();
        denied.denied.push(ws.join("secret"));
        assert_eq!(
            denied.open_reference("secret/plan.txt").err(),
            Some(OpenRefusal::Refused(Refusal::Denied(
                std::fs::canonicalize(ws.join("secret")).unwrap_or_else(|_| ws.join("secret"))
            )))
        );
        // nothing there, under a file, or spelled too deep
        assert_eq!(
            role.open_reference("missing.txt").err(),
            Some(OpenRefusal::NotFound)
        );
        assert_eq!(
            role.open_reference("note.txt/deeper").err(),
            Some(OpenRefusal::NotFound)
        );
        let deep = vec!["a"; 65].join("/");
        assert_eq!(
            role.open_reference(&deep).err(),
            Some(OpenRefusal::NotFound)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_open_target_is_located_by_its_descriptor() {
        use std::io::Read;
        let dir = scratch("open");
        let (ws, outside) = (dir.join("ws"), dir.join("outside"));
        for d in [&ws, &ws.join("sub"), &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(outside.join("x.txt"), "X").unwrap();
        std::fs::write(ws.join("sub/a.txt"), "A").unwrap();
        std::os::unix::fs::symlink(outside.join("x.txt"), ws.join("link")).unwrap();
        // a file is where its open descriptor is, and it is read from there
        let (mut file, real) = match open_target(&ws.join("link")).unwrap() {
            Opened::File { file, real } => (file, real),
            Opened::Dir(_) => panic!("a file"),
        };
        assert_eq!(real, std::fs::canonicalize(outside.join("x.txt")).unwrap());
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "X");
        // a directory is opened, located and listed
        let listed = match open_target(&ws).unwrap() {
            Opened::Dir(listed) => listed,
            Opened::File { .. } => panic!("a directory"),
        };
        assert_eq!(listed.real, std::fs::canonicalize(&ws).unwrap());
        let names: Vec<_> = listed
            .entries()
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.contains(&"sub".to_string()) && names.contains(&"link".to_string()),
            "{names:?}"
        );
        // the pseudo-filesystems, by what they are and not by where they are
        let e = open_target(Path::new("/proc/version")).unwrap_err();
        assert!(on_pseudo_filesystem(&e), "{e}");
        // what is neither a regular file nor a directory is not opened
        let status = std::process::Command::new("mkfifo")
            .arg(ws.join("pipe"))
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo");
        assert_eq!(
            open_target(&ws.join("pipe")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            open_target(&ws.join("missing")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            open_target(&ws.join("sub/a.txt/deeper"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_spelling_that_goes_under_proc_is_seen_before_it_is_touched() {
        let dir = scratch("proc");
        let ws = dir.join("ws");
        std::fs::create_dir_all(ws.join("proc")).unwrap();
        std::fs::write(ws.join("proc/x"), "x").unwrap();
        for (name, target) in [
            ("env", "/proc/self/environ"),
            ("chain", "env"),
            ("own", "../ws/proc/x"),
            ("out", "/tmp"),
            ("to-proc", "/proc/self"),
        ] {
            std::os::unix::fs::symlink(target, ws.join(name)).unwrap();
        }
        for (spelled, hits) in [
            ("/proc/self/environ", true),
            ("/proc/version", true),
            ("/dev/null", false),
            ("proc/x", false),
            ("env", true),
            ("env/anything", true),
            ("chain", true),
            ("chain/../environ", true),
            ("own", false),
            ("out", false),
            ("missing/link", false),
        ] {
            assert_eq!(
                links_into_proc(&ws.join(spelled)).unwrap(),
                hits,
                "{spelled}"
            );
        }
        // a `..` after a link applies to the link's target
        assert!(links_into_proc(&ws.join("to-proc/../version")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_open_file_must_be_where_the_kernel_says_it_is() {
        let dir = scratch("where");
        std::fs::write(dir.join("a.txt"), "A").unwrap();
        let (file, real) = match open_target(&dir.join("a.txt")).unwrap() {
            Opened::File { file, real } => (file, real),
            Opened::Dir(_) => panic!("a file"),
        };
        assert_eq!(real, dir.join("a.txt"));
        // renamed while open: reported where it is now, and that is where it is
        std::fs::rename(dir.join("a.txt"), dir.join("b.txt")).unwrap();
        assert_eq!(
            real_path_of(&file, Path::new("")).unwrap(),
            dir.join("b.txt")
        );
        assert_eq!(verified(&file).unwrap(), dir.join("b.txt"));
        // removed while open: where it was; a kernel without `openat2`
        // has nothing to vouch for it
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        assert_eq!(
            real_path_of(&file, Path::new("")).unwrap(),
            dir.join("b.txt")
        );
        assert!(verified(&file).is_err());
        // the kernel refused magic links on the way
        assert!(KERNEL_REFUSES_MAGIC_LINKS.load(std::sync::atomic::Ordering::Relaxed));
        // a name that merely ends like the kernel's suffix for a removed file
        std::fs::write(dir.join("c (deleted)"), "C").unwrap();
        let real = match open_target(&dir.join("c (deleted)")).unwrap() {
            Opened::File { real, .. } => real,
            Opened::Dir(_) => panic!("a file"),
        };
        assert_eq!(real, dir.join("c (deleted)"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
