# Releasing

Dive uses semantic versioning, driven by conventional commits.

## Cut a release

```bash
mise run release:patch    # or release:minor / release:major — prepare, then stop
# review docs/snippets/changelog/dive/<version>/ (and CHANGELOG.md)
mise run release:publish  # commit, tag, push
```

Two steps, with the review in between. **Prepare** bumps the single
workspace version in `Cargo.toml` and the docs' `release_version` variable
in `docs/docs.json` (the installation page and download cards
render from it), moves the `ghcr.io/loon-rocks/dive` image pin in
`.github/workflows/dive-checks.yaml` to the new version and migrates
`.dive/config.toml` to the current config version (so this repo's checks
move to the new release in the release commit itself, with no follow-up PR;
checks run only on PRs, and the image exists minutes after the tag, before
the next PR needs it), regenerates `CHANGELOG.md`, and rebuilds the
docs changelog page — Dive dogfooding itself: the `changelog_entry` plan
infers the release's summary (and a migration prompt when consumers must
act) into `docs/snippets/changelog/dive/<version>/`, and the `compose_changelog`
plan renders `docs/changelog.mdx`, which imports those snippets (snippets
are never published as standalone pages), so each piece of prose
exists in exactly one file. Nothing is committed: the tree is left holding
exactly the release's files for you to read and edit.

Snippets live one directory per changelog entry, `<module>/<version>/`:
`dive/v0.14.0/` for the binary, `config/v2/` (or `plan/`, `tool/`,
`agent/`, `store/`, `pack/`, `lock/`) for a file version the release bumps. `changelog_entry` only
ever writes the `dive/` directory; when the release bumps a file version,
move the inferred migration prompt (and a summary, if you write one) into
that kind's directory during the review, and the page renders it under
the kind's own entry instead of the binary's. Summary themes are `###`
headings; the commit groups the page renders below them are `####`.

**Publish** commits the tree exactly as reviewed as `chore(release): vX.Y.Z`,
tags `vX.Y.Z`, and pushes. It regenerates nothing: what you reviewed is what
ships. The docs site goes live with the release too: once the GitHub
release exists, the release workflow moves the `docs-live` branch to the
tag and triggers a rebuild of the loon.rocks site, which builds from it. Docs merged to `main` between releases
stay unpublished until then. Editing a snippet's text needs no further step, because the page
imports the snippet. Adding, removing, or moving a snippet file changes the
page's imports, so after that re-run
`DIVE_STORAGE=memory dive plan run compose_changelog --input tag=vX.Y.Z`
and review the page again; publish refuses a page whose imports name a
snippet that does not exist. It also refuses a tree with changes outside
the release's file set, and it re-derives everything the tag needs from the
same facts prepare used rather than trusting a scratch file.
`mise run release:abort` drops a prepared release instead.

### What is the source of truth

**The tag is.** Which commits are in a release, its date, their subjects
and grouping — all of that lives in git and is derived on demand through
`git-cliff`. Nothing about it is stored a second time.

The one thing git cannot supply is the prose: the inferred, then curated,
summary and migration prompt. That is the only content this repo stores
for a release, in `docs/snippets/changelog/<module>/<version>/`.

So there is one set of facts and three renderings of it:

| Rendering | Built from | Regenerated |
|---|---|---|
| `CHANGELOG.md` | tags, via git-cliff | in full, every release |
| `docs/changelog.mdx` | tags × the prose snippets | in full, every release |
| GitHub release notes | PR titles, via `--generate-notes` | per release |

`CHANGELOG.md` is an **output**, never an input — no plan reads it. It
used to be scraped for the inference evidence, which coupled the docs
build to its heading format; `release_subjects` now reads the tag
directly instead.

**The review between prepare and publish is for
`docs/snippets/changelog/dive/<version>/`**: the summary and the migration
verdict are inferred and meant to be curated. Edit the snippet files
freely — they are never regenerated, and the page imports them as they
are at publish time. To correct a release that is already out, edit its snippet, re-run
`dive plan run compose_changelog --input tag=""`, and commit. Never edit
`docs/changelog.mdx` by hand; it is composed in full every time.
Requires `dive` ≥ v0.10.0 on PATH (`mise run install`); the release
script validates this before touching anything. The pushed tag triggers
`.github/workflows/release.yaml`, which builds and uploads release binaries
(macOS arm64, Linux x86_64) with checksums to the GitHub release.

Preconditions enforced by the script: on `main`, clean tree, in sync with
origin, tag doesn't already exist.

## Choosing the level

- **patch** — fixes and internal changes (`fix:`, `chore:`, `perf:`)
- **minor** — new user-facing capability (`feat:`), backward compatible
- **major** — breaking changes to the CLI surface, config format, plan/tool
  document formats, or the template dialect

Pre-1.0, minor releases may include breaking changes; call them out in the
release notes.

The script enforces the floor: if any commit since the last tag is breaking
(a `!` subject or a `BREAKING CHANGE:` footer, as git-cliff reports it) or
any file-version constant moved, `patch` is refused; from 1.0 on, `minor` is
refused too.

## Changelog entries

The changelog is a flat list of entries, one per **module version**, newest
first. Cutting a binary release produces a `Dive v0.13.0` entry; a release
that also bumps a file version produces one more entry per bumped kind —
`Config v2`, `Plan v2`, `Tool v2`, `Agent v2`, `Store v2`, `Pack v2`, `Lock v2` — each with its own heading and
the same date (on the docs page, each `<Update>` card is also tagged with
its module name, so readers can filter to one). Nothing is nested: a reader looking for what changed in the
config schema finds a `Config v2` entry, not a subsection of the binary's.

Which commits go where:

- a **breaking commit scoped `config`, `plan`, `tool`, `agent`, `store`, `pack`, or `lock`** is that
  kind's entry, when the release bumps that kind;
- everything else is the `Dive` entry;
- a kind whose version is new in this release (its first constant) gets an
  entry that says `Introduced with Dive vX.Y.Z` when no commit is scoped to
  it.

Both renderings — `CHANGELOG.md` via `cliff.toml`, `docs/changelog.mdx` via
the `cliff_context` tool — read the bumps from the tag message's
`file versions:` line (`config 2 (from 1), plan 1, tool 1, store 1 (new)`),
which `release.sh` writes. A bump with no `(kind)!` commit names the commit
that set the constant instead (`store 4 (from 3 by cbf83c3c5732)`), and that
commit moves from the Dive entry into the kind's. The tag stays the source of
truth: a regeneration produces the same entries.

The seven scopes are therefore reserved: they mean "this commit bumps that
file kind's version", nothing else. `check-commit-subject.sh` rejects a
reserved scope without `!` (an ordinary change to the crate that reads those
files takes another scope: `dive-config`, `plans`, `tools`, `agents`, `packs`, `storage`, or
none), and `release.sh` checks the other direction before cutting: a
`(kind)!` commit needs a moved constant, and a moved constant with no
`(kind)!` commit is credited to the commit that set it. The `BREAKING CHANGE:` footer is optional; when a commit has one, it
must name the new version.

Breaking commits are exactly what git-cliff reports as breaking: a `!` before
the colon, or a `BREAKING CHANGE:` footer. Either sets the commit's
`breaking` flag; the footer text, when there is one, is what prints after the
subject. `protect_breaking_commits` keeps a skip parser from ever
hiding one.

## Version bumps

`config.toml`, plan documents, tool documents, agent documents, the data directory,
pack manifests (`pack.toml`), and pack lockfiles (`packs.lock`) each
carry an integer file version, independent of the binary version
(`docs/reference/file-versions.mdx` is the user-facing contract). **Every** schema
change to one of those files — a new optional key just as much as a
removed or renamed one, a changed shape or meaning, a newly required key —
is a **version bump**: the number is the schema's generation, and a binary
reads a window of generations (`*_FORMAT_OLDEST..=*_FORMAT`) that narrows
only at a major release. A bump ships as one PR containing all of:

1. The constant raised: `CONFIG_FORMAT` (`crates/dive-config/src/format.rs`),
   `PLAN_FORMAT` / `TOOL_FORMAT` / `AGENT_FORMAT` (`crates/dive-core/src/format.rs`),
   `STORE_FORMAT` (`crates/dive-store/src/file.rs`), or `PACK_FORMAT` /
   `LOCK_FORMAT` (`crates/dive-config/src/pack.rs`).
2. A migration appended to that file kind's chain — a forward-only function
   from version N to N+1 over the raw document, returning notes for anything
   it could not carry over. An additive change appends a no-op step.
3. A frozen fixture pair: the version N file stays under
   `tests/fixtures/v<N>/`, its version N+1 twin lands under `v<N+1>/` with the
   same file name, and the golden-pair test proves they load identically.
   Pack manifests and lockfiles keep theirs under
   `crates/dive-config/tests/fixtures/pack/v<N>/` and `lock/v<N>/`.
   Fixtures for every version in the window must keep loading.
4. A breaking commit scoped to the file kind (`feat(config)!: …`), which is
   what gives it the changelog's own `Config v2` entry. Without one, the
   entry lists the commit that raised the constant. A footer is optional;
   one that adds detail names the new version — `BREAKING CHANGE: config
   version 2 (Dive config migrate)`. That entry is the record of what
   changed; the file-versions page states the contract and never lists
   versions.

The `format_drift` check (`.dive/plans/format_drift.yaml`, run by
`dive-checks.yaml`) fails a PR that changes a model file's schema when the
matching constant hasn't been raised since the last release tag. A version
raised on `main` and not yet released absorbs later changes to that file
kind, so they need no second bump; give them their own fixtures under the
unreleased version. The fixture tests catch a removed or renamed key
mechanically. At
release time the script diffs the seven constants between the last tag and
`HEAD`, checks step 4 both ways, writes the result into the
tag message (`file versions: config 2 (from 1), plan 1, tool 1, store 1` —
the tag is the source of truth, so the changelog reads it from there on
every regeneration), and passes the delta to `changelog_entry` as its
`formats` input, which forces `migration_needed` and builds the migration
prompt around `dive config check` and the `migrate` commands rather than
inferring from commit subjects. A bump PR leaves this repo's own
`.dive/` files at the old version, because its checks still run in the
previous release's image, which refuses a newer file version by name;
prepare moves the image pin and migrates `.dive/config.toml` when the
release ships.

### Postgres migrations

The Postgres schema is versioned by its migrations
(`crates/dive-store/migrations/`), not by a file version. Releases up to 12
months old share a database with newer ones, so migrations expand, then
contract (`docs/serve/postgres.mdx` is the user-facing contract):

- **Expand.** Add tables, indexes, and columns that are nullable or have a
  default. Raise `POSTGRES_SCHEMA` (`crates/dive-store/src/postgres.rs`) to
  the new migration's number.
- **Raise the floor only when the code needs it.** `POSTGRES_SCHEMA_FLOOR` is
  the oldest schema this build works with; any schema at or above it is
  accepted. Raise it when a query depends on something a later migration
  added.
- **Contract after 12 months.** Drop, rename or tighten something only when
  the last release that depends on it is more than 12 months old. Older
  builds accept any newer schema, so nothing but this rule stops them from
  running against a database they can't use.
- **Never edit a migration that has shipped.** Every build verifies the
  checksums of the migrations it knows.

## Commit convention

Conventional commits (`feat:`, `fix:`, `docs:`, `chore:`, `ci:`, `refactor:`,
`test:`, plus `perf:`, `style:`, `build:`, `revert:`) — the changelog is
generated from them, so the subject line should describe the user-visible
effect. `test:`/`chore:`/`ci:`/`style:` commits are excluded from the
changelog.

The changelog's audience is Dive's users, not Dive's developers. Work on
this repo's own dogfooding — the review plans under `.dive/`, the drift
gate, the CI workflows, the release plans — ships to nobody, so it is typed
`ci:` and stays out of the release notes. Ask before typing a commit: would
someone who installs this version get this change? If not, it is `ci:`.

The convention is enforced, not just documented, because git-cliff reports
every non-conforming subject as a parse error and the count only ever grows:

- **`scripts/check-commit-subject.sh`** is the single validator. The
  commit-msg hook, CI, and anyone running it by hand all call it.
- **`mise run hooks`** points `core.hooksPath` at `.githooks/`, so the
  `commit-msg` hook rejects a bad subject before the commit exists — for every
  author in the clone, human or agent, and across every worktree (git keeps
  `core.hooksPath` in the shared config). Run it once per clone.
  `git commit --no-verify` bypasses it; CI does not.
- **`.github/workflows/commit-lint.yaml`** checks the PR title and every
  non-merge commit in the PR. It has no `paths-ignore`: a docs-only PR still
  lands commits on `main`.
- **The repo allows squash merges only**, with the squash subject taken from
  the PR title. Merge-button merge commits (`Merge pull request #N from …`)
  were the single largest source of parse errors — 30 of 41 — and squash-only
  means they cannot be created. It also makes the linted PR title the exact
  subject that reaches `main`.

Two classes of commit reached `main` without an author here: merge commits and,
before the docs moved to the loon.rocks site, the Mintlify app's `Updated
mintlify pages` write-backs. `cliff.toml`'s
`commit_preprocessors` rewrite those into conventional form so the existing
skip parsers drop them silently, instead of counting them as parse errors.
With that in place `git-cliff` runs warning-free, so any future warning is a
real, actionable one.

`cliff.toml` has two backstops, and neither replaces getting the type right.
`exclude_paths` drops a commit only when *every* file it touches is excluded,
and plan edits often touch `docs/` or `CLAUDE.md`
as well. The skip list above the group parsers
is a fixed set of historical corrections for commits that predate this rule —
don't extend it.

## Corrections are retroactive, by design

Because every rendering derives from the tags, a `cliff.toml` change rewrites
the published history of *every* release, not just the next one. That is what
you want when the config was wrong — the fix reaches the releases that were
already wrong — but it has two edges worth knowing:

- **Hand edits to `CHANGELOG.md` do not survive.** It is rewritten in full at
  every release. A correction to a released section has to go in `cliff.toml`;
  that is why the historical skip list exists.
- **Read the whole diff after any `cliff.toml` change.** Diff `CHANGELOG.md`
  and `docs/changelog.mdx` and check what moved in the *older* sections, not
  just the new one.

To correct the prose of a past release, edit its snippet and re-run
`compose_changelog` — snippets are never regenerated, so that sticks.
