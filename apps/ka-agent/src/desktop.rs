//! `ka-agent desktop`: the web control panel in its own app window.
//!
//! No Tauri/Electron: an installed Chromium-family browser already has an
//! app mode (`--app=<url>`) that drops the tab strip and address bar, which
//! is the whole desktop shell. The URL is the same one-shot login link
//! `ka-agent dashboard` prints, so the window authenticates on open.

use std::path::{Path, PathBuf};

use crate::dashboard;

fn fail(msg: &str) -> std::process::ExitCode {
    eprintln!("ka-agent: {msg}");
    std::process::ExitCode::FAILURE
}

pub fn desktop(
    config: PathBuf,
    url: Option<String>,
    browser: Option<String>,
    print: bool,
) -> std::process::ExitCode {
    // `--url` skips resolution entirely (tests, a public URL, a relay);
    // otherwise the daemon publishes `web.url` and we mint a one-shot link.
    let link = match url {
        Some(url) => url,
        None => match dashboard::login_link(&config) {
            Ok(link) => link,
            Err(msg) => return fail(&msg),
        },
    };
    // `--browser` is the explicit override; the env var is the same escape
    // hatch one level down, for shells and launchers that cannot pass args.
    let forced = browser.or_else(|| {
        std::env::var("KA_DESKTOP_BROWSER")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });

    if print {
        if let Some((program, args)) = chosen(&link, forced) {
            println!("{}", invocation_line(&program, &args));
        }
        return std::process::ExitCode::SUCCESS;
    }

    match forced {
        Some(program) => {
            let args = app_args(&link);
            if try_launch(&program, &args) {
                std::process::ExitCode::SUCCESS
            } else {
                // A forced program is an instruction, not a preference:
                // quietly opening a tab would hide the typo or the missing
                // install.
                fail(&format!(
                    "could not start {program} in app mode — is it installed and on PATH?"
                ))
            }
        }
        None => {
            for (bin, args) in candidates(&link) {
                if try_launch(&bin, &args) {
                    return std::process::ExitCode::SUCCESS;
                }
            }
            fallback(&link)
        }
    }
}

/// The app-mode argument, verbatim: `--browser` and the env var go through
/// the same builder so a forced program launches a window too, not a tab.
fn app_args(url: &str) -> Vec<String> {
    vec![format!("--app={url}")]
}

/// App-mode launchers in preference order for this platform. Pure except
/// for `is_wsl`, which only reorders the list (WSL sees both worlds).
fn candidates(url: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        // A bundle name is not an executable: `open -na` starts the app
        // instance and `--args` forwards the app-mode flag to it.
        for app in [
            "Google Chrome",
            "Microsoft Edge",
            "Chromium",
            "Brave Browser",
        ] {
            out.push((
                "open".into(),
                vec![
                    "-na".into(),
                    app.into(),
                    "--args".into(),
                    format!("--app={url}"),
                ],
            ));
        }
    }
    #[cfg(windows)]
    {
        // Edge and Chrome are not on PATH on a normal Windows install; the
        // per-user and per-machine locations are the reliable ones.
        for root in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
            let Some(base) = std::env::var_os(root) else {
                continue;
            };
            let base = PathBuf::from(base);
            for rel in [
                "Microsoft/Edge/Application/msedge.exe",
                "Google/Chrome/Application/chrome.exe",
            ] {
                let path = base.join(rel);
                if path.is_file() {
                    out.push((path.display().to_string(), app_args(url)));
                }
            }
        }
        for exe in ["msedge", "chrome"] {
            out.push((exe.into(), app_args(url)));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // WSL: the Windows browser is the one with a desktop window, and a
        // Linux distro may have no GUI browser at all. `try_spawn` skips an
        // absolute path that does not exist, so a browser-less Windows
        // setup still reaches the Linux candidates below.
        if dashboard::is_wsl() {
            for exe in [
                "/mnt/c/Program Files/Google/Chrome/Application/chrome.exe",
                "/mnt/c/Program Files (x86)/Google/Chrome/Application/chrome.exe",
                "/mnt/c/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
                "/mnt/c/Program Files/Microsoft/Edge/Application/msedge.exe",
            ] {
                out.push((exe.into(), app_args(url)));
            }
        }
        for bin in [
            "google-chrome",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "brave-browser",
            "vivaldi",
        ] {
            out.push((bin.into(), app_args(url)));
        }
    }
    out
}

/// The invocation `--print` shows: the forced program as given, else the
/// first candidate present on this machine, else the first candidate (so a
/// bare install still prints the command it would try).
fn chosen(url: &str, forced: Option<String>) -> Option<(String, Vec<String>)> {
    if let Some(program) = forced {
        return Some((program, app_args(url)));
    }
    let list = candidates(url);
    if let Some(found) = list.iter().find(|(bin, _)| resolvable(bin)).cloned() {
        return Some(found);
    }
    list.into_iter().next()
}

/// `program arg1 arg2 …`: no quoting, so this line is directly pasteable
/// and greppable in tests.
fn invocation_line(program: &str, args: &[String]) -> String {
    if args.is_empty() {
        program.to_string()
    } else {
        format!("{program} {}", args.join(" "))
    }
}

/// Whether `bin` could be started: an absolute path must exist, a bare
/// name must appear in PATH. Only `--print` needs this — launching asks
/// the OS to resolve the name and reports failure through `spawn`.
fn resolvable(bin: &str) -> bool {
    let path = Path::new(bin);
    if path.is_absolute() {
        return path.exists();
    }
    std::env::var_os("PATH").is_some_and(|dirs| {
        std::env::split_paths(&dirs).any(|dir| {
            let candidate = dir.join(bin);
            candidate.is_file()
        })
    })
}

fn try_launch(bin: &str, args: &[String]) -> bool {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    dashboard::try_spawn(bin, &refs)
}

/// No Chromium-family app-mode browser started: hand the same one-shot
/// link to the normal browser launcher, which is better than an error.
fn fallback(link: &str) -> std::process::ExitCode {
    if dashboard::open_browser(link) {
        println!("(no app-mode browser found — opened the panel in a normal browser tab)");
    } else {
        println!("open: {link}");
        println!("(couldn't launch a browser — paste the URL above)");
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn app_mode_is_one_argument() {
        assert_eq!(
            app_args("http://127.0.0.1:8480/auth?token=abc"),
            vec!["--app=http://127.0.0.1:8480/auth?token=abc"]
        );
    }

    #[test]
    fn print_line_is_the_program_then_its_arguments() {
        assert_eq!(
            invocation_line(
                "chromium",
                &app_args("http://127.0.0.1:8480/auth?token=abc")
            ),
            "chromium --app=http://127.0.0.1:8480/auth?token=abc"
        );
        assert_eq!(
            invocation_line("open", &["-na".to_string(), "Google Chrome".to_string()]),
            "open -na Google Chrome"
        );
        assert_eq!(invocation_line("/bin/true", &[]), "/bin/true");
    }

    #[test]
    fn forced_program_keeps_app_mode() {
        let (program, args) = chosen("http://x", Some("brave".into())).unwrap();
        assert_eq!(program, "brave");
        assert_eq!(args, vec!["--app=http://x"]);
    }

    #[test]
    fn candidates_start_with_the_platform_browser() {
        let list = candidates("http://127.0.0.1:8480/");
        assert!(!list.is_empty(), "every platform has a candidate");
        let (program, args) = &list[0];
        #[cfg(target_os = "macos")]
        {
            assert_eq!(program, "open");
            assert!(args.iter().any(|a| a == "Google Chrome"));
            assert!(args.iter().any(|a| a == "--app=http://127.0.0.1:8480/"));
        }
        #[cfg(windows)]
        {
            assert!(
                program.to_ascii_lowercase().contains("msedge"),
                "Windows starts with Edge: {program}"
            );
            assert_eq!(args, &app_args("http://127.0.0.1:8480/"));
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            if dashboard::is_wsl() {
                assert!(
                    program.ends_with(".exe") || program == "google-chrome",
                    "WSL starts with the Windows browser: {program}"
                );
            } else {
                assert_eq!(program, "google-chrome");
            }
            assert!(args.iter().all(|a| a.starts_with("--app=")));
        }
    }

    #[test]
    fn app_mode_candidates_all_pass_the_app_flag() {
        for (program, args) in candidates("http://x") {
            if program != "open" {
                assert_eq!(args, vec!["--app=http://x"], "{program}");
            }
        }
    }
}
