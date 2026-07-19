//! Non-interactive output: `--report text` / `--report json` print results to
//! stdout instead of launching the TUI. Still strictly read-only — redirect
//! stdout if you want the report in a file.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::channel;

use clap::ValueEnum;

use crate::scanner::{self, DupeGroup, ScanOptions, ScanStats};
use crate::ui::human_size;

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum ReportFormat {
    Text,
    Json,
}

pub fn run(root: &Path, options: &ScanOptions, format: ReportFormat) -> std::io::Result<()> {
    eprintln!("Scanning {} (read-only)…", root.display());
    // Progress events have no consumer in report mode; scan ignores the
    // failed sends on the dropped receiver.
    let (tx, rx) = channel();
    drop(rx);
    let cancel = AtomicBool::new(false);
    match scanner::scan(root, options, &tx, &cancel) {
        Ok(Some((groups, stats))) => {
            let out = match format {
                ReportFormat::Text => render_text(root, &groups, &stats),
                ReportFormat::Json => render_json(root, &groups, &stats),
            };
            print!("{out}");
            Ok(())
        }
        Ok(None) => Ok(()), // cancellation is impossible here, but harmless
        Err(msg) => {
            eprintln!("error: {msg}");
            std::process::exit(1);
        }
    }
}

fn render_text(root: &Path, groups: &[DupeGroup], stats: &ScanStats) -> String {
    let wasted: u64 = groups.iter().map(|g| g.wasted()).sum();
    let dupe_files: usize = groups.iter().map(|g| g.files.len()).sum();
    let mut out = format!(
        "# DupeFinder report — {}\n\
         # {} duplicate groups · {} files · {} reclaimable · scanned {} files in {:.1}s\n",
        root.display(),
        groups.len(),
        dupe_files,
        human_size(wasted),
        stats.files_seen,
        stats.elapsed.as_secs_f64(),
    );
    if stats.errors > 0 {
        out.push_str(&format!("# {} unreadable/skipped\n", stats.errors));
    }
    if stats.cloud_skipped > 0 {
        out.push_str(&format!(
            "# {} cloud-only placeholder files skipped (pass --cloud to scan them)\n",
            stats.cloud_skipped
        ));
    }
    if stats.hardlinks_collapsed > 0 {
        out.push_str(&format!(
            "# {} extra hardlink names collapsed\n",
            stats.hardlinks_collapsed
        ));
    }
    for g in groups {
        out.push_str(&format!(
            "\n{} × {} ({} reclaimable)\n",
            g.files.len(),
            human_size(g.size),
            human_size(g.wasted()),
        ));
        for f in &g.files {
            out.push_str(&format!("  {}\n", f.display()));
        }
    }
    out
}

fn render_json(root: &Path, groups: &[DupeGroup], stats: &ScanStats) -> String {
    let wasted: u64 = groups.iter().map(|g| g.wasted()).sum();
    let mut out = String::from("{\n");
    out.push_str(&format!(
        "  \"root\": \"{}\",\n",
        json_escape(&root.display().to_string())
    ));
    out.push_str(&format!("  \"files_scanned\": {},\n", stats.files_seen));
    out.push_str(&format!("  \"unreadable_skipped\": {},\n", stats.errors));
    out.push_str(&format!(
        "  \"cloud_only_skipped\": {},\n",
        stats.cloud_skipped
    ));
    out.push_str(&format!(
        "  \"hardlinks_collapsed\": {},\n",
        stats.hardlinks_collapsed
    ));
    out.push_str(&format!(
        "  \"elapsed_seconds\": {:.3},\n",
        stats.elapsed.as_secs_f64()
    ));
    out.push_str(&format!("  \"total_reclaimable_bytes\": {wasted},\n"));
    out.push_str("  \"groups\": [");
    for (i, g) in groups.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "\n    {{\n      \"size_bytes\": {},\n      \"reclaimable_bytes\": {},\n      \"files\": [",
            g.size,
            g.wasted(),
        ));
        for (j, f) in g.files.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "\n        \"{}\"",
                json_escape(&f.display().to_string())
            ));
        }
        out.push_str("\n      ]\n    }");
    }
    out.push_str("\n  ]\n}\n");
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn sample() -> (Vec<DupeGroup>, ScanStats) {
        let groups = vec![DupeGroup {
            size: 2048,
            files: vec![
                PathBuf::from("C:\\data\\a.jpg"),
                PathBuf::from("C:\\data\\b\\a.jpg"),
            ],
        }];
        let stats = ScanStats {
            files_seen: 10,
            elapsed: Duration::from_millis(1500),
            ..Default::default()
        };
        (groups, stats)
    }

    #[test]
    fn text_report_lists_groups() {
        let (groups, stats) = sample();
        let out = render_text(Path::new("C:\\data"), &groups, &stats);
        assert!(out.contains("1 duplicate groups"), "{out}");
        assert!(out.contains("2 × 2.0 KiB (2.0 KiB reclaimable)"), "{out}");
        assert!(out.contains("  C:\\data\\a.jpg\n"), "{out}");
    }

    #[test]
    fn json_report_is_valid_and_escaped() {
        let (groups, stats) = sample();
        let out = render_json(Path::new("C:\\data"), &groups, &stats);
        // Backslashes in Windows paths must be escaped.
        assert!(out.contains(r#""C:\\data\\a.jpg""#), "{out}");
        assert!(out.contains(r#""total_reclaimable_bytes": 2048"#), "{out}");
        assert!(out.contains(r#""files_scanned": 10"#), "{out}");
        assert!(out.contains(r#""elapsed_seconds": 1.500"#), "{out}");
        assert!(out.contains(r#""cloud_only_skipped": 0"#), "{out}");
        assert!(out.contains(r#""hardlinks_collapsed": 0"#), "{out}");
    }

    #[test]
    fn json_escaping() {
        assert_eq!(json_escape(r"C:\x"), r"C:\\x");
        assert_eq!(json_escape("a\"b"), "a\\\"b");
        assert_eq!(json_escape("a\nb"), "a\\nb");
        assert_eq!(json_escape("\u{1}"), "\\u0001");
        assert_eq!(json_escape("plain"), "plain");
    }

    #[test]
    fn empty_groups_render() {
        let stats = ScanStats::default();
        let text = render_text(Path::new("C:\\data"), &[], &stats);
        assert!(text.contains("0 duplicate groups"), "{text}");
        let json = render_json(Path::new("C:\\data"), &[], &stats);
        assert!(json.contains("\"groups\": [\n  ]"), "{json}");
    }
}
