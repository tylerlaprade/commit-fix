# commit-fix

commit-fix formats your Rust code and applies Clippy's automatic fixes each time
you commit. The fixes go into the commit you're making, so CI doesn't fail over
something a tool could have fixed for you.

```console
$ git commit -m "List the names"
commit-fix: rustfmt fixed src/main.rs
commit-fix: clippy fixed src/main.rs
[main f958b0d] List the names
```

Your unfinished edits stay out of the commit, even in a file you've partly
staged. Tools such as [lint-staged](https://github.com/lint-staged/lint-staged)
do that by hiding those edits while they run. commit-fix never stashes or hides
anything, so a coding agent or a second person can keep working in the same
folder while you commit.

## Install

```sh
cargo install commit-fix
```

Then, in a repository that has no pre-commit hook yet:

```sh
mkdir -p .hooks
printf '#!/bin/sh\ncommit-fix\nexit 0\n' > .hooks/pre-commit
chmod +x .hooks/pre-commit
git config core.hooksPath .hooks
```

If it already has one, add a `commit-fix` line to that hook instead. The last
command above makes git ignore any hooks in `.git/hooks`.

Commit `.hooks` to share the hook. Each person who clones the repository runs the
last command once.

It needs `rustfmt` and `clippy`. If you don't have them, run
`rustup component add rustfmt clippy`. Your `Cargo.toml` has to be at the top of
the repository. commit-fix doesn't look for crates in subfolders unless they
belong to a workspace there.

## What it does

- **Formats Rust.** Every `.rs` file in the commit is formatted with `rustfmt`.
  So are the repository's other `.rs` files, unless you're editing them or you
  committed only certain files with `git commit <paths>`.
- **Applies Clippy's fixes** in the packages you changed. If a fix breaks the
  build, commit-fix puts the file back and tells you. Clippy's other warnings
  about the files you're committing are summed up in one line.
- **Updates `Cargo.lock`** when the commit changes `Cargo.toml`, and adds it to
  the commit.
- **Formats with [Biome](https://biomejs.dev)** too, if the repository has a
  Biome config and `biome` is on your `PATH`.

There's nothing to configure. Clippy follows your own `[lints]` table and
`clippy.toml`.

It never blocks a commit. If something can't be fixed, or your code doesn't
compile, you get a `commit-fix WARN` line and the commit goes ahead. Keep your
checks in CI.

To skip it once, use `git commit --no-verify`.

[How each fix works, and how it stays out of your unfinished edits](docs/how-it-works.md)

## License

[GPL-3.0](LICENSE)
