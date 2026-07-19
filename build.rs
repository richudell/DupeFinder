//! Generates a third-party license report at build time from `cargo metadata`
//! and the license files shipped inside each dependency's package. The result
//! is embedded in the binary and printed by `dupefinder --licenses`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=Cargo.lock");
    println!("cargo::rerun-if-changed=Cargo.toml");
    let report = match generate_report() {
        Ok(r) => r,
        Err(e) => panic!("failed to generate third-party license report: {e}"),
    };
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
    fs::write(Path::new(&out_dir).join("licenses.txt"), report)
        .expect("failed to write licenses.txt");
}

fn generate_report() -> Result<String, String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1"])
        .output()
        .map_err(|e| format!("running cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let meta: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("parsing cargo metadata: {e}"))?;

    let package_ids = runtime_dependency_ids(&meta)?;

    // (name, version) -> (license expression, license texts found in the package)
    let mut summary: BTreeMap<(String, String), String> = BTreeMap::new();
    // license text -> crates that ship it (deduplicates identical texts)
    let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for pkg in meta["packages"].as_array().ok_or("no packages array")? {
        let id = pkg["id"].as_str().unwrap_or_default();
        if !package_ids.contains(id) {
            continue;
        }
        let name = pkg["name"].as_str().unwrap_or("?").to_string();
        let version = pkg["version"].as_str().unwrap_or("?").to_string();
        let license = pkg["license"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| "(no SPDX expression declared)".into());
        let label = format!("{name} {version}");

        let mut found_text = false;
        if let Some(manifest) = pkg["manifest_path"].as_str()
            && let Some(dir) = Path::new(manifest).parent()
        {
            for text in license_texts_in(dir) {
                found_text = true;
                texts.entry(text).or_default().push(label.clone());
            }
        }
        let note = if found_text {
            license
        } else {
            format!("{license} (no license file bundled in the package)")
        };
        summary.insert((name, version), note);
    }

    let mut out = String::new();
    out.push_str("DupeFinder — third-party crate licenses\n");
    out.push_str("========================================\n\n");
    out.push_str(
        "This report was generated at build time from Cargo.lock and covers every\n\
         crate compiled into the dupefinder binary (normal dependencies, including\n\
         transitive ones; build-time-only tools are excluded).\n\n",
    );

    out.push_str("Summary\n-------\n");
    for ((name, version), license) in &summary {
        out.push_str(&format!("  {name} {version} — {license}\n"));
    }

    out.push_str("\nFull license texts\n------------------\n");
    out.push_str("Identical texts are deduplicated; each text lists the crates it came from.\n");
    for (text, mut crates) in texts {
        crates.sort();
        crates.dedup();
        out.push('\n');
        out.push_str(&"-".repeat(78));
        out.push('\n');
        out.push_str(&format!("Applies to: {}\n", crates.join(", ")));
        out.push_str(&"-".repeat(78));
        out.push('\n');
        out.push_str(text.trim_end());
        out.push('\n');
    }
    Ok(out)
}

/// IDs of every crate reachable from the root through normal (non-dev,
/// non-build) dependency edges — i.e. what actually links into the binary.
fn runtime_dependency_ids(meta: &serde_json::Value) -> Result<HashSet<String>, String> {
    let resolve = &meta["resolve"];
    let root = resolve["root"].as_str().ok_or("no resolve root")?;
    let mut nodes: HashMap<&str, &serde_json::Value> = HashMap::new();
    for node in resolve["nodes"].as_array().ok_or("no resolve nodes")? {
        if let Some(id) = node["id"].as_str() {
            nodes.insert(id, node);
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut queue = vec![root.to_string()];
    seen.insert(root.to_string());
    while let Some(id) = queue.pop() {
        let Some(node) = nodes.get(id.as_str()) else {
            continue;
        };
        for dep in node["deps"].as_array().into_iter().flatten() {
            let is_normal = dep["dep_kinds"]
                .as_array()
                .is_none_or(|kinds| kinds.iter().any(|k| k["kind"].is_null()));
            if !is_normal {
                continue;
            }
            if let Some(pkg) = dep["pkg"].as_str()
                && seen.insert(pkg.to_string())
            {
                queue.push(pkg.to_string());
            }
        }
    }
    seen.remove(root);
    Ok(seen)
}

/// License/notice texts shipped inside a crate's package directory.
fn license_texts_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            let lower = n.to_lowercase();
            ["license", "licence", "copying", "notice"]
                .iter()
                .any(|p| lower.starts_with(p))
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| fs::read(dir.join(n)).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect()
}
