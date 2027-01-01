//! Scenario tests: each builds a throwaway git repo and runs the real binary
//! the way a pre-commit hook would, then inspects the index.

use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_commit-fix");
const UNFORMATTED: &str = "pub fn probe( x:i32 ) ->  i32 {   x+ 1 }\n";
const FORMATTED: &str = "pub fn probe(x: i32) -> i32 {\n    x + 1\n}\n";
// What the full pipeline produces: fmt plus clippy's must_use_candidate fix.
const FIXED: &str = "#[must_use]\npub fn probe(x: i32) -> i32 {\n    x + 1\n}\n";

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

fn sh(dir: &Path, cmd: &str, args: &[&str]) -> std::process::Output {
    let out = command(cmd)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("{cmd} {args:?}: {e}"));
    assert!(
        out.status.success(),
        "{cmd} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&sh(dir, "git", args).stdout).into_owned()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// Fresh empty git repo; returns its path.
fn init_repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cfx-test-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    start_git(&dir);
    dir
}

fn start_git(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    sh(dir, "git", &["init", "-q"]);
    for (k, v) in [
        ("user.email", "t@t"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
    ] {
        sh(dir, "git", &["config", k, v]);
    }
}

fn commit_all(dir: &Path) {
    sh(dir, "git", &["add", "-A"]);
    sh(dir, "git", &["commit", "-qm", "all"]);
}

/// Fresh package repo with one committed lib.rs; returns its path.
fn make_repo(name: &str) -> PathBuf {
    let dir = init_repo(name);
    write(
        &dir,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lints.clippy]\npedantic = {{ level = \"warn\", priority = -1 }}\n"
        ),
    );
    write(&dir, "src/lib.rs", "pub fn base() {}\n");
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "init"]);
    dir
}

/// Runs the hook and returns what it printed to stderr.
fn run_hook(dir: &Path, envs: &[(&str, &str)]) -> String {
    let mut c = command(BIN);
    c.current_dir(dir)
        .env("CARGO_TERM_COLOR", "always")
        .env_remove("GIT_INDEX_FILE");
    for (k, v) in envs {
        c.env(k, v);
    }
    let out = c.output().unwrap();
    assert!(out.status.success(), "hook must always exit 0");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn staged_blob(dir: &Path, rel: &str) -> String {
    git(dir, &["show", &format!(":{rel}")])
}

#[test]
fn stages_pure_fmt_fix() {
    let dir = make_repo("fmtfix");
    write(&dir, "src/lib.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    run_hook(&dir, &[]);
    assert_eq!(staged_blob(&dir, "src/lib.rs"), FIXED);
}

#[test]
fn never_stages_preexisting_wip() {
    let dir = make_repo("wip");
    write(&dir, "src/other.rs", "pub fn committed() {}\n");
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add other"]);
    // Staged work in lib.rs; unstaged WIP in other.rs.
    write(&dir, "src/lib.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    write(&dir, "src/other.rs", "pub fn committed( ) {}\n");
    run_hook(&dir, &[]);
    let staged = git(&dir, &["diff", "--cached", "--name-only"]);
    assert!(staged.contains("src/lib.rs"));
    assert!(
        !staged.contains("src/other.rs"),
        "WIP file must stay unstaged"
    );
    assert_eq!(staged_blob(&dir, "src/other.rs"), "pub fn committed() {}\n");
}

#[test]
fn unfinished_edits_stay_as_they_were_typed() {
    let dir = make_repo("typed");
    write(&dir, "src/lib.rs", "mod other;\n");
    write(&dir, "src/other.rs", "pub fn committed() {}\n");
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add other"]);
    let staged = format!("mod other;\n{UNFORMATTED}");
    write(&dir, "src/lib.rs", &staged);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    let wip_on_staged = format!("{staged}pub fn half( ) {{}}\n");
    let wip = "pub fn committed( ) {}\n";
    write(&dir, "src/lib.rs", &wip_on_staged);
    write(&dir, "src/other.rs", wip);
    run_hook(&dir, &[]);
    assert_eq!(read(&dir, "src/lib.rs"), wip_on_staged);
    assert_eq!(read(&dir, "src/other.rs"), wip);
}

fn path_that_first_runs(dir: &Path, program: &str, script: &str) -> String {
    let find = ["-c", &format!("command -v {program}")];
    let real = String::from_utf8(sh(dir, "sh", &find).stdout).unwrap();
    let bin = dir.join(".git/first");
    std::fs::create_dir_all(&bin).unwrap();
    let wrapper = bin.join(program);
    let body = format!("#!/bin/sh\n{script}\nexec '{}' \"$@\"\n", real.trim());
    std::fs::write(&wrapper, body).unwrap();
    sh(dir, "chmod", &["+x", wrapper.to_str().unwrap()]);
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

#[test]
fn each_file_is_formatted_by_the_settings_nearest_to_it() {
    let dir = make_repo("nested");
    let wide = "pub fn wide() -> Vec<&'static str> {\n    vec![\"one hundred and fifty\", \"columns are allowed\", \"in this folder\", \"but not in the others\"]\n}\n";
    write(&dir, "src/wide/rustfmt.toml", "max_width = 150\n");
    write(&dir, "src/wide/committed.rs", wide);
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add wide"]);
    write(&dir, "src/wide/staged.rs", wide);
    write(&dir, "src/narrow.rs", wide);
    sh(&dir, "git", &["add", "-A"]);
    run_hook(&dir, &[]);
    assert_eq!(staged_blob(&dir, "src/wide/committed.rs"), wide);
    assert_eq!(staged_blob(&dir, "src/wide/staged.rs"), wide);
    assert_ne!(staged_blob(&dir, "src/narrow.rs"), wide);
}

fn make_workspace(name: &str) -> PathBuf {
    let dir = init_repo(name);
    write(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"3\"\n",
    );
    for member in ["a", "b", "c"] {
        write(
            &dir,
            &format!("{member}/Cargo.toml"),
            &member_manifest(member, ""),
        );
        write(&dir, &format!("{member}/src/lib.rs"), "");
    }
    sh(&dir, "cargo", &["metadata", "--format-version", "1"]);
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "init"]);
    dir
}

fn member_manifest(name: &str, dependencies: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{dependencies}"
    )
}

#[test]
fn the_lock_holds_only_what_the_commit_depends_on() {
    let dir = make_workspace("lockown");
    let on_c = "c = { path = \"../c\" }\n";
    write(&dir, "a/Cargo.toml", &member_manifest("a", on_c));
    sh(&dir, "git", &["add", "a/Cargo.toml"]);
    write(&dir, "b/Cargo.toml", &member_manifest("b", on_c));
    run_hook(&dir, &[]);
    let lock = staged_blob(&dir, "Cargo.lock");
    let depends = |name: &str| {
        lock.split("[[package]]")
            .find(|package| package.contains(&format!("name = \"{name}\"")))
            .unwrap()
            .contains("dependencies")
    };
    assert!(depends("a"), "{lock}");
    assert!(!depends("b"), "{lock}");
}

#[test]
fn a_lock_changed_while_cargo_runs_is_kept() {
    let dir = make_workspace("lockrace");
    write(
        &dir,
        "a/Cargo.toml",
        &member_manifest("a", "c = { path = \"../c\" }\n"),
    );
    sh(&dir, "git", &["add", "a/Cargo.toml"]);
    let save = format!(
        "case $1 in metadata) echo '# saved' >> '{}/Cargo.lock';; esac",
        dir.display()
    );
    run_hook(
        &dir,
        &[("PATH", &path_that_first_runs(&dir, "cargo", &save))],
    );
    let tree = read(&dir, "Cargo.lock");
    assert!(tree.contains("# saved"), "{tree}");
    let staged = staged_blob(&dir, "Cargo.lock");
    assert!(!staged.contains("# saved"), "{staged}");
    assert!(git(&dir, &["diff", "--cached", "--name-only"]).contains("Cargo.lock"));
}

#[test]
fn an_ignored_lock_stays_out_of_the_commit() {
    let dir = make_repo("ignoredlock");
    write(&dir, ".gitignore", "Cargo.lock\ntarget\n");
    write(&dir, "Cargo.toml", &member_manifest("ignoredlock", ""));
    sh(&dir, "git", &["add", ".gitignore", "Cargo.toml"]);
    run_hook(&dir, &[]);
    assert_eq!(git(&dir, &["ls-files", "Cargo.lock"]), "");
}

#[test]
fn an_unstaged_lock_stays_out_of_the_commit() {
    let dir = make_repo("unstagedlock");
    write(&dir, "Cargo.lock", "version = 4\n");
    write(&dir, "Cargo.toml", &member_manifest("unstagedlock", ""));
    sh(&dir, "git", &["add", "Cargo.toml"]);
    let said = run_hook(&dir, &[]);
    assert!(said.contains("Cargo.lock isn't staged"), "{said}");
    assert_eq!(git(&dir, &["ls-files", "Cargo.lock"]), "");
}

#[test]
fn a_lock_cargo_cannot_work_out_is_left_with_the_reason() {
    let dir = make_workspace("lockreason");
    let before = staged_blob(&dir, "Cargo.lock");
    let missing = "gone = { path = \"../../nowhere-at-all\" }\n";
    write(&dir, "a/Cargo.toml", &member_manifest("a", missing));
    sh(&dir, "git", &["add", "a/Cargo.toml"]);
    let said = run_hook(&dir, &[]);
    assert!(said.contains("Cargo.lock left as it was"), "{said}");
    assert!(said.contains("gone"), "{said}");
    assert!(!said.contains("commit-fix-"), "{said}");
    assert_eq!(staged_blob(&dir, "Cargo.lock"), before);
}

#[test]
fn a_member_can_depend_on_a_crate_inside_another_workspace() {
    let dir = make_workspace("lockreach");
    let other = dir.with_extension("other");
    start_git(&other);
    write(
        &other,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\n[workspace.package]\nversion = \"0.3.0\"\n",
    );
    write(
        &other,
        "crates/far/Cargo.toml",
        "[package]\nname = \"far\"\nversion.workspace = true\nedition = \"2024\"\n",
    );
    write(&other, "crates/far/src/lib.rs", "");
    commit_all(&other);
    let unfinished = read(&other, "Cargo.toml").replace("0.3.0", "0.4.0");
    write(&other, "Cargo.toml", &unfinished);
    let name = other.file_name().unwrap().to_str().unwrap();
    let far = format!("far = {{ path = \"../../{name}/crates/far\" }}\n");
    write(&dir, "a/Cargo.toml", &member_manifest("a", &far));
    sh(&dir, "git", &["add", "a/Cargo.toml"]);
    let said = run_hook(&dir, &[]);
    let lock = staged_blob(&dir, "Cargo.lock");
    assert!(
        lock.contains("name = \"far\"\nversion = \"0.3.0\""),
        "{said}{lock}"
    );
}

#[test]
fn a_dependency_in_a_submodule_reaches_the_lock() {
    let dir = make_workspace("lockmodule");
    let library = make_repo("moduledep");
    let from = library.to_str().unwrap();
    let allow = "protocol.file.allow=always";
    sh(
        &dir,
        "git",
        &["-c", allow, "submodule", "add", "-q", from, "dep"],
    );
    commit_all(&dir);
    let newer = read(&dir, "dep/Cargo.toml").replace("0.1.0", "0.2.0");
    write(&dir, "dep/Cargo.toml", &newer);
    for (key, value) in [("user.email", "t@t"), ("user.name", "t")] {
        sh(&dir.join("dep"), "git", &["config", key, value]);
    }
    commit_all(&dir.join("dep"));
    let on_dep = "moduledep = { path = \"../dep\" }\n";
    write(&dir, "a/Cargo.toml", &member_manifest("a", on_dep));
    let root = read(&dir, "Cargo.toml") + "exclude = [\"dep\"]\n";
    write(&dir, "Cargo.toml", &root);
    sh(&dir, "git", &["add", "Cargo.toml", "a/Cargo.toml"]);
    let said = run_hook(&dir, &[]);
    let lock = staged_blob(&dir, "Cargo.lock");
    assert!(
        lock.contains("name = \"moduledep\"\nversion = \"0.1.0\""),
        "{said}{lock}"
    );
}

#[test]
fn a_sibling_that_depends_back_on_this_repo_does_not_undo_the_commit() {
    let dir = make_workspace("lockback");
    let sibling = dir.with_extension("sibling");
    let this = dir.file_name().unwrap().to_str().unwrap();
    let back =
        format!("a = {{ path = \"../../{this}/a\" }}\nb = {{ path = \"../../{this}/b\" }}\n");
    start_git(&sibling);
    write(
        &sibling,
        "Cargo.toml",
        "[workspace]\nmembers = [\"lib\", \"tool\"]\n",
    );
    write(&sibling, "lib/Cargo.toml", &member_manifest("library", ""));
    write(&sibling, "lib/src/lib.rs", "");
    write(&sibling, "tool/Cargo.toml", &member_manifest("tool", &back));
    write(&sibling, "tool/src/lib.rs", "");
    commit_all(&sibling);
    let name = sibling.file_name().unwrap().to_str().unwrap();
    let needs = format!("library = {{ path = \"../../{name}/lib\" }}\n");
    write(&dir, "a/Cargo.toml", &member_manifest("a", &needs));
    sh(&dir, "cargo", &["metadata", "--format-version", "1"]);
    let correct = read(&dir, "Cargo.lock");
    sh(&dir, "git", &["add", "Cargo.lock", "a/Cargo.toml"]);
    let said = run_hook(&dir, &[]);
    assert!(correct.contains("name = \"library\""), "{correct}");
    assert_eq!(staged_blob(&dir, "Cargo.lock"), correct, "{said}");
    assert_eq!(read(&dir, "Cargo.lock"), correct, "{said}");
}

#[test]
fn a_member_left_out_of_archives_stays_in_the_lock() {
    let dir = make_workspace("lockignore");
    write(&dir, "Cargo.toml", "[workspace]\nmembers = [\"[abc]\"]\n");
    write(&dir, ".gitattributes", "b export-ignore\n");
    let on_c = "c = { path = \"../c\" }\n";
    write(&dir, "a/Cargo.toml", &member_manifest("a", on_c));
    sh(&dir, "git", &["add", "-A"]);
    let said = run_hook(&dir, &[]);
    let lock = staged_blob(&dir, "Cargo.lock");
    assert!(lock.contains("name = \"b\""), "{said}{lock}");
    assert!(lock.contains("dependencies = [\n \"c\""), "{said}{lock}");
}

#[cfg(unix)]
#[test]
fn cargo_settings_kept_elsewhere_in_the_repo_shape_the_lock() {
    settings_through_a_link("locksettings", "../ci/cargo.toml", ".cargo/config.toml");
}

#[cfg(unix)]
#[test]
fn a_linked_folder_of_cargo_settings_shapes_the_lock() {
    settings_through_a_link("lockfolder", "ci", ".cargo");
}

#[cfg(unix)]
fn settings_through_a_link(name: &str, target: &str, link: &str) {
    let dir = make_workspace(name);
    let settings = "build.rustc-wrapper = \"./tools/wrap.sh\"\n[patch.crates-io]\ntiny-patched = { path = \"tiny\" }\n";
    write(&dir, "ci/cargo.toml", settings);
    write(&dir, "ci/config.toml", settings);
    write(&dir, "tools/wrap.sh", "#!/bin/sh\nexec \"$@\"\n");
    sh(&dir, "chmod", &["+x", "tools/wrap.sh"]);
    let link = dir.join(link);
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(target, link).unwrap();
    write(
        &dir,
        "tiny/Cargo.toml",
        &member_manifest("tiny-patched", ""),
    );
    write(&dir, "tiny/src/lib.rs", "");
    let root = read(&dir, "Cargo.toml") + "exclude = [\"tiny\"]\n";
    write(&dir, "Cargo.toml", &root);
    let on_tiny = "tiny-patched = \"0.1\"\n";
    write(&dir, "a/Cargo.toml", &member_manifest("a", on_tiny));
    sh(&dir, "git", &["add", "-A"]);
    let said = run_hook(&dir, &[]);
    let lock = staged_blob(&dir, "Cargo.lock");
    assert!(lock.contains("name = \"tiny-patched\""), "{said}{lock}");
}

#[cfg(unix)]
#[test]
fn a_lock_that_is_a_symlink_keeps_what_it_points_to() {
    let dir = make_workspace("locklink");
    let real = dir.with_extension("lock");
    std::fs::rename(dir.join("Cargo.lock"), &real).unwrap();
    let before = std::fs::read(&real).unwrap();
    std::os::unix::fs::symlink(&real, dir.join("Cargo.lock")).unwrap();
    commit_all(&dir);
    write(&dir, "notes/Cargo.toml", &member_manifest("notes", ""));
    write(&dir, "notes/src/lib.rs", "");
    let root = read(&dir, "Cargo.toml") + "exclude = [\"notes\"]\n";
    write(&dir, "Cargo.toml", &root);
    sh(&dir, "git", &["add", "-A"]);
    let said = run_hook(&dir, &[]);
    assert!(said.contains("it is a symlink"), "{said}");
    assert_eq!(std::fs::read(&real).unwrap(), before);
}

#[test]
fn a_file_filter_does_not_run_for_the_lock() {
    let dir = make_workspace("lockfilter");
    write(&dir, "art.bin", "art");
    commit_all(&dir);
    let ran = dir.join(".git/filter-ran");
    let smudge = format!("touch '{}'; false", ran.display());
    for (key, value) in [
        ("filter.art.smudge", smudge.as_str()),
        ("filter.art.clean", "cat"),
        ("filter.art.required", "true"),
    ] {
        sh(&dir, "git", &["config", key, value]);
    }
    write(&dir, ".gitattributes", "*.bin filter=art\n");
    let on_c = "c = { path = \"../c\" }\n";
    write(&dir, "a/Cargo.toml", &member_manifest("a", on_c));
    sh(&dir, "git", &["add", ".gitattributes", "a/Cargo.toml"]);
    let said = run_hook(&dir, &[]);
    let lock = staged_blob(&dir, "Cargo.lock");
    assert!(lock.contains("dependencies = [\n \"c\""), "{said}{lock}");
    assert!(!ran.exists());
}

#[test]
fn a_scratch_folder_is_removed_once_its_run_is_gone() {
    let dir = make_workspace("lockscratch");
    let temp = dir.join(".git/temp");
    let left = temp.join("commit-fix-1-1");
    let in_use = temp.join("commit-fix-2-2");
    for folder in [&left, &in_use] {
        write(folder, ".running", "");
    }
    let running = std::fs::File::open(in_use.join(".running")).unwrap();
    running.lock().unwrap();
    let on_c = "c = { path = \"../c\" }\n";
    write(&dir, "a/Cargo.toml", &member_manifest("a", on_c));
    sh(&dir, "git", &["add", "a/Cargo.toml"]);
    run_hook(&dir, &[("TMPDIR", temp.to_str().unwrap())]);
    assert!(!left.exists());
    assert!(in_use.exists());
    assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 1);
}

#[test]
fn a_file_staged_again_while_rustfmt_runs_keeps_what_was_staged() {
    let dir = make_repo("restaged");
    write(&dir, "src/lib.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    let newer = "pub fn newer() {}\n";
    write(&dir, "newer.txt", newer);
    let restage = format!(
        "cd '{}' && cp newer.txt src/lib.rs && git add src/lib.rs",
        dir.display()
    );
    let script = format!("({restage})");
    let path = path_that_first_runs(&dir, "rustfmt", &script);
    let said = run_hook(&dir, &[("PATH", &path)]);
    assert_eq!(staged_blob(&dir, "src/lib.rs"), newer, "{said}");
    assert!(said.contains("staged again"), "{said}");
}

#[test]
fn each_member_is_formatted_in_its_own_edition() {
    let dir = init_repo("editions");
    write(&dir, "rustfmt.toml", "");
    write(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"old\", \"new\"]\nresolver = \"3\"\n",
    );
    let by_2021 = "mod m {\n    pub fn a10() {}\n    pub fn a9() {}\n}\npub use m::{a10, a9};\n";
    let by_2024 = by_2021.replace("{a10, a9}", "{a9, a10}");
    let manifest = member_manifest("old", "").replace("2024", "2021");
    write(&dir, "old/Cargo.toml", &manifest);
    write(&dir, "new/Cargo.toml", &member_manifest("new", ""));
    write(&dir, "old/src/lib.rs", "mod rides;\n");
    write(&dir, "old/src/rides.rs", by_2021);
    write(&dir, "new/src/lib.rs", "");
    commit_all(&dir);
    write(&dir, "old/src/lib.rs", by_2021);
    write(&dir, "new/src/lib.rs", by_2021);
    sh(&dir, "git", &["add", "-A"]);
    run_hook(&dir, &[]);
    assert_eq!(staged_blob(&dir, "old/src/lib.rs"), by_2021);
    assert_eq!(staged_blob(&dir, "old/src/rides.rs"), by_2021);
    assert_eq!(staged_blob(&dir, "new/src/lib.rs"), by_2024);
}

#[test]
fn a_vendored_dependency_reaches_the_lock() {
    let dir = make_repo("lockvendor");
    write(
        &dir,
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"vendor\"\n",
    );
    write(&dir, "vendor/tiny/Cargo.toml", &member_manifest("tiny", ""));
    write(&dir, "vendor/tiny/src/lib.rs", "");
    let checksum = format!("{{\"files\":{{}},\"package\":\"{}\"}}", "0".repeat(64));
    write(&dir, "vendor/tiny/.cargo-checksum.json", &checksum);
    commit_all(&dir);
    let manifest = member_manifest("lockvendor", "tiny = \"0.1\"\n");
    write(&dir, "Cargo.toml", &manifest);
    sh(&dir, "git", &["add", "Cargo.toml"]);
    let said = run_hook(&dir, &[]);
    assert!(staged_blob(&dir, "Cargo.lock").contains("tiny"), "{said}");
}

#[test]
fn an_edit_saved_while_rustfmt_runs_is_kept() {
    let dir = make_repo("midrun");
    write(&dir, "src/other.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add other"]);
    write(&dir, "src/lib.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    let save = format!(
        "for f in lib other; do echo '// saved' >> '{}'/src/$f.rs; done",
        dir.display()
    );
    run_hook(
        &dir,
        &[("PATH", &path_that_first_runs(&dir, "rustfmt", &save))],
    );
    for file in ["src/lib.rs", "src/other.rs"] {
        let tree = read(&dir, file);
        assert!(
            tree.starts_with(&format!("{UNFORMATTED}// saved\n")),
            "{file}: {tree}"
        );
    }
    assert_eq!(staged_blob(&dir, "src/lib.rs"), FORMATTED);
    assert_eq!(staged_blob(&dir, "src/other.rs"), UNFORMATTED);
}

#[test]
fn an_unedited_file_is_formatted_into_a_whole_commit_only() {
    let dir = make_repo("rides");
    std::fs::copy(BIN, dir.join(".git/hooks/pre-commit")).unwrap();
    write(&dir, "notes.txt", "one\n");
    write(&dir, "src/other.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add other", "--no-verify"]);
    write(&dir, "notes.txt", "two\n");
    sh(&dir, "git", &["commit", "-qm", "partial", "notes.txt"]);
    assert_eq!(read(&dir, "src/other.rs"), UNFORMATTED);
    write(&dir, "notes.txt", "three\n");
    sh(&dir, "git", &["add", "notes.txt"]);
    sh(&dir, "git", &["commit", "-qm", "whole"]);
    assert_eq!(git(&dir, &["show", "HEAD:src/other.rs"]), FORMATTED);
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
}

#[test]
fn pathspec_commit_gets_fixed() {
    // A real `git commit <path>` with the binary installed as the real
    // pre-commit hook, so git's temp-index reconciliation is exercised.
    let dir = make_repo("pathspec");
    std::fs::copy(BIN, dir.join(".git/hooks/pre-commit")).unwrap();
    write(&dir, "src/lib.rs", UNFORMATTED);
    sh(&dir, "git", &["commit", "-qm", "pathspec", "src/lib.rs"]);
    assert_eq!(
        git(&dir, &["show", "HEAD:src/lib.rs"]),
        FIXED,
        "pathspec commit must ship the fixes"
    );
    assert_eq!(
        git(&dir, &["status", "--porcelain", "--", "src/lib.rs"]),
        ""
    );
}

#[test]
fn contended_staged_file_still_gets_fixed() {
    // Another session's edits on top of the staged file must not block the
    // staged fix, and must never leak into it.
    let dir = make_repo("contended");
    write(&dir, "src/lib.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    write(
        &dir,
        "src/lib.rs",
        &format!("{UNFORMATTED}pub fn foreign_wip() {{}}\n"),
    );
    run_hook(&dir, &[]);
    let blob = staged_blob(&dir, "src/lib.rs");
    assert_eq!(
        blob, FORMATTED,
        "staged content must be fixed despite contention"
    );
    assert!(
        !blob.contains("foreign_wip"),
        "foreign bytes must never be staged"
    );
    let tree = std::fs::read_to_string(dir.join("src/lib.rs")).unwrap();
    assert!(
        tree.contains("foreign_wip"),
        "the WIP tree copy must survive"
    );
}

#[test]
fn regenerates_standalone_lock_with_sibling_dep() {
    let parent = make_repo("parent-scope"); // just to get a unique temp parent
    let parent = parent
        .parent()
        .unwrap()
        .join(format!("cfx-lockland-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&parent);
    std::fs::create_dir_all(&parent).unwrap();

    // Sibling dependency crate, its own git repo.
    let dep = parent.join("depcrate");
    std::fs::create_dir_all(&dep).unwrap();
    sh(&dep, "git", &["init", "-q"]);
    for (k, v) in [
        ("user.email", "t@t"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
    ] {
        sh(&dep, "git", &["config", k, v]);
    }
    write(
        &dep,
        "Cargo.toml",
        "[package]\nname = \"depcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&dep, "src/lib.rs", "pub fn dep() {}\n");
    sh(&dep, "git", &["add", "-A"]);
    sh(&dep, "git", &["commit", "-qm", "init"]);

    // Main crate: lock generated BEFORE the dep is added, then Cargo.toml
    // gains the path dep and is staged — the lock is now stale.
    let main = parent.join("maincrate");
    std::fs::create_dir_all(&main).unwrap();
    sh(&main, "git", &["init", "-q"]);
    for (k, v) in [
        ("user.email", "t@t"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
    ] {
        sh(&main, "git", &["config", k, v]);
    }
    write(
        &main,
        "Cargo.toml",
        "[package]\nname = \"maincrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
    );
    write(&main, "src/lib.rs", "pub fn m() {}\n");
    sh(&main, "cargo", &["metadata", "--format-version", "1"]);
    sh(&main, "git", &["add", "-A"]);
    sh(&main, "git", &["commit", "-qm", "init"]);
    write(
        &main,
        "Cargo.toml",
        "[package]\nname = \"maincrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndepcrate = { path = \"../depcrate\" }\n",
    );
    sh(&main, "git", &["add", "Cargo.toml"]);
    let git_dir = main.join(".git");
    run_hook(&main, &[("GIT_DIR", git_dir.to_str().unwrap())]);
    let staged = git(&main, &["diff", "--cached", "--name-only"]);
    assert!(
        staged.contains("Cargo.lock"),
        "lock must be staged: {staged}"
    );
    assert!(staged_blob(&main, "Cargo.lock").contains("depcrate"));
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn denied_clippy_fix_is_staged_when_safe() {
    let dir = make_repo("clippy");
    let lint = "#![deny(clippy::manual_contains)]\npub fn has(v: &[i32], x: i32) -> bool {\n    v.iter().any(|a| *a == x)\n}\n";
    write(&dir, "src/lib.rs", lint);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    run_hook(&dir, &[]);
    let blob = staged_blob(&dir, "src/lib.rs");
    assert!(
        blob.contains("v.contains(&x)"),
        "clippy fix not staged: {blob}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        blob
    );
}

#[test]
fn fixable_lint_in_clean_unstaged_file_rides_along() {
    let dir = make_repo("sweep");
    write(&dir, "src/lib.rs", "pub mod extra;\npub fn base() {}\n");
    write(&dir, "src/extra.rs", "pub fn gives() -> i32 {\n    5\n}\n");
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add extra"]);
    // Stage an unrelated change; extra.rs is committed, clean, and carries
    // a machine-fixable must_use_candidate.
    write(
        &dir,
        "src/lib.rs",
        "pub mod extra;\npub fn base() {}\npub fn more() {}\n",
    );
    sh(&dir, "git", &["add", "src/lib.rs"]);
    run_hook(&dir, &[]);
    assert!(
        staged_blob(&dir, "src/extra.rs").contains("#[must_use]"),
        "crate-wide fixable lint must ride along"
    );
}

#[test]
fn workspace_member_repo_gets_clippy_fixes() {
    // Mirrors the umbrella layout: the git repo is a MEMBER of an enclosing
    // cargo workspace, so clippy diagnostics carry workspace-root-relative
    // paths ("member/src/lib.rs"), not repo-relative ones. The hook must
    // normalize them or it silently fixes nothing (the bug this guards).
    let ws = std::env::temp_dir().join(format!(
        "cfx-ws-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"member\"]\n",
    )
    .unwrap();
    let dir = ws.join("member");
    std::fs::create_dir_all(&dir).unwrap();
    sh(&dir, "git", &["init", "-q"]);
    for (k, v) in [
        ("user.email", "t@t"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
    ] {
        sh(&dir, "git", &["config", k, v]);
    }
    write(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lints.clippy]\npedantic = { level = \"warn\", priority = -1 }\n",
    );
    write(&dir, "src/lib.rs", "pub fn gives() -> i32 {\n    5\n}\n");
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "init"]);
    // Stage a benign change so the hook runs its clippy pass.
    write(
        &dir,
        "src/lib.rs",
        "pub fn gives() -> i32 {\n    5\n}\npub fn more() {}\n",
    );
    sh(&dir, "git", &["add", "src/lib.rs"]);
    run_hook(&dir, &[]);
    assert!(
        staged_blob(&dir, "src/lib.rs").contains("#[must_use]"),
        "workspace-member diagnostics must be normalized and fixed"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn a_staged_member_outside_the_default_members_is_linted() {
    let dir = make_repo("defaultmembers");
    write(
        &dir,
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"front\", \"back\"]\ndefault-members = [\"front\"]\n",
    );
    for member in ["front", "back"] {
        write(
            &dir,
            &format!("{member}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{member}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lints.clippy]\npedantic = {{ level = \"warn\", priority = -1 }}\n"
            ),
        );
        write(&dir, &format!("{member}/src/lib.rs"), "pub fn base() {}\n");
    }
    std::fs::remove_file(dir.join("src/lib.rs")).unwrap();
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "workspace"]);
    write(
        &dir,
        "back/src/lib.rs",
        "#![warn(clippy::missing_panics_doc)]\npub fn head(v: &[i32]) -> i32 {\n    *v.first().unwrap()\n}\n",
    );
    sh(&dir, "git", &["add", "back/src/lib.rs"]);
    let out = command(BIN).current_dir(&dir).output().unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("missing_panics_doc at back/src/lib.rs"),
        "a staged package must be linted even when cargo's default skips it: {err}"
    );
}

#[test]
fn unfixable_clippy_warning_is_reported() {
    let dir = make_repo("lintreport");
    let code = "#![warn(clippy::missing_panics_doc)]\npub fn head(v: &[i32]) -> i32 {\n    *v.first().unwrap()\n}\n";
    write(&dir, "src/lib.rs", code);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    let out = command(BIN).current_dir(&dir).output().unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("missing_panics_doc"),
        "pedantic lint must appear in the report: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn broken_tree_skips_clippy_and_names_the_error() {
    let dir = make_repo("brokentree");
    write(&dir, "src/lib.rs", "pub mod part;\npub fn base() {}\n");
    write(&dir, "src/part.rs", "pub fn whole() {}\n");
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add module"]);
    // Stage an unformatted change; another session breaks part.rs unstaged.
    write(&dir, "src/lib.rs", &format!("pub mod part;\n{UNFORMATTED}"));
    sh(&dir, "git", &["add", "src/lib.rs"]);
    write(&dir, "src/part.rs", "pub fn half(");
    let out = command(BIN).current_dir(&dir).output().unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("clippy skipped") && err.contains("src/part.rs:1"),
        "an unchecked commit must say so and name what broke: {err}"
    );
    // The staged fmt fix still applies.
    assert!(staged_blob(&dir, "src/lib.rs").contains("pub fn probe(x: i32) -> i32 {"));
}

#[test]
fn a_fix_that_does_not_compile_is_backed_out() {
    let dir = make_repo("unbuildable");
    // clippy::assert_is_empty rewrites this assert with the type path
    // `menus::Keybindings`, which menus.rs itself cannot resolve.
    let menus = "#[derive(Debug, PartialEq)]\npub struct Keybindings {\n    pub up: char,\n}\n\npub struct Settings {\n    pub player_keybindings: Vec<Keybindings>,\n}\n\npub fn require_no_bindings(settings: &Settings) {\n    assert!(settings.player_keybindings.is_empty());\n}\n";
    write(&dir, "src/lib.rs", "pub mod menus;\npub fn base() {}\n");
    write(&dir, "src/menus.rs", menus);
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "add menus"]);
    write(
        &dir,
        "src/lib.rs",
        &format!("pub mod menus;\n{UNFORMATTED}"),
    );
    sh(&dir, "git", &["add", "src/lib.rs"]);
    let out = command(BIN).current_dir(&dir).output().unwrap();
    assert!(out.status.success(), "hook must always exit 0");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("clippy fix for src/menus.rs backed out") && err.contains("src/menus.rs:"),
        "a backed-out fix must say so and name the error: {err}"
    );
    assert_eq!(staged_blob(&dir, "src/menus.rs"), menus);
    assert_eq!(
        std::fs::read_to_string(dir.join("src/menus.rs")).unwrap(),
        menus
    );
    assert_eq!(
        staged_blob(&dir, "src/lib.rs"),
        format!("pub mod menus;\n{FIXED}")
    );
}

#[test]
fn never_blocks_when_cargo_missing() {
    let dir = make_repo("nocargo");
    write(&dir, "src/lib.rs", UNFORMATTED);
    sh(&dir, "git", &["add", "src/lib.rs"]);
    let out = command(BIN)
        .current_dir(&dir)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(out.status.success(), "must exit 0 without cargo");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("could not format staged"),
        "the staged file's unfixed state must be warned about"
    );
    assert_eq!(staged_blob(&dir, "src/lib.rs"), UNFORMATTED);
}

const UNFORMATTED_JS: &str = "const a = {b:1}\n";
const FORMATTED_JS: &str = "const a = { b: 1 };\n";
const UNFORMATTED_MD: &str = "# Notes\n\n* item\n";
const FORMATTED_MD: &str = "# Notes\n\n- item\n";
const BIOME_CONFIG: &str = "{ \"files\": { \"includes\": [\"**\", \"!skip/**\"] } }\n";

/// Fresh repo with no Cargo.toml and a committed Biome config.
fn make_biome_repo(name: &str) -> PathBuf {
    let dir = init_repo(name);
    write(&dir, "biome.json", BIOME_CONFIG);
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "init"]);
    dir
}

fn read(dir: &Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap()
}

#[test]
fn biome_formats_only_the_commits_own_files() {
    let dir = make_repo("biome");
    write(&dir, "biome.json", BIOME_CONFIG);
    write(&dir, "web/bystander.js", UNFORMATTED_JS);
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "biome config"]);
    write(&dir, "web/app.js", UNFORMATTED_JS);
    write(&dir, "docs/notes.md", UNFORMATTED_MD);
    write(&dir, "skip/raw.js", UNFORMATTED_JS);
    write(&dir, "skip/gone.js", UNFORMATTED_JS);
    sh(&dir, "git", &["add", "web/app.js", "docs", "skip"]);
    std::fs::remove_file(dir.join("skip/gone.js")).unwrap();
    let err = run_hook(&dir, &[]);
    assert!(err.contains("commit-fix: biome fixed"), "{err}");
    assert_eq!(staged_blob(&dir, "web/app.js"), FORMATTED_JS);
    assert_eq!(staged_blob(&dir, "docs/notes.md"), FORMATTED_MD);
    assert_eq!(
        read(&dir, "web/app.js"),
        FORMATTED_JS,
        "an untouched working copy must follow the staged fix"
    );
    assert_eq!(
        staged_blob(&dir, "skip/raw.js"),
        UNFORMATTED_JS,
        "the config's exclusions must hold"
    );
    assert_eq!(
        staged_blob(&dir, "skip/gone.js"),
        UNFORMATTED_JS,
        "the config's exclusions must hold for a file missing from the worktree"
    );
    assert_eq!(
        staged_blob(&dir, "web/bystander.js"),
        UNFORMATTED_JS,
        "a file the commit doesn't stage must stay unstaged"
    );
    assert_eq!(read(&dir, "web/bystander.js"), UNFORMATTED_JS);
}

#[test]
fn contended_biome_file_gets_the_staged_fix_and_keeps_its_tree_copy() {
    let dir = make_biome_repo("biomecontended");
    write(&dir, "app.js", UNFORMATTED_JS);
    sh(&dir, "git", &["add", "app.js"]);
    let wip = format!("{UNFORMATTED_JS}const wip = 1;\n");
    write(&dir, "app.js", &wip);
    run_hook(&dir, &[]);
    assert_eq!(staged_blob(&dir, "app.js"), FORMATTED_JS);
    assert_eq!(read(&dir, "app.js"), wip, "the WIP tree copy must survive");
}

#[test]
fn repo_without_a_biome_config_is_untouched_by_biome() {
    let dir = make_repo("nobiome");
    write(&dir, "app.js", UNFORMATTED_JS);
    sh(&dir, "git", &["add", "app.js"]);
    run_hook(&dir, &[]);
    assert_eq!(staged_blob(&dir, "app.js"), UNFORMATTED_JS);
}

#[test]
fn biome_other_than_the_pinned_version_formats_nothing() {
    let dir = init_repo("biomepin");
    write(
        &dir,
        "biome.json",
        "{ \"$schema\": \"https://biomejs.dev/schemas/0.0.1/schema.json\" }\n",
    );
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "init"]);
    write(&dir, "app.js", UNFORMATTED_JS);
    sh(&dir, "git", &["add", "app.js"]);
    let err = run_hook(&dir, &[]);
    assert!(
        err.contains("is not the 0.0.1 that biome.json pins"),
        "{err}"
    );
    assert_eq!(staged_blob(&dir, "app.js"), UNFORMATTED_JS);
}

#[test]
fn biome_formats_under_the_latest_schema() {
    let dir = init_repo("biomelatest");
    write(
        &dir,
        "biome.json",
        "{ \"$schema\": \"https://biomejs.dev/schemas/latest/schema.json\" }\n",
    );
    sh(&dir, "git", &["add", "-A"]);
    sh(&dir, "git", &["commit", "-qm", "init"]);
    write(&dir, "app.js", UNFORMATTED_JS);
    sh(&dir, "git", &["add", "app.js"]);
    let err = run_hook(&dir, &[]);
    assert!(!err.contains("pins"), "{err}");
    assert_eq!(staged_blob(&dir, "app.js"), FORMATTED_JS);
}

#[test]
fn biome_failure_is_warned_and_a_declined_file_is_not() {
    let dir = make_biome_repo("biomebroken");
    let page = "<div><p>x</p></div>\n";
    write(&dir, "broken.js", "const a = {\n");
    write(&dir, "page.html", page);
    sh(&dir, "git", &["add", "broken.js", "page.html"]);
    let err = run_hook(&dir, &[]);
    assert!(err.contains("could not format staged broken.js"), "{err}");
    assert!(
        !err.contains("page.html"),
        "HTML's formatter is off by default, which is no failure: {err}"
    );
    assert_eq!(staged_blob(&dir, "page.html"), page);
}

#[cfg(unix)]
#[test]
fn staged_symlink_is_not_formatted() {
    let dir = make_biome_repo("biomelink");
    write(&dir, "AGENTS.md", "# Agents\n");
    std::os::unix::fs::symlink("AGENTS.md", dir.join("CLAUDE.md")).unwrap();
    sh(&dir, "git", &["add", "-A"]);
    run_hook(&dir, &[]);
    assert_eq!(staged_blob(&dir, "CLAUDE.md"), "AGENTS.md");
}

#[test]
fn only_keeps_formatted_entries_in_both_indexes() {
    let dir = make_biome_repo("only");
    write(&dir, "app.js", "const x = 1;\n");
    write(&dir, "notes.md", "before\n");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-qm", "base"]);
    std::fs::copy(BIN, dir.join(".git/hooks/pre-commit")).unwrap();
    write(&dir, "app.js", UNFORMATTED_JS);
    write(&dir, "notes.md", UNFORMATTED_MD);
    git(
        &dir,
        &[
            "commit", "-qm", "only", "--only", "--", "app.js", "notes.md",
        ],
    );
    assert_eq!(git(&dir, &["show", "HEAD:app.js"]), FORMATTED_JS);
    assert_eq!(read(&dir, "notes.md"), FORMATTED_MD);
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
    write(&dir, "other", "staged");
    git(&dir, &["add", "other"]);
    write(&dir, "other", "unstaged");
    write(&dir, "app.js", "const   y=2\n");
    git(
        &dir,
        &["commit", "--amend", "--no-edit", "--only", "--", "app.js"],
    );
    assert_eq!(git(&dir, &["status", "--porcelain"]), "AM other\n");
    assert_eq!(staged_blob(&dir, "other"), "staged");
    assert_eq!(read(&dir, "other"), "unstaged");
}
