//! MCP tool definitions. Two namespaces:
//!  * `solidtime_*` — typed Solidtime reads and writes.
//!  * `activity_*` / `worklog_*` — read-only GitLab/Multica signals and glue.

mod batch;
pub mod cli;

use std::collections::BTreeMap;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{tool::ToolCallContext, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
        Implementation, ServerCapabilities, ServerConfig,
    },
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity;
use crate::err;
use crate::helpers::{data_array, entries_between, events_for_day};
use crate::ok;
use crate::solidtime::Solidtime;
use crate::timeutil as t;

const INSTRUCTIONS: &str = "Time logging against Solidtime, with GitLab/Multica activity as \
evidence. All dates are YYYY-MM-DD and times HH:MM in Europe/Oslo local time. Get project ids \
from the project list. To reconcile a day, use worklog_check_gaps or \
worklog_suggest_entries, then log with solidtime_create_entry. start_timer, stop_timer and \
create_entry change the user's timesheet: confirm times and project with the user first and \
never invent start/end times from activity spans.";

/// Compact generated input schemas: `Option<T>` becomes a plain scalar `type`
/// (optional fields are already absent from `required`; serde still accepts
/// an explicit null), and non-standard integer `format`s are dropped.
fn compact_schema(schema: &mut schemars::Schema) {
    schemars::transform::transform_subschemas(&mut compact_schema, schema);
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if object.get("default").is_some_and(Value::is_null) {
        object.remove("default");
    }
    if let Some(types) = object.get("type").and_then(Value::as_array).cloned() {
        let mut non_null: Vec<Value> = types.into_iter().filter(|t| t != "null").collect();
        let ty = if non_null.len() == 1 {
            non_null.remove(0)
        } else {
            Value::Array(non_null)
        };
        object.insert("type".into(), ty);
    }
    if object.get("type").is_some_and(|t| t == "integer") {
        object.remove("format");
    }
}

/// Keep the API's paginated records and navigation metadata together.
fn paginated_result(value: &Value, records_key: &str) -> Value {
    let mut result = json!({
        "pagination": {
            "links": value.get("links").cloned().unwrap_or(Value::Null),
            "meta": value.get("meta").cloned().unwrap_or(Value::Null),
        }
    });
    result[records_key] = json!(data_array(value));
    result
}

#[derive(Clone)]
pub struct WorklogMcp {
    client: Solidtime,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
struct EmptyParams {}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct DateParams {
    /// Oslo-local date (YYYY-MM-DD). Defaults to today when omitted.
    #[arg(long)]
    date: Option<String>,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct RangeParams {
    /// Inclusive start date (YYYY-MM-DD), Oslo-local.
    #[arg(long)]
    start_date: String,
    /// Inclusive end date (YYYY-MM-DD), Oslo-local.
    #[arg(long)]
    end_date: String,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct ListTasksParams {
    /// Project UUID from the project list; omit to list all visible tasks.
    #[arg(long)]
    project_id: Option<String>,
    /// 1-based page number; use pagination metadata to continue (default 1).
    #[arg(long)]
    page: Option<u32>,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct ListTagsParams {
    /// 1-based page number; use pagination metadata to continue (default 1).
    #[arg(long)]
    page: Option<u32>,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct StartTimerParams {
    /// Solidtime tag UUID (replaces the tag list when supplied).
    #[arg(long)]
    tag_id: Option<String>,
    /// Project UUID from the project list; omit for "No project".
    #[arg(long)]
    project_id: Option<String>,
    /// Task UUID from the task list (must belong to project_id).
    #[arg(long)]
    task_id: Option<String>,
    /// What was worked on.
    #[arg(long)]
    description: Option<String>,
    /// Billable flag (default true).
    #[arg(long, action = clap::ArgAction::Set)]
    billable: Option<bool>,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct CreateEntryParams {
    /// Solidtime tag UUID (replaces the tag list when supplied).
    #[arg(long)]
    tag_id: Option<String>,
    /// Oslo-local date (YYYY-MM-DD) for the block.
    #[arg(long)]
    date: String,
    /// Oslo-local start time (HH:MM).
    #[arg(long)]
    start: String,
    /// Oslo-local end time (HH:MM).
    #[arg(long)]
    end: String,
    /// Project UUID from the project list; omit for "No project".
    #[arg(long)]
    project_id: Option<String>,
    /// Task UUID from the task list (must belong to project_id).
    #[arg(long)]
    task_id: Option<String>,
    /// What was worked on.
    #[arg(long)]
    description: Option<String>,
    /// Billable flag (default true).
    #[arg(long, action = clap::ArgAction::Set)]
    billable: Option<bool>,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct UpdateEntryParams {
    /// Solidtime tag UUID (replaces the tag list when supplied).
    #[arg(long)]
    tag_id: Option<String>,
    /// Time entry UUID (the `id` from a day or range listing).
    #[arg(long)]
    entry_id: String,
    /// New project UUID from the project list.
    #[arg(long)]
    project_id: Option<String>,
    /// New task UUID from the task list; must belong to the entry's (new) project. Empty string clears it.
    #[arg(long)]
    task_id: Option<String>,
    /// New description. Empty string clears it.
    #[arg(long)]
    description: Option<String>,
    /// New billable flag.
    #[arg(long, action = clap::ArgAction::Set)]
    billable: Option<bool>,
    /// Oslo-local date (YYYY-MM-DD); required when start or end is given.
    #[arg(long)]
    date: Option<String>,
    /// New Oslo-local start time (HH:MM).
    #[arg(long)]
    start: Option<String>,
    /// New Oslo-local end time (HH:MM).
    #[arg(long)]
    end: Option<String>,
}

/// Build the PUT body for an entry update; only provided fields are sent.
fn update_body(p: &UpdateEntryParams) -> Result<Value, McpError> {
    let mut body = json!({});
    if let Some(tag) = &p.tag_id {
        body["tags"] = json!([tag]);
    }
    if let Some(project) = p.project_id.as_deref() {
        body["project_id"] = json!(project);
    }
    if let Some(task) = p.task_id.as_deref() {
        body["task_id"] = if task.is_empty() {
            Value::Null
        } else {
            json!(task)
        };
    }
    if let Some(description) = p.description.as_deref() {
        body["description"] = json!(description);
    }
    if let Some(billable) = p.billable {
        body["billable"] = json!(billable);
    }
    if p.start.is_some() || p.end.is_some() {
        let date = p
            .date
            .as_deref()
            .ok_or_else(|| err("date is required when changing start or end"))?;
        if let Some(start) = p.start.as_deref() {
            body["start"] = json!(t::fmt_utc(t::local_to_utc(date, start).map_err(err)?));
        }
        if let Some(end) = p.end.as_deref() {
            body["end"] = json!(t::fmt_utc(t::local_to_utc(date, end).map_err(err)?));
        }
    }
    if body.as_object().is_some_and(|o| o.is_empty()) {
        return Err(err("nothing to update: pass at least one field"));
    }
    Ok(body)
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct GitlabParams {
    /// Oslo-local date (YYYY-MM-DD) to filter events to. Defaults to today.
    #[arg(long)]
    date: Option<String>,
    /// Recent GitLab events to fetch before filtering to the day (default 100).
    #[arg(long)]
    per_page: Option<u32>,
    /// GitLab hostname (default git.paral.no).
    #[arg(long)]
    host: Option<String>,
}

#[derive(clap::Args, Debug, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = compact_schema)]
struct MulticaParams {
    /// Multica workspace UUID (default: the CLI's configured workspace).
    #[arg(long)]
    workspace_id: Option<String>,
    /// Max issues, 1-100 (default 20).
    #[arg(long)]
    limit: Option<u32>,
    /// Issues to skip; use next_offset from a previous call to page.
    #[arg(long)]
    offset: Option<u32>,
}

impl WorklogMcp {
    pub fn new(client: Solidtime) -> Self {
        Self { client }
    }

    /// Resolve an optional date argument to an Oslo-local date.
    fn resolve_date(&self, date: Option<&str>) -> Result<chrono::NaiveDate, McpError> {
        match date {
            Some(value) => t::parse_date(value).map_err(err),
            None => Ok(t::today_local()),
        }
    }

    fn host<'a>(&self, host: Option<&'a str>) -> &'a str {
        host.unwrap_or(activity::DEFAULT_GITLAB_HOST)
    }
}

#[tool_router]
impl WorklogMcp {
    #[tool(
        description = "Solidtime: return the authenticated user and their organization/member IDs. Use this first to confirm connectivity and IDs.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_whoami(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let memberships = self.client.memberships().await.map_err(err)?;
        let (org, member) = self.client.context().await.map_err(err)?;
        ok(json!({
            "memberships": memberships.get("data").cloned().unwrap_or(Value::Null),
            "organization_id": org,
            "member_id": member,
            "base_url": std::env::var("SOLIDTIME_BASE_URL")
                .unwrap_or_else(|_| "https://solidtime.paral.no".into()),
            "timezone": "Europe/Oslo",
        }))
    }

    #[tool(
        description = "Solidtime: list the organization's projects with id, name, client_id and archived flag. Use the `id` (UUID) when creating entries.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_list_projects(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let projects = self.client.projects().await.map_err(err)?;
        let rows: Vec<Value> = data_array(&projects)
            .iter()
            .map(|p| {
                json!({
                    "id": p.get("id").cloned().unwrap_or(Value::Null),
                    "name": p.get("name").cloned().unwrap_or(Value::Null),
                    "is_billable": p["is_billable"],
                    "client_id": p.get("client_id").cloned().unwrap_or(Value::Null),
                    "is_archived": p.get("is_archived").cloned().unwrap_or(json!(false)),
                })
            })
            .collect();
        ok(json!({ "projects": rows }))
    }

    #[tool(
        description = "Solidtime: list the organization's clients with id, name and archived flag.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_list_clients(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let clients = self.client.clients().await.map_err(err)?;
        let rows: Vec<Value> = data_array(&clients)
            .iter()
            .map(|c| {
                json!({
                    "id": c.get("id").cloned().unwrap_or(Value::Null),
                    "name": c.get("name").cloned().unwrap_or(Value::Null),
                    "is_archived": c.get("is_archived").cloned().unwrap_or(json!(false)),
                })
            })
            .collect();
        ok(json!({ "clients": rows }))
    }

    #[tool(
        description = "Solidtime: list visible organization tasks, optionally filtered by project UUID. Results are paginated; use the returned pagination metadata to request the next page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_list_tasks(
        &self,
        Parameters(p): Parameters<ListTasksParams>,
    ) -> Result<CallToolResult, McpError> {
        let tasks = self
            .client
            .tasks(p.project_id.as_deref(), p.page.unwrap_or(1).max(1))
            .await
            .map_err(err)?;
        ok(paginated_result(&tasks, "tasks"))
    }

    #[tool(
        description = "Solidtime: list organization tags. Results are paginated; use the returned pagination metadata to request the next page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_list_tags(
        &self,
        Parameters(p): Parameters<ListTagsParams>,
    ) -> Result<CallToolResult, McpError> {
        let tags = self
            .client
            .tags(p.page.unwrap_or(1).max(1))
            .await
            .map_err(err)?;
        ok(paginated_result(&tags, "tags"))
    }

    #[tool(
        description = "Solidtime: list time entries for a single Oslo-local day (YYYY-MM-DD, defaults to today), with Oslo-local times, project names, descriptions and the day total.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_list_entries(
        &self,
        Parameters(p): Parameters<DateParams>,
    ) -> Result<CallToolResult, McpError> {
        let date = self.resolve_date(p.date.as_deref())?;
        ok(entries_between(&self.client, date, date).await?)
    }

    #[tool(
        description = "Solidtime: list time entries across an inclusive Oslo-local date range (start_date..end_date) with per-day totals.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_list_entries_range(
        &self,
        Parameters(p): Parameters<RangeParams>,
    ) -> Result<CallToolResult, McpError> {
        let from = t::parse_date(&p.start_date).map_err(err)?;
        let to = t::parse_date(&p.end_date).map_err(err)?;
        ok(entries_between(&self.client, from, to).await?)
    }

    #[tool(
        description = "Solidtime: return the currently running time entry, or running=false when no timer is active.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_get_active_timer(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        match self.client.active().await.map_err(err)? {
            Some(entry) => ok(json!({ "running": true, "entry": entry })),
            None => ok(json!({ "running": false, "entry": null })),
        }
    }

    #[tool(
        description = "Solidtime: start a running timer now. Optional project_id and description. Fails if a timer is already running (stop it first).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn solidtime_start_timer(
        &self,
        Parameters(p): Parameters<StartTimerParams>,
    ) -> Result<CallToolResult, McpError> {
        if self.client.active().await.map_err(err)?.is_some() {
            return Err(err("a timer is already running; stop it first"));
        }
        let now = chrono::Utc::now();
        let entry = self
            .client
            .create_entry(
                p.project_id.as_deref().unwrap_or(""),
                p.task_id.as_deref().unwrap_or(""),
                &t::fmt_utc(now),
                None,
                p.description.as_deref().unwrap_or(""),
                p.billable.unwrap_or(true),
                p.tag_id.as_deref(),
            )
            .await
            .map_err(err)?;
        ok(json!({ "started": true, "start_local": t::fmt_local_hm(now), "entry": entry }))
    }

    #[tool(
        description = "Solidtime: stop the running timer by setting its end to now. Errors if no timer is running.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn solidtime_stop_timer(
        &self,
        Parameters(_): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(entry) = self.client.active().await.map_err(err)? else {
            return Err(err("no timer is running"));
        };
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| err("active entry has no id"))?;
        let now = chrono::Utc::now();
        let updated = self
            .client
            .set_end(id, &t::fmt_utc(now))
            .await
            .map_err(err)?;
        ok(
            json!({ "stopped": true, "id": id, "end_local": t::fmt_local_hm(now), "entry": updated }),
        )
    }

    #[tool(
        description = "Solidtime: create a completed time entry from Oslo-local date + start + end (HH:MM). Converts to UTC automatically. Provide project_id and description when known.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn solidtime_create_entry(
        &self,
        Parameters(p): Parameters<CreateEntryParams>,
    ) -> Result<CallToolResult, McpError> {
        let start = t::local_to_utc(&p.date, &p.start).map_err(err)?;
        let end = t::local_to_utc(&p.date, &p.end).map_err(err)?;
        if end <= start {
            return Err(err("end must be after start (same-day block)"));
        }
        let entry = self
            .client
            .create_entry(
                p.project_id.as_deref().unwrap_or(""),
                p.task_id.as_deref().unwrap_or(""),
                &t::fmt_utc(start),
                Some(&t::fmt_utc(end)),
                p.description.as_deref().unwrap_or(""),
                p.billable.unwrap_or(true),
                p.tag_id.as_deref(),
            )
            .await
            .map_err(err)?;
        ok(json!({
            "created": true,
            "date": p.date,
            "start_local": p.start,
            "end_local": p.end,
            "hours": t::hours((end - start).num_seconds()),
            "entry": entry,
        }))
    }

    #[tool(
        description = "Solidtime: update an existing time entry by id. Only the fields you pass change: project_id, task_id, description, billable, and/or start/end (Oslo-local HH:MM with date). Use it to move entries between projects/tasks.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn solidtime_update_entry(
        &self,
        Parameters(p): Parameters<UpdateEntryParams>,
    ) -> Result<CallToolResult, McpError> {
        let body = update_body(&p)?;
        let updated = self
            .client
            .update_entry(&p.entry_id, &body)
            .await
            .map_err(err)?;
        let projects = self.client.projects().await.map_err(err)?;
        let index = crate::helpers::project_index(&projects);
        let data = updated.get("data").cloned().unwrap_or(updated);
        ok(json!({
            "updated": true,
            "sent": body,
            "entry": crate::helpers::shape_entry(&data, &index),
        }))
    }

    #[tool(
        description = "Solidtime: summarise the Oslo-local week (Monday–Sunday) containing the given date (defaults to today): per-day and per-project totals plus the week total.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn solidtime_week_summary(
        &self,
        Parameters(p): Parameters<DateParams>,
    ) -> Result<CallToolResult, McpError> {
        let date = self.resolve_date(p.date.as_deref())?;
        let (monday, sunday) = t::week_bounds(date);
        let result = entries_between(&self.client, monday, sunday).await?;
        let mut by_project: BTreeMap<String, i64> = BTreeMap::new();
        if let Some(entries) = result.get("entries").and_then(Value::as_array) {
            for entry in entries {
                let name = entry
                    .get("project")
                    .and_then(Value::as_str)
                    .unwrap_or("(unknown)")
                    .to_string();
                *by_project.entry(name).or_default() += entry
                    .get("duration_seconds")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
            }
        }
        let projects: Vec<Value> = by_project
            .iter()
            .map(|(name, seconds)| json!({ "project": name, "hours": t::hours(*seconds) }))
            .collect();
        ok(json!({
            "week_start": monday.to_string(),
            "week_end": sunday.to_string(),
            "total_hours": result["total_hours"].clone(),
            "by_day": result["daily"].clone(),
            "by_project": projects,
        }))
    }

    #[tool(
        description = "Activity: recent GitLab events (read-only, via the authenticated glab CLI), filtered to one Oslo-local day (defaults to today), with project paths resolved.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn activity_gitlab(
        &self,
        Parameters(p): Parameters<GitlabParams>,
    ) -> Result<CallToolResult, McpError> {
        let date = self.resolve_date(p.date.as_deref())?;
        let host = self.host(p.host.as_deref());
        let events = events_for_day(date, host, p.per_page.unwrap_or(100)).await?;
        ok(
            json!({ "date": date.to_string(), "host": host, "count": events.len(), "events": events }),
        )
    }

    #[tool(
        description = "Activity: list Multica issues (read-only, via the multica CLI). Long text fields are shortened; page with offset/next_offset.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn activity_multica(
        &self,
        Parameters(p): Parameters<MulticaParams>,
    ) -> Result<CallToolResult, McpError> {
        let workspace = p.workspace_id.unwrap_or_default();
        let limit = p.limit.unwrap_or(20).clamp(1, 100);
        let offset = p.offset.unwrap_or(0);
        let value = activity::multica_issues(&workspace, limit, offset)
            .await
            .map_err(err)?;
        ok(activity::compact_issue_page(value, limit, offset))
    }

    #[tool(
        description = "Glue: for one Oslo-local day, show logged Solidtime entries next to that day's GitLab activity, and flag GitLab events whose title/project does not appear in any logged description — i.e. work that may not be logged yet.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn worklog_check_gaps(
        &self,
        Parameters(p): Parameters<GitlabParams>,
    ) -> Result<CallToolResult, McpError> {
        let date = self.resolve_date(p.date.as_deref())?;
        let host = self.host(p.host.as_deref());
        let logged = entries_between(&self.client, date, date).await?;
        let events = events_for_day(date, host, p.per_page.unwrap_or(100)).await?;

        let haystack = logged
            .get("entries")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| e.get("description").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_lowercase()
            })
            .unwrap_or_default();

        let unlogged: Vec<Value> = events
            .iter()
            .filter(|event| {
                let title = event.get("title").and_then(Value::as_str).unwrap_or("");
                let project = event.get("project").and_then(Value::as_str).unwrap_or("");
                !title.is_empty()
                    && !haystack.contains(&title.to_lowercase())
                    && (project.is_empty() || !haystack.contains(&project.to_lowercase()))
            })
            .cloned()
            .collect();

        ok(json!({
            "date": date.to_string(),
            "logged_total_hours": logged["total_hours"].clone(),
            "logged_entries": logged["entries"].clone(),
            "gitlab_event_count": events.len(),
            "possibly_unlogged": unlogged,
        }))
    }

    #[tool(
        description = "Glue: suggest candidate work blocks for one Oslo-local day by grouping that day's GitLab activity by project. Does NOT invent exact start/end times — it reports each project's activity time span and titles so a human or agent can decide the real block.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn worklog_suggest_entries(
        &self,
        Parameters(p): Parameters<GitlabParams>,
    ) -> Result<CallToolResult, McpError> {
        let date = self.resolve_date(p.date.as_deref())?;
        let host = self.host(p.host.as_deref());
        let events = events_for_day(date, host, p.per_page.unwrap_or(100)).await?;

        let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for event in events {
            let project = event
                .get("project")
                .and_then(Value::as_str)
                .unwrap_or("(unknown)")
                .to_string();
            groups.entry(project).or_default().push(event);
        }

        let suggestions: Vec<Value> = groups
            .iter()
            .map(|(project, items)| {
                let times: Vec<&str> = items
                    .iter()
                    .filter_map(|e| e.get("time_local").and_then(Value::as_str))
                    .collect();
                let first = times.first().copied().unwrap_or("");
                let last = times.last().copied().unwrap_or("");
                let titles: Vec<String> = items
                    .iter()
                    .filter_map(|e| e.get("title").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                json!({
                    "project": project,
                    "activity_first_local": first,
                    "activity_last_local": last,
                    "event_count": items.len(),
                    "titles": titles,
                    "note": "Activity span is NOT a worked block; confirm real start/end before logging.",
                })
            })
            .collect();

        ok(json!({ "date": date.to_string(), "suggestions": suggestions }))
    }
}

#[tool_handler]
impl ServerHandler for WorklogMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("worklog", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    /// Route the call, turning tool failures into `isError: true` results so the
    /// model sees the message (e.g. "a timer is already running"). Unknown tools
    /// and argument deserialization errors stay protocol errors.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tcc = ToolCallContext::new(self, request, context);
        match Self::tool_router().call(tcc).await {
            Err(e) if e.code == ErrorCode::INTERNAL_ERROR => Ok(tool_error(e).into()),
            other => other,
        }
    }
}

fn tool_error(e: McpError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!("error: {}", e.message))])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_params_render_as_scalar_types() {
        let schema = rmcp::handler::server::common::schema_for_input::<Parameters<MulticaParams>>()
            .expect("schema");
        let limit = &schema["properties"]["limit"];
        assert_eq!(limit["type"], "integer");
        assert!(limit.get("format").is_none());
        assert_eq!(schema["properties"]["workspace_id"]["type"], "string");
        let p: MulticaParams = serde_json::from_value(json!({ "limit": null })).unwrap();
        assert!(p.limit.is_none());
    }

    #[test]
    fn paginated_results_keep_records_and_navigation_metadata() {
        let value = json!({
            "data": [{ "id": "task-1", "name": "Review" }],
            "links": { "next": "?page=2" },
            "meta": { "current_page": 1, "last_page": 2 }
        });
        let result = paginated_result(&value, "tasks");
        assert_eq!(result["tasks"][0]["id"], "task-1");
        assert_eq!(result["pagination"]["links"]["next"], "?page=2");
        assert_eq!(result["pagination"]["meta"]["last_page"], 2);
    }

    #[test]
    fn paginated_results_handle_missing_api_metadata() {
        let result = paginated_result(&json!({ "data": [] }), "tags");
        assert_eq!(result["tags"], json!([]));
        assert!(result["pagination"]["links"].is_null());
        assert!(result["pagination"]["meta"].is_null());
    }

    #[test]
    fn new_tool_params_render_optional_fields_as_scalars() {
        let tasks_schema =
            rmcp::handler::server::common::schema_for_input::<Parameters<ListTasksParams>>()
                .expect("task schema");
        assert_eq!(tasks_schema["properties"]["page"]["type"], "integer");
        assert_eq!(tasks_schema["properties"]["project_id"]["type"], "string");
        let tags_schema =
            rmcp::handler::server::common::schema_for_input::<Parameters<ListTagsParams>>()
                .expect("tag schema");
        assert_eq!(tags_schema["properties"]["page"]["type"], "integer");
    }

    #[test]
    fn update_body_sends_only_given_fields() {
        let p = UpdateEntryParams {
            entry_id: "e".into(),
            tag_id: None,
            project_id: Some("p".into()),
            task_id: Some("t".into()),
            description: None,
            billable: None,
            date: None,
            start: None,
            end: None,
        };
        let body = update_body(&p).unwrap();
        assert_eq!(body, json!({"project_id": "p", "task_id": "t"}));
    }

    #[test]
    fn update_body_converts_times_and_requires_date() {
        let mut p = UpdateEntryParams {
            entry_id: "e".into(),
            tag_id: None,
            project_id: None,
            task_id: Some(String::new()),
            description: None,
            billable: None,
            date: None,
            start: Some("10:00".into()),
            end: None,
        };
        assert!(update_body(&p).is_err());
        p.date = Some("2026-11-02".into());
        let body = update_body(&p).unwrap();
        assert_eq!(body["start"], "2026-11-02T09:00:00Z");
        assert!(body["task_id"].is_null());
    }

    #[test]
    fn tool_failures_become_error_results() {
        let result = tool_error(err("a timer is already running; stop it first"));
        assert_eq!(result.is_error, Some(true));
        assert!(
            serde_json::to_string(&result.content)
                .unwrap()
                .contains("already running")
        );
    }

    #[test]
    fn write_tools_are_annotated_as_non_read_only() {
        let tools = WorklogMcp::tool_router().list_all();
        for tool in &tools {
            let annotations = tool.annotations.as_ref().expect("annotations");
            let writes = matches!(
                tool.name.as_ref(),
                "solidtime_start_timer"
                    | "solidtime_stop_timer"
                    | "solidtime_create_entry"
                    | "solidtime_update_entry"
            );
            assert_eq!(annotations.read_only_hint, Some(!writes), "{}", tool.name);
        }
        assert_eq!(tools.len(), 17);
    }
}
