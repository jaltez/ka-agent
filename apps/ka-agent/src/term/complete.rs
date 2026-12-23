//! Tab completion: `/word` completes command names/aliases; `@word`
//! completes paths relative to the workspace; the word after `/model`
//! completes vendor and model selectors from a table built once at
//! startup (≤ 10 candidates shown, a single match is inserted).

use super::editor::Editor;
use ka_agent_port::registry::ModelsListing;

/// One completion: the replacement text and a human hint.
pub struct Completion {
    pub insert: String,
    pub hint: String,
}

/// A Tab cycle: the candidates for the word under the cursor, and where
/// that word starts in the draft. Both terminal clients use it: it changes
/// the draft and reports the candidates, and draws nothing.
#[derive(Default)]
pub struct Cycle {
    candidates: Vec<Completion>,
    index: usize,
    /// Where the cycled word starts in the draft, in chars.
    start: Option<usize>,
}

/// One vendor's slice of the `/model` completion table.
struct VendorEntry {
    /// ka vendor name (the selector prefix).
    name: String,
    /// The vendor row's hint: the provider note, else `(N models)`.
    hint: String,
    /// Full selectors (recommended first) with per-model hints.
    models: Vec<(String, String)>,
}

/// The commands Tab offers: the shared table filtered by the one rule
/// routing enforces for a role, read once where the Terminal is
/// constructed (an empty table offers no command).
#[derive(Default)]
pub struct Commands(Vec<&'static ka_agent_channels::commands::CommandSpec>);

impl Commands {
    /// What `role` may run on this install: what `/help` lists for it.
    pub fn for_role(runtime: &ka_agent_runtime::Runtime, role: &str) -> Self {
        Self(ka_agent_channels::commands_for(runtime, role).collect())
    }

    /// The rule's admin case without a runtime to ask (an attached
    /// client has none): every command.
    pub fn operator() -> Self {
        Self(ka_agent_channels::commands::COMMANDS.iter().collect())
    }
}

/// The `/model <partial>` completion table: every vendor in display
/// order with its full selectors, recommended first — the same source
/// the `/model` picker lists. Built once where the Terminal is
/// constructed; empty when there is nothing to offer, and `/model `
/// then completes nothing beyond commands.
#[derive(Default)]
pub struct Models(Vec<VendorEntry>);

impl Models {
    /// From the models.dev registry cache under `root` (no fetch):
    /// catalog vendors in display order, each with its
    /// `registry::merged_preferred` selectors.
    pub fn from_registry_cache(root: &std::path::Path) -> Self {
        let reg = ka_agent_port::registry::read_cache(root)
            .map(|(body, at)| ka_agent_port::registry::snapshot(&body, at, true));
        Self::from_listing(ka_agent_port::registry::listing(reg.as_ref(), None))
    }

    fn from_listing(listing: ModelsListing) -> Self {
        Self(
            listing
                .providers
                .into_iter()
                .map(|p| {
                    let recommended = ka_agent_port::catalog::default_model(&p.name);
                    let models: Vec<(String, String)> = p
                        .models
                        .into_iter()
                        .map(|selector| {
                            let hint = if Some(selector.as_str()) == recommended {
                                "recommended".to_string()
                            } else {
                                String::new()
                            };
                            (selector, hint)
                        })
                        .collect();
                    VendorEntry {
                        hint: if p.note.is_empty() {
                            format!("({} models)", models.len())
                        } else {
                            p.note
                        },
                        name: p.name,
                        models,
                    }
                })
                .collect(),
        )
    }

    /// The word after `/model`: no `/` in the partial → the matching
    /// vendors (inserting `vendor/`); `vendor/…` → that vendor's
    /// matching full selectors. Display order kept, ≤ 10 candidates.
    fn complete_arg(&self, partial: &str) -> Vec<Completion> {
        let mut out = Vec::new();
        if let Some((vendor, _)) = partial.split_once('/') {
            out.extend(
                self.0
                    .iter()
                    .filter(|v| v.name == vendor)
                    .flat_map(|v| v.models.iter())
                    .filter(|(selector, _)| selector.starts_with(partial))
                    .map(|(selector, hint)| Completion {
                        insert: selector.clone(),
                        hint: hint.clone(),
                    }),
            );
        } else {
            out.extend(
                self.0
                    .iter()
                    .filter(|v| v.name.starts_with(partial))
                    .map(|v| Completion {
                        insert: format!("{}/", v.name),
                        hint: v.hint.clone(),
                    }),
            );
        }
        out.truncate(10);
        out
    }
}

/// Complete the word under the cursor: `/word` completes the commands
/// `commands` holds (names and aliases), `@word` paths, the word after
/// `/model` selectors.
pub fn complete(
    input: &str,
    workspace: &std::path::Path,
    models: &Models,
    commands: &Commands,
) -> Vec<Completion> {
    let word_start = input.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
    let word = &input[word_start..];
    // `/model <partial>`: the command's first argument completes
    // selectors instead of paths; the bare command word still completes
    // as a command below.
    if input[..word_start].split_whitespace().eq(["/model"]) {
        return models.complete_arg(word);
    }
    if let Some(stem) = word.strip_prefix('/') {
        let stem = stem.split_whitespace().next().unwrap_or("");
        let mut out = Vec::new();
        for spec in &commands.0 {
            let mut names = vec![spec.name];
            names.extend(spec.aliases.iter().copied());
            for name in names {
                if name.starts_with(stem) {
                    out.push(Completion {
                        insert: format!("/{name}"),
                        hint: spec.summary.to_string(),
                    });
                }
            }
        }
        out.sort_by(|a, b| a.insert.cmp(&b.insert));
        out.dedup_by(|a, b| a.insert == b.insert);
        return out;
    }
    if let Some(stem) = word.strip_prefix('@') {
        let (dir_part, file_stem) = match stem.rfind('/') {
            Some(i) => (&stem[..=i], &stem[i + 1..]),
            None => ("", stem),
        };
        let base = if dir_part.is_empty() {
            workspace.to_path_buf()
        } else {
            workspace.join(dir_part)
        };
        let Ok(entries) = std::fs::read_dir(&base) else {
            return Vec::new();
        };
        let mut out: Vec<Completion> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with(file_stem) || name.starts_with('.') {
                    return None;
                }
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                Some(Completion {
                    insert: format!("@{dir_part}{name}{}", if is_dir { "/" } else { "" }),
                    hint: if is_dir {
                        "dir".to_string()
                    } else {
                        String::new()
                    },
                })
            })
            .collect();
        out.sort_by(|a, b| a.insert.cmp(&b.insert));
        out.truncate(10);
        return out;
    }
    Vec::new()
}

impl Cycle {
    /// Tab: complete the word under the cursor. Nothing to complete gives
    /// `None`; a single match is inserted and gives `None` too; several arm
    /// the cycle — the first inserts, every later Tab steps to the next —
    /// and give the candidates as the row to show.
    pub fn tab(
        &mut self,
        editor: &mut Editor,
        workspace: &std::path::Path,
        models: &Models,
        commands: &Commands,
        width: usize,
    ) -> Option<String> {
        let text = editor.text();
        if self.candidates.is_empty() {
            let candidates = complete(&text, workspace, models, commands);
            match candidates.as_slice() {
                [] => return None,
                [one] => {
                    editor.set(&with_candidate(&text, last_word_start(&text), &one.insert));
                    return None;
                }
                _ => {
                    self.start = Some(last_word_start(&text));
                    self.index = 0;
                    self.candidates = candidates;
                }
            }
        } else {
            self.index = (self.index + 1) % self.candidates.len();
        }
        let insert = self.candidates[self.index].insert.clone();
        editor.set(&with_candidate(&text, self.start.unwrap_or(0), &insert));
        Some(row(&self.candidates, width))
    }

    /// Any key but Tab ends the cycle.
    pub fn end(&mut self) {
        self.candidates.clear();
        self.start = None;
    }
}

/// Where the last word of the draft starts, in chars.
fn last_word_start(text: &str) -> usize {
    text.rfind(char::is_whitespace)
        .map_or(0, |i| text[..=i].chars().count())
}

/// The draft from `start` on replaced by a candidate. One ending in `/` (a
/// directory, a model vendor) keeps the cursor attached, so the next Tab
/// completes inside it; anything else readies the next word.
fn with_candidate(text: &str, start: usize, insert: &str) -> String {
    let head: String = text.chars().take(start).collect();
    let pad = if insert.ends_with('/') { "" } else { " " };
    format!("{head}{insert}{pad}")
}

/// The candidates as one row, each with its hint (paths without one), cut
/// to `width` columns.
pub fn row(candidates: &[Completion], width: usize) -> String {
    let joined = candidates
        .iter()
        .map(|c| {
            if c.hint.is_empty() || c.insert.starts_with('@') {
                c.insert.clone()
            } else {
                format!("{} ({})", c.insert, c.hint)
            }
        })
        .collect::<Vec<_>>()
        .join("  ");
    super::view::truncate_display(&joined, width)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use ka_agent_runtime::surface::Surface;
    use ka_agent_runtime::{Paths, Runtime};

    struct NullSurface;
    impl Surface for NullSurface {
        fn emit(&self, _env: &ka_agent_runtime::Envelope) {}
    }

    /// A runtime whose config defines `roles`, over a fresh store.
    fn runtime_with(roles: Vec<ka_agent_core::config::RoleSpec>) -> Runtime {
        let dir = std::env::temp_dir().join(format!(
            "ka-comp-rt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store =
            std::sync::Arc::new(ka_agent_store::Store::open(&dir.join("state.db")).unwrap());
        Runtime::new(
            ka_agent_core::DaemonConfig {
                workspace: dir.clone(),
                roles,
                ..ka_agent_core::DaemonConfig::default()
            },
            Paths::new(dir),
            store,
            ka_agent_port::WorkerPort::default(),
            std::sync::Arc::new(NullSurface),
        )
        .unwrap()
    }

    fn operator_table() -> Commands {
        let role = ka_agent_core::Principal::operator().role;
        Commands::for_role(&runtime_with(Vec::new()), &role)
    }

    #[test]
    fn completes_commands_and_paths() {
        let ws = std::env::temp_dir().join(format!("ka-comp-{}", std::process::id()));
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("README.md"), "x").unwrap();
        std::fs::write(ws.join("report.txt"), "x").unwrap();
        let empty = Models::default();
        let all = operator_table();

        let cmds = complete("/sta", &ws, &empty, &all);
        assert!(
            cmds.iter().any(|c| c.insert == "/status"),
            "{:?}",
            cmds.iter().map(|c| &c.insert).collect::<Vec<_>>()
        );
        // Aliases complete too.
        let alias = complete("/q", &ws, &empty, &all);
        assert!(
            alias.iter().any(|c| c.insert == "/quit"),
            "{:?}",
            alias.len()
        );

        let files = complete("@RE", &ws, &empty, &all);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].insert, "@README.md");

        let dirs = complete("@sr", &ws, &empty, &all);
        assert_eq!(dirs[0].insert, "@src/");

        // The rule's admin case is the whole table, with or without a runtime.
        let every: Vec<&str> = ka_agent_channels::commands::COMMANDS
            .iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(all.0.iter().map(|c| c.name).collect::<Vec<_>>(), every);
        assert_eq!(
            Commands::operator()
                .0
                .iter()
                .map(|c| c.name)
                .collect::<Vec<_>>(),
            every
        );

        assert!(complete("plain text", &ws, &empty, &all).is_empty());
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Tab offers a role only what `/help` lists for it (the rule routing
    /// enforces): the local surface speaks as the operator, so this is the
    /// table a subject's surface would complete from.
    #[test]
    fn completes_only_the_commands_a_role_may_use() {
        let ws = std::env::temp_dir();
        let runtime = runtime_with(vec![ka_agent_core::config::RoleSpec {
            name: "dev".into(),
            mode: "readonly".into(),
            commands: vec!["remind".into(), "history".into()],
            ..ka_agent_core::config::RoleSpec::default()
        }]);
        let dev = Commands::for_role(&runtime, "dev");
        let names: Vec<String> = complete("/", &ws, &Models::default(), &dev)
            .into_iter()
            .map(|c| c.insert)
            .collect();
        assert_eq!(names, ["/help", "/history", "/remind", "/start", "/status"]);
        // A prefix shared with a command the role lacks completes to the
        // allowed one only.
        let skills = complete("/sk", &ws, &Models::default(), &dev);
        assert!(
            skills.is_empty(),
            "{:?}",
            skills.iter().map(|c| &c.insert).collect::<Vec<_>>()
        );
        assert!(
            !complete("/quit", &ws, &Models::default(), &dev)
                .iter()
                .any(|c| c.insert == "/quit")
        );
    }

    #[test]
    fn completes_model_selectors() {
        let ws = std::env::temp_dir().join(format!("ka-comp-model-{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        // No registry cache under `ws`: the table falls back to the
        // catalog, exactly like the picker's listing.
        let models = Models::from_registry_cache(&ws);
        let all = operator_table();

        // `/model ` offers vendors in catalog display order.
        let vendors = complete("/model ", &ws, &models, &all);
        assert_eq!(vendors[0].insert, "anthropic/");
        assert!(vendors.iter().all(|c| c.insert.ends_with('/')));

        // `vendor/` offers that vendor's full selectors, the
        // recommended one first and flagged.
        let anthropic = complete("/model anthropic/", &ws, &models, &all);
        assert_eq!(anthropic[0].insert, "anthropic/claude-sonnet-5");
        assert_eq!(anthropic[0].hint, "recommended");
        assert!(anthropic.iter().all(|c| c.insert.starts_with("anthropic/")));

        // Partials filter by prefix, on both halves of the selector.
        let filtered = complete("/model an", &ws, &models, &all);
        assert!(filtered.iter().all(|c| c.insert.starts_with("an")));
        assert!(filtered.iter().any(|c| c.insert == "anthropic/"));
        let ids = complete("/model anthropic/claude-s", &ws, &models, &all);
        assert!(
            ids.iter()
                .all(|c| c.insert.starts_with("anthropic/claude-s"))
        );

        // An empty table offers nothing after `/model `.
        assert!(complete("/model ", &ws, &Models::default(), &all).is_empty());

        // Only the command's first argument completes; everything else
        // keeps today's behavior (the bare command completes as one).
        assert!(complete("/model a b", &ws, &models, &all).is_empty());
        assert!(complete("/memory an", &ws, &models, &all).is_empty());
        let cmd = complete("/model", &ws, &models, &all);
        assert!(cmd.iter().any(|c| c.insert == "/model"));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn tab_inserts_a_single_match_and_cycles_through_several() {
        let ws = std::env::temp_dir().join(format!("ka-cycle-{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        let (models, mut editor, mut cycle) =
            (Models::default(), Editor::default(), Cycle::default());
        let all = operator_table();

        // Nothing completes a plain word.
        editor.set("plain te");
        assert_eq!(cycle.tab(&mut editor, &ws, &models, &all, 80), None);
        assert_eq!(editor.text(), "plain te");

        // One command starts with `/hist`: it is inserted, ready for Enter.
        editor.set("/hist");
        assert_eq!(cycle.tab(&mut editor, &ws, &models, &all, 80), None);
        assert_eq!(editor.text(), "/history ");

        // Several commands share a prefix: the first inserts and the
        // candidates come back as one row; each later Tab steps through
        // them.
        editor.set("/sk");
        let candidates = complete("/sk", &ws, &models, &all);
        assert!(candidates.len() > 1, "{} candidates", candidates.len());
        assert_eq!(
            cycle.tab(&mut editor, &ws, &models, &all, 200),
            Some(row(&candidates, 200))
        );
        assert_eq!(editor.text(), format!("{} ", candidates[0].insert));
        cycle.tab(&mut editor, &ws, &models, &all, 200);
        assert_eq!(editor.text(), format!("{} ", candidates[1].insert));
        // The row is cut to the width it is shown at.
        let narrow = cycle.tab(&mut editor, &ws, &models, &all, 12).unwrap();
        assert!(narrow.chars().count() <= 12, "{narrow}");

        // Any other key ends the cycle: Tab then starts over, and after a
        // completed word there is nothing to complete.
        let settled = editor.text();
        cycle.end();
        assert_eq!(cycle.tab(&mut editor, &ws, &models, &all, 200), None);
        assert_eq!(editor.text(), settled);
        let _ = std::fs::remove_dir_all(&ws);
    }
}
