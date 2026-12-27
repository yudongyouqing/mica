//! OpenSSH `~/.ssh/config` discovery for `ssh:` domains (#198 P1-3A).
//!
//! Parses the subset of options Mica needs per host alias — `HostName`,
//! `User`, `Port`, `Include` — with first-match-wins semantics consistent
//! with OpenSSH. Two documented approximations:
//!
//! * `Match` blocks are recognized but their criteria are NOT evaluated:
//!   options inside a `Match` block are attributed to no alias (never merged
//!   into the preceding `Host` block — prefer no data to wrong data) and a
//!   one-time notice is logged per file.
//! * `Include` expands a leading `~` like OpenSSH; glob support covers `*`
//!   only (`?` is not supported and such paths are treated literally).
//!
//! Everything is best-effort: a missing or malformed config yields an empty
//! host list, never an error.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// One `Host <alias>` block from an SSH config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHostEntry {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
}

/// Maximum `Include` nesting depth (cycle guard alongside canonical-path tracking).
const MAX_INCLUDE_DEPTH: usize = 4;

/// Parse SSH config text into host entries (first block per alias wins).
///
/// `base_dir` anchors relative `Include` paths (typically the directory of
/// the config file being parsed); `None` falls back to `~/.ssh`.
pub fn parse_ssh_config(content: &str, base_dir: Option<&Path>) -> Vec<SshHostEntry> {
    let home = home_dir();
    let mut entries: Vec<SshHostEntry> = Vec::new();
    let mut visited = HashSet::new();
    parse_into(
        content,
        base_dir,
        home.as_deref(),
        0,
        &mut visited,
        &mut entries,
    );
    entries
}

/// Read and parse the user's default `~/.ssh/config`, ignoring any error.
pub fn discover_ssh_hosts() -> Vec<SshHostEntry> {
    default_ssh_config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|content| {
            let base = default_ssh_dir();
            parse_ssh_config(&content, Some(&base))
        })
        .unwrap_or_default()
}

/// `$HOME` or `%USERPROFILE%` + `.ssh/config` (`None` when no home is set).
pub fn default_ssh_config_path() -> Option<PathBuf> {
    Some(default_ssh_dir().join("config"))
}

/// User home directory (`$HOME`, falling back to `%USERPROFILE%`).
fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(PathBuf::from)
}

fn default_ssh_dir() -> PathBuf {
    home_dir().unwrap_or_default().join(".ssh")
}

fn parse_into(
    content: &str,
    base_dir: Option<&Path>,
    home: Option<&Path>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    entries: &mut Vec<SshHostEntry>,
) {
    if depth > MAX_INCLUDE_DEPTH {
        return;
    }
    let anchor = base_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_ssh_dir);
    // Indices of entries receiving option lines; empty until a `Host` line
    // creates at least one (blocks whose patterns are all skipped/duped receive nothing).
    let mut current: Vec<usize> = Vec::new();
    let mut logged_match = false;
    for raw_line in content.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = split_key_value(line) else {
            continue;
        };
        match key.as_str() {
            "host" => {
                current.clear();
                for pattern in value.split_whitespace() {
                    // Wildcard / negated patterns describe rules, not connectable aliases.
                    if pattern.contains('*') || pattern.contains('?') || pattern.starts_with('!') {
                        continue;
                    }
                    let alias = pattern.trim_matches('"').to_string();
                    if alias.is_empty() {
                        continue;
                    }
                    // OpenSSH first-match semantics: the first block naming an alias wins.
                    if entries.iter().any(|e| e.alias == alias) {
                        continue;
                    }
                    entries.push(SshHostEntry {
                        alias,
                        hostname: None,
                        user: None,
                        port: None,
                    });
                    current.push(entries.len() - 1);
                }
            }
            "match" => {
                // OpenSSH evaluates `Match` criteria per-connection at connect
                // time; this static parse cannot. Attributing Match-block
                // options to the preceding `Host` alias produced silently
                // wrong hostname/user/port (F6-05) — prefer no data to wrong
                // data: drop them, and say so once per file.
                if !logged_match {
                    logged_match = true;
                    eprintln!(
                        "[mica-mux] ssh_config: options inside `Match` block(s) are skipped (conditional matching is not evaluated)"
                    );
                }
                current.clear();
            }
            "hostname" => {
                if let Some(v) = unquote(&value) {
                    for idx in &current {
                        entries[*idx].hostname = Some(v.clone());
                    }
                }
            }
            "user" => {
                if let Some(v) = unquote(&value) {
                    for idx in &current {
                        entries[*idx].user = Some(v.clone());
                    }
                }
            }
            "port" => {
                if let Some(v) = unquote(&value)
                    && let Ok(port) = v.parse::<u16>()
                {
                    for idx in &current {
                        entries[*idx].port = Some(port);
                    }
                }
            }
            "include" => {
                for inc in value.split_whitespace().filter_map(unquote) {
                    include_file(&inc, &anchor, home, depth, visited, entries);
                }
            }
            _ => {}
        }
    }
}

/// Leading-`~` handling for `Include` paths (F6-06).
#[derive(Debug, Clone, PartialEq, Eq)]
enum TildePath {
    /// No leading `~` — use the path as-is.
    Literal,
    /// Expanded to an absolute path under the home directory.
    Expanded(PathBuf),
    /// A leading `~` (bare or `~user`) that cannot be resolved in this
    /// environment — logged and skipped instead of silently joining a
    /// literal `~` directory component.
    Unresolvable,
}

fn expand_tilde(path: &str, home: Option<&Path>) -> TildePath {
    if !path.starts_with('~') {
        return TildePath::Literal;
    }
    let Some(home) = home else {
        return TildePath::Unresolvable;
    };
    if path == "~" {
        return TildePath::Expanded(home.to_path_buf());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return TildePath::Expanded(home.join(rest));
    }
    // `~user/...` needs account lookups Mica does not perform.
    TildePath::Unresolvable
}

/// Resolve one `Include` argument: `~`-expanded (F6-06), then direct path or
/// simple `*.conf` glob, relative to `anchor`. Unresolvable/missing files are
/// logged and skipped; cycles are cut by canonical-path tracking plus the
/// depth bound.
fn include_file(
    inc: &str,
    anchor: &Path,
    home: Option<&Path>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    entries: &mut Vec<SshHostEntry>,
) {
    let inc: String = match expand_tilde(inc, home) {
        TildePath::Literal => inc.to_string(),
        TildePath::Expanded(path) => path.to_string_lossy().into_owned(),
        TildePath::Unresolvable => {
            eprintln!("[mica-mux] ssh_config: cannot expand include path `{inc}`; skipped");
            return;
        }
    };
    let candidates: Vec<PathBuf> = if inc.contains('*') {
        glob_simple(&inc, anchor)
    } else {
        vec![anchor.join(&inc)]
    };
    for path in candidates {
        let Ok(canonical) = path.canonicalize() else {
            // A direct include that does not resolve is worth a line; glob
            // misses are normal (the pattern legitimately matched nothing).
            if !inc.contains('*') {
                eprintln!(
                    "[mica-mux] ssh_config: include `{inc}` not found under {}; skipped",
                    anchor.display()
                );
            }
            continue;
        };
        if !visited.insert(canonical.clone()) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&canonical) else {
            continue;
        };
        // Included files resolve their own relative Includes against their directory.
        let base = canonical.parent().map(Path::to_path_buf);
        parse_into(&content, base.as_deref(), home, depth + 1, visited, entries);
    }
}

/// Expand a single-pattern glob (`dir/prefix*.suffix`) relative to `dir`.
/// Handles one `*` in the file-name component; directory components are literal.
fn glob_simple(pattern: &str, dir: &Path) -> Vec<PathBuf> {
    // SSH configs use forward slashes even on Windows; keep both separators.
    let normalized = pattern.replace('\\', "/");
    let (subdir, file_pattern) = match normalized.rsplit_once('/') {
        Some((p, f)) => (dir.join(p), f),
        None => (dir.to_path_buf(), pattern),
    };
    let Some((prefix, suffix)) = file_pattern.split_once('*') else {
        return vec![dir.join(pattern)];
    };
    let Ok(rd) = std::fs::read_dir(&subdir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
        })
        .collect();
    out.sort();
    out
}

/// Drop a trailing `#` comment (quotes protect `#` inside values).
fn strip_comment(line: &str) -> &str {
    let mut in_quote = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            '#' if !in_quote => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Split `key value` / `key=value` (case-insensitive key, lowercased).
/// Returns `None` for lines without a value (`Host` alone is not a directive).
fn split_key_value(line: &str) -> Option<(String, String)> {
    // Prefer `=` separation when it introduces the value: `Host=foo`, `Host = foo`.
    let (key, value) = if let Some(eq) = line.find('=') {
        (line[..eq].trim(), line[eq + 1..].trim())
    } else {
        let (k, v) = line.split_once(char::is_whitespace)?;
        (k, v.trim())
    };
    if key.is_empty() || value.is_empty() {
        return None;
    }
    Some((key.to_ascii_lowercase(), value.to_string()))
}

/// Trim matching surrounding quotes from a value.
fn unquote(v: &str) -> Option<String> {
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    Some(
        if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')))
        {
            v[1..v.len() - 1].to_string()
        } else {
            v.to_string()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_hosts_with_options() {
        let cfg = "\
# Personal hosts
Host gpu-01
  HostName gpu.internal.lan
  User alice
  Port 2222

Host bastion
    hostname bastion.example.com
    user deploy
    port 22
";
        let hosts = parse_ssh_config(cfg, None);
        assert_eq!(
            hosts,
            vec![
                SshHostEntry {
                    alias: "gpu-01".into(),
                    hostname: Some("gpu.internal.lan".into()),
                    user: Some("alice".into()),
                    port: Some(2222),
                },
                SshHostEntry {
                    alias: "bastion".into(),
                    hostname: Some("bastion.example.com".into()),
                    user: Some("deploy".into()),
                    port: Some(22),
                },
            ]
        );
    }

    #[test]
    fn equals_syntax_quoted_values_and_comments() {
        let cfg = "\
Host=quoted
  HostName=\"my host.example\"
  User='bob'
  Port \"2222\"

Host inline # trailing comment
  HostName a.b # comment after value
  Port not-a-port
";
        let hosts = parse_ssh_config(cfg, None);
        assert_eq!(hosts[0].alias, "quoted");
        assert_eq!(hosts[0].hostname.as_deref(), Some("my host.example"));
        assert_eq!(hosts[0].user.as_deref(), Some("bob"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[1].alias, "inline");
        assert_eq!(hosts[1].hostname.as_deref(), Some("a.b"));
        // Invalid port is dropped rather than failing the parse.
        assert_eq!(hosts[1].port, None);
    }

    #[test]
    fn multi_pattern_host_lines_skip_wildcards_negations_and_dedupe() {
        let cfg = "\
Host * !internal.example
  User wildcard-user

Host a b c
  HostName shared.example.com

Host b
  HostName second-block.example.com

Host ?
  User q-user
";
        let hosts = parse_ssh_config(cfg, None);
        // Wildcard-only and negated patterns contribute nothing; a/b/c share one block;
        // the second `Host b` block is dropped by first-match semantics.
        assert_eq!(
            hosts.iter().map(|h| h.alias.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert!(
            hosts
                .iter()
                .all(|h| h.hostname.as_deref() == Some("shared.example.com"))
        );
        assert!(hosts.iter().all(|h| h.user.is_none()));
    }

    #[test]
    fn include_direct_files_globs_and_missing_are_tolerated() {
        let dir =
            std::env::temp_dir().join(format!("mica-ssh-cfg-{}-{}", std::process::id(), line!()));
        let ssh_dir = dir.join(".ssh");
        std::fs::create_dir_all(ssh_dir.join("conf.d")).expect("mkdir");
        std::fs::write(
            ssh_dir.join("conf.d").join("10-work.conf"),
            "Host work\n  HostName work.example.com\n",
        )
        .expect("write work");
        std::fs::write(
            ssh_dir.join("conf.d").join("20-lab.conf"),
            "Host lab\n  HostName lab.example.com\n",
        )
        .expect("write lab");
        std::fs::write(ssh_dir.join("direct"), "Host direct\n").expect("write direct");

        let cfg = "\
Include conf.d/*.conf
Include direct
Include missing-file.conf
Host main
";
        let hosts = parse_ssh_config(cfg, Some(&ssh_dir));
        assert_eq!(
            hosts.iter().map(|h| h.alias.as_str()).collect::<Vec<_>>(),
            vec!["work", "lab", "direct", "main"]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn include_cycles_terminate() {
        let dir =
            std::env::temp_dir().join(format!("mica-ssh-cycle-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("a.conf"), "Host a\nInclude b.conf\n").expect("write a");
        std::fs::write(dir.join("b.conf"), "Include a.conf\nHost b\n").expect("write b");
        let hosts = parse_ssh_config("Include a.conf\nHost top\n", Some(&dir));
        assert_eq!(
            hosts.iter().map(|h| h.alias.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "top"]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn blank_garbage_and_option_before_host_are_ignored() {
        let cfg = "\n\nHostName orphan.example.com\n\nnot a directive\n\nHost solo\n";
        let hosts = parse_ssh_config(cfg, None);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].alias, "solo");
        assert_eq!(hosts[0].hostname, None);
    }

    #[test]
    fn default_ssh_config_path_lives_under_home_ssh() {
        let p = default_ssh_config_path().expect("home always resolves");
        assert!(p.parent().is_some_and(|d| d.ends_with(".ssh")));
        assert!(p.file_name().is_some_and(|n| n == "config"));
    }

    /// F6-05: `Match` blocks are conditional — their options must never be
    /// merged into the preceding `Host` alias (the old parser silently
    /// overwrote `work`'s hostname/user/port with the Match block's values).
    #[test]
    fn match_block_options_do_not_leak_into_previous_host() {
        let cfg = "\
Host work
  HostName work.example.com
  Port 2222

Match host work user alice
  User alice
  HostName work-alice.internal
  Port 2223

Host later
  HostName later.example.com
";
        let mut entries = Vec::new();
        let mut visited = HashSet::new();
        parse_into(cfg, None, None, 0, &mut visited, &mut entries);
        // The Match block contributes no alias of its own.
        assert_eq!(
            entries.iter().map(|e| e.alias.as_str()).collect::<Vec<_>>(),
            vec!["work", "later"]
        );
        let work = entries.iter().find(|e| e.alias == "work").unwrap();
        assert_eq!(work.hostname.as_deref(), Some("work.example.com"));
        assert_eq!(work.user, None);
        assert_eq!(work.port, Some(2222));
        // A `Host` line after the Match block resumes normal attribution.
        let later = entries.iter().find(|e| e.alias == "later").unwrap();
        assert_eq!(later.hostname.as_deref(), Some("later.example.com"));
        assert_eq!(later.user, None);
    }

    /// F6-05: a Match block before any `Host` line (or after a skipped/duped
    /// Host line) must not break parsing of later blocks.
    #[test]
    fn match_block_before_any_host_does_not_break_parsing() {
        let cfg = "Match all\n  User nobody\n\nHost solo\n  User real\n";
        let mut entries = Vec::new();
        let mut visited = HashSet::new();
        parse_into(cfg, None, None, 0, &mut visited, &mut entries);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].alias, "solo");
        assert_eq!(entries[0].user.as_deref(), Some("real"));
    }

    #[test]
    fn expand_tilde_shapes() {
        let home = Path::new("/home/alice");
        assert_eq!(expand_tilde("plain.conf", Some(home)), TildePath::Literal);
        assert_eq!(
            expand_tilde("~", Some(home)),
            TildePath::Expanded(PathBuf::from("/home/alice"))
        );
        assert_eq!(
            expand_tilde("~/.ssh/conf.d/*.conf", Some(home)),
            TildePath::Expanded(PathBuf::from("/home/alice/.ssh/conf.d/*.conf"))
        );
        // `~user` needs account lookups Mica does not perform.
        assert_eq!(
            expand_tilde("~bob/pool.conf", Some(home)),
            TildePath::Unresolvable
        );
        // No home resolvable: any tilde form is unresolvable, plain paths pass.
        assert_eq!(expand_tilde("~/x.conf", None), TildePath::Unresolvable);
        assert_eq!(expand_tilde("~", None), TildePath::Unresolvable);
        assert_eq!(expand_tilde("plain.conf", None), TildePath::Literal);
    }

    /// F6-06: `Include ~/.ssh/conf.d/*.conf` must expand `~` (previously the
    /// path was joined literally under the anchor and silently dropped).
    #[test]
    fn include_with_tilde_glob_expands_against_home() {
        let home =
            std::env::temp_dir().join(format!("mica-ssh-tilde-{}-{}", std::process::id(), line!()));
        let conf = home.join(".ssh").join("conf.d");
        std::fs::create_dir_all(&conf).expect("mkdir");
        std::fs::write(
            conf.join("10-work.conf"),
            "Host work\n  HostName work.example.com\n",
        )
        .expect("write work");
        let cfg = "Include ~/.ssh/conf.d/*.conf\nHost main\n";
        let mut entries = Vec::new();
        let mut visited = HashSet::new();
        parse_into(
            cfg,
            None,
            Some(home.as_path()),
            0,
            &mut visited,
            &mut entries,
        );
        assert_eq!(
            entries.iter().map(|e| e.alias.as_str()).collect::<Vec<_>>(),
            vec!["work", "main"]
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// F6-06: direct tilde includes work, and an unresolvable `~user` include
    /// is logged and skipped instead of hiding later hosts.
    #[test]
    fn include_with_tilde_direct_file_and_unresolvable_user() {
        let home = std::env::temp_dir().join(format!(
            "mica-ssh-tilde2-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(home.join(".ssh")).expect("mkdir");
        std::fs::write(home.join(".ssh").join("extra"), "Host extra\n").expect("write extra");
        let cfg = "Include ~/.ssh/extra\nInclude ~other/pool.conf\nHost main\n";
        let mut entries = Vec::new();
        let mut visited = HashSet::new();
        parse_into(
            cfg,
            None,
            Some(home.as_path()),
            0,
            &mut visited,
            &mut entries,
        );
        assert_eq!(
            entries.iter().map(|e| e.alias.as_str()).collect::<Vec<_>>(),
            vec!["extra", "main"]
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
