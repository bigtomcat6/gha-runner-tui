# gha-fleet

The Rust center CLI for fleet-managed `gha-runner-tui` profiles. CLI commands
invoke the node over SSH; `serve` is the center daemon that collects snapshots
and dispatches deferred apply through api-exec. The center does not parse
profile YAML for normal SSH flows, and relies on the node for validation,
locking and writes.

## Build and test

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

The release binary is `target/release/gha-fleet`.

## Expected-state directory

`--dir` defaults to `$GHA_FLEET_DIR` and then `/etc/gha-fleet`:

```
fleet.toml
hosts/<host>/profiles/*.yaml
```

Each profile file is the node's original profile text and must carry a
top-level `managed_by: fleet` line. Every `.yaml` entry must be a regular file;
symlinks and other special files are refused before any SSH, so a prune cannot
silently drop a profile from the bundle. The center builds the node bundle from
these files: sorted by file name, documents separated by a single `---` line,
each document ending in a newline, at most 1 MiB.

```toml
state_dir = "/var/lib/gha-fleet"
# Optional: the Mac uses this SSH destination for `apply --defer`.
center_ssh = "tokyo-s2"
# Optional: the controller journal read by `gha-fleet gate`.
controller_unit = "instabox-controller-live-20261117.service"

[hosts.s1]
ssh = "instabox-s1"
cli = "/data/gha-runner/tools/<sha>/bin/gha-runner-tui"
config = "/etc/gha-runner-tui/config-live-20261117.yaml"
timeout_seconds = 60
instabox_machine_id = "m_..."
instabox_api_key_env = "INSTABOX_S1_API_KEY"   # optional sleep gate
```

Validation rejects non-absolute `cli`/`config`, characters outside
`[A-Za-z0-9._/-]`, host names outside `[a-z0-9-]`, SSH targets that could look
like options, unsafe environment variable names, and unknown TOML keys. SSH is
always called as `ssh -o BatchMode=yes -o ConnectTimeout=10 -- <target> ...`
and every remote argument is single-quoted, so the target cannot become an
option and profile values cannot become shell syntax.

## Commands

`--host` is repeatable; omitting it or passing `all` selects every configured
host. Runtime and adopt `--match` values are limited to
`[A-Za-z0-9._*?\[\]-]` and must not start with `-`.

- `status [--json] [--cached]` — concurrent `status --config C --json
  --no-github`. The JSON form passes the node's status object through as
  `"status"`. `--cached` reads `<state_dir>/snapshots/<host>.json` written by
  `serve` (T4); no snapshot is reported as such, with a stale marker after
  three actual serve periods (the default 300-second interval makes that 900
  seconds). It also prints the host's pending summary (count, submit time,
  `pending`/`blocked` with a redacted reason, last dispatch). Neither the JSON
  nor the text form includes pending YAML.
- `plan [--prune]` — dry-run `apply` per host; prints actions and the opaque
  node `plan_id`. Hosts without expected-state files are skipped. An empty or
  missing directory plus `--prune` refuses the whole run because an empty
  bundle would delete every fleet profile on the node.
- `apply [--prune] [--create-only] [--defer] [--yes]` — previews every host, prints all
  plans, asks once for confirmation, then executes only hosts whose preview was
  accepted and had changes, passing the exact preview `plan_id` and reusing the
  same in-memory bundle and flags. Without a terminal and without `--yes` it
  exits 2 before executing. `--create-only` refuses the whole run (exit 1, no
  execute) unless every previewed action is `create` or `unchanged`, and lists
  the offending host/profile/action pairs. It cannot be combined with `--prune`
  (argument error, exit 2). `--defer` cannot be combined with `--prune` either
  (argument error, exit 2).
- `apply --defer` requires exactly one explicit `--host HOST` (not omitted, not
  `all`). It asks the center wrapper for a fresh controller-log gate.
  Only `state=running` with `run-remaining` at least 20 minutes takes the
  existing direct plan/confirm/apply path. Every other state stays deferred and
  never opens SSH to the node: the center profile hashes are compared with the
  expected-state directory, new/changed profiles are printed with the last
  observation time, and (after confirmation or `--yes`) only those documents
  plus the host, git commit, expected action and old/new sha256 are submitted to
  `gha-fleet submit <host>`. No snapshot means exit 1. `--create-only` refuses
  a deferred update before submitting anything.
- `gate HOST` — center-only. Reads the last two minutes of the controller
  journal, returns JSON with `state`, `run_remaining_seconds`, and the
  `snapshots/<host>.profiles.json` hashes (never YAML).
- `submit HOST` — center-only. Reads at most 1 MiB of UTF-8 JSON from stdin,
  validates every claimed document/digest against the snapshot, merges rows by
  name into `pending/<host>.json`, and records the D commit and submit time.
- `pending [HOST | drop HOST]` — center-only. Lists, details (names/actions/
  digests only) or drops pending state. A `blocked` pending is never retried;
  submit again or drop it.
- `jobs` — center-only and read-only. Prints the cached F2 view written by
  `serve`: running jobs, queued jobs, the host/profile each running job maps to,
  and which hosts can take each queued job. It never calls GitHub or a node and
  never reads the token file.
- `adopt --match GLOB [--owner fleet|local] [--yes]` — same preview/execute
  flow for ownership-only changes. Previews are `adopt --dry-run`; execution
  uses the preview plan id. It never triggers a restart.
- `import [--force]` — `export --owner fleet --json`. Every selected export
  must have `complete=true`; otherwise nothing is written. Names are validated
  before use as file names, duplicates (including names that differ only by
  case) and non-fleet ownership are refused, and existing different files are
  refused unless `--force`. An existing local file whose name differs only by
  case from an exported name also refuses the import. All new contents are
  staged with exclusive-create temporary files and renamed only after the whole
  run preflights. Local-only files are reported and never deleted.
- `mode --match GLOB 0|1|2 [--delay-seconds N]`,
  `start|stop|restart --match GLOB` — forwarded to the node; the center never
  offers `--force`.

## Results and exit codes

Host categories are `ok`, `asleep(<state>)`, `unreachable`, `unknown`, `error`
for reads, and `applied`, `rejected`, `partial`, `unknown`, `asleep`,
`unreachable` (plus `error`) for writes.

- 0 — all succeeded, or there was nothing to change. `status` treats `asleep`
  as success.
- 1 — at least one host did not execute: rejected/preflight conflict, asleep,
  unreachable, or a local/node error.
- 2 — argument error, or non-terminal stdin without `--yes`.
- 3 — at least one host is `partial` or `unknown`.

Classification follows the node contract strictly:

- `unreachable` only when ssh could not be started locally, which proves no
  remote command was dispatched. Every SSH exit 255 is `unknown`: ssh shares
  its stderr with the remote command and also reports a remote command that
  itself exited 255, so no stderr text or stdout can prove dispatch did not
  happen. Valid-looking JSON is ignored when the ssh status is 255.
- timeout (ssh killed), a stdout/stderr pipe not closed by the deadline even
  after the child exited, child death by signal, invalid/truncated JSON, or an
  unexpected node reply is `unknown`.
- `unknown` is never retried, because it does not mean "nothing ran". The
  message suggests the read-only follow-up: `plan` after `apply`, a fresh
  `adopt` preview after `adopt`, `status` after runtime commands.

Incomplete export is a valid JSON report with `complete=false` and node exit 1;
`import` refuses it. Attempted runtime failures are per-target JSON with node
exit 3 and are reported as `partial`. Apply/adopt pre-execution rejections are
`phase=plan`, `complete=false`, node exit 1, and the center reports
`rejected`.

## Sleep gate

If `instabox_machine_id` is configured, `GET
https://api.instabox.sh/v1/machines/{id}` with `X-API-Key` is called before
each SSH (15 second timeout). A state other than `running` yields
`asleep(<state>)` and no SSH. A missing/empty key environment variable is a
host error and no SSH. Hosts without a machine id are not checked; one note is
printed on stderr. `serve` uses a stricter form for api-exec: the GET must
return exactly HTTP 200 and a response `id` equal to `instabox_machine_id`, so
a mismatched or unidentified machine is an error and no exec POST is sent.
The SSH commands keep the legacy state-only check above. In debug/test builds
the API base can be overridden with `GHA_FLEET_INSTABOX_API_BASE` (HTTP is
accepted for local mock servers);
release builds always use `https://api.instabox.sh`.

## Partner contract fixtures

T2's hand-written samples live in `tests/fixtures/<scenario>.json` and use the
same names as the node's Go goldens. Once T1 has published
`src/cmd/gha-runner-tui/testdata/contract/`, run the cross-check explicitly:

```bash
GOLDEN_DIR=../src/cmd/gha-runner-tui/testdata/contract \
  cargo test --test golden_contract
```

The test decodes each Go golden with the center's contract types, checks the
scenario's expected phase/exit code (an optional `<scenario>.exit` sidecar is
honored), compares object schemas with our fixture, and drives the same golden
through fake-ssh center flows. The default path is used when `GOLDEN_DIR` is
unset; either path must exist, and the test fails when it is missing instead of
skipping.

## Deferred apply

`serve` collects a second, separate hash file on every awake round:
`<state_dir>/snapshots/<host>.profiles.json` (`observed_at` plus
`{name, sha256}` only). It is replaced only by an exit-0 export with
`complete=true`, no errors and only fleet-owned profiles; the hash is over the
raw decoded `yaml` bytes, not normalized or re-encoded. A failed or incomplete
export leaves the previous hash file untouched.

Submissions are untrusted. The center validates only the top-level YAML facts it
must trust (one document with no extra `---`/`...` delimiter, no duplicate
top-level keys, no `delete`/`prune`, exactly one matching `name`,
`managed_by: fleet`). Nested repository, label, resource and path mappings and
flow scalars are left to the node's YAML decoder and preserved byte-for-byte;
the scan never echoes submitted YAML in an error. It recomputes the sha256,
checks `create`/`update` against the stored snapshot and rejects payloads for
unknown or unsafe hosts. Pending is stored per host in `pending/<host>.json`;
same-name rows replace old rows and a re-submit updates the submit time. A
persisted or merged queue is capped below the 32 MiB service memory limit
(8 MiB) and is refused before it is read, parsed again or written; an oversized
result leaves the previous queue intact.
Submit input itself is capped at 1 MiB. Submit, drop and dispatch hold an
exclusive per-host lock and use atomic replace with file, rename, directory and
parent-directory fsync before a mutating request may be sent.

Dispatch is deliberately narrow. A pending file is processed only in the same
`serve` process that first observed the host asleep and then produced a fresh
`status` plus a fresh complete export in one round. Startup with an already-awake
host, or an `unknown`/`unreachable` to `ok` transition, never dispatches. One
observed wake causes at most one attempt. The center checks the strict machine
GET immediately before each api-exec, and `serve` rechecks it after status and
before the separate export exec, so a host that sleeps between the two phases
never receives the export. A bundle whose aggregate stdin exceeds 1 MiB is
blocked before any exec. The center accepts only a one-to-one dry-run row set
with a valid `plan_id`, `phase=plan`, `complete=false`, exit 0, no
conflicts/errors, and exact action/`disk_sha`/`input_sha` correlation.
`unchanged` rows are accepted only when both disk and input hashes equal the
desired new hash. If an unchanged subset remains, the center removes those rows
and runs a second dry-run, then binds that second plan id to the identical
filtered stdin for `--expect-plan`. A failed filtered dry-run is logged after
sanitizing the API detail, while the persisted block reason stays a fixed
category.

`apply --defer` requires exactly one explicit `--host HOST` (not `all`). After
the confirmation prompt it rereads the controller gate for every host still
scheduled for submission; if a host has become eligible for the direct path it
aborts without enqueueing. The direct path requires an eligible controller
gate immediately before preview and again after confirmation, before execute.
If it closes, the command stops without enqueueing.

The center persists an `in_flight` marker before the mutating exec. An unknown
execute result, exit 1/2/3, invalid reply, CRLF/UTF-8/truncation problem or a
crash leaves the host `blocked`; it is never retried. A later submit or an
explicit drop is the only way out. `blocked` reasons are fixed categories and
never include YAML or node output.

## Job view (F2)

`serve` starts one additional worker thread for the job view. It runs on a
fixed 60-second start-to-start cadence, independently of the slower F1
`--interval-seconds` round, and skips missed ticks instead of replaying them.
Its only write is `<state_dir>/jobs.json`, replaced atomically. Each tick probes
the Instabox machine state through the documented `GET /v1/machines/<id>`
without waking anything, reads the cached F1 node snapshots, and asks GitHub for
queued and in-progress jobs.

The GitHub token is read only from `GITHUB_TOKEN` in the process environment.
The unit adds the optional
`EnvironmentFile=-/etc/gha-fleet/github.env` line, so a missing file is not an
error. The binary never opens, copies or prints that file. With no token it
makes no GitHub request and `jobs` says the token is not configured.

The node status contract must publish top-level `max_jobs` (`integer` or
`null`) plus per-profile `repo` (`string` or `null`), `runner_name_prefix`,
`labels`, and `managed_by`. When those fields are missing, `jobs` reports that
the node needs an upgrade; the center never parses profile YAML as a fallback.
Capacity counts live slot holders (`created`, `running`, `restarting`,
`paused`); stale snapshots, `slot_error`, null `max_jobs`, and unknown or
missing holder states are never reported as a free slot. A sleeping or cooling
host keeps its last-known repository/label capability, but is not counted as
free. On every read of the cached view, `jobs` rechecks the node-status and
machine-observation ages instead of trusting the recorded fresh flag, and an
F1 attempt that is newer than its `last_ok` and not `ok` (including `asleep`)
makes that capacity unknown while the last-known profiles remain. A matching
profile (fleet or local) must report `service.active` and `service.enabled`.
Mode 1 (normal) can be eligible for a free slot. Mode 2 (delayed) is always
shown as delayed with the job's GitHub queue age and configured delay, because
the node's per-job grace starts when the node first sees the job and cannot be
proven from GitHub timestamps; without local evidence it is never shown as
ready or free.

A running job maps to a host only when the status snapshot has the job's repo
and either the exact holder runner name or one unambiguous
`<runner_name_prefix>-YYYYMMDD-HHMMSS` match. Collisions are shown as ambiguous
rather than guessed. Cooldown is shown only from verified Instabox
`cooldownUntil`/`cooldownReason` fields on a non-running machine. A nonempty
`cooldownReason` blocks even when `cooldownUntil` is absent or already past; an
expiry is displayed only while it is still in the future. A running machine
stays awake and overrides cooldown metadata, matching the existing controller
semantics.

GitHub responses are conditional (`If-None-Match`; a 304 reuses the parsed
page), and rate-limit handling slows to five minutes below 1000 remaining and
pauses until the reset below 300. A failed, paused or skipped poll keeps the
previous jobs and the previous last-success timestamp; it never turns into an
empty result. The poller reads only `actions/runs?status=queued` and
`actions/runs?status=in_progress`; it deliberately does not add a separate
`pending` run filter, so a job whose run is still pending may not appear until
GitHub moves the run to queued or in-progress. The poller keeps the
authoritative owning run ID from the run listing that already drove the jobs
request. A job is eligible only when it carries exactly one canonical numeric
`run-<id>` label equal to its positive run ID; a mismatched, noncanonical,
multiple, or snapshot without a run ID is not eligible. Older snapshots without
the field are treated as unknown rather than guessed. Nonnumeric `run-*`
labels are ordinary exact labels, like the Go runner.

## Center wrapper and least privilege

`deploy/gha-fleet-wrapper` is the repository template for
`/usr/local/bin/gha-fleet` on the center. It accepts only:

```
status --cached
jobs
gate <host>
submit <host>
pending [<host> | drop <host>]
```

All other arguments, flags, host shapes, executable paths and environment
variables are rejected. It always runs the binary with
`--dir /etc/gha-fleet` under `env -i`, a fixed `PATH`, `umask 077` and `cd /`.
`gate` runs as root because the controller journal requires journal access;
`jobs`, `submit`, `pending` and `status --cached` run as the unprivileged `gha-fleet`
state owner. `submit` pipes at most 1 MiB + 1 byte to the validator, which
rejects the oversized document. Deployment must install the template with
`@SUDO@` and `@BIN@` replaced and add the narrow sudoers rules documented in
the script. It forwards no `GITHUB_TOKEN`; `jobs` reads the snapshot instead.

## Service unit template

`deploy/gha-fleet.service` is a repository-only systemd template for the
`serve` collector/dispatcher on the center host. Nothing in the build,
tests or CI installs it, and no gha-fleet command writes it to
`/etc/systemd/system`; installation is part of the separately authorized T4
deployment.

`ExecStart` names the binary absolutely and per release:

```ini
ExecStart=/opt/gha-fleet/@SHA@/gha-fleet --dir /etc/gha-fleet serve
```

Before installing, replace `@SHA@` with the release commit SHA of the static
`x86_64-unknown-linux-musl` binary. Keeping one directory per SHA makes the
running version visible in `systemctl cat`, and a rollback becomes a SHA edit
plus `systemctl daemon-reload`. The unit runs the bare
`gha-fleet --dir /etc/gha-fleet serve`, whose default interval is
300 seconds; `--interval-seconds` is intentionally not in the unit.

`User=` and `Group=` are the dedicated `gha-fleet` system user, which needs
no login shell and no SSH key. The center does not need an SSH identity, SSH
alias, known_hosts entry, or `hosts/<host>/profiles` tree:
`serve` reads only the top-level `state_dir` and each host's
`instabox_machine_id`, `instabox_api_key_env`, `cli`, `config` and
`timeout_seconds` from the shared `fleet.toml`. The shared parser still
requires an `ssh` string, but `serve` never connects with it. Expected state
stays in the Mac git repository, and `serve` does not write to runner nodes.
With the default 300-second interval, `status --cached` reports the `last_ok`
age and marks a snapshot stale once it is more than 900 seconds old (three
periods).

`EnvironmentFile=/etc/gha-fleet/instabox.env` has no leading `-`,
so systemd refuses to start when the file is absent. systemd reads it as root
before dropping privileges. The file must define every environment variable
named by `instabox_api_key_env`; keys never belong in `fleet.toml`, the unit,
or this repository, and no sample env file is shipped. Its sibling
`EnvironmentFile=-/etc/gha-fleet/github.env` is optional and supplies only the
read-only F2 token. F2 adds a single worker with a 2 MiB stack and a bounded
poller cache; `jobs.json` stores the filtered list (at most 1000 jobs), so the
32 MiB unit cap is unchanged. `MemoryMax=32M`,
`Restart=on-failure`, `RestartSec=10s` and `StateDirectory=gha-fleet`
bound the loop; `StateDirectory` also makes the state directory writable under
`ProtectSystem=strict`.

### Center layout

| Path | Owner:group | Mode | Purpose |
|---|---|---|---|
| `/opt/gha-fleet/@SHA@/gha-fleet` | `root:root` | `0755` | Static release binary; parent directories are also root-owned and traversable. |
| `/usr/local/bin/gha-fleet` | `root:root` | `0755` | Installed copy of `deploy/gha-fleet-wrapper` after replacing `@SUDO@` and `@BIN@`; fixed command and privilege whitelist. |
| `/etc/systemd/system/gha-fleet.service` | `root:root` | `0644` | Installed copy of this template after replacing `@SHA@`. |
| `/etc/gha-fleet` | `root:gha-fleet` | `0750` | Config directory; no `hosts/` subtree is needed. |
| `/etc/gha-fleet/fleet.toml` | `root:gha-fleet` | `0640` | Shared host config; `state_dir` must be `/var/lib/gha-fleet`. |
| `/etc/gha-fleet/instabox.env` | `gha-fleet:gha-fleet` | `0600` | Required key material, created by the operator once deployment is authorized. |
| `/etc/gha-fleet/github.env` | `root:root` | `0600` | Optional read-only GitHub token for the F2 job view; absent means no GitHub requests. |
| `/var/lib/gha-fleet` | `gha-fleet:gha-fleet` | `0700` | `serve.lock`, `snapshots/`, `pending/`, `jobs.json`; created by `StateDirectory`. |

Runtime files under the state directory inherit `UMask=0077` and are normally
`0600`. Because the directory is `0700`, run `status --cached` as gha-fleet
or root (for example with `sudo -u gha-fleet`); an ordinary login
user cannot read the snapshots. The table is a deployment specification, not
evidence that any of it exists on the center: this change creates no user, key
file, center directory or installed unit, and the template is statically
validated only. A real systemd start and the measured 32 MiB resident set
remain deployment gates.
