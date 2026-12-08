//! OpenSSH `~/.ssh/config` discovery for `ssh:` domains (#198 P1-3A).
//!
//! Parses the subset of options Mica needs per host alias — `HostName`,
//! `User`, `Port`, `Include` — with first-match-wins semantics consistent
//! with OpenSSH. Everything is best-effort: a missing or malformed config
//! yields an empty host list, never an error.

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
    let mut entries: Vec<SshHostEntry> = Vec::new();
    let mut visited = HashSet::new();
    parse_into(content, base_dir, 0, &mut visited, &mut entries);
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

fn default_ssh_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    Path::new(&home).join(".ssh")
}

fn parse_into(
    content: &str,
    base_dir: Option<&Path>,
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
                    include_file(&inc, &anchor, depth, visited, entries);
                }
            }
            _ => {}
        }
    }
}

/// Resolve one `Include` argument: direct path or simple `*.conf` glob,
/// relative to `anchor`. Missing files are silently ignored; cycles are cut
/// by canonical-path tracking plus the depth bound.
fn include_file(
    inc: &str,
    anchor: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    entries: &mut Vec<SshHostEntry>,
) {
    let candidates: Vec<PathBuf> = if inc.contains('*') {
        glob_simple(inc, anchor)
    } else {
        vec![anchor.join(inc)]
    };
    for path in candidates {
        let Ok(canonical) = path.canonicalize() else {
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
        parse_into(&content, base.as_deref(), depth + 1, visited, entries);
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
}
