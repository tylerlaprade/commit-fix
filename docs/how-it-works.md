# How commit-fix works

## The fixes

On every commit:

1. Every staged `.rs` file is reformatted **into the commit in flight**,
   unconditionally — the fix is rustfmt of the file's own staged content, so
   nothing happening in the working tree can block it. The tree is also
   formatted repo-wide, one rustfmt per tracked file (so one unparseable
   mid-edit file never blocks the rest), and clean unstaged files whose only
   change is that formatting ride along into the commit.
2. If the commit stages Rust code or a manifest, runs `cargo clippy` on each
   package that owns a staged file, in diagnostic mode (no scratch build —
   it reuses your warm target dir) and applies machine-applicable fixes crate-wide via
   [rustfix](https://crates.io/crates/rustfix). Clippy's machine-applicable
   label does not promise code that compiles, so the same clippy run is
   repeated over the fixed files before any is staged, as `cargo fix` does;
   a file whose fix breaks the build is put back as it was, with a warning
   naming the error. Lint policy is whatever
   your `[lints]` table, `clippy.toml`, and crate attributes say —
   commit-fix passes no lint flags of its own. Lints with no automatic fix
   in the commit's own files are summarized in one warning line. A tree
   that doesn't compile — someone's mid-edit code anywhere in the dep
   graph — skips this pass with one warning naming the first error. Commits that touch no Rust
   never pay for a build.
3. If the commit changes `Cargo.toml`, freshens `Cargo.lock` and stages it —
   including the case where the repo is checked out inside an umbrella
   workspace but CI builds it standalone (resolution runs in a momentary
   scratch export with `path = "../x"` dependencies as flat siblings).
4. If the repo has a Biome config at its root (`biome.json`, `biome.jsonc`,
   `.biome.json` or `.biome.jsonc`), each staged file in a language Biome
   formats is formatted with that config **into the commit in flight**: the
   fix is Biome's formatting of the file's own staged content, and the
   working copy follows only when it still equals that content. Only staged
   files are touched, and the config's own includes and ignores decide the
   rest. When the config's `$schema` URL names a version, the `biome` on
   your PATH must be that version, so the commit is formatted as CI will
   check it; any other version skips the pass with a warning naming both.
   A `latest` schema URL names no version.

Most failures, such as code that doesn't compile or a lock file it can't update,
become a `commit-fix WARN` line. The commit always goes ahead.

## Staying out of unfinished edits

Hooks that stash can lose edits in a working tree that more than one program writes to,
such as a second agent session or an editor that saves by itself. commit-fix
never stashes, and never lets a change it isn't sure of into a commit:

- Everything staged is staged **content-addressed** (`git hash-object` +
  `update-index`) from bytes this process derived from the immutable index —
  the worktree is never re-read at stage time, so a concurrent write cannot
  change what gets committed, no matter when it lands.
- Staged-file fmt and lock fixes are pure functions of the commit's own
  content, so they apply even when another session is editing the same file;
  the working copy is formatted where it is, and its unfinished edits stay out
  of the commit.
- A ride-along fix (an unstaged file swept into the commit) qualifies only
  when nobody was editing it and its working copy is byte-identical to
  rustfmt of its blob. A clippy fix applies only when the working copy still
  equals the blob its diagnostics were computed against — the one
  best-effort fixer, since its byte offsets are meaningless against any
  other content. A contended file in the commit itself gets a named
  warning; contended bystanders are passed over silently.
- Partial commits (`git commit <paths>`) get their staged files fixed in the
  commit; ride-along and lock staging are suppressed there (git's throwaway
  `next-index` would keep them only as index reversals).

## Choosing lint rules

commit-fix applies the automatic fixes for whatever plain `cargo clippy` reports. Your `[lints]` table,
`clippy.toml` and crate attributes decide what that is. To turn on Clippy's
pedantic lints except for one:

```toml
[lints.clippy]
pedantic = { level = "warn", priority = -1 }
cast_possible_truncation = "allow"
```
