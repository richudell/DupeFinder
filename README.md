# DupeFinder

A read-only terminal UI (TUI) for finding duplicate files on a drive, written in Rust with [ratatui](https://ratatui.rs).

**Non-destructive by design:** the program only ever opens files for reading. There is no delete, move, or modify functionality anywhere in the codebase.

## Installation

With a [Rust toolchain](https://rustup.rs) installed:

```
cargo install --git https://github.com/richudell/DupeFinder
```

or from a local clone: `cargo install --path .` (or just `cargo build --release` and run `target\release\dupefinder.exe` directly).

Building from source is the recommended install path: Windows SmartScreen and Smart App Control are unfriendly to unsigned downloaded binaries, but have no issue with executables you compile yourself.

## Usage

```
dupefinder [OPTIONS] [PATH]
```

`PATH` is the directory or drive to scan (e.g. `C:\` or `D:\Photos`). It defaults to the current directory. Scanning a whole drive works but will take a while on first run; unreadable files and folders are skipped and counted, not treated as fatal.

Other flags:

- `--min-size <SIZE>` — skip files smaller than SIZE. Plain bytes or a binary-unit suffix: `4096`, `10K`, `1.5M`, `2GiB`. Empty files are always skipped.
- `--exclude <GLOB>` — skip matching files and directories (matched dirs are not descended into). Matches both full paths and bare names, so `--exclude node_modules`, `--exclude "*.tmp"`, and `--exclude "**/target/**"` all work. Repeatable.
- `--include <GLOB>` — only consider matching files, e.g. `--include "*.jpg" --include "*.png"` to hunt duplicate photos. Directories are still traversed; `--exclude` takes precedence. Repeatable.
- `--follow-symlinks` — follow symbolic links while scanning (off by default).
- `--cloud` — also hash cloud-only placeholder files (OneDrive etc.). Off by default: hashing a placeholder forces OneDrive to download its full contents, which is rarely what you want from a disk-space tool. Skipped placeholders are counted and shown in the summary.
- `--report <text|json>` — print results to stdout instead of launching the TUI; progress goes to stderr, so `dupefinder D:\ --report json > dupes.json` gives you a clean machine-readable file.
- `--licenses` — print the licenses of every crate compiled into the binary. The report is generated at build time by [build.rs](build.rs) from `Cargo.lock` (runtime dependencies only, build-time tooling excluded) and includes the full, deduplicated license texts shipped in each crate's package.
- `-h` / `--help`, `-V` / `--version` — usage and version.

## Keys

| Key | Action |
|---|---|
| ↑/↓ or j/k | Move selection |
| Enter / Space | Expand or collapse the selected group |
| e / c | Expand / collapse all groups |
| PgUp / PgDn, Home / End | Jump around the list |
| q / Esc / Ctrl-C | Quit (also cancels a scan in progress) |

## How it works

Files are only fully read when it's genuinely necessary:

1. **Walk** the tree (symlinks not followed unless `--follow-symlinks`) and group files by exact size — files with a unique size can't have a duplicate.
2. **Prefix hash**: BLAKE3-hash the first 16 KiB of each remaining candidate in parallel (rayon).
3. **Full hash**: only files that still collide after step 2 get a full-content BLAKE3 hash.

Two files are reported as duplicates only when their sizes and full-content hashes both match. Results are sorted by reclaimable space (group size × extra copies). Zero-byte files are ignored.

Two Windows realities are handled so the numbers stay honest:

- **Hardlinks**: multiple paths that are hard links to the same physical file (common in cargo/rustc build directories) are collapsed to one entry before hashing — they share storage, so "deleting" one reclaims nothing. The count of collapsed names is shown in the summary.
- **Cloud placeholders**: OneDrive-style cloud-only files are skipped by default (see `--cloud` above) because reading them would trigger downloads.

## Non-goals (for now)

**DupeFinder does not delete files, and that is deliberate.** Keeping the tool strictly read-only means it can be pointed at any drive with zero risk. A safe, opt-in cleanup workflow (mark files in the TUI, export a reviewable script — never all copies of a file, never executed by DupeFinder itself) is a possible future feature: see [#1](https://github.com/richudell/DupeFinder/issues/1) for the design, and upvote it there if you want it.

In the meantime, `--report json` gives you everything needed to script your own cleanup with the tool of your choice — deletions stay in your hands, by design.

## Development

```
cargo test      # scanner pipeline + UI rendering tests
cargo clippy    # lints (clean)
```

## License

MIT — see [LICENSE](LICENSE). Third-party crate licenses are embedded in the binary; print them with `dupefinder --licenses`.
