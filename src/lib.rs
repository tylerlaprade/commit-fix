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
//!   its session commits). Tracked files nobody has edited are formatted
//!   too, and ride along. Each file follows the rustfmt settings nearest to
//!   it. A partial commit formats only its own files.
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
//!   staged, unless git ignores the lock. It is resolved in a scratch
//!   export of the commit, so nobody's uncommitted dependency gets in, with
//!   its submodules and the repos its `../` paths reach — a repo checked out
//!   inside an umbrella workspace would otherwise resolve the umbrella's
//!   lock instead of its own (the one its standalone CI uses).
//! - A repo with a Biome config at its root gets each staged file in a
//!   language Biome formats formatted with that config. The staged bytes
//!   are Biome's formatting of the file's indexed blob, and the working copy
//!   follows only while it still equals that blob. The `biome` on PATH must
//!   be the version the config's `$schema` names, or the pass is skipped
//!   with a warning.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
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
fn stage_bytes(path: &str, from: Option<&[u8]>, bytes: &[u8]) -> bool {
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
        let staged = index_blob(path);
        if staged.as_deref() != from && staged.as_deref() != Some(bytes) {
            warn(&format!(
                "fix for {path} skipped: it was staged again during this commit"
            ));
            return false;
        }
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

fn manifest_edition(folder: &Path) -> Option<String> {
    std::fs::read_to_string(folder.join("Cargo.toml"))
        .ok()?
        .lines()
        .find_map(|line| {
            let stated = line
                .split('#')
                .next()?
                .trim()
                .strip_prefix("edition")?
                .trim_start()
                .strip_prefix('=')?
                .trim()
                .trim_matches('"');
            (!stated.is_empty() && stated.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| stated.to_string())
        })
}

#[derive(Default)]
struct Editions(HashMap<PathBuf, Option<String>>);

impl Editions {
    fn of(&mut self, path: &str) -> String {
        Path::new(path)
            .ancestors()
            .skip(1)
            .find_map(|folder| {
                self.0
                    .entry(folder.to_path_buf())
                    .or_insert_with(|| manifest_edition(folder))
                    .clone()
            })
            .unwrap_or_else(|| "2024".to_string())
    }
}

/// rustfmt applied to bytes; None if rustfmt failed (e.g. edition mismatch).
fn rustfmt(path: &str, bytes: &[u8], edition: &str) -> Option<Vec<u8>> {
    let folder = Path::new(path)
        .ancestors()
        .skip(1)
        .find(|folder| folder.is_dir())
        .unwrap_or(Path::new("."));
    let mut child = Command::new("rustfmt")
        .args(["--edition", edition, "--emit", "stdout"])
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(bytes).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

fn replace_unless_edited(path: &str, known: &[u8], new: &[u8]) -> bool {
    std::fs::read(path).is_ok_and(|now| now == known) && std::fs::write(path, new).is_ok()
}

fn create(path: &str, new: &[u8]) -> bool {
    File::create_new(path).is_ok_and(|mut file| file.write_all(new).is_ok())
}

fn unformatted(files: &[String], edition: &str) -> HashSet<PathBuf> {
    Command::new("rustfmt")
        .args(["--edition", edition, "--check", "-l", "--"])
        .args(files)
        .stderr(Stdio::null())
        .output()
        .map_or_default(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(PathBuf::from)
                .collect()
        })
}

fn format_unedited(path: &str, edition: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let tree = std::fs::read(path).ok()?;
    let formatted = rustfmt(path, &tree, edition)?;
    (formatted != tree
        && index_blob(path)? == tree
        && replace_unless_edited(path, &tree, &formatted))
    .then_some((tree, formatted))
}

fn folders_outside(root: &Path, exported: &Path) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    let mut pending = vec![(root.to_path_buf(), exported.to_path_buf())];
    while let Some((real, copy)) = pending.pop() {
        for entry in std::fs::read_dir(&copy).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push((real.join(entry.file_name()), entry.path()));
            }
        }
        let manifest = std::fs::read_to_string(copy.join("Cargo.toml")).unwrap_or_default();
        folders.extend(
            manifest
                .lines()
                .filter_map(|line| line.split('#').next())
                .flat_map(|line| line.split('"').skip(1).step_by(2))
                .filter(|quoted| quoted.split('/').any(|part| part == ".."))
                .map(|relative| without_dots(&real.join(relative)))
                .filter(|folder| !folder.starts_with(root)),
        );
    }
    folders
}

fn without_dots(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                plain.pop();
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => plain.push(part),
        }
    }
    plain
}

fn git_in(repo: &Path) -> Command {
    let mut git = Command::new("git");
    git.arg("-C").arg(repo);
    for inherited in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        git.env_remove(inherited);
    }
    git
}

fn hook_git(repo: Option<&Path>) -> Command {
    repo.map_or_else(|| Command::new("git"), git_in)
}

fn cargo_reads(path: &str) -> bool {
    [
        "Cargo.toml",
        "Cargo.lock",
        ".cargo-checksum.json",
        "rust-toolchain",
        "rust-toolchain.toml",
    ]
    .iter()
    .any(|name| is_named(path, name))
        || is_cargo_setting(path)
}

fn is_cargo_setting(path: &str) -> bool {
    path.split('/').any(|folder| folder == ".cargo")
}

struct Entry {
    mode: String,
    id: String,
}

impl Entry {
    fn is_link(&self) -> bool {
        self.mode == "120000"
    }

    fn write(&self, blob: &[u8], file: &Path) -> std::io::Result<()> {
        if self.is_link() {
            return link(blob, file);
        }
        std::fs::write(file, blob)?;
        if self.mode == "100755" {
            make_executable(file)?;
        }
        Ok(())
    }

    fn names(&self, path: &str, setting: Option<&str>, blob: &[u8]) -> Vec<Wanted> {
        let text = String::from_utf8_lossy(blob);
        if self.is_link() {
            return vec![Wanted {
                path: beside(path, &text),
                setting: setting.map(str::to_string),
                linked: true,
            }];
        }
        let Some(setting) = setting else {
            return Vec::new();
        };
        let folder = beside(setting, "");
        text.lines()
            .flat_map(|line| line.split(['"', '\'']))
            .flat_map(|name| {
                [
                    Wanted {
                        path: beside(setting, name),
                        setting: Some(setting.to_string()),
                        linked: false,
                    },
                    Wanted {
                        path: beside(&folder, name),
                        setting: None,
                        linked: false,
                    },
                ]
            })
            .collect()
    }
}

struct Wanted {
    path: String,
    setting: Option<String>,
    linked: bool,
}

impl Wanted {
    fn settings_inside(&self, entries: &HashMap<String, Entry>) -> Vec<Self> {
        let Some(setting) = self.setting.as_deref().filter(|_| self.linked) else {
            return Vec::new();
        };
        entries
            .keys()
            .filter_map(|path| {
                let inside = path.strip_prefix(&self.path)?.strip_prefix('/')?;
                Some(Self {
                    path: path.clone(),
                    setting: Some(format!("{setting}/{inside}")),
                    linked: false,
                })
            })
            .collect()
    }
}

fn beside(path: &str, name: &str) -> String {
    let folder = Path::new(path).parent().unwrap_or(Path::new(""));
    without_dots(&folder.join(name))
        .to_string_lossy()
        .into_owned()
}

fn blobs(repo: Option<&Path>, ids: &[String]) -> Option<Vec<Vec<u8>>> {
    let mut git = hook_git(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut asked = git.stdin.take()?;
    let list = ids.join("\n") + "\n";
    let out = std::thread::scope(|scope| {
        scope.spawn(move || asked.write_all(list.as_bytes()));
        git.wait_with_output()
    })
    .ok()?;
    let mut rest = out.stdout.as_slice();
    ids.iter()
        .map(|_| {
            let start = rest.iter().position(|byte| *byte == b'\n')? + 1;
            let header = std::str::from_utf8(&rest[..start]).ok()?;
            let size: usize = header.trim_end().rsplit_once(" blob ")?.1.parse().ok()?;
            let blob = rest.get(start..start + size)?.to_vec();
            rest = rest.get(start + size + 1..)?;
            Some(blob)
        })
        .collect()
}

#[cfg(unix)]
fn link(target: &[u8], at: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), at)
}

#[cfg(unix)]
fn make_executable(file: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_file: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn link(target: &[u8], at: &Path) -> std::io::Result<()> {
    std::fs::write(at, target)
}

const RUNNING: &str = ".running";

fn remove_abandoned_scratch(temp: &Path) {
    for entry in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let folder = entry.path();
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("commit-fix-")
            && File::open(folder.join(RUNNING)).is_ok_and(|running| running.try_lock().is_ok())
        {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

struct Scratch {
    root: PathBuf,
    repo_root: PathBuf,
    _running: File,
}

impl Scratch {
    fn build(repo_root: &Path, lock: Option<&[u8]>) -> Option<Scratch> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .subsec_nanos();
        let temp = std::env::temp_dir();
        remove_abandoned_scratch(&temp);
        let root = temp.join(format!("commit-fix-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).ok()?;
        let starting = root.join(".starting");
        let running = File::create(&starting).ok()?;
        if running.lock().is_ok() {
            std::fs::rename(starting, root.join(RUNNING)).ok()?;
        }
        let scratch = Scratch {
            root,
            repo_root: repo_root.to_path_buf(),
            _running: running,
        };

        let tree = String::from_utf8_lossy(&output("git", &["write-tree"])?)
            .trim()
            .to_string();
        let exported = scratch.export(None, repo_root, &tree).is_some()
            && lock.is_none_or(|lock| {
                std::fs::write(scratch.self_dir().join("Cargo.lock"), lock).is_ok()
            });
        if !exported {
            warn("could not export the pending commit");
            return None;
        }
        let mut queue = folders_outside(repo_root, &scratch.self_dir());
        let mut seen = HashSet::new();
        while let Some(folder) = queue.pop() {
            if folder
                .canonicalize()
                .is_ok_and(|real| real.starts_with(repo_root))
            {
                continue;
            }
            let Some(inside) = git_in(&folder)
                .args(["rev-parse", "--show-prefix"])
                .output()
                .ok()
                .filter(|out| out.status.success())
            else {
                continue;
            };
            let inside = String::from_utf8_lossy(&inside.stdout).into_owned();
            let depth = Path::new(inside.trim()).components().count();
            let repo = folder
                .ancestors()
                .nth(depth)
                .filter(|repo| !repo_root.starts_with(repo))
                .unwrap_or(&folder)
                .to_path_buf();
            if seen.insert(repo.clone()) {
                scratch.export(Some(&repo), &repo, "HEAD");
                queue.extend(folders_outside(&repo, &scratch.copy_of(&repo)));
            }
        }
        Some(scratch)
    }

    fn export(&self, repo: Option<&Path>, at: &Path, treeish: &str) -> Option<()> {
        let real = at.canonicalize().ok()?;
        let from_elsewhere = !real.starts_with(&self.repo_root);
        let copy = self.copy_of(at);
        std::fs::create_dir_all(&copy).ok()?;
        let listed = hook_git(repo)
            .args(["ls-tree", "-r", "-z", treeish])
            .output()
            .ok()
            .filter(|out| out.status.success())?;
        let mut entries = HashMap::new();
        let mut wanted = Vec::new();
        for entry in String::from_utf8_lossy(&listed.stdout).split('\0') {
            let Some((described, path)) = entry.split_once('\t') else {
                continue;
            };
            if from_elsewhere && real.join(path).starts_with(&self.repo_root) {
                continue;
            }
            let entry = Entry {
                mode: described.split(' ').next()?.to_string(),
                id: described.rsplit(' ').next()?.to_string(),
            };
            let file = copy.join(path);
            if entry.mode == "160000" {
                std::fs::create_dir_all(&file).ok()?;
                let module = at.join(path);
                if module.join(".git").exists() {
                    self.export(Some(&module), &module, &entry.id);
                }
                continue;
            }
            if entry.is_link() || cargo_reads(path) {
                wanted.push(Wanted {
                    path: path.to_string(),
                    setting: is_cargo_setting(path).then(|| path.to_string()),
                    linked: false,
                });
            } else if is_rust_source(path) {
                std::fs::create_dir_all(file.parent()?).ok()?;
                File::create(file).ok()?;
            }
            entries.insert(path.to_string(), entry);
        }
        while !wanted.is_empty() {
            let inside: Vec<Wanted> = wanted
                .iter()
                .flat_map(|want| want.settings_inside(&entries))
                .collect();
            wanted.extend(inside);
            let found: Vec<(Wanted, Entry)> = wanted
                .drain(..)
                .filter_map(|want| entries.remove(&want.path).map(|entry| (want, entry)))
                .collect();
            let ids: Vec<String> = found.iter().map(|(_, entry)| entry.id.clone()).collect();
            for ((want, entry), blob) in found.iter().zip(blobs(repo, &ids)?) {
                let file = copy.join(&want.path);
                std::fs::create_dir_all(file.parent()?).ok()?;
                entry.write(&blob, &file).ok()?;
                wanted.extend(entry.names(&want.path, want.setting.as_deref(), &blob));
            }
        }
        Some(())
    }

    fn copy_of(&self, folder: &Path) -> PathBuf {
        self.root.join(folder.strip_prefix("/").unwrap_or(folder))
    }

    fn self_dir(&self) -> PathBuf {
        self.copy_of(&self.repo_root)
    }

    fn resolve(&self) -> Result<(), String> {
        let out = Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--color", "never"])
            .current_dir(self.self_dir())
            .output()
            .map_err(|error| error.to_string())?;
        if out.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&out.stderr)
            .replace(
                &*self
                    .root
                    .canonicalize()
                    .unwrap_or_default()
                    .to_string_lossy(),
                "",
            )
            .replace(&*self.root.to_string_lossy(), "");
        Err(said
            .find("error: ")
            .map_or("cargo metadata failed", |start| &said[start + 7..])
            .split("Caused by:")
            .filter_map(|cause| cause.trim().lines().next())
            .collect::<Vec<_>>()
            .join(": "))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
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
    editions: &mut Editions,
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
        let fixed = rustfmt(&file, fixed.as_bytes(), &editions.of(&file))
            .unwrap_or_else(|| fixed.into_bytes());
        if fixed == code.as_bytes() {
            continue;
        }
        if replace_unless_edited(&file, code.as_bytes(), &fixed) {
            applied.push(AppliedFix {
                file,
                original: code.into_bytes(),
                fixed,
            });
        }
    }
    let staged: Vec<String> = keep_fixes_that_compile(&args, repo_root, &ws_root, applied)
        .into_iter()
        .filter(|fix| stage_bytes(&fix.file, Some(&fix.original), &fix.fixed))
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
    replace_unless_edited(&fix.file, &fix.fixed, &fix.original);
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
    if status_ok("git", &["check-ignore", "-q", "Cargo.lock"], None) {
        return;
    }
    if index_mode("Cargo.lock") == "120000" {
        warn("Cargo.lock left as it was: it is a symlink");
        return;
    }
    let staged_lock = index_blob("Cargo.lock");
    if staged_lock.is_none() && lock_at_start.is_some() {
        warn("Cargo.lock isn't staged, so this commit goes without it");
        return;
    }
    let Some(scratch) = Scratch::build(repo_root, staged_lock.as_deref()) else {
        return;
    };
    let selfd = scratch.self_dir();
    if let Err(reason) = scratch.resolve() {
        warn(&format!(
            "Cargo.lock left as it was: cargo could not resolve this commit on its own ({reason})"
        ));
        return;
    }
    let Ok(new_bytes) = std::fs::read(selfd.join("Cargo.lock")) else {
        return;
    };
    if lock_at_start == staged_lock.as_deref() {
        match lock_at_start {
            Some(known) => replace_unless_edited("Cargo.lock", known, &new_bytes),
            None => create("Cargo.lock", &new_bytes),
        };
    }

    if staged_lock.as_deref() != Some(new_bytes.as_slice())
        && stage_bytes("Cargo.lock", staged_lock.as_deref(), &new_bytes)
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
        if formatted == fix.blob || !stage_bytes(&fix.file, Some(&fix.blob), &formatted) {
            continue;
        }
        replace_unless_edited(&fix.file, &fix.blob, &formatted);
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

fn format_all_unedited(
    repo_root: &Path,
    files: &[String],
    edition: &str,
) -> Vec<(String, Vec<u8>, Vec<u8>)> {
    std::thread::scope(|scope| {
        let workers: Vec<_> = files
            .chunks(files.len().div_ceil(8).max(1))
            .map(|chunk| {
                scope.spawn(move || {
                    let unformatted = unformatted(chunk, edition);
                    chunk
                        .iter()
                        .filter(|file| unformatted.contains(&repo_root.join(file)))
                        .filter_map(|file| {
                            let (tree, want) = format_unedited(file, edition)?;
                            Some((file.clone(), tree, want))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap_or_default())
            .collect()
    })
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

    let mut editions = Editions::default();

    let staged_set: HashSet<&str> = staged_names.iter().map(String::as_str).collect();

    let mut staged = Vec::new();
    for f in staged_names.iter().filter(|p| is_rust_source(p)) {
        let Some(blob) = index_blob(f) else {
            continue; // e.g. staged deletion
        };
        let Some(want) = rustfmt(f, &blob, &editions.of(f)) else {
            warn(&format!("could not format staged {f} (CI will fail)"));
            continue;
        };
        if want != blob && stage_bytes(f, Some(&blob), &want) {
            replace_unless_edited(f, &blob, &want);
            staged.push(f.clone());
        }
    }

    if !pathspec_mode {
        let mut bystanders: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for file in git_paths(&["ls-files", "-z", "--", "*.rs"]).unwrap_or_default() {
            if !staged_set.contains(file.as_str()) && !pre_wip.contains(&file) {
                bystanders.entry(editions.of(&file)).or_default().push(file);
            }
        }
        for (edition, files) in &bystanders {
            for (file, tree, want) in format_all_unedited(repo_root, files, edition) {
                if stage_bytes(&file, Some(&tree), &want) {
                    staged.push(file);
                }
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
        clippy_fix(
            repo_root,
            &staged_set,
            &pre_wip,
            &mut editions,
            pathspec_mode,
        );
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
