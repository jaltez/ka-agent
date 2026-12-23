//! Ops commands: backup, restore, export, purge, and the web login token.
//! Everything here is local file work against the data root.

use std::path::PathBuf;

use ka_agent_runtime::paths::{InstanceLock, Paths};
use ka_agent_store::Store;

/// `YYYY-MM-DDTHH:MM:SSZ` for backup manifests (dependency-free).
fn backup_ts(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // days since epoch → civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// `ka-agent backup <dir>`: a restorable snapshot — the SQLite state via
/// `VACUUM INTO` (consistent even while the daemon writes), the memory repo
/// (git history included), notes, and the config. Written to a staging dir
/// and renamed, so a half-written backup is never visible.
/// `ka-agent backup [OUT] [--keep N]`. No `OUT`: `<root>/backups/<ts>`,
/// pruned to the newest `keep` (default 7). An explicit `OUT` is never
/// pruned and must not exist.
pub fn backup_to(out: Option<PathBuf>, keep: usize, config: PathBuf) -> std::process::ExitCode {
    let paths = Paths::new(Paths::default_root());
    let pruned = out.is_none();
    let out = out.unwrap_or_else(|| {
        let stamp = backup_ts(ka_agent_core::now_ms()).replace(':', "-");
        paths.backups().join(stamp)
    });
    if out.exists() {
        eprintln!("ka-agent: {} already exists", out.display());
        return std::process::ExitCode::FAILURE;
    }
    let store = match Store::open(&paths.state_db()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ka-agent: cannot open {}: {e}", paths.state_db().display());
            return std::process::ExitCode::FAILURE;
        }
    };
    let staging = out.with_extension("staging");
    if staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    if let Err(e) = std::fs::create_dir_all(&staging) {
        eprintln!("ka-agent: {}: {e}", staging.display());
        return std::process::ExitCode::FAILURE;
    }
    if let Err(e) = store.backup_to(&staging.join("state.db")) {
        eprintln!("ka-agent: state backup: {e}");
        return std::process::ExitCode::FAILURE;
    }
    for dir in ["memory", "notes"] {
        let src = paths.root().join(dir);
        if src.exists() {
            let mut files = Vec::new();
            if let Err(e) = copy_tree(&src, &staging.join(dir), &mut files) {
                let _ = std::fs::remove_dir_all(&staging);
                eprintln!("ka-agent: copy {dir}: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    if config.exists()
        && let Err(e) = std::fs::copy(&config, staging.join("config.toml"))
    {
        eprintln!("ka-agent: copy config: {e}");
        return std::process::ExitCode::FAILURE;
    }
    let manifest = serde_json::json!({
        "version": 1,
        "at": backup_ts(ka_agent_core::now_ms()),
        "ka_agent": env!("CARGO_PKG_VERSION"),
        "ka_pin": ka_agent_port::KA_PIN,
    });
    if let Err(e) = std::fs::write(
        staging.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    ) {
        eprintln!("ka-agent: manifest: {e}");
        return std::process::ExitCode::FAILURE;
    }
    if let Err(e) = std::fs::rename(&staging, &out) {
        eprintln!("ka-agent: rename to {}: {e}", out.display());
        return std::process::ExitCode::FAILURE;
    }
    // A pointer so `doctor` can report freshness without copying anything.
    let pointers = paths.root().join("backups");
    let _ = std::fs::create_dir_all(&pointers);
    let _ = std::fs::write(
        pointers.join("latest.json"),
        serde_json::to_string(&serde_json::json!({
            "path": out.display().to_string(),
            "at": manifest["at"],
            "at_ms": ka_agent_core::now_ms(),
        }))
        .unwrap_or_default(),
    );
    println!(
        "backup at {} ({})",
        out.display(),
        manifest["at"].as_str().unwrap_or("?")
    );
    if pruned {
        prune_backups(&paths.backups(), keep.max(1));
    }
    std::process::ExitCode::SUCCESS
}

/// Keep the newest `keep` timestamped backup directories. Only names that
/// look like our `<date>T<time>Z` stamps are pruned; explicit user-chosen
/// paths elsewhere are untouched.
fn prune_backups(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut stamps: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            n.len() == "2026-10-30T18-30-00Z".len()
                && n.as_bytes()[4] == b'-'
                && n.as_bytes()[10] == b'T'
        })
        .collect();
    stamps.sort();
    if stamps.len() > keep {
        for name in &stamps[..stamps.len() - keep] {
            let _ = std::fs::remove_dir_all(dir.join(name));
        }
    }
}

/// `ka-agent restore <dir>`: unpack a backup into the data root. Refuses a
/// non-empty root unless `--force` (restoring over a live instance is how
/// data dies).
pub fn restore_from(dir: PathBuf, force: bool) -> std::process::ExitCode {
    for required in ["state.db", "manifest.json"] {
        if !dir.join(required).exists() {
            eprintln!(
                "ka-agent: {} is not a backup (no {required})",
                dir.display()
            );
            return std::process::ExitCode::FAILURE;
        }
    }
    let paths = Paths::new(Paths::default_root());
    let root = paths.root();
    let root_is_empty = std::fs::read_dir(root)
        .map(|mut d| d.next().is_none())
        .unwrap_or(true);
    if !root_is_empty && !force {
        eprintln!(
            "ka-agent: data root {} is not empty — pass --force to restore over it",
            root.display()
        );
        return std::process::ExitCode::FAILURE;
    }
    if let Err(e) = paths.ensure_dirs() {
        eprintln!("ka-agent: {}: {e}", root.display());
        return std::process::ExitCode::FAILURE;
    }
    // A live daemon (or local chat) holds SQLite locks; refuse rather than
    // fight it. The instance lock is the proof; a leftover socket is not.
    if InstanceLock::is_held(&paths) {
        eprintln!("ka-agent: a daemon or chat is running — stop it first");
        return std::process::ExitCode::FAILURE;
    }
    let sock = crate::ipc::socket_path(&paths);
    if sock.exists() {
        if crate::ipc::is_running(&paths) {
            eprintln!("ka-agent: a daemon or chat is running — stop it first");
            return std::process::ExitCode::FAILURE;
        }
        println!("removing stale admin socket (no daemon holds the data root)");
        let _ = std::fs::remove_file(&sock);
    }
    if let Err(e) = std::fs::copy(dir.join("state.db"), root.join("state.db")) {
        eprintln!("ka-agent: state: {e}");
        return std::process::ExitCode::FAILURE;
    }
    for name in ["memory", "notes"] {
        let src = dir.join(name);
        if src.exists() {
            let dst = root.join(name);
            if dst.exists() {
                let _ = std::fs::remove_dir_all(&dst);
            }
            let mut files = Vec::new();
            if let Err(e) = copy_tree(&src, &dst, &mut files) {
                eprintln!("ka-agent: restore {name}: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    // The restored store must open and report a known schema.
    match Store::open(&root.join("state.db")) {
        Ok(s) => {
            let v = s.user_version().unwrap_or(0);
            println!("restored into {} (schema v{v})", root.display());
        }
        Err(e) => {
            eprintln!("ka-agent: restored store does not open: {e}");
            return std::process::ExitCode::FAILURE;
        }
    }
    if dir.join("config.toml").exists() {
        println!(
            "config backup at {} — install it at your config path if needed",
            dir.join("config.toml").display()
        );
    }
    std::process::ExitCode::SUCCESS
}

pub fn export(out: &std::path::Path) -> std::process::ExitCode {
    let paths = Paths::new(Paths::default_root());
    std::fs::create_dir_all(out).unwrap_or_else(|e| {
        eprintln!("ka-agent: cannot create {out:?}: {e}");
        std::process::exit(1);
    });
    let mut manifest = Vec::new();
    // Memory Markdown
    let mem = paths.root().join("memory");
    if mem.is_dir() {
        let dest = out.join("memory");
        if let Err(e) = copy_tree(&mem, &dest, &mut manifest) {
            eprintln!("ka-agent: export memory: {e}");
            return std::process::ExitCode::FAILURE;
        }
    }
    // Notes
    let notes = paths.root().join("notes");
    if notes.is_dir() {
        let dest = out.join("notes");
        if let Err(e) = copy_tree(&notes, &dest, &mut manifest) {
            eprintln!("ka-agent: export notes: {e}");
            return std::process::ExitCode::FAILURE;
        }
    }
    // State tables as JSONL
    {
        for (table, file) in [
            ("sessions", "sessions.jsonl"),
            ("turns", "turns.jsonl"),
            ("approvals", "approvals.jsonl"),
            ("intents", "intents.jsonl"),
            ("audit", "audit.jsonl"),
            ("tasks", "tasks.jsonl"),
        ] {
            let sql = format!("SELECT * FROM {table}");
            if let Ok(conn) = rusqlite::Connection::open(paths.state_db())
                && let Ok(mut stmt) = conn.prepare(&sql)
            {
                let cols: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
                let path = out.join(file);
                if let Ok(f) = std::fs::File::create(&path) {
                    let mut w = std::io::BufWriter::new(f);
                    if let Ok(mut rows) = stmt.query([]) {
                        while let Ok(Some(row)) = rows.next() {
                            let obj: std::collections::BTreeMap<String, serde_json::Value> = cols
                                .iter()
                                .map(|c| {
                                    (
                                        c.clone(),
                                        row.get_ref(c.as_str())
                                            .map(cell_to_json)
                                            .unwrap_or(serde_json::Value::Null),
                                    )
                                })
                                .collect();
                            if let Ok(line) = serde_json::to_string(&obj) {
                                writeln!(w, "{line}").ok();
                            }
                        }
                    }
                }
                manifest.push(file.to_string());
            }
        }
    }
    // Manifest
    use std::io::Write;
    let mpath = out.join("manifest.txt");
    if let Ok(mut f) = std::fs::File::create(&mpath) {
        for entry in &manifest {
            writeln!(f, "{entry}").ok();
        }
    }
    println!("exported {} files to {}", manifest.len(), out.display());
    std::process::ExitCode::SUCCESS
}

fn cell_to_json(cell: rusqlite::types::ValueRef<'_>) -> serde_json::Value {
    use rusqlite::types::ValueRef;
    match cell {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => serde_json::Value::Number(i.into()),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ValueRef::Text(t) => serde_json::Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => serde_json::Value::Array(
            b.iter()
                .map(|&x| serde_json::Value::Number(x.into()))
                .collect(),
        ),
    }
}

/// Copy `src` into `dest`, creating `dest` first: the callers hand a
/// destination that does not exist yet (`staging/memory`, a fresh
/// `root/notes`), and a top-level file whose parent is absent was skipped
/// silently — a `notes/` of plain files lost in full, and `memory/facts.md`
/// kept only when `read_dir` happened to list `.git` or `projects` first.
/// The first failure names the path and stops the caller's backup/restore.
fn copy_tree(
    src: &std::path::Path,
    dest: &std::path::Path,
    manifest: &mut Vec<String>,
) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let entries = std::fs::read_dir(src).map_err(|e| format!("{}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", src.display()))?;
        let path = entry.path();
        let rel = path.strip_prefix(src).unwrap_or(&path).to_path_buf();
        let dest_path = dest.join(&rel);
        if path.is_dir() {
            copy_tree(&path, &dest_path, manifest)?;
        } else {
            std::fs::copy(&path, &dest_path).map_err(|e| format!("{}: {e}", path.display()))?;
            manifest.push(rel.display().to_string());
        }
    }
    Ok(())
}

pub fn purge(confirm: bool) -> std::process::ExitCode {
    let paths = Paths::new(Paths::default_root());
    if !confirm {
        println!(
            "this will delete all ka-agent data in {}\nre-run with --confirm",
            paths.root().display()
        );
        return std::process::ExitCode::FAILURE;
    }
    if InstanceLock::is_held(&paths) {
        eprintln!("ka-agent: a daemon or chat is running — stop it first");
        return std::process::ExitCode::FAILURE;
    }
    match std::fs::remove_dir_all(paths.root()) {
        Ok(()) => {
            println!("purged {}", paths.root().display());
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ka-agent: purge: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// `ka-agent audit verify`: recompute the audit log's hash chain. Exit 0
/// when every record links to the one before it; exit 1 naming the first
/// record that does not (rewritten, removed or inserted outside the store).
pub fn audit_verify() -> std::process::ExitCode {
    let paths = Paths::new(Paths::default_root());
    if !paths.state_db().exists() {
        eprintln!(
            "ka-agent: no store at {} — run `ka-agent setup`",
            paths.state_db().display()
        );
        return std::process::ExitCode::FAILURE;
    }
    let store = match Store::open(&paths.state_db()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ka-agent: store: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match store.verify_audit_chain() {
        Ok(records) => {
            println!("audit chain intact: {records} records");
            std::process::ExitCode::SUCCESS
        }
        Err(ka_agent_store::StoreError::BrokenAuditChain { seq, why }) => {
            eprintln!(
                "ka-agent: audit chain broken at record {seq}: {why} — \
                 it was rewritten, removed or inserted outside ka-agent"
            );
            std::process::ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("ka-agent: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// `ka-agent transcript <session> [-o PATH]`: one session's transcript as
/// the self-contained HTML page `ka export --html` writes. The session is
/// the operator's own (the CLI acts as the operator); a missing strand
/// file is named, never invented.
pub fn transcript(session: Option<&str>, out: Option<PathBuf>) -> std::process::ExitCode {
    let paths = Paths::new(Paths::default_root());
    if !paths.state_db().exists() {
        eprintln!(
            "ka-agent: no store at {} — run `ka-agent setup`",
            paths.state_db().display()
        );
        return std::process::ExitCode::FAILURE;
    }
    let store = match Store::open(&paths.state_db()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ka-agent: store: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let row = match session {
        Some(prefix) => match store.find_session_by_prefix(prefix) {
            Ok(Some(s)) => s,
            Ok(None) => {
                eprintln!("ka-agent: no session matches {prefix:?}");
                return std::process::ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("ka-agent: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
        None => match store.list_recent_sessions(1, true) {
            Ok(mut rows) if !rows.is_empty() => rows.remove(0),
            Ok(_) => {
                eprintln!("ka-agent: no sessions yet");
                return std::process::ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("ka-agent: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
    };
    // A private conversation is the operator's own and its strand lives
    // in a scratch dir that is gone once the session ends.
    let Some(strand) = row.strand_path.as_deref() else {
        eprintln!(
            "ka-agent: session {} has no strand file yet — it is written after \
             the first completed turn",
            ka_agent_core::ids::short_id(row.id.as_str())
        );
        return std::process::ExitCode::FAILURE;
    };
    let page = match ka_agent_port::export_html(strand) {
        Ok(page) => page,
        Err(e) => {
            eprintln!("ka-agent: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let target = out.unwrap_or_else(|| {
        let stem = strand
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| ka_agent_core::ids::short_id(row.id.as_str()).to_string());
        PathBuf::from(format!("{stem}.html"))
    });
    match std::fs::write(&target, page) {
        Ok(()) => {
            println!("{}", target.display());
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ka-agent: cannot write {}: {e}", target.display());
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::copy_tree;

    #[test]
    fn copy_tree_creates_the_destination_and_copies_top_level_files() {
        let root = std::env::temp_dir().join(format!("ka-ops-copy-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("facts.md"), "top").unwrap();
        std::fs::write(src.join("nested/deep.md"), "deep").unwrap();
        // The destination does not exist: the `notes/` case of a backup and
        // the fresh root of a restore, where a tree of plain files used to be
        // dropped because `fs::copy` cannot create the parent.
        let dest = root.join("dest");
        let mut manifest = Vec::new();
        copy_tree(&src, &dest, &mut manifest).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("facts.md")).unwrap(),
            "top"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("nested/deep.md")).unwrap(),
            "deep"
        );
        manifest.sort();
        assert!(manifest.contains(&"facts.md".to_string()), "{manifest:?}");
        assert_eq!(manifest.len(), 2, "{manifest:?}");
        // A source that disappears is named, not swallowed.
        std::fs::remove_dir_all(&src).unwrap();
        let err = copy_tree(&src, &root.join("dest2"), &mut Vec::new()).unwrap_err();
        assert!(err.contains("src"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
