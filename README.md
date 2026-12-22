# worklog

Rust CLI for Solidtime and GitLab/Multica activity. Run `cargo install --locked --path . --bin worklog` or use `cargo run -- day`. Set `SOLIDTIME_API_KEY` or point `WORKLOG_ENV_FILE` to a trusted dotenv file containing `TOKEN`. The CLI defaults to `~/.config/worklog/.env`. Exported variables take precedence.

```sh
worklog day --date 2026-12-21
worklog range --start-date 2026-12-14 --end-date 2026-12-21
worklog week --json
worklog projects
worklog tasks --project-id "$PROJECT"
worklog gaps --date 2026-12-21
worklog create --date 2026-12-21 --start 08:00 --end 11:30 --project-id "$PROJECT" --description Review
```

Times use Europe/Oslo. Piping returns JSON. Use `worklog --help` for all commands. The individual write commands (`create`, `update`, `start`, `stop`) preview locally until you add `--confirm`. A preview does not check server permissions or existing entries. Overlapping entries count separately.

Use `--tag-id UUID` on `start`, `create` and `update`. On update this replaces the tag list. Day and range JSON include tag IDs. `projects` includes the project's billable default.

## Day batches

Use a private JSON file outside the repository. Replace sample IDs with live values from `projects`, `tasks` and `tags`.

```json
{
  "date": "2026-11-19",
  "entries": [
    {"start":"08:00", "end":"09:30", "project_id":"project-uuid", "task_id":"task-uuid",
     "tag_id":"tag-uuid", "billable":false, "description":"Reviewed deployment configuration"}
  ],
  "update": [],
  "delete": []
}
```

`worklog batch day.json` reads Solidtime and previews all changes, overlap details and resulting elapsed, logged and billable hours. Each block requires explicit billing and one tag. Omit task for no task. An update is an object with `was` (a full row from `worklog day --date DATE --json` under `entries`) and `replacement` (a full new block). For deletion, put the original day row directly into `delete`.

Review before running `worklog batch day.json --confirm`. Conflicts with existing or proposed blocks require `--allow-overlap`. Matching intervals on the same project and task are rejected even with that flag. The CLI rechecks original entries, writes a snapshot to `~/.config/worklog/backups/`, then creates, updates and deletes sequentially. These calls are not atomic. Re-read the day after success or failure and reconcile before retrying.

## Agent-led sync

`worklog sync` fetches `origin/development` in `~/code/paral/skillz` (override with `--repo PATH`) without checking out or merging. It lists skill changes since the local Git ref `refs/worklog/reviewed`, or all skill files on first use. The worklog skill compares those commits and records the reviewed revision after review. Sync needs Git access only. It never updates the installed skill or CLI itself.

## Optional MCP server

Run `cargo run --bin worklog_mcp` for the existing stdio interface.

A local stdio [MCP](https://modelcontextprotocol.io) server for time logging.

It exposes **typed tools** over the [Solidtime](https://solidtime.io) REST API
(Solidtime has no official MCP), plus read-only GitLab/Multica activity signals
and glue tools that help reconcile logged hours with real work.

Written in Rust with [`rmcp`](https://crates.io/crates/rmcp), matching the
pattern of the other local `*_mcp` servers.

## Tools

### Solidtime

| Tool | Description |
| --- | --- |
| `solidtime_whoami` | Authenticated user + organization/member IDs (connectivity check). |
| `solidtime_list_projects` | Projects with id, name, client_id, archived flag. |
| `solidtime_list_clients` | Clients with id, name, archived flag. |
| `solidtime_list_tasks` | Visible tasks, optionally filtered by project UUID; paginated. |
| `solidtime_list_tags` | Organization tags; paginated. |
| `solidtime_list_entries` | Time entries for one Oslo-local day (defaults to today). |
| `solidtime_list_entries_range` | Time entries across an inclusive Oslo-local date range. |
| `solidtime_get_active_timer` | The currently running entry, if any. |
| `solidtime_start_timer` | Start a running timer now (fails if one is already running). |
| `solidtime_stop_timer` | Stop the running timer by setting its end to now. |
| `solidtime_create_entry` | Create a completed entry from a local date + start/end times. |
| `solidtime_update_entry` | Change selected fields of an existing entry. |
| `solidtime_week_summary` | Per-day and per-project totals for the week containing a date. |

### Activity (read-only)

| Tool | Description |
| --- | --- |
| `activity_gitlab` | Recent GitLab events for one day, via the authenticated `glab` CLI. |
| `activity_multica` | Multica issues, via the authenticated `multica` CLI. |

### Glue

| Tool | Description |
| --- | --- |
| `worklog_check_gaps` | Logged entries vs. that day's GitLab activity; flags work that may not be logged. |
| `worklog_suggest_entries` | Groups a day's GitLab activity by project as candidate blocks (never invents times). |

## Time handling

All input and output times are **Europe/Oslo local**. The Solidtime API requires
UTC ISO-8601, and every conversion goes through `src/timeutil.rs` — offsets are
never hand-computed. Daylight-saving transitions are handled. Task and tag reads
return the current API page together with its pagination links and metadata.

## Configuration

### Environment

| Variable | Required | Purpose |
| --- | --- | --- |
| `SOLIDTIME_API_KEY` | yes* | Solidtime API token. |
| `SOLIDTIME_TOKEN` / `TOKEN` | fallback | Alternative token names. |
| `SOLIDTIME_BASE_URL` | no | Defaults to `https://solidtime.paral.no`. |
| `WORKLOG_ENV_FILE` | no | Path to a `.env` file to load when the token is not already in the shell environment. |
| `MULTICA_WORKSPACE_ID` | no | Workspace for `activity_multica`; defaults to the CLI's configured workspace. |

\* A token must be available as a shell variable, or via the file named by
`WORKLOG_ENV_FILE`. The server exits with a clear message if neither is set.

Activity tools shell out to `glab` and `multica`; make sure both are installed
and authenticated for the relevant hosts.

### Registering with RustCode

Add to `~/.config/rustcode/config.toml`:

```toml
[[mcp_servers]]
name = "worklog"
command = "/Users/lagos/code/worklog_mcp/target/release/worklog_mcp"
args = []
enabled = true
always_include = false

[mcp_servers.env]
SOLIDTIME_BASE_URL = "https://solidtime.paral.no"
WORKLOG_ENV_FILE = "/path/to/.env"   # a file containing TOKEN=...
```

## Build

```sh
cargo build --release
cargo test
```

The binary is written to `target/release/worklog_mcp` and speaks MCP over stdio.

## Layout

```
src/
  main.rs       # entrypoint, env loading, server bootstrap
  tools.rs      # MCP tool definitions (@tool_router)
  solidtime.rs  # Solidtime REST client
  activity.rs   # glab / multica read-only wrappers
  helpers.rs    # payload shaping into Oslo-local JSON
  timeutil.rs   # Europe/Oslo <-> UTC conversions
```
