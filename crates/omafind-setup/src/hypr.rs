//! Omafind's Hyprland config: one file Omafind owns, `~/.config/hypr/omafind.lua`, with the keybinding, the window rules and
//! the autostart line, loaded by one line in `~/.config/hypr/hyprland.lua`:
//!
//! ```text
//! require("hypr.omafind") -- omafind
//! ```
//!
//! Omarchy's `hyprland.lua` requires `hypr.bindings`, `hypr.autostart` and friends; a `windows.lua` is not loaded
//! by every version of it, so a file of our own with a require is the only arrangement that works everywhere.
//! Earlier Omafind builds appended marked lines to the three files; those are removed on install and uninstall.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub const MARKER: &str = "-- omafind";
pub const FILE: &str = "omafind.lua";
const HYPRLAND: &str = "hyprland.lua";
const HEADER: &str = "-- Omafind: written by `omafind setup`; `omafind uninstall` removes it. Edit freely, Omafind only adds what is missing.\n";
const INTRO: &str = "-- Omafind: search your files (omafind.lua is written by `omafind setup`).";
pub const REQUIRE_LINE: &str = "require(\"hypr.omafind\") -- omafind";

pub const BINDING: &str = "o.bind(\"SUPER + CTRL + G\", \"Omafind\", \"omafind toggle\")";
pub const RULES: &str = "o.window({ class = \"^omafind$\" }, { workspace = \"special:omafind silent\" })\n\
o.window({ class = \"^omafind$\" }, { float = true })\n\
o.window({ class = \"^omafind$\" }, { center = true })";
pub const AUTOSTART: &str = "o.launch_on_start(\"omafind-app\")";

/// What `omafind.lua` holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Parts {
    pub binding: bool,
    pub rules: bool,
    pub autostart: bool,
}

pub fn config_dir() -> PathBuf {
    omafind_core::paths::config_dir()
        .parent()
        .map(|p| p.join("hypr"))
        .unwrap_or_else(|| PathBuf::from("~/.config/hypr"))
}

/// A file's bytes, none when it doesn't exist yet. Bytes, since a config with a stray Latin-1 character still loads in
/// Hyprland; an unreadable one is an error, never taken for an empty one.
fn read(path: &Path) -> Result<Vec<u8>> {
    match std::fs::read(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        read => read.with_context(|| format!("reading {}", path.display())),
    }
}

/// Adds to the end of a file, so what is already in it can't be lost.
fn append(path: &Path, existing: &[u8], text: &str) -> Result<()> {
    let newline = if existing.is_empty() || existing.ends_with(b"\n") {
        ""
    } else {
        "\n"
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(format!("{newline}{text}").as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

/// Takes the lines that match out of a file, leaving the rest as it is. Says whether there were any.
fn drop_lines(path: &Path, matches: impl Fn(&str) -> bool) -> Result<bool> {
    let text = read(path)?;
    let kept: Vec<u8> = text
        .split_inclusive(|b| *b == b'\n')
        .filter(|l| !matches(&String::from_utf8_lossy(l)))
        .flatten()
        .copied()
        .collect();
    if kept.len() == text.len() {
        return Ok(false);
    }
    std::fs::write(path, kept).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

fn standalone_require(line: &str) -> bool {
    matches!(
        line.trim(),
        r#"require("hypr.omafind")"# | "require('hypr.omafind')"
    )
}

fn is_required(hyprland_lua: &[u8]) -> bool {
    statements(&String::from_utf8_lossy(hyprland_lua))
        .iter()
        .any(|s| {
            let s = s.trim();
            (s.contains("require") && s.contains("hypr")
                || s.contains("dofile")
                || s.contains("loadfile") && s.ends_with("()"))
                && s.split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| word == "omafind")
        })
}

/// The length of the `[[…]]` or `[=[…]=]` that `text` starts with, up to the end when it isn't closed.
fn long_bracket(text: &str) -> Option<usize> {
    let level = text
        .strip_prefix('[')?
        .bytes()
        .take_while(|b| *b == b'=')
        .count();
    let open = level + 2;
    if text.as_bytes().get(level + 1) != Some(&b'[') {
        return None;
    }
    let close = format!("]{}]", "=".repeat(level));
    Some(
        text[open..]
            .find(&close)
            .map_or(text.len(), |at| open + at + close.len()),
    )
}

/// The Lua statements in `text` without its comments. A call spread over several lines is one statement.
fn statements(text: &str) -> Vec<String> {
    let (mut all, mut current, mut depth) = (Vec::new(), String::new(), 0usize);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        if let Some(comment) = rest.strip_prefix("--") {
            len = 2 + long_bracket(comment)
                .unwrap_or_else(|| comment.find('\n').unwrap_or(comment.len()));
            rest = &rest[len..];
            continue;
        }
        match c {
            '"' | '\'' => {
                let mut escaped = false;
                len = rest[1..]
                    .find(|n| {
                        let ends = !escaped && (n == c || n == '\n');
                        escaped = !escaped && n == '\\';
                        ends
                    })
                    .map_or(rest.len(), |at| at + 2);
            }
            '[' => len = long_bracket(rest).unwrap_or(len),
            '(' | '{' => depth += 1,
            ')' | '}' => depth = depth.saturating_sub(1),
            '\n' | ';' if depth == 0 => {
                all.push(std::mem::take(&mut current));
                rest = &rest[len..];
                continue;
            }
            _ => {}
        }
        current.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    all.push(current);
    all
}

/// Whether `code` has a rule for the window that sets what `rule` sets, to whatever value.
fn has_rule(code: &[String], rule: &str) -> bool {
    let sets = rule
        .rsplit_once("{ ")
        .and_then(|(_, r)| r.split_once(" ="))
        .map_or(rule, |(name, _)| name);
    code.iter()
        .any(|s| s.contains("^omafind$") && s.contains(sets))
}

/// Which parts `code` has, by what they do rather than word for word: the user may have picked another key or size.
fn parts_in(code: &[String]) -> Parts {
    Parts {
        binding: code.iter().any(|s| {
            s.split_once('(').is_some_and(|(name, args)| {
                name.trim_end().ends_with(".bind") && args.contains("omafind toggle")
            })
        }),
        rules: RULES.lines().all(|rule| has_rule(code, rule)),
        autostart: code
            .iter()
            .any(|s| s.contains("launch_on_start") && s.contains("omafind-app")),
    }
}

/// Which parts are installed right now (the file's contents, and only if `hyprland.lua` loads it).
pub fn installed() -> Parts {
    installed_in(&config_dir())
}

fn installed_in(dir: &Path) -> Parts {
    if !read(&dir.join(HYPRLAND)).is_ok_and(|t| is_required(&t)) {
        return Parts::default();
    }
    parts_in(&statements(&String::from_utf8_lossy(
        &read(&dir.join(FILE)).unwrap_or_default(),
    )))
}

/// Adds the parts wanted that `omafind.lua` doesn't have yet and makes sure it is required.
pub fn install(wanted: Parts) -> Result<bool> {
    install_in(&config_dir(), wanted)
}

fn install_in(dir: &Path, wanted: Parts) -> Result<bool> {
    let (ours, main) = (dir.join(FILE), dir.join(HYPRLAND));
    let (existing, hyprland) = (read(&ours)?, read(&main)?);
    let required = is_required(&hyprland);
    let current = statements(&String::from_utf8_lossy(&existing));
    let have = parts_in(&current);
    if !required && have.binding && !wanted.binding {
        anyhow::bail!(
            "Loading {} would enable its shortcut. Remove the binding or choose to enable it.",
            ours.display()
        );
    }
    remove_legacy_lines(dir)?;
    let mut text = String::new();
    if wanted.binding && !have.binding {
        text.push_str("\n-- Show or hide the search window.\n");
        text.push_str(BINDING);
        text.push('\n');
    }
    if wanted.rules && !have.rules {
        text.push_str("\n-- The window lives in its own special workspace, like the scratchpad console: showing it is a workspace\n-- toggle, and Hyprland dims what is behind it.\n");
        for rule in RULES.lines().filter(|rule| !has_rule(&current, rule)) {
            text.push_str(rule);
            text.push('\n');
        }
    }
    if wanted.autostart && !have.autostart {
        text.push_str("\n-- Keep the window ready so it opens instantly.\n");
        text.push_str(AUTOSTART);
        text.push('\n');
    }
    if existing.is_empty() {
        text.insert_str(0, HEADER);
    }
    std::fs::create_dir_all(dir)?;
    let mut changed = false;
    if !text.is_empty() {
        append(&ours, &existing, &text)?;
        changed = true;
    }
    if !required {
        append(&main, &hyprland, &format!("\n{INTRO}\n{REQUIRE_LINE}\n"))?;
        changed = true;
    }
    Ok(changed)
}

/// Earlier builds appended marked lines to bindings.lua, windows.lua and autostart.lua.
fn remove_legacy_lines(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut touched = Vec::new();
    for file in ["bindings.lua", "windows.lua", "autostart.lua"] {
        let path = dir.join(file);
        if drop_lines(&path, |l| {
            l.trim_end().strip_suffix(MARKER).is_some_and(|code| {
                let code = code.trim();
                code == BINDING || code == AUTOSTART || RULES.lines().any(|rule| rule == code)
            })
        })? {
            touched.push(path);
        }
    }
    Ok(touched)
}

/// Removes the generated file, its require line, and any legacy lines. Returns what was touched.
pub fn uninstall() -> Result<Vec<PathBuf>> {
    uninstall_in(&config_dir())
}

fn uninstall_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut touched = remove_legacy_lines(dir)?;
    let (ours, main) = (dir.join(FILE), dir.join(HYPRLAND));
    let owned = read(&ours)?.starts_with(HEADER.as_bytes());
    // The line that loads the file goes first: without the file it would be an error in Hyprland.
    let unloaded = drop_lines(&main, |l| {
        matches!(l.trim(), REQUIRE_LINE | INTRO) || standalone_require(l)
    })?;
    // A custom load alongside other code cannot be removed as a whole line.
    if is_required(&read(&main)?) {
        anyhow::bail!(
            "Remove the custom load of {FILE} from {} and run uninstall again",
            main.display()
        );
    }
    if owned {
        std::fs::remove_file(&ours)?;
        touched.push(ours);
    }
    if unloaded {
        touched.push(main);
    }
    Ok(touched)
}

/// Asks Hyprland to re-read its config.
pub fn reload() {
    let _ = std::process::Command::new("hyprctl").arg("reload").output();
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Parts = Parts {
        binding: true,
        rules: true,
        autostart: true,
    };

    #[test]
    fn declining_the_shortcut_does_not_activate_a_dormant_binding() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join(FILE);
        let binding = "o.bind('SUPER + F', 'Find', 'omafind toggle')";
        std::fs::write(&ours, binding).unwrap();
        let no_key = Parts {
            binding: false,
            ..ALL
        };
        assert!(install_in(dir.path(), no_key).is_err());
        assert!(!dir.path().join(HYPRLAND).exists());
        assert_eq!(std::fs::read_to_string(ours).unwrap(), binding);
        assert!(install_in(dir.path(), ALL).unwrap());
        assert!(!install_in(dir.path(), no_key).unwrap());
    }

    #[test]
    fn custom_loads_need_manual_removal_before_deleting_the_file() {
        for load in [
            r#"require("hypr.omafind"); require("hypr.extra")"#,
            "require [[hypr.omafind]]",
            "local search = require('hypr.omafind')",
            "require('hypr' .. '.omafind')",
            "dofile(os.getenv('HOME') .. '/.config/hypr/omafind.lua')",
            "loadfile(os.getenv('HOME') .. '/.config/hypr/omafind.lua')()",
        ] {
            let dir = tempfile::tempdir().unwrap();
            install_in(dir.path(), ALL).unwrap();
            let main = dir.path().join(HYPRLAND);
            std::fs::write(&main, load).unwrap();

            assert!(!install_in(dir.path(), ALL).unwrap(), "{load}");
            assert!(uninstall_in(dir.path()).is_err(), "{load}");
            assert!(dir.path().join(FILE).exists());
            assert_eq!(std::fs::read_to_string(main).unwrap(), load);
        }
    }

    #[test]
    fn cleanup_leaves_unrelated_lines_alone() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join(HYPRLAND);
        let bindings = dir.path().join("bindings.lua");
        let module = b"-- caf\xe9\nrequire(\"hypr.omafind_extra\")\n";
        let user = b"o.bind('SUPER + B', 'Browser', 'firefox') -- omafind uses F\n-- caf\xe9\n";
        std::fs::write(&main, module).unwrap();
        let legacy = format!("{BINDING} {MARKER}\n");
        std::fs::write(&bindings, [user.as_slice(), legacy.as_bytes()].concat()).unwrap();

        install_in(dir.path(), ALL).unwrap();
        assert_eq!(std::fs::read(&bindings).unwrap(), user);
        uninstall_in(dir.path()).unwrap();
        assert_eq!(
            std::fs::read(&main).unwrap().trim_ascii_end(),
            module.trim_ascii_end()
        );
        assert!(!dir.path().join(FILE).exists());
    }

    #[test]
    fn a_commented_require_does_not_load_omafind() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join(HYPRLAND);
        let comment = format!("--[[\n{REQUIRE_LINE}\n]]\n");
        std::fs::write(&main, &comment).unwrap();

        install_in(dir.path(), ALL).unwrap();
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(text.strip_prefix(&comment).unwrap().contains(REQUIRE_LINE));
        assert!(!install_in(dir.path(), ALL).unwrap());
    }

    #[test]
    fn a_command_string_is_not_a_binding() {
        assert!(!parts_in(&statements("local cmd = 'omafind toggle'")).binding);
    }

    #[test]
    fn uninstall_keeps_a_file_that_predates_setup() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join(FILE);
        let user = b"-- my shortcuts\no.bind('SUPER + F', 'Find', 'omafind toggle')\n";
        std::fs::write(&ours, user).unwrap();
        install_in(dir.path(), ALL).unwrap();
        uninstall_in(dir.path()).unwrap();
        assert!(std::fs::read(ours).unwrap().starts_with(user));
    }

    #[test]
    fn another_window_on_the_same_line_does_not_count() {
        let code = statements(
            "o.window({ class = '^omafind$' }, { float = true }); o.window({ class = '^x$' }, { center = true, workspace = 'special:z' })",
        );
        assert!(!parts_in(&code).rules);
    }

    #[test]
    fn a_config_that_isnt_utf8_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join(HYPRLAND);
        let config = b"-- caf\xe9\nrequire(\"hypr.bindings\")\n";
        std::fs::write(&main, config).unwrap();

        assert!(install_in(dir.path(), ALL).unwrap());
        assert!(std::fs::read(&main).unwrap().starts_with(config));
        assert_eq!(installed_in(dir.path()), ALL);

        uninstall_in(dir.path()).unwrap();
        assert_eq!(
            std::fs::read(&main).unwrap().trim_ascii_end(),
            config.trim_ascii_end()
        );
        assert!(!dir.path().join(FILE).exists());
    }

    #[test]
    fn a_config_that_cant_be_read_stops_the_install() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(HYPRLAND)).unwrap();
        assert!(install_in(dir.path(), ALL).is_err());
        assert!(!dir.path().join(FILE).exists());
    }

    #[test]
    fn the_users_edits_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join(FILE);
        install_in(dir.path(), ALL).unwrap();
        let edited = std::fs::read_to_string(&ours)
            .unwrap()
            .replace("SUPER + CTRL + G", "SUPER + F")
            .replace("{ center = true }", "{ center = false }")
            + "-- mine\n";
        std::fs::write(&ours, &edited).unwrap();

        assert_eq!(installed_in(dir.path()), ALL);
        assert!(!install_in(dir.path(), ALL).unwrap());
        assert_eq!(std::fs::read_to_string(&ours).unwrap(), edited);

        // Only what was taken out comes back.
        let without = edited.replace(AUTOSTART, "");
        std::fs::write(&ours, &without).unwrap();
        assert!(install_in(dir.path(), ALL).unwrap());
        let text = std::fs::read_to_string(&ours).unwrap();
        assert!(text.starts_with(&without) && text.contains(AUTOSTART));
        assert_eq!(text.matches("omafind toggle").count(), 1);
    }

    #[test]
    fn a_rule_over_several_lines_counts() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join(FILE);
        install_in(dir.path(), ALL).unwrap();
        let edited = std::fs::read_to_string(&ours).unwrap().replace(
            "{ center = true })",
            "{ -- (off\n  center = false,\n  title = \"a \\\" )\",\n})",
        );
        std::fs::write(&ours, &edited).unwrap();

        assert_eq!(installed_in(dir.path()), ALL);
        assert!(!install_in(dir.path(), ALL).unwrap());

        // A later statement's setting isn't the window's.
        let other = edited.replace("center = false,", "") + "x({ center = true })\n";
        std::fs::write(&ours, &other).unwrap();
        assert!(!installed_in(dir.path()).rules);
    }

    #[test]
    fn parts_in_a_block_comment_come_back() {
        for (open, close) in [("--[[", "]]"), ("--[==[", "]] ]==]")] {
            let dir = tempfile::tempdir().unwrap();
            let ours = dir.path().join(FILE);
            install_in(dir.path(), ALL).unwrap();
            let written = std::fs::read_to_string(&ours).unwrap();
            let commented = format!("{open}\n{written}{close}\n");
            std::fs::write(&ours, &commented).unwrap();

            assert_eq!(installed_in(dir.path()), Parts::default());
            assert!(install_in(dir.path(), ALL).unwrap());
            assert_eq!(installed_in(dir.path()), ALL);
            assert!(
                std::fs::read_to_string(&ours)
                    .unwrap()
                    .starts_with(&commented)
            );
        }
    }
}
