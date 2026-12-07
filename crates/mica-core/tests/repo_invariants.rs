//! Executable repository invariants converted from prose rules in CLAUDE.md / CONTRIBUTING.md:
//! 1. Strict unidirectional crate boundaries (`mica-app -> mica-render -> mica-core`; zero GUI deps in `mica-core`).
//! 2. License hygiene (`MIT OR Apache-2.0` commercial self-ownership; forbid copyleft-only GPL/AGPL/LGPL/SSPL deps).
//! 3. Root markdown documentation links (`README.md`, `CONTRIBUTING.md`, `CLAUDE.md`) must resolve to real paths.

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/mica-core -> workspace root")
        .to_path_buf()
}

fn resolved_metadata() -> serde_json::Value {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target = env!("MICA_BUILD_TARGET");
    let mut cmd = Command::new(cargo);
    cmd.current_dir(workspace_root())
        .args(["metadata", "--format-version", "1", "--offline"]);
    if !target.is_empty() {
        cmd.args(["--filter-platform", target]);
    }
    let output = cmd.output().expect("invoke cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse cargo metadata JSON")
}

#[test]
fn crate_dependency_boundaries_are_unidirectional() {
    let meta = resolved_metadata();
    let packages = meta["packages"].as_array().expect("packages array");

    let direct_deps = |pkg_name: &str| -> Vec<String> {
        let pkg = packages
            .iter()
            .find(|p| p["name"].as_str() == Some(pkg_name))
            .unwrap_or_else(|| panic!("workspace package {pkg_name} not found"));
        pkg["dependencies"]
            .as_array()
            .expect("dependencies array")
            .iter()
            .filter_map(|d| {
                // Dev-dependencies are allowed for tests; check normal/build deps strictly.
                let kind = d["kind"].as_str();
                if kind == Some("dev") {
                    return None;
                }
                d["name"].as_str().map(str::to_owned)
            })
            .collect()
    };

    let core_deps = direct_deps("mica-core");
    let forbidden_core = [
        "mica-render",
        "mica-app",
        "wgpu",
        "winit",
        "raw-window-handle",
        "image",
        "pollster",
        "windows",
    ];
    for banned in forbidden_core {
        assert!(
            !core_deps.iter().any(|d| d == banned),
            "mica-core must remain GUI-free (forbidden dependency `{banned}` found in {core_deps:?})"
        );
    }

    let render_deps = direct_deps("mica-render");
    let forbidden_render = ["mica-app", "winit", "raw-window-handle"];
    for banned in forbidden_render {
        assert!(
            !render_deps.iter().any(|d| d == banned),
            "mica-render must not depend on windowing/app shell (`{banned}` found in {render_deps:?})"
        );
    }

    let mux_deps = direct_deps("mica-mux");
    let forbidden_mux = [
        "mica-render",
        "mica-app",
        "wgpu",
        "winit",
        "raw-window-handle",
        "image",
        "pollster",
    ];
    for banned in forbidden_mux {
        assert!(
            !mux_deps.iter().any(|d| d == banned),
            "mica-mux must remain GUI-free for Linux/macOS cross-platform builds (`{banned}` found in {mux_deps:?})"
        );
    }
}

fn is_copyleft_only_spdx(expr: &str) -> bool {
    // An SPDX expression is acceptable if at least one top-level `OR` alternative
    // does not require GPL / AGPL / LGPL / SSPL.
    expr.split(" OR ").all(|branch| {
        let upper = branch.to_ascii_uppercase();
        upper.contains("GPL") || upper.contains("SSPL")
    })
}

#[test]
fn workspace_dependencies_forbid_copyleft_gpl_licenses() {
    let meta = resolved_metadata();
    let packages = meta["packages"].as_array().expect("packages array");
    let mut violations = Vec::new();
    for pkg in packages {
        let name = pkg["name"].as_str().unwrap_or("<unknown>");
        let version = pkg["version"].as_str().unwrap_or("?");
        if let Some(license) = pkg["license"].as_str()
            && is_copyleft_only_spdx(license)
        {
            violations.push(format!("{name} {version}: {license}"));
        }
    }
    assert!(
        violations.is_empty(),
        "copyleft-only GPL/AGPL/LGPL/SSPL dependencies are forbidden: {violations:?}"
    );
}

fn extract_relative_markdown_links(content: &str) -> Vec<String> {
    let mut links = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    let mut in_fence = false;
    while i < bytes.len() {
        // Track fenced code blocks so examples inside ```...``` are not treated as links.
        if (i == 0 || bytes[i - 1] == b'\n') && content[i..].starts_with("```") {
            in_fence = !in_fence;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if !in_fence && bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            let start = i + 2;
            let mut end = start;
            let mut depth = 1usize;
            while end < bytes.len() && depth > 0 {
                match bytes[end] {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    b'\n' => break,
                    _ => {}
                }
                end += 1;
            }
            if depth == 0 {
                let raw = content[start..end].trim();
                let target = raw.split_whitespace().next().unwrap_or("");
                if !target.is_empty()
                    && !target.starts_with('#')
                    && !target.starts_with("http://")
                    && !target.starts_with("https://")
                    && !target.starts_with("mailto:")
                {
                    let clean = target.split('#').next().unwrap_or(target);
                    if !clean.is_empty() {
                        links.push(clean.to_owned());
                    }
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    links
}

#[test]
fn root_markdown_relative_links_exist() {
    let root = workspace_root();
    let mut broken = Vec::new();
    for doc in ["README.md", "CONTRIBUTING.md", "CLAUDE.md"] {
        let path = root.join(doc);
        if !path.is_file() {
            continue;
        }
        let content = std::fs::read_to_string(&path).expect("read markdown file");
        for link in extract_relative_markdown_links(&content) {
            let resolved = root.join(&link);
            if !resolved.exists() {
                broken.push(format!("{doc} -> {link}"));
            }
        }
    }
    assert!(broken.is_empty(), "broken root markdown links: {broken:?}");
}
