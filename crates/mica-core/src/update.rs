//! Self-update domain logic (pwsh-style update check): SemVer ordering,
//! GitHub release JSON parsing, host allowlist enforcement, SHA256SUMS
//! parsing, and the on-disk check cache.
//!
//! Pure logic, zero I/O: the app shell owns the network (read-only HTTPS GET
//! via WinHTTP) and the privacy contract lives here as data — the only hosts
//! any release artifact may point at are `api.github.com`, `github.com`, and
//! `objects.githubusercontent.com`.

use serde::{Deserialize, Serialize};

/// Hosts a release URL is allowed to point at (strict allowlist; no wildcards).
pub const ALLOWED_HOSTS: [&str; 3] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
];

/// Default freshness window for [`UpdateCache`]: 24h, pwsh-style.
pub const UPDATE_CACHE_TTL_SECS: u64 = 86_400;

/// `major.minor.patch` with an optional `-prerelease` suffix (semver 2.0.0
/// precedence; `+build` metadata parses but never affects ordering).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// Dot-separated pre-release identifiers (`rc.1` in `2.0.0-rc.1`).
    pub prerelease: Option<String>,
}

impl SemVer {
    /// Parse `1.6.0`, `v1.6.0`, `1.6.0-rc.1`, `V2.0.0-beta+meta`. Build
    /// metadata (`+...`) is accepted and ignored (semver precedence rule 10).
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().strip_prefix(['v', 'V']).unwrap_or(text.trim());
        // Drop build metadata before splitting the pre-release.
        let text = text.split('+').next()?;
        let (core, prerelease) = match text.split_once('-') {
            Some((core, pre)) if !pre.is_empty() => (core, Some(pre.to_string())),
            Some(_) => return None, // `1.6.0-` is not a semver string
            None => (text, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        if let Some(pre) = &prerelease
            && pre.split('.').any(|id| id.is_empty())
        {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    /// Semver precedence: `self > current`? A pre-release sorts below the
    /// same `major.minor.patch` release (`1.6.0-rc.1 < 1.6.0`).
    pub fn is_newer_than(&self, current: &SemVer) -> bool {
        self > current
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Core triple first; only equal triples fall through to pre-release.
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                (None, None) => std::cmp::Ordering::Equal,
                // A release outranks any of its pre-releases.
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => cmp_prerelease(a, b),
            })
    }
}

/// Semver rule 11: identifiers compared pairwise — numeric < alphanumeric,
/// numerically among themselves, lexically otherwise; fewer identifiers sort
/// lower when all preceding pairs are equal.
fn cmp_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => {
                let ordering = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(nx), Ok(ny)) => nx.cmp(&ny),
                    (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
        }
    }
}

/// Which GitHub releases the check considers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateChannel {
    /// `releases/latest` — newest non-prerelease full release.
    #[default]
    Stable,
    /// `releases?per_page=N` — newest release, pre-releases included.
    Prerelease,
}

impl UpdateChannel {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "prerelease" | "pre" | "beta" => Some(Self::Prerelease),
            _ => None,
        }
    }
}

/// User-facing update behavior (`check-updates` config key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdatePolicy {
    /// Show the titlebar pill when a newer release exists (default).
    #[default]
    Notify,
    /// Never check or notify.
    Off,
}

impl UpdatePolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "notify" => Some(Self::Notify),
            "off" | "none" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }
}

/// A validated GitHub release for update purposes. URLs are HTTPS on
/// allowlisted hosts only — guaranteed by [`parse_github_release_json`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReleaseInfo {
    /// Plain `1.6.0` (no `v` prefix, no pre-release semantics attached).
    pub version: String,
    /// Source tag, e.g. `v1.6.0` or `v1.7.0-rc.1`.
    pub tag: String,
    /// Human-facing release page (`https://github.com/...`).
    pub html_url: String,
    /// `mica.msi` (or any `*.msi`) asset download URL.
    pub msi_url: Option<String>,
    /// `SHA256SUMS.txt` asset download URL (verification is mandatory).
    pub sha256sums_url: Option<String>,
    /// Whether the release is marked as a pre-release on GitHub.
    pub prerelease: bool,
}

/// Extract the host of a strict `https://host/...` URL. Rejects anything with
/// userinfo, a different scheme, or a missing path separator.
pub fn https_url_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    if rest.is_empty() || rest.starts_with('/') || rest.contains('\\') {
        return None;
    }
    let host_end = rest.find(['/', ':', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty() || host.contains('@') {
        return None; // userinfo has no place in a download URL
    }
    Some(host)
}

/// Allowlist check for a full URL: `https://` and a known host (exact,
/// case-insensitive; subdomains are deliberately NOT allowed).
pub fn url_allowed(url: &str) -> bool {
    match https_url_host(url) {
        Some(host) => ALLOWED_HOSTS.iter().any(|a| a.eq_ignore_ascii_case(host)),
        None => false,
    }
}

fn asset_url_allowed(url: &str) -> bool {
    url_allowed(url)
}

/// Parse a GitHub releases API response body into a [`ReleaseInfo`].
///
/// Both shapes are supported: the `/releases/latest` single object and the
/// `/releases` array (pre-release channel). For arrays, `Stable` picks the
/// first non-draft non-prerelease entry and `Prerelease` picks the first
/// non-draft entry (GitHub orders newest-first). Returns `None` when no
/// suitable release exists or any chosen URL violates the allowlist.
pub fn parse_github_release_json(body: &str, channel: UpdateChannel) -> Option<ReleaseInfo> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let releases: Vec<serde_json::Value> = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(_) => vec![value],
        _ => return None,
    };
    let pick = |release: &serde_json::Value| -> Option<ReleaseInfo> {
        if release
            .get("draft")
            .and_then(|d| d.as_bool())
            .unwrap_or(false)
        {
            return None;
        }
        let prerelease = release
            .get("prerelease")
            .and_then(|p| p.as_bool())
            .unwrap_or(false);
        let tag = release.get("tag_name").and_then(|t| t.as_str())?;
        SemVer::parse(tag)?; // non-semver tags cannot participate in update checks
        let html_url = release.get("html_url").and_then(|u| u.as_str())?;
        if !url_allowed(html_url) {
            return None;
        }
        let mut msi_url = None;
        let mut sums_url = None;
        if let Some(assets) = release.get("assets").and_then(|a| a.as_array()) {
            for asset in assets {
                let Some(url) = asset.get("browser_download_url").and_then(|u| u.as_str()) else {
                    continue;
                };
                let Some(name) = asset.get("name").and_then(|n| n.as_str()) else {
                    continue;
                };
                if !asset_url_allowed(url) {
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                if sums_url.is_none() && lower == "sha256sums.txt" {
                    sums_url = Some(url.to_string());
                } else if lower.ends_with(".msi") {
                    // The canonical `mica.msi` outranks any other MSI asset,
                    // regardless of the order assets appear in.
                    let canonical = lower == "mica.msi";
                    let upgrade =
                        msi_url.is_none() || (canonical && !asset_is_preferred_msi(&msi_url));
                    if upgrade {
                        msi_url = Some(url.to_string());
                    }
                }
            }
        }
        Some(ReleaseInfo {
            version: strip_v(tag).to_string(),
            tag: tag.to_string(),
            html_url: html_url.to_string(),
            msi_url,
            sha256sums_url: sums_url,
            prerelease,
        })
    };
    let mut candidates = releases.iter().filter_map(pick);
    match channel {
        UpdateChannel::Stable => candidates.find(|r| !r.prerelease),
        UpdateChannel::Prerelease => candidates.next(),
    }
}

/// `mica.msi` (exact) outranks any other `*.msi` already captured.
fn asset_is_preferred_msi(slot: &Option<String>) -> bool {
    slot.as_deref().is_some_and(|url| {
        url.rsplit('/')
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("mica.msi"))
    })
}

fn strip_v(tag: &str) -> &str {
    tag.trim().strip_prefix(['v', 'V']).unwrap_or(tag.trim())
}

/// Find `filename`'s digest in `sha256sum`-format text (`<64-hex>  name`
/// per line). Returns the lowercase digest only for a valid 64-char hex line.
pub fn parse_sha256_for_asset(sums_text: &str, filename: &str) -> Option<String> {
    // U+FEFF(BOM)不属 `char::is_whitespace`,trim 不剥;UTF-8 BOM 只会出现在
    // 文件头,剥一次即可(F4-06:否则首个摘要混入 BOM 过不了 hex 校验)。
    let sums_text = sums_text.strip_prefix('\u{feff}').unwrap_or(sums_text);
    for line in sums_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Accept both the two-space sha256sum format and single-space variants.
        // F4-06:任一无空白的杂行(头注释、格式演变产物)只跳过该行——
        // 此前 `?` 会把整个函数打成 None,一份合法 SHA256SUMS 因一个头行
        // 被整体拒收,更新通道全量失效。匹配到目标文件名后仍保持既有语义:
        // 摘要无效 = 硬失败(不跨行模糊匹配,测试锁定)。
        let Some((digest, name)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let name = name.trim_start();
        if !name.eq_ignore_ascii_case(filename) {
            continue;
        }
        let digest = digest.to_ascii_lowercase();
        let valid = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        if valid {
            return Some(digest);
        }
        return None;
    }
    None
}

/// On-disk state of the last check (`%LOCALAPPDATA%\mica\update-check.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UpdateCache {
    pub checked_at_epoch_secs: u64,
    #[serde(default)]
    pub latest: Option<ReleaseInfo>,
    #[serde(default)]
    pub dismissed_version: Option<String>,
}

impl UpdateCache {
    /// True while `now` is within `ttl_secs` of the last successful check.
    /// A cache that has never been written (`checked_at == 0`) is never fresh.
    pub fn is_fresh(&self, now_secs: u64, ttl_secs: u64) -> bool {
        self.checked_at_epoch_secs != 0
            && now_secs >= self.checked_at_epoch_secs
            && now_secs - self.checked_at_epoch_secs < ttl_secs.max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    fn v(text: &str) -> SemVer {
        SemVer::parse(text).unwrap_or_else(|| panic!("parse {text}"))
    }

    #[test]
    fn semver_parses_v_prefix_prerelease_and_build_metadata() {
        assert_eq!(
            v("1.6.0"),
            SemVer {
                major: 1,
                minor: 6,
                patch: 0,
                prerelease: None
            }
        );
        assert_eq!(v("v1.6.0"), v("1.6.0"));
        assert_eq!(
            v("V2.0.1"),
            SemVer {
                major: 2,
                minor: 0,
                patch: 1,
                prerelease: None
            }
        );
        assert_eq!(
            v("1.7.0-rc.1"),
            SemVer {
                major: 1,
                minor: 7,
                patch: 0,
                prerelease: Some("rc.1".into())
            }
        );
        // Build metadata parses but never orders.
        assert_eq!(v("1.7.0-rc.1+001"), v("1.7.0-rc.1"));
        for bad in [
            "",
            "1",
            "1.6",
            "1.6.x",
            "01.6.0.9",
            "1.6.0-",
            "1.6.0-rc..1",
            "v",
            "1.6.0.9",
        ] {
            assert!(SemVer::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn semver_orders_core_triple_then_prerelease() {
        assert!(v("1.6.1").is_newer_than(&v("1.6.0")));
        assert!(v("1.10.0").is_newer_than(&v("1.9.9")));
        assert!(v("2.0.0").is_newer_than(&v("1.99.99")));
        assert!(!v("1.6.0").is_newer_than(&v("1.6.0")));
        // Pre-release sorts below its own release…
        assert!(v("1.6.0").is_newer_than(&v("1.6.0-rc.1")));
        assert!(!v("1.6.0-rc.1").is_newer_than(&v("1.6.0")));
        // …and follows semver identifier rules inside itself.
        assert!(v("1.6.0-rc.2").is_newer_than(&v("1.6.0-rc.1")));
        assert!(v("1.6.0-rc.1").is_newer_than(&v("1.6.0-beta.9")));
        assert_eq!(v("1.6.0-alpha").cmp(&v("1.6.0-alpha")), Ordering::Equal);
        // Numeric identifiers compare numerically, not lexically: 10 > 2.
        assert!(v("1.6.0-10").is_newer_than(&v("1.6.0-2")));
        // Numeric < alphanumeric.
        assert!(v("1.6.0-alpha").is_newer_than(&v("1.6.0-1")));
        // Larger identifier set wins on ties.
        assert!(v("1.6.0-rc.1.1").is_newer_than(&v("1.6.0-rc.1")));
    }

    const RELEASE_JSON: &str = r#"{
        "tag_name": "v1.6.0",
        "html_url": "https://github.com/yudongyouqing/mica/releases/tag/v1.6.0",
        "draft": false,
        "prerelease": false,
        "assets": [
            {"name": "mica.msi", "browser_download_url": "https://github.com/yudongyouqing/mica/releases/download/v1.6.0/mica.msi"},
            {"name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/yudongyouqing/mica/releases/download/v1.6.0/SHA256SUMS.txt"},
            {"name": "mica.msi.sha256", "browser_download_url": "https://github.com/yudongyouqing/mica/releases/download/v1.6.0/mica.msi.sha256"}
        ]
    }"#;

    #[test]
    fn parses_latest_release_object_and_picks_assets() {
        let info = parse_github_release_json(RELEASE_JSON, UpdateChannel::Stable).unwrap();
        assert_eq!(info.version, "1.6.0");
        assert_eq!(info.tag, "v1.6.0");
        assert_eq!(
            info.html_url,
            "https://github.com/yudongyouqing/mica/releases/tag/v1.6.0"
        );
        assert_eq!(
            info.msi_url.as_deref(),
            Some("https://github.com/yudongyouqing/mica/releases/download/v1.6.0/mica.msi")
        );
        assert!(
            info.sha256sums_url
                .as_deref()
                .is_some_and(|u| u.ends_with("SHA256SUMS.txt"))
        );
        assert!(!info.prerelease);
    }

    #[test]
    fn array_json_selects_by_channel_and_skips_drafts() {
        let array = format!(
            "[{}, {}, {}]",
            r#"{"tag_name":"v1.7.0-rc.1","html_url":"https://github.com/o/r/releases/tag/v1.7.0-rc.1","draft":false,"prerelease":true,"assets":[]}"#,
            r#"{"tag_name":"v1.8.0-draft","html_url":"https://github.com/o/r","draft":true,"prerelease":false,"assets":[]}"#,
            r#"{"tag_name":"v1.6.0","html_url":"https://github.com/o/r/releases/tag/v1.6.0","draft":false,"prerelease":false,"assets":[]}"#
        );
        let stable = parse_github_release_json(&array, UpdateChannel::Stable).unwrap();
        assert_eq!(
            stable.tag, "v1.6.0",
            "stable skips prerelease + draft entries"
        );
        let pre = parse_github_release_json(&array, UpdateChannel::Prerelease).unwrap();
        assert_eq!(pre.tag, "v1.7.0-rc.1");
        assert!(pre.prerelease);
    }

    #[test]
    fn host_allowlist_rejects_off_policy_urls() {
        // Cleartext scheme and off-list hosts must both fail validation.
        assert!(!url_allowed("http://github.com/o/r"));
        assert!(!url_allowed("https://evil.com/mica.msi"));
        assert!(!url_allowed("https://github.com.evil.com/mica.msi"));
        assert!(!url_allowed("https://user@github.com/mica.msi"));
        assert!(!url_allowed("https://api.github.com\\evil.com/x"));
        assert!(!url_allowed("ftp://github.com/x"));
        assert!(!url_allowed("github.com/x"));
        assert!(url_allowed(
            "https://api.github.com/repos/yudongyouqing/mica/releases/latest"
        ));
        assert!(url_allowed("https://objects.githubusercontent.com/msi"));
        assert!(
            url_allowed("https://GITHUB.COM/x"),
            "host is case-insensitive"
        );

        // A release whose page URL is off-list is rejected entirely…
        let off_list = r#"{"tag_name":"v1.6.0","html_url":"https://evil.com/x","assets":[]}"#;
        assert!(parse_github_release_json(off_list, UpdateChannel::Stable).is_none());
        // …and off-list asset URLs are dropped rather than trusted.
        let bad_asset = r#"{
            "tag_name":"v1.6.0",
            "html_url":"https://github.com/o/r/releases/tag/v1.6.0",
            "assets":[{"name":"mica.msi","browser_download_url":"https://evil.com/mica.msi"}]
        }"#;
        let info = parse_github_release_json(bad_asset, UpdateChannel::Stable).unwrap();
        assert_eq!(info.msi_url, None, "off-host asset must not be trusted");
        // Missing msi/prerelease-only release with no stable entry → None.
        assert!(parse_github_release_json(
            r#"[{"tag_name":"v1.9.0-rc.1","html_url":"https://github.com/o/r","draft":false,"prerelease":true,"assets":[]}]"#,
            UpdateChannel::Stable
        )
        .is_none());
        assert!(parse_github_release_json("not json", UpdateChannel::Stable).is_none());
        assert!(parse_github_release_json("42", UpdateChannel::Stable).is_none());
    }

    #[test]
    fn prefers_canonical_mica_msi_over_other_msi_assets() {
        let body = r#"{
            "tag_name":"v1.6.0",
            "html_url":"https://github.com/o/r/releases/tag/v1.6.0",
            "assets":[
                {"name":"setup-other.msi","browser_download_url":"https://github.com/o/r/d/setup-other.msi"},
                {"name":"mica.msi","browser_download_url":"https://github.com/o/r/d/mica.msi"}
            ]
        }"#;
        let info = parse_github_release_json(body, UpdateChannel::Stable).unwrap();
        assert!(
            info.msi_url
                .as_deref()
                .is_some_and(|u| u.ends_with("/mica.msi"))
        );
    }

    #[test]
    fn sha256sums_parsing_validates_digest_and_filename() {
        let sums = "\
3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09  mica.msi
0000000000000000000000000000000000000000000000000000000000000000  other.txt
";
        assert_eq!(
            parse_sha256_for_asset(sums, "mica.msi").as_deref(),
            Some("3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09")
        );
        // Case-insensitive filename, single-space separator tolerated.
        assert_eq!(
            parse_sha256_for_asset("ABC1 aBc", "abc").as_deref(),
            None,
            "digest must be valid hex of 64 chars (this one is too short)"
        );
        let upper = "3D77F535DF848E44225C2A8912AC844FECB23F3057732B639F3034B587496F09  MICA.MSI";
        assert_eq!(
            parse_sha256_for_asset(upper, "mica.msi").as_deref(),
            Some("3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09"),
            "uppercase digest normalized, filename case-insensitive"
        );
        assert_eq!(parse_sha256_for_asset(sums, "missing.txt"), None);
        assert_eq!(parse_sha256_for_asset("", "mica.msi"), None);
        // Invalid hex for the requested file is a hard None, not a fuzzy match.
        let invalid = "zzzz  mica.msi\n1111  mica.msi";
        assert_eq!(parse_sha256_for_asset(invalid, "mica.msi"), None);
    }

    /// F4-06 回归:扫描中止不得挂在“行级解析失败”上。此前任一无空白行
    /// (`?` 早退)或文件头 BOM 都会把整份合法 SHA256SUMS 判成 None,
    /// 强制校验闸门随之拒绝一切安装(更新通道全量失效)。
    #[test]
    fn sha256sums_scan_survives_foreign_lines_and_bom() {
        const DIGEST: &str = "3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09";
        // 头部无空白杂行(注释被 CI 改掉空格等格式演变)只跳过该行。
        let headerless = format!("#sha256\n{DIGEST}  mica.msi\n");
        assert_eq!(
            parse_sha256_for_asset(&headerless, "mica.msi").as_deref(),
            Some(DIGEST)
        );
        // UTF-8 BOM 文件头:trim 不剥 U+FEFF,必须显式剥离。
        let bom = format!("\u{feff}{DIGEST}  mica.msi\n");
        assert_eq!(
            parse_sha256_for_asset(&bom, "mica.msi").as_deref(),
            Some(DIGEST)
        );
        // 任意数量的畸形杂行散布在目标条目前后,均不影响命中。
        let noisy =
            format!("sha256sums\n\n\u{feff}generated\n{DIGEST}  mica.msi\n###do-not-edit\n");
        assert_eq!(
            parse_sha256_for_asset(&noisy, "mica.msi").as_deref(),
            Some(DIGEST)
        );
        // 目标行自身摘要无效仍硬失败(既有刻意语义,与杂行跳过区分)。
        let poisoned = format!("#sha256\nzzzz  mica.msi\n{DIGEST}  mica.msi\n");
        assert_eq!(parse_sha256_for_asset(&poisoned, "mica.msi"), None);
    }

    #[test]
    fn cache_ttl_window() {
        let mut cache = UpdateCache::default();
        assert!(!cache.is_fresh(500, UPDATE_CACHE_TTL_SECS), "never checked");
        cache.checked_at_epoch_secs = 1_000;
        assert!(cache.is_fresh(1_000 + UPDATE_CACHE_TTL_SECS - 1, UPDATE_CACHE_TTL_SECS));
        assert!(
            !cache.is_fresh(1_000 + UPDATE_CACHE_TTL_SECS, UPDATE_CACHE_TTL_SECS),
            "ttl boundary expires"
        );
        assert!(
            !cache.is_fresh(999, UPDATE_CACHE_TTL_SECS),
            "clock went backwards"
        );
        // Cache round-trips through JSON (update-check.json schema stability).
        cache.latest =
            Some(parse_github_release_json(RELEASE_JSON, UpdateChannel::Stable).unwrap());
        cache.dismissed_version = Some("1.6.0".into());
        let text = serde_json::to_string(&cache).unwrap();
        let back: UpdateCache = serde_json::from_str(&text).unwrap();
        assert_eq!(back, cache);
        // Forward-compat: fields added later default in.
        let minimal: UpdateCache = serde_json::from_str(r#"{"checked_at_epoch_secs":42}"#).unwrap();
        assert_eq!(minimal.latest, None);
        assert_eq!(minimal.dismissed_version, None);
    }

    #[test]
    fn policy_and_channel_parse_user_values() {
        assert_eq!(UpdatePolicy::parse("notify"), Some(UpdatePolicy::Notify));
        assert_eq!(UpdatePolicy::parse("OFF"), Some(UpdatePolicy::Off));
        assert_eq!(UpdatePolicy::parse("nope"), None);
        assert_eq!(UpdateChannel::parse("stable"), Some(UpdateChannel::Stable));
        assert_eq!(
            UpdateChannel::parse("Prerelease"),
            Some(UpdateChannel::Prerelease)
        );
        assert_eq!(UpdateChannel::parse("nightly"), None);
    }
}
