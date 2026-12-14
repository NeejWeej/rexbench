# Read-only JSON inspection, version 1

Run the binary from a Git checkout or any subdirectory. The nearest checkout
root must already be trusted under Rexbench's normal workspace rules. Trust
inherited from an ancestor counts. Trusting only a subdirectory does not grant
access to the rest of the repository. The command never grants trust, writes
settings, opens Rex or starts a server.

```sh
rexbench --inspect-json changes
rexbench --inspect-json diff "src/main.rs"
rexbench --inspect-json list
rexbench --inspect-json list src
rexbench --inspect-json read "src/main.rs"
```

Paths are literal, UTF-8 and relative to the repository root even when invoked
inside a subdirectory. Pass arguments separately. Only `list` accepts `.` for
the root. An older binary may reject the flag with plain usage text. Check
the exit status, JSON format, schema version and operation before using data.

## Wire format

One compact UTF-8 JSON object and LF on stdout. There is no terminal output or
Git stderr. An example success looks like this.

```json
{"schema_version":1,"ok":true,"operation":"changes","branch":"topic","files":[{"path":"src/main.rs","xy":"MM","staged":true,"unstaged":true,"conflict":false}]}
```

Success exits 0. The envelope always includes `schema_version`, `ok` and
`operation` (null for an unknown or missing operation). Ignore additional fields.

- **changes** returns `branch` (string, null for detached HEAD) and `files`
  sorted by path. Each file has a string `path`, two-character Git status `xy`
  with spaces preserved, and boolean `staged`, `unstaged`, `conflict`. The first
  column describes the index and the second the working tree. An untracked
  file has `??`, false, true, false. A staged deletion with an untracked
  replacement has `D?`. Renames appear as deletion and addition. For conflicts
  use `conflict` and the unmerged XY code instead of interpreting the flags as
  independent edits.
- **diff** returns those same five fields at the top level plus boolean
  `cancelled` and array `hunks`. The comparison uses raw HEAD blob bytes and
  current working file bytes, with an empty side for additions or deletions.
  A staged edit subsequently undone in the working file can have `xy="MM"`
  and `cancelled=true`. This flag requires both edits, matching content and
  matching Git modes. Empty hunks alone can also indicate mode-only changes
  or an empty file. Unchanged files have no diff and return `not_found`.
  Each hunk has one-based `old_start` and `new_start` cursor positions and a
  `lines` array with up to three context lines on each side. Every line has
  `kind` (`context`, `delete` or `add`), one-based `old_line` and `new_line`
  (null for a missing side), `text` without the final LF, and boolean `newline`
  indicating that LF. A preceding CR stays in the string.
- **list** returns `path` (root is `.`) and sorted immediate `entries`, each
  with a repository-relative `path` and `kind` of `file` or `directory`. Git's
  tracked and non-ignored untracked paths supply the candidates. Empty
  directories and those without eligible Git paths can be absent.
- **read** returns `path`, `text` and boolean `truncated`. At most the first
  128 KiB are returned, backing up to a UTF-8 boundary. Only the returned
  prefix is validated for text.

Failures have an `error` object. Use its stable `code` for decisions. The
human-readable `message` may change.

```json
{"schema_version":1,"ok":false,"operation":"changes","error":{"code":"untrusted","message":"The repository root requires existing workspace trust."}}
```

| Exit | Code | Meaning |
| --- | --- | --- |
| 2 | `usage` | Missing, extra, unknown or non-UTF-8 arguments |
| 1 | `not_repository` | No checkout root found |
| 1 | `untrusted` | Missing or insufficient existing trust |
| 1 | `blocked` | Disallowed path, inaccessible entry or unsafe file type |
| 1 | `not_found` | No matching entry or eligible change |
| 1 | `unsupported_config` | Git clean or process filters configured |
| 1 | `git_error` | Git command failed or returned unexpected status data |
| 1 | `io_error` | Could not read workspace data |
| 1 | `conflict` | A combined diff is unavailable for an unmerged path |
| 1 | `not_text` | NUL or invalid UTF-8 in inspected data |
| 1 | `limit_exceeded` | A bound below was exceeded |

## Compatibility

This page is the single specification for version 1. Consumers should link
here rather than copy it.

Within version 1, changes are additive only:

- New fields may appear at any level. Ignore fields you do not recognize.
- New values may appear in string enumerations: error `code`, list entry
  `kind`, diff line `kind` and Git `xy` codes. Treat an unknown error code
  as a generic failure and skip or plainly display other unknown values.
- New operations may be added. Existing operations keep their arguments.
- Limits in the section below may change. A request that newly exceeds one
  fails with `limit_exceeded` rather than returning partial data, except the
  documented `read` truncation.

Removing or renaming a field, changing its type or meaning, or making a
non-null field nullable requires `schema_version` 2. Consumers should reject
any version they do not support instead of guessing. The documented fields and
types are pinned by `tests/inspect.rs`.

## Bounds and limitations

- Maximum 1 MiB serialized response including LF, 4 MiB of stdout per Git
  metadata command, 2,000 entries per listing or change set, 128 KiB per
  diff side and 4,000 emitted diff lines. Only `read` returns partial content.
  Diff computation uses a 250 ms algorithm budget and may produce coarser
  hunks. Git scanning time and process memory have no hard limit. Callers
  needing a wall-clock bound should enforce their own timeout.
- Paths over 1,024 bytes, absolute paths, empty components, traversal, leading
  dashes, backslashes, ASCII controls, dot-prefixed components and names
  blocked by the web diff sensitive-file policy are excluded. Worktree
  contents are opened relative to directory handles without following
  symlinks. Only regular files with a single hard link are read. Listings
  and status omit ineligible entries. Submodule inspection, history, remote
  operations and writes are outside this interface.
- Name filtering cannot identify secrets in an ordinary source file, including
  its HEAD version. Git ignore rules do not hide already tracked content.
  Treat all returned text and names as untrusted data, including control
  characters after decoding JSON. Render as text.
- Git runs with explicit work tree and Git directory, literal pathspecs,
  optional locks disabled, hooks and filesystem monitor disabled, no lazy
  fetch or allowed transport, and a restricted environment. Global and system
  Git config are excluded. Standard per-user Git ignore files are retained
  when HOME or XDG_CONFIG_HOME is absolute. Custom global excludes and
  local line-ending conversions can make results differ from interactive Git.
  No external diff or text conversion is used.
- This command assumes trusted local Git metadata, checkout configuration
  and settings. It offers no isolation against malicious repository metadata,
  mounts or concurrent changes. Git status and content reads are separate
  operations. Results can race with edits or index changes.
