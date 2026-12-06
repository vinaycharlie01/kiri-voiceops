//! Architecture tests: the hexagonal dependency rules, checked on every
//! `cargo test` by reading each crate's manifest.
//!
//! - The domain depends on nothing.
//! - The application depends on the domain only.
//! - Adapters depend on the domain (the ports they implement), never on the
//!   application, the UI, another adapter or the Kiri binaries' internals.
//! - The UI depends on the application, never on an adapter.
//! - Only composition (the bootstrap library, and the composition roots:
//!   the server and the demo tool) may depend on adapters.
//! - Nothing depends on a composition root.
//! - No cycles between crates.
//! - Every crate is classified, so a new one cannot dodge the rules.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct Manifest {
    name: String,
    /// `[dependencies]` and `[target.*.dependencies]`: what ships.
    normal: BTreeSet<String>,
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Reads the package name and normal dependency names from a Cargo.toml.
/// Enough TOML for the manifests in this repository: section headers,
/// `name = …`, `name.workspace = true` and `name = { … }` lines.
fn read_manifest(path: &Path) -> Manifest {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut name = None;
    let mut normal = BTreeSet::new();
    let mut section = String::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            section = line.trim_matches(['[', ']']).to_owned();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if section == "package" && key == "name" {
            name = Some(value.trim().trim_matches('"').to_owned());
        }
        let is_normal = section == "dependencies"
            || (section.starts_with("target.") && section.ends_with(".dependencies"));
        if is_normal {
            let dep = key
                .split('.')
                .next()
                .unwrap_or(key)
                .trim()
                .trim_matches('"');
            // `package = "…"` renames: the real crate name is what matters.
            let real = value
                .split("package")
                .nth(1)
                .and_then(|r| r.split('"').nth(1))
                .unwrap_or(dep);
            normal.insert(real.to_owned());
        }
    }
    Manifest {
        name: name.unwrap_or_else(|| panic!("{}: no package name", path.display())),
        normal,
    }
}

fn manifests_in(dir: &Path) -> Vec<Manifest> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<_> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path().join("Cargo.toml"))
        .filter(|p| p.is_file())
        .map(|p| read_manifest(&p))
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Every crate of the repository (crates/ and crates/adapters/).
fn all() -> (Vec<Manifest>, Vec<Manifest>) {
    let root = repo_root();
    let kai = manifests_in(&root.join("crates"))
        .into_iter()
        .chain(manifests_in(&root.join("crates/adapters")))
        .collect();
    (kai, Vec::new())
}

fn is_ours(name: &str) -> bool {
    name.starts_with("kai-") || name.starts_with("kiri-voiceops") || name == "kiri-demo"
}

#[derive(Debug, PartialEq)]
enum Role {
    Domain,
    Application,
    Testkit,
    Adapter,
    Ui,
    /// Wires adapters into the application (a library).
    Composition,
    CompositionRoot,
}

fn role(name: &str) -> Option<Role> {
    Some(match name {
        "kai-domain" => Role::Domain,
        "kai-application" => Role::Application,
        "kai-testkit" => Role::Testkit,
        "kai-ui" => Role::Ui,
        "kiri-voiceops-bootstrap" => Role::Composition,
        "kai-desktop" | "kiri-voiceops-server" | "kiri-demo" => Role::CompositionRoot,
        n if n.starts_with("kai-adapter-") => Role::Adapter,
        _ => return None,
    })
}

const UPSTREAM_BINARIES: [&str; 2] = ["kiri", "kiri-win"];

#[test]
fn the_crates_under_test_were_found() {
    let (kai, _) = all();
    let names: Vec<_> = kai.iter().map(|m| m.name.as_str()).collect();
    for expected in [
        "kai-domain",
        "kai-application",
        "kai-testkit",
        "kai-adapter-kiri",
        "kai-adapter-gemini",
        "kai-adapter-twilio",
        "kai-adapter-asterisk",
        "kai-adapter-sqlite",
        "kiri-voiceops-bootstrap",
        "kiri-voiceops-server",
    ] {
        assert!(
            names.contains(&expected),
            "{expected} not found in {names:?}"
        );
    }
}

#[test]
fn only_composition_wires_adapters_and_nothing_depends_on_a_root() {
    let (kai, _) = all();
    for m in &kai {
        let mine = role(&m.name);
        for d in &m.normal {
            if role(d) == Some(Role::CompositionRoot) {
                panic!("{} must not depend on the composition root {d}", m.name);
            }
            if role(d) == Some(Role::Composition) {
                assert_eq!(
                    mine,
                    Some(Role::CompositionRoot),
                    "only a composition root may use {d}, not {}",
                    m.name
                );
            }
            if role(d) == Some(Role::Adapter) {
                assert!(
                    matches!(mine, Some(Role::Composition | Role::CompositionRoot)),
                    "{} must not depend on the adapter {d}",
                    m.name
                );
            }
        }
    }
}

#[test]
fn every_kai_crate_has_an_architectural_role() {
    let (kai, _) = all();
    for m in kai.iter().filter(|m| is_ours(&m.name)) {
        assert!(
            role(&m.name).is_some(),
            "{} has no role in tests/architecture.rs: classify it",
            m.name
        );
    }
}

#[test]
fn the_domain_depends_on_nothing() {
    let (kai, _) = all();
    let domain = kai.iter().find(|m| m.name == "kai-domain").unwrap();
    assert!(
        domain.normal.is_empty(),
        "kai-domain must depend on std only, has {:?}",
        domain.normal
    );
}

#[test]
fn the_application_depends_on_the_domain_only() {
    let (kai, _) = all();
    for m in kai
        .iter()
        .filter(|m| matches!(role(&m.name), Some(Role::Application | Role::Testkit)))
    {
        let extra: Vec<_> = m.normal.iter().filter(|d| *d != "kai-domain").collect();
        assert!(
            extra.is_empty(),
            "{} may depend on kai-domain only, also has {extra:?}",
            m.name
        );
    }
}

#[test]
fn adapters_implement_ports_and_reach_nothing_above_them() {
    let (kai, _) = all();
    for m in kai.iter().filter(|m| role(&m.name) == Some(Role::Adapter)) {
        assert!(
            m.normal.contains("kai-domain"),
            "{} implements no port: no kai-domain dependency",
            m.name
        );
        for d in &m.normal {
            let forbidden = matches!(
                role(d),
                Some(
                    Role::Application
                        | Role::Ui
                        | Role::Composition
                        | Role::CompositionRoot
                        | Role::Adapter
                        | Role::Testkit
                )
            ) || UPSTREAM_BINARIES.contains(&d.as_str());
            assert!(!forbidden, "adapter {} must not depend on {d}", m.name);
        }
    }
}

#[test]
fn the_ui_never_touches_infrastructure() {
    let (kai, _) = all();
    for m in kai.iter().filter(|m| role(&m.name) == Some(Role::Ui)) {
        assert!(
            m.normal.contains("kai-application"),
            "{} must drive the application layer",
            m.name
        );
        for d in &m.normal {
            let forbidden = matches!(
                role(d),
                Some(Role::Adapter | Role::Testkit | Role::Composition | Role::CompositionRoot)
            );
            assert!(!forbidden, "UI crate {} must not depend on {d}", m.name);
        }
    }
}

#[test]
fn kai_crates_have_no_dependency_cycles() {
    let (kai, _) = all();
    let graph: BTreeMap<&str, Vec<&str>> = kai
        .iter()
        .map(|m| {
            (
                m.name.as_str(),
                m.normal
                    .iter()
                    .map(String::as_str)
                    .filter(|d| is_ours(d))
                    .collect(),
            )
        })
        .collect();
    // Depth-first search with colours: 1 = on the current path, 2 = done.
    fn visit<'a>(
        n: &'a str,
        g: &BTreeMap<&'a str, Vec<&'a str>>,
        colour: &mut BTreeMap<&'a str, u8>,
        path: &mut Vec<&'a str>,
    ) {
        match colour.get(n) {
            Some(1) => panic!("dependency cycle: {} -> {n}", path.join(" -> ")),
            Some(2) => return,
            _ => {}
        }
        colour.insert(n, 1);
        path.push(n);
        for d in g.get(n).into_iter().flatten() {
            visit(d, g, colour, path);
        }
        path.pop();
        colour.insert(n, 2);
    }
    let mut colour = BTreeMap::new();
    for n in graph.keys() {
        visit(n, &graph, &mut colour, &mut Vec::new());
    }
}

#[test]
fn the_manifest_reader_sees_renamed_and_target_specific_dependencies() {
    let dir = std::env::temp_dir().join(format!("kai-arch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("Cargo.toml");
    std::fs::write(
        &path,
        "[package]\nname = \"x\"\n[dependencies]\na = \"1\"\nb.workspace = true\ngpui = { package = \"gpui-ce\", version = \"0.3\" } # c\n[dev-dependencies]\nd = \"1\"\n[target.'cfg(unix)'.dependencies]\ne = \"1\"\n",
    )
    .unwrap();
    let m = read_manifest(&path);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        m.normal,
        ["a", "b", "gpui-ce", "e"]
            .into_iter()
            .map(String::from)
            .collect()
    );
}
