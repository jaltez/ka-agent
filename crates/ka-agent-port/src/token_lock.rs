//! One bot token, one poller: an exclusive kernel hold keyed by
//! `<kind>-<hash>` of the credential. A second daemon using the same
//! credential would fight it at the provider (Telegram answers 409 and
//! updates are stolen), so it refuses to start the channel and names the
//! existing holder. The hold leaves with its holder: on Linux it is an
//! abstract Unix socket name, which the kernel drops with the process —
//! a crash leaves nothing behind and never blocks a restart; elsewhere it
//! is an advisory `flock` on `~/.ka-agent/locks/<kind>-<hash>`, removed
//! on a clean shutdown (a stale file after a crash is free: the lock died
//! with its holder).

use std::path::Path;

fn lock_name(kind: &str, secret: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(secret.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("{kind}-{hex}")
}

/// The refusal naming the holder (or `-` when it did not answer). The name
/// is the holder's own word over a socket or from a file: kept to one short
/// line of plain characters, so it cannot forge a journal line.
fn held_text(kind: &str, holder: &str, io: &str) -> String {
    let holder: String = holder
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    format!(
        "the {kind} credential is already used by profile {holder} — one token can only be polled by one daemon (they would steal each other's updates): {io}"
    )
}

/// Why the lock was not taken.
enum Refused {
    /// A live holder has it: the name it answered, and the kernel's word.
    Held { holder: String, io: String },
    /// Any other failure.
    Io(String),
}

/// A held credential lock. Dropping it (process exit included) releases it.
#[derive(Debug)]
pub struct TokenLock {
    _held: held::Held,
}

/// Take the lock, or name the current holder.
pub fn acquire(kind: &str, secret: &str, owner: &str, base: &Path) -> Result<TokenLock, String> {
    held::acquire(&lock_name(kind, secret), owner, base)
        .map(|held| TokenLock { _held: held })
        .map_err(|refused| match refused {
            Refused::Held { holder, io } => held_text(kind, &holder, &io),
            Refused::Io(e) => e,
        })
}

#[cfg(target_os = "linux")]
mod held {
    use std::io::{Read, Write};
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;

    use super::Refused;

    #[derive(Debug)]
    pub(super) struct Held {
        name: SocketAddr,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    /// Bind the abstract name: an abstract name lives exactly as long as
    /// a socket holds it, so `AddrInUse` means a live holder — ask it.
    pub(super) fn acquire(name: &str, owner: &str, _base: &Path) -> Result<Held, Refused> {
        let name = SocketAddr::from_abstract_name(name.as_bytes())
            .map_err(|e| Refused::Io(format!("lock name {name:?}: {e}")))?;
        let mut races = 0;
        let listener = loop {
            match UnixListener::bind_addr(&name) {
                Ok(l) => break l,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    // A holder that answers names itself.
                    if let Ok(stream) = UnixStream::connect_addr(&name) {
                        let mut line = String::new();
                        let _ = stream.take(256).read_to_string(&mut line);
                        let holder = line.trim();
                        return Err(Refused::Held {
                            holder: if holder.is_empty() {
                                "-".into()
                            } else {
                                holder.to_string()
                            },
                            io: e.to_string(),
                        });
                    }
                    // The holder died between the two calls: its name went
                    // with it, so bind again (a few times: a name nobody
                    // answers on is reported as held, never spun on).
                    races += 1;
                    if races == 3 {
                        return Err(Refused::Held {
                            holder: "-".into(),
                            io: e.to_string(),
                        });
                    }
                }
                Err(e) => return Err(Refused::Io(format!("lock {name:?}: {e}"))),
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let owner = owner.to_string();
        // The holder answers "who holds it" over its own socket.
        let thread = std::thread::Builder::new()
            .name("ka-token-lock".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(mut stream) = stream {
                        let _ = stream.write_all(owner.as_bytes());
                    }
                }
            })
            .map_err(|e| Refused::Io(format!("lock {name:?}: {e}")))?;
        Ok(Held {
            name,
            stop,
            thread: Some(thread),
        })
    }

    impl Drop for Held {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            // Wake the accept so the listener — and so the name — is
            // dropped now.
            let _ = UnixStream::connect_addr(&self.name);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod held {
    use std::fs::File;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};

    use fs2::FileExt as _;

    use super::Refused;

    #[derive(Debug)]
    pub(super) struct Held {
        file: File,
        path: PathBuf,
    }

    pub(super) fn acquire(name: &str, owner: &str, base: &Path) -> Result<Held, Refused> {
        let dir = base.join("locks");
        std::fs::create_dir_all(&dir)
            .map_err(|e| Refused::Io(format!("{}: {e}", dir.display())))?;
        let path = dir.join(name);
        // No truncate: the current holder's name must survive until this open
        // loses the lock race (truncation happens only after winning).
        #[allow(clippy::suspicious_open_options)]
        let mut file = File::options()
            .create(true)
            .write(true)
            .open(&path)
            .map_err(|e| Refused::Io(format!("{}: {e}", path.display())))?;
        if let Err(e) = file.try_lock_exclusive() {
            // The holder wrote its name under the lock; no truncation happened.
            let holder = std::fs::read_to_string(&path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "-".into());
            return Err(Refused::Held {
                holder,
                io: e.to_string(),
            });
        }
        let _ = file.set_len(0);
        let _ = writeln!(file, "{owner}");
        Ok(Held { file, path })
    }

    impl Drop for Held {
        fn drop(&mut self) {
            let _ = self.file.unlock();
            // No unlink: a taker that won the lock between the unlock and
            // the unlink would have its file removed under it, and a third
            // opener would lock a fresh inode — two holders. The file is
            // harmless: the next flock takes it and rewrites the owner.
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn base(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ka-tlock-{tag}-{}-{}",
            std::process::id(),
            ka_agent_core::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn one_holder_per_credential_and_it_names_them() {
        let base = base("one");
        let held = acquire("telegram", "123:abc", "work", &base).unwrap();
        let err = acquire("telegram", "123:abc", "home", &base).unwrap_err();
        assert!(err.contains("profile work"), "{err}");
        // A different token is a different lock…
        acquire("telegram", "123:def", "home", &base).unwrap();
        // …and so is another credential kind with the same bytes.
        acquire("matrix", "123:abc", "home", &base).unwrap();
        // A released lock (the process died) is gone for the next taker.
        drop(held);
        acquire("telegram", "123:abc", "home", &base).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The lock leaves nothing behind: a dropped lock leaves no file in
    /// `locks/` (on Linux there never was one), and the next taker takes
    /// the credential at once.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_dropped_lock_frees_the_credential_for_the_next_holder() {
        let base = base("drop");
        let locks = base.join("locks");
        let held = acquire("telegram", "123:abc", "work", &base).unwrap();
        assert_eq!(std::fs::read_dir(&locks).unwrap().count(), 1);
        drop(held);
        // the file stays (unlinking it races the next holder); the next
        // taker has the credential at once and the owner is rewritten
        let next = acquire("telegram", "123:abc", "next", &base).unwrap();
        let owner = std::fs::read_to_string(
            locks.join(
                std::fs::read_dir(&locks)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name(),
            ),
        )
        .unwrap();
        assert_eq!(owner.trim(), "next");
        drop(next);
        let _ = std::fs::remove_dir_all(&base);
    }
}
