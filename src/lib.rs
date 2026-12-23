//! commit-fix: commit-time auto-fix built to raise the odds a problem is
//! fixed before CI sees it, in trees that several agents or editors write
//! to at once.
//!
//! Two hard floors, everything else best-effort:
//! - Never blocks: every failure degrades to a stderr warning and the
//!   commit proceeds. CI is the enforcer of record; `git commit
//!   --no-verify` is the skip. No configuration exists.
//! - Never stages foreign bytes: everything staged is content-addressed
//!   (`git hash-object` + `update-index`) from bytes this process derived
//!   from the immutable index — the worktree is never re-read at stage
//!   time, so a concurrent write can change nothing about what gets
//!   committed.
//!
//! What gets fixed:
//! - Every staged `.rs` file is reformatted unconditionally: the staged
//!   fix is rustfmt of the file's own indexed blob, a pure function of the
//!   commit's content, so worktree contention is irrelevant to it. A
//!   contended worktree copy is simply left alone (states converge when
//!   its session commits). The tree is also formatted repo-wide — one
//!   rustfmt per tracked file, so a single unparseable mid-edit file never
//!   blocks the rest — and clean unstaged files whose only change is that
//!   formatting ride along, gated on being byte-identical to rustfmt of
//!   their blob.
//! - Clippy runs whenever the commit stages Rust code or a manifest:
//!   `cargo clippy --message-format=json -p <package>` for each package that
//!   owns a staged file, in the real tree, reusing
//!   the warm target dir (cargo may refresh a stale Cargo.lock as part of
//!   resolution — the lock pass tolerates that). Lint policy — pedantic
//!   level, whitelisted lints — belongs in each repo's `[lints.clippy]`
//!   manifest table, the one place every tool reads; this binary passes no
//!   lint flags of its own. Machine-applicable suggestions are applied crate-wide via
//!   rustfix to indexed blobs, so fixes ride along with whatever commit is
//!   in flight (files with local edits are passed over, silently unless the
//!   file is the commit's own). The label does not promise code that
//!   compiles, so the same clippy run is repeated over the fixed files
//!   before any is staged, and a file whose fix breaks the build is put back
//!   with a warning naming the error. Lints with no automatic fix are summarized in one
//!   warning covering only the commit's staged files. Per-repo clippy.toml
//!   and crate attributes are honored natively. If the tree doesn't
//!   compile — someone's mid-edit code, anywhere in the dep graph — the
//!   pass is skipped with a warning naming the first error, since clippy
//!   compiles the working tree rather than the commit and an unchecked
//!   commit must never pass for a checked one.
//! - A commit that changes Cargo.toml gets Cargo.lock freshened and
//!   staged. Non-workspace repos are resolved in a scratch export with
//!   `path = "../x"` dependencies as flat siblings — a repo checked out
//!   inside an umbrella workspace would otherwise resolve the umbrella's
//!   lock instead of its own (the one its standalone CI uses).
//! - A repo with a Biome config at its root gets each staged file in a
//!   language Biome formats formatted with that config. The staged bytes
//!   are Biome's formatting of the file's indexed blob, and the working copy
//!   follows only while it still equals that blob. The `biome` on PATH must
//!   be the version the config's `$schema` names, or the pass is skipped
//!   with a warning.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn warn(msg: &str) {
    eprintln!("commit-fix WARN: {msg}");
}

/// Capture stdout of a command; None on spawn failure or non-zero exit.
fn output(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new(cmd).args(args).output().ok()?;
    out.status.success().then_some(out.stdout)
}

fn status_ok(cmd: &str, args: &[&str], cwd: Option<&Path>) -> bool {
    let mut c = Command::new(cmd);
    c.args(args);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c.stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// NUL-separated path list from git; None if git itself failed.
fn git_paths(args: &[&str]) -> Option<Vec<String>> {
    let out = output("git", args)?;
    Some(
        String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
    )
}

/// The staged blob for a path, from the index.
fn is_rust_source(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "rs")
}

fn is_named(path: &str, name: &str) -> bool {
    Path::new(path).file_name().is_some_and(|file| file == name)
}

fn index_blob(path: &str) -> Option<Vec<u8>> {
    output("git", &["show", &format!(":{path}")])
}

fn index_mode(path: &str) -> String {
    output("git", &["ls-files", "-s", "--", path])
        .and_then(|o| {
            String::from_utf8_lossy(&o)
                .split_whitespace()
                .next()
                .map(String::from)
        })
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "100644".to_string())
}

fn partial_commit_index() -> Option<PathBuf> {
    let index = PathBuf::from(std::env::var_os("GIT_INDEX_FILE")?);
    let name = index.file_name()?.to_str()?;
    name.strip_prefix("next-index-")?
        .strip_suffix(".lock")?
        .parse::<u32>()
        .ok()?;
    Some(index.with_file_name("index.lock"))
}

/// Stage exact bytes for a path without re-reading the worktree: write the
/// blob to the object store, then point the index at it. A concurrent
/// worktree write cannot change what gets committed.
fn stage_bytes(path: &str, bytes: &[u8]) -> bool {
    let Ok(mut child) = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let fed = child
        .stdin
        .take()
        .is_some_and(|mut s| s.write_all(bytes).is_ok());
    let Ok(out) = child.wait_with_output() else {
        return false;
    };
    if !fed || !out.status.success() {
        return false;
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let spec = format!("{},{oid},{path}", index_mode(path));
    // Another process's momentary `git add` holds the index lock; retry a
    // few times before giving the fix up as a warning.
    for attempt in 0..5 {
        let args = ["update-index", "--add", "--cacheinfo", &spec];
        if status_ok("git", &args, None) {
            if let Some(index) = partial_commit_index()
                && !(index.is_file()
                    && Command::new("git")
                        .env("GIT_INDEX_FILE", index)
                        .args(args)
                        .status()
                        .is_ok_and(|status| status.success()))
            {
                warn(&format!("could not update the pending index for {path}"));
            }
            return true;
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(50 << attempt));
        }
    }
    warn(&format!("could not stage fix for {path} (index busy)"));
    false
}

/// Edition from a literal `edition = "NNNN"`; workspace-inherited or dotted
/// forms fall through to a default that only affects whether a fix can be
/// staged (a mismatch fails the purity gate — safe), never what is staged.
fn manifest_edition(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("Cargo.toml"))
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                let rest = l
                    .trim()
                    .strip_prefix("edition")?
                    .trim_start()
                    .strip_prefix('=')?;
                let val = rest.trim().trim_matches('"');
                (!val.is_empty() && val.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| val.to_string())
            })
        })
        .unwrap_or_else(|| "2024".to_string())
}

/// rustfmt applied to bytes; None if rustfmt failed (e.g. edition mismatch).
fn rustfmt(bytes: &[u8], edition: &str) -> Option<Vec<u8>> {
    let mut child = Command::new("rustfmt")
        .args(["--edition", edition, "--emit", "stdout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(bytes).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// The validated pure-formatting bytes for `path`: rustfmt of the indexed
/// blob, but only when the working copy already equals them.
fn pure_fmt_bytes(path: &str, edition: &str) -> Option<Vec<u8>> {
    let blob = index_blob(path)?;
    let want = rustfmt(&blob, edition)?;
    (std::fs::read(path).ok()? == want).then_some(want)
}

/// True when the working copy of `path` is exactly rustfmt of its indexed
/// blob — i.e. the on-disk change is provably pure formatting.
#[must_use]
pub fn is_pure_fmt(path: &str, edition: &str) -> bool {
    pure_fmt_bytes(path, edition).is_some()
}

/// True for a `[workspace]` table header, tolerating inner whitespace and a
/// trailing comment.
fn is_workspace_header(line: &str) -> bool {
    let l = line.split('#').next().unwrap_or("");
    let compact: String = l.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "[workspace]"
}

/// `path = "../x"` dependency names from a manifest: inline-table deps and
/// `path` keys in multi-line dependency tables.
fn sibling_deps(manifest_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(manifest_dir.join("Cargo.toml")) else {
        return Vec::new();
    };
    let mut deps: Vec<String> = text
        .lines()
        .filter_map(|l| {
            let l = l.split('#').next().unwrap_or("");
            let (key, rest) = l.split_once('=')?;
            let key = key.trim();
            let is_path_key = key.rsplit('.').next() == Some("path");
            let inline = rest.contains("path");
            if !is_path_key && !inline {
                return None;
            }
            let (_, after) = rest.split_once("\"../")?;
            let name = after.split('"').next()?;
            (!name.is_empty() && !name.contains('/')).then(|| name.to_string())
        })
        .collect();
    deps.sort();
    deps.dedup();
    deps
}

/// Extract a git tree-ish into `dst` (git archive | tar -x).
fn export_tree(repo: &Path, treeish: &str, dst: &Path) -> bool {
    std::fs::create_dir_all(dst).is_ok()
        && (|| {
            let mut archive = Command::new("git")
                .args(["-C", &repo.to_string_lossy(), "archive", treeish])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let tar_in = archive.stdout.take()?;
            let tar = Command::new("tar")
                .args(["-x", "-C", &dst.to_string_lossy()])
                .stdin(tar_in)
                .status()
                .ok();
            let arch = archive.wait().ok()?;
            (arch.success() && tar.is_some_and(|t| t.success())).then_some(())
        })()
        .is_some()
}

/// Ephemeral scratch mirroring a standalone CI checkout: the pending commit
/// at <scratch>/self with the recursive ../ path-dep closure as flat
/// siblings. Used only for lockfile resolution (cargo metadata — no build),
/// so it lives for seconds and holds sources only.
struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn build(repo_root: &Path) -> Option<Scratch> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .subsec_nanos();
        let root = std::env::temp_dir().join(format!("commit-fix-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).ok()?;
        let scratch = Scratch { root };

        let tree = String::from_utf8_lossy(&output("git", &["write-tree"])?)
            .trim()
            .to_string();
        if !export_tree(repo_root, &tree, &scratch.self_dir()) {
            warn("could not export the pending commit");
            return None;
        }
        let parent = repo_root.parent()?;
        let mut queue = sibling_deps(&scratch.self_dir());
        let mut seen = HashSet::new();
        while let Some(dep) = queue.pop() {
            if !seen.insert(dep.clone()) {
                continue;
            }
            let dst = scratch.root.join(&dep);
            if !export_tree(&parent.join(&dep), "HEAD", &dst) {
                warn(&format!("could not export sibling dependency {dep}"));
                return None;
            }
            queue.extend(sibling_deps(&dst));
        }
        Some(scratch)
    }

    fn self_dir(&self) -> PathBuf {
        self.root.join("self")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn cargo_in(dir: &Path, args: &[&str]) -> bool {
    status_ok("cargo", args, Some(dir))
}

/// Run clippy in diagnostic mode (reuses the warm target dir) and stage its
/// machine-applicable fixes for the commit's own staged files, each applied
/// via rustfix to the indexed blob and gated on an untouched working copy.
/// Diagnostic paths arrive relative to the CARGO WORKSPACE root (or
/// absolute), not the git repo — for a repo that is a member of an
/// enclosing workspace those differ. Resolve to repo-relative; None for
/// files outside this repo (e.g. sibling path-dep diagnostics).
fn repo_rel(file: &str, repo_root: &Path, ws_root: &Path) -> Option<String> {
    let p = Path::new(file);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        ws_root.join(p)
    };
    abs.strip_prefix(repo_root)
        .ok()
        .map(|r| r.to_string_lossy().into_owned())
}

fn lint_code(message: &serde_json::Value) -> Option<&str> {
    let code = message["code"]["code"].as_str()?;
    let bytes = code.as_bytes();
    let hard_error_code =
        bytes.len() == 5 && bytes[0] == b'E' && bytes[1..].iter().all(u8::is_ascii_digit);
    (!hard_error_code).then_some(code)
}

fn compile_error_in_words(message: &serde_json::Value, repo_root: &Path, ws_root: &Path) -> String {
    let text = message["message"].as_str().unwrap_or("error");
    let span = &message["spans"][0];
    match span["file_name"]
        .as_str()
        .and_then(|file| repo_rel(file, repo_root, ws_root))
    {
        Some(at) => format!("{at}:{}: {text}", span["line_start"].as_u64().unwrap_or(0)),
        None => text.to_string(),
    }
}

/// The packages that own the commit's staged files, so clippy lints the code
/// being committed rather than a workspace's default members, which can
/// leave a staged member out entirely. Empty when no staged file sits in a
/// package, and then clippy runs on cargo's own default.
fn staged_packages(repo_root: &Path, staged_set: &HashSet<&str>) -> BTreeSet<String> {
    let Some(metadata) = output("cargo", &["metadata", "--no-deps", "--format-version", "1"])
        .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out).ok())
    else {
        return BTreeSet::new();
    };
    let packages: Vec<(PathBuf, String)> = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|package| {
            let manifest = Path::new(package["manifest_path"].as_str()?);
            let dir = std::fs::canonicalize(manifest.parent()?).ok()?;
            Some((dir, package["name"].as_str()?.to_string()))
        })
        .collect();
    let root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    staged_set
        .iter()
        .filter_map(|file| {
            let path = root.join(file);
            packages
                .iter()
                .filter(|(dir, _)| path.starts_with(dir))
                .max_by_key(|(dir, _)| dir.components().count())
                .map(|(_, name)| name.clone())
        })
        .collect()
}

fn clippy_fix(
    repo_root: &Path,
    staged_set: &HashSet<&str>,
    pre_wip: &HashSet<String>,
    edition: &str,
    pathspec_mode: bool,
) {
    let ws_root = output(
        "cargo",
        &["locate-project", "--workspace", "--message-format", "plain"],
    )
    .and_then(|o| {
        Path::new(String::from_utf8_lossy(&o).trim())
            .parent()
            .map(Path::to_path_buf)
    })
    .and_then(|p| std::fs::canonicalize(p).ok())
    .unwrap_or_else(|| repo_root.to_path_buf());
    let mut args = vec!["clippy".to_string(), "--message-format=json".to_string()];
    for package in staged_packages(repo_root, staged_set) {
        args.extend(["-p".to_string(), package]);
    }
    let Ok(out) = Command::new("cargo")
        .args(&args)
        .stderr(Stdio::null())
        .output()
    else {
        return; // no cargo — the staged fmt pass already warned
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut compile_error: Option<String> = None;
    let mut lint_error = false;
    let mut by_file: HashMap<String, Vec<rustfix::Suggestion>> = HashMap::new();
    let mut unfixable: Vec<String> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v["reason"] != "compiler-message" {
            continue;
        }
        let msg = &v["message"];
        if msg["level"] == "error" {
            if lint_code(msg).is_some() {
                lint_error = true;
            } else if compile_error.is_none() {
                compile_error = Some(compile_error_in_words(msg, repo_root, &ws_root));
            }
        }
        let sugs = rustfix::get_suggestions_from_json(
            &msg.to_string(),
            &HashSet::new(),
            rustfix::Filter::MachineApplicableOnly,
        )
        .unwrap_or_default();
        if sugs.is_empty() {
            // A real lint with no machine-applicable fix, in a file this
            // commit stages: remember it for the report. Debt in files the
            // commit doesn't touch is not this committer's noise (a repo
            // can carry hundreds of outstanding pedantic notes).
            let raw = msg["spans"][0]["file_name"].as_str().unwrap_or("?");
            let Some(at) = repo_rel(raw, repo_root, &ws_root) else {
                continue;
            };
            if (msg["level"] == "warning" || msg["level"] == "error")
                && staged_set.contains(at.as_str())
                && lint_code(msg).is_some_and(|c| c.starts_with("clippy::"))
            {
                let code = msg["code"]["code"].as_str().unwrap_or("clippy");
                let ln = msg["spans"][0]["line_start"].as_u64().unwrap_or(0);
                unfixable.push(format!("{code} at {at}:{ln}"));
            }
            continue;
        }
        for s in sugs {
            let files: HashSet<String> = s
                .solutions
                .iter()
                .flat_map(|sol| sol.replacements.iter())
                .map(|r| r.snippet.file_name.clone())
                .collect();
            // Single-file suggestions inside this repo only: cross-file
            // suggestions and sibling-dep files are skipped.
            if files.len() == 1 {
                let f = files.into_iter().next().unwrap();
                if let Some(rel) = repo_rel(&f, repo_root, &ws_root) {
                    by_file.entry(rel).or_default().push(s);
                }
            }
        }
    }
    if !out.status.success() && !lint_error && compile_error.is_none() {
        compile_error = Some(format!("cargo clippy exited with {}", out.status));
    }
    if let Some(error) = compile_error {
        warn(&format!(
            "clippy skipped, nothing was linted or fixed: the working tree does not compile ({error})"
        ));
        return;
    }
    if !unfixable.is_empty() {
        unfixable.sort();
        unfixable.dedup();
        let shown = unfixable.iter().take(10).cloned().collect::<Vec<_>>();
        let more = unfixable.len().saturating_sub(10);
        let suffix = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        warn(&format!("clippy: {}{suffix}", shown.join(", ")));
    }
    let mut applied = Vec::new();
    for (file, sugs) in by_file {
        // Fixes sweep the whole crate, riding along with whatever commit is
        // in flight. In pathspec mode only the commit's own files (anything
        // else would survive just as an index reversal).
        if pathspec_mode && !staged_set.contains(file.as_str()) {
            continue;
        }
        if pre_wip.contains(&file) {
            // Only the committer's own staged files earn a warning; a
            // busy tree always has someone's WIP somewhere.
            if staged_set.contains(file.as_str()) {
                warn(&format!(
                    "clippy fix for {file} skipped: file has local edits"
                ));
            }
            continue;
        }
        // Suggestions carry byte offsets into the compiled source; they are
        // valid against the indexed blob only while the working copy (what
        // clippy compiled) still equals it.
        let Some(blob) = index_blob(&file) else {
            continue;
        };
        if std::fs::read(&file).map_or(true, |w| w != blob) {
            warn(&format!(
                "clippy fix for {file} skipped: file has local edits"
            ));
            continue;
        }
        let Ok(code) = String::from_utf8(blob) else {
            continue;
        };
        let Ok(fixed) = rustfix::apply_suggestions(&code, &sugs) else {
            warn(&format!(
                "clippy fix for {file} did not apply cleanly; skipped"
            ));
            continue;
        };
        let fixed = rustfmt(fixed.as_bytes(), edition).unwrap_or_else(|| fixed.into_bytes());
        if fixed == code.as_bytes() {
            continue;
        }
        if std::fs::write(&file, &fixed).is_ok() {
            applied.push(AppliedFix {
                file,
                original: code.into_bytes(),
                fixed,
            });
        }
    }
    let staged: Vec<String> = keep_fixes_that_compile(&args, repo_root, &ws_root, applied)
        .into_iter()
        .filter(|fix| stage_bytes(&fix.file, &fix.fixed))
        .map(|fix| fix.file)
        .collect();
    if !staged.is_empty() {
        eprintln!("commit-fix: clippy fixed {}", staged.join(" "));
    }
}

struct AppliedFix {
    file: String,
    original: Vec<u8>,
    fixed: Vec<u8>,
}

/// Puts a fixed file back as it was, unless someone edited it since the fix.
fn back_out(fix: &AppliedFix) {
    if std::fs::read(&fix.file).is_ok_and(|now| now == fix.fixed) {
        let _ = std::fs::write(&fix.file, &fix.original);
    }
}

/// The compile errors a rerun of the clippy pass reports, each with the
/// repo-relative file it points at; Err when cargo failed without saying why.
fn compile_errors(
    args: &[String],
    repo_root: &Path,
    ws_root: &Path,
) -> Result<Vec<(Option<String>, String)>, String> {
    let out = Command::new("cargo")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    let mut errors = Vec::new();
    let mut lint_error = false;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let msg = &v["message"];
        if v["reason"] != "compiler-message" || msg["level"] != "error" {
            continue;
        }
        if lint_code(msg).is_some() {
            lint_error = true;
            continue;
        }
        let file = msg["spans"][0]["file_name"]
            .as_str()
            .and_then(|file| repo_rel(file, repo_root, ws_root));
        errors.push((file, compile_error_in_words(msg, repo_root, ws_root)));
    }
    if !out.status.success() && !lint_error && errors.is_empty() {
        return Err(format!("cargo clippy exited with {}", out.status));
    }
    Ok(errors)
}

/// rustfix's machine-applicable label does not promise code that compiles
/// (clippy's `assert_is_empty` names a type by a path its own module cannot
/// see), so, as `cargo fix` does, the fixes are rebuilt before any is staged:
/// a file whose fix breaks the build goes back to its original text, and an
/// error in a file no fix touched backs every fix out.
fn keep_fixes_that_compile(
    args: &[String],
    repo_root: &Path,
    ws_root: &Path,
    mut fixes: Vec<AppliedFix>,
) -> Vec<AppliedFix> {
    while !fixes.is_empty() {
        let errors = match compile_errors(args, repo_root, ws_root) {
            Ok(errors) if errors.is_empty() => return fixes,
            Ok(errors) => errors,
            Err(error) => vec![(None, error)],
        };
        let (broken, intact): (Vec<AppliedFix>, Vec<AppliedFix>) =
            fixes.into_iter().partition(|fix| {
                errors
                    .iter()
                    .any(|(file, _)| file.as_deref() == Some(fix.file.as_str()))
            });
        if broken.is_empty() {
            intact.iter().for_each(back_out);
            warn(&format!(
                "clippy fixes backed out, nothing was fixed: they break the build ({})",
                errors[0].1
            ));
            return Vec::new();
        }
        for fix in &broken {
            back_out(fix);
            let error = errors
                .iter()
                .find(|(file, _)| file.as_deref() == Some(fix.file.as_str()))
                .map_or("", |(_, error)| error.as_str());
            warn(&format!(
                "clippy fix for {} backed out: it does not compile ({error})",
                fix.file
            ));
        }
        fixes = intact;
    }
    fixes
}

/// Freshen Cargo.lock for the pending commit. The staged bytes are derived
/// from the commit's own manifest (index content), so staging is
/// unconditional — decided by byte-compare against the staged lock, never
/// by `--locked` against the tree, which cargo's own resolution during the
/// clippy pass may already have satisfied. The tree copy is only synced
/// when it was untouched since hook start (`lock_at_start`); a contended
/// tree lock is left alone.
fn freshen_lock(repo_root: &Path, lock_at_start: Option<&[u8]>) {
    let is_workspace = std::fs::read_to_string(repo_root.join("Cargo.toml"))
        .is_ok_and(|s| s.lines().any(is_workspace_header));
    let staged_lock = index_blob("Cargo.lock");

    let new_bytes = if is_workspace {
        // In-place: the root lock is the right lock for a workspace root.
        // Resolution rewrites the tree lock, so back off when the tree copy
        // carries someone's pre-run edits.
        if staged_lock.as_deref() != lock_at_start {
            if !cargo_in(
                repo_root,
                &["metadata", "--locked", "--format-version", "1"],
            ) {
                warn(
                    "workspace Cargo.lock is stale but has local edits; leaving it alone (CI will fail)",
                );
            }
            return;
        }
        if !cargo_in(repo_root, &["metadata", "--format-version", "1"]) {
            warn("workspace Cargo.lock could not be resolved (CI will fail)");
            return;
        }
        let Ok(bytes) = std::fs::read(repo_root.join("Cargo.lock")) else {
            return;
        };
        bytes
    } else {
        // Standalone: resolve in the scratch export — index-derived, so
        // tree contention never blocks the staged fix.
        let Some(scratch) = Scratch::build(repo_root) else {
            return;
        };
        let selfd = scratch.self_dir();
        if !cargo_in(&selfd, &["metadata", "--format-version", "1"]) {
            warn("Cargo.lock could not be resolved standalone (CI will fail)");
            return;
        }
        let Ok(bytes) = std::fs::read(selfd.join("Cargo.lock")) else {
            return;
        };
        // Sync the tree copy only when it was untouched at hook start.
        if lock_at_start == staged_lock.as_deref() {
            let _ = std::fs::write(repo_root.join("Cargo.lock"), &bytes);
        }
        bytes
    };

    if staged_lock.as_deref() != Some(new_bytes.as_slice()) && stage_bytes("Cargo.lock", &new_bytes)
    {
        eprintln!("commit-fix: refreshed Cargo.lock");
    }
}

const BIOME_CONFIG_NAMES: [&str; 4] = ["biome.json", "biome.jsonc", ".biome.json", ".biome.jsonc"];

/// Extensions of the languages Biome formats, including the ones whose
/// formatter a config must switch on (HTML and the frameworks).
const BIOME_EXTENSIONS: [&str; 23] = [
    "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "json", "jsonc", "css", "scss",
    "graphql", "gql", "md", "markdown", "yaml", "yml", "html", "htm", "vue", "svelte", "astro",
];

fn is_biome_source(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| BIOME_EXTENSIONS.contains(&extension))
}

/// The version a Biome config pins through its `$schema` URL, if it names one.
fn pinned_biome_version(config: &str) -> Option<String> {
    let text = std::fs::read_to_string(config).ok()?;
    let (_, rest) = text.split_once("biomejs.dev/schemas/")?;
    rest.split('/')
        .next()
        .filter(|version| !version.is_empty() && *version != "latest")
        .map(String::from)
}

fn biome_version() -> Option<String> {
    let out = output("biome", &["--version"])?;
    Some(
        String::from_utf8_lossy(&out)
            .trim()
            .trim_start_matches("Version:")
            .trim()
            .to_string(),
    )
}

/// Biome's formatting of `bytes` as the file at `path`, under the repo's
/// config; None if Biome could not format them (e.g. a syntax error). A file
/// Biome leaves alone comes back as it went in: an ignored path exits 0, and
/// a language whose formatter is off exits 1 with the bytes echoed.
fn biome(path: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new("biome")
        .args(["format", &format!("--stdin-file-path={path}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(bytes).ok()?;
    let out = child.wait_with_output().ok()?;
    (out.status.success() || out.stdout == bytes).then_some(out.stdout)
}

/// The staged paths that hold a regular file's blob, so a symlink's target
/// text is never formatted as if it were the file's content.
fn staged_regular_files(paths: &[&str]) -> Vec<String> {
    let mut args = vec!["--literal-pathspecs", "ls-files", "-s", "-z", "--"];
    args.extend(paths);
    git_paths(&args)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let regular = meta.starts_with("100644 ") || meta.starts_with("100755 ");
            regular.then(|| path.to_string())
        })
        .collect()
}

struct BiomeFix {
    file: String,
    blob: Vec<u8>,
    formatted: Option<Vec<u8>>,
}

/// Biome-formats the commit's own staged files with the repo's Biome config:
/// the staged bytes are Biome's formatting of each file's indexed blob, so
/// worktree contention is irrelevant to them, and the working copy follows
/// only when it still equals that blob.
fn biome_fix(config: &str, staged_names: &[String]) {
    let candidates: Vec<&str> = staged_names
        .iter()
        .map(String::as_str)
        .filter(|path| is_biome_source(path))
        .collect();
    if candidates.is_empty() {
        return;
    }
    let Some(version) = biome_version() else {
        warn("biome is not installed; staged files were not formatted (CI may fail)");
        return;
    };
    if let Some(pinned) = pinned_biome_version(config)
        && pinned != version
    {
        warn(&format!(
            "biome {version} is not the {pinned} that {config} pins; staged files were not formatted (CI may fail)"
        ));
        return;
    }
    // Biome 2.6.9 applies a config's `files.includes` exclusions to a stdin
    // path only when that path exists on disk, so a staged file missing from
    // the worktree would be formatted even where the config excludes it.
    let files: Vec<String> = staged_regular_files(&candidates)
        .into_iter()
        .filter(|path| Path::new(path).exists())
        .collect();
    let mut fixes: Vec<BiomeFix> = Vec::new();
    std::thread::scope(|scope| {
        let workers: Vec<_> = files
            .chunks(files.len().div_ceil(8).max(1))
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .filter_map(|file| {
                            let blob = index_blob(file)?;
                            let formatted = biome(file, &blob);
                            Some(BiomeFix {
                                file: file.clone(),
                                blob,
                                formatted,
                            })
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for worker in workers {
            fixes.extend(worker.join().unwrap_or_default());
        }
    });
    let mut staged = Vec::new();
    for fix in fixes {
        let Some(formatted) = fix.formatted else {
            warn(&format!(
                "could not format staged {} (CI will fail)",
                fix.file
            ));
            continue;
        };
        if formatted == fix.blob || !stage_bytes(&fix.file, &formatted) {
            continue;
        }
        if std::fs::read(&fix.file).is_ok_and(|tree| tree == fix.blob) {
            let _ = std::fs::write(&fix.file, &formatted);
        }
        staged.push(fix.file);
    }
    if !staged.is_empty() {
        eprintln!("commit-fix: biome fixed {}", staged.join(" "));
    }
}

pub fn run() {
    let Some(root) = output("git", &["rev-parse", "--show-toplevel"]) else {
        return; // not a git repo
    };
    let repo_root = PathBuf::from(String::from_utf8_lossy(&root).trim());
    // Canonical form, so workspace-relative diagnostic paths strip cleanly
    // even when temp dirs or symlinks give the two roots different spellings.
    let repo_root = std::fs::canonicalize(&repo_root).unwrap_or(repo_root);
    if std::env::set_current_dir(&repo_root).is_err() {
        return;
    }
    let cargo = repo_root.join("Cargo.toml").exists();
    let biome_config = BIOME_CONFIG_NAMES
        .into_iter()
        .find(|name| repo_root.join(name).exists());
    if !cargo && biome_config.is_none() {
        return;
    }

    // Partial commit (`git commit <pathspec>`): the throwaway next-index
    // means only fixes to the staged (pathspec) files survive into the
    // commit; anything else staged here would linger as an index reversal.
    let pathspec_mode = partial_commit_index().is_some();

    // Nothing staged (message-only amend etc.)? A failure here means no HEAD
    // yet (initial commit) — proceed in that case.
    if status_ok("git", &["diff", "--cached", "--quiet"], None) {
        return;
    }

    // Staged paths; on a no-HEAD initial commit fall back to the full index.
    let staged_names = git_paths(&["diff", "--cached", "--name-only", "-z"])
        .or_else(|| git_paths(&["ls-files", "-z"]))
        .unwrap_or_default();

    if cargo {
        fix_rust(&repo_root, &staged_names, pathspec_mode);
    }
    if let Some(config) = biome_config {
        biome_fix(config, &staged_names);
    }
}

fn fix_rust(repo_root: &Path, staged_names: &[String], pathspec_mode: bool) {
    // Unstaged-modified files before we touch anything: ride-along cleanup
    // never stages these (their tree state is someone's work in progress).
    let pre_wip: HashSet<String> = git_paths(&["diff", "--name-only", "-z"])
        .unwrap_or_default()
        .into_iter()
        .collect();
    // Lock bytes before this run: the clippy pass's cargo invocation may
    // legitimately rewrite a stale lock, and that must not read as WIP.
    let lock_at_start = std::fs::read(repo_root.join("Cargo.lock")).ok();

    let edition = manifest_edition(repo_root);

    let staged_set: HashSet<&str> = staged_names.iter().map(String::as_str).collect();

    // Tree-wide format, one rustfmt per tracked file (parallelized).
    // Deliberately not `cargo fmt`: that is all-or-nothing, so one
    // unparseable mid-edit file anywhere would kill formatting for the
    // whole tree. Per file, broken ones stay as they are (the staged pass
    // warns for anything actually being committed).
    let all_rs = git_paths(&["ls-files", "-z", "--", "*.rs"]).unwrap_or_default();
    std::thread::scope(|scope| {
        for chunk in all_rs.chunks(all_rs.len().div_ceil(8).max(1)) {
            let edition = &edition;
            scope.spawn(move || {
                for f in chunk {
                    let _ = status_ok("rustfmt", &["--edition", edition, f], None);
                }
            });
        }
    });

    // Staged .rs files are fixed unconditionally: the staged bytes are
    // rustfmt of each file's own indexed blob — a pure function of the
    // commit's content — so worktree contention is irrelevant here. This
    // needs no working `cargo fmt` either; rustfmt alone suffices.
    let mut staged = Vec::new();
    for f in staged_names.iter().filter(|p| is_rust_source(p)) {
        let Some(blob) = index_blob(f) else {
            continue; // e.g. staged deletion
        };
        let Some(want) = rustfmt(&blob, &edition) else {
            warn(&format!("could not format staged {f} (CI will fail)"));
            continue;
        };
        if want != blob && stage_bytes(f, &want) {
            staged.push(f.clone());
        }
    }

    // Ride-along cleanup of unstaged files: only provably-pure formatting
    // changes on files nobody was editing, and never in pathspec mode
    // (git would keep them only as index reversals).
    if !pathspec_mode {
        for f in git_paths(&["diff", "--name-only", "-z", "--", "*.rs"]).unwrap_or_default() {
            if staged_set.contains(f.as_str()) || pre_wip.contains(&f) {
                continue;
            }
            let Some(want) = pure_fmt_bytes(&f, &edition) else {
                continue;
            };
            if stage_bytes(&f, &want) {
                staged.push(f);
            }
        }
    }
    if !staged.is_empty() {
        eprintln!("commit-fix: rustfmt fixed {}", staged.join(" "));
    }

    let commits_rust = staged_names
        .iter()
        .any(|p| is_rust_source(p) || is_named(p, "Cargo.toml") || is_named(p, "Cargo.lock"));
    let commits_manifest = staged_names.iter().any(|p| is_named(p, "Cargo.toml"));

    // Clippy needs a build — only pay for it when the commit touches Rust.
    if commits_rust {
        clippy_fix(repo_root, &staged_set, &pre_wip, &edition, pathspec_mode);
    }
    if commits_manifest {
        if pathspec_mode && !staged_set.contains("Cargo.lock") {
            // Staging the lock into the next-index would only linger as a
            // reversal; the commit ships whatever lock it staged (or none).
            warn(
                "partial commit changes Cargo.toml without Cargo.lock; lock not freshened (CI may fail)",
            );
        } else {
            freshen_lock(repo_root, lock_at_start.as_deref());
        }
    }
}
