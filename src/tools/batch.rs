//! Preview a whole Oslo day against live Solidtime data before any write.
use super::{Solidtime, t};
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Day {
    date: String,
    #[serde(default)]
    entries: Vec<Block>,
    #[serde(default)]
    update: Vec<Edit>,
    #[serde(default)]
    delete: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    was: Value,
    replacement: Block,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Block {
    start: String,
    end: String,
    project_id: String,
    task_id: Option<String>,
    tag_id: String,
    billable: bool,
    description: String,
}

impl Block {
    fn body(&self, date: &str) -> Result<Value> {
        let start = t::local_to_utc(date, &self.start)?;
        let end = t::local_to_utc(date, &self.end)?;
        ensure!(
            end > start && end <= Utc::now(),
            "expected a completed, positive interval on {date}"
        );
        ensure!(!self.description.trim().is_empty(), "missing description");
        Ok(json!({"start": t::fmt_utc(start), "end": t::fmt_utc(end),
            "project_id":self.project_id, "task_id":self.task_id, "tags":[self.tag_id],
            "billable":self.billable, "description":self.description}))
    }
}

fn rows(v: &Value) -> Result<&Vec<Value>> {
    v["data"].as_array().context("invalid Solidtime list")
}

fn more(v: &Value) -> bool {
    v["links"]["next"].is_string()
        || v["meta"]["current_page"].as_u64().unwrap_or(1)
            < v["meta"]["last_page"].as_u64().unwrap_or(1)
}

async fn validate_ids(api: &Solidtime, day: &Day, projects: &Value) -> Result<()> {
    let mut tags = HashSet::new();
    let mut tasks = HashSet::new();
    for b in day
        .entries
        .iter()
        .chain(day.update.iter().map(|e| &e.replacement))
    {
        ensure!(
            rows(projects)?
                .iter()
                .any(|p| p["id"] == b.project_id && p["is_archived"] != true),
            "unknown or archived project {}",
            b.project_id
        );
        tags.insert(b.tag_id.as_str());
        if let Some(id) = &b.task_id {
            tasks.insert((b.project_id.clone(), id.clone()));
        }
    }
    for page in 1.. {
        if tags.is_empty() {
            break;
        }
        let list = api.tags(page).await?;
        for tag in rows(&list)? {
            if let Some(id) = tag["id"].as_str() {
                tags.remove(id);
            }
        }
        if !more(&list) {
            break;
        }
    }
    ensure!(tags.is_empty(), "unknown tags {tags:?}");
    for page in 1.. {
        if tasks.is_empty() {
            break;
        }
        let list = api.tasks(None, page).await?;
        for task in rows(&list)? {
            if let (Some(p), Some(id)) = (task["project_id"].as_str(), task["id"].as_str()) {
                tasks.remove(&(p.to_owned(), id.to_owned()));
            }
        }
        if !more(&list) {
            break;
        }
    }
    ensure!(
        tasks.is_empty(),
        "unknown tasks or project mismatch {tasks:?}"
    );
    Ok(())
}

fn check_snapshot<'a>(
    was: &'a Value,
    live: &[Value],
    touched: &mut HashSet<String>,
) -> Result<&'a str> {
    let id = was["id"]
        .as_str()
        .context("expected a worklog day entry with id")?;
    ensure!(touched.insert(id.to_owned()), "two changes to {id}");
    let row = live
        .iter()
        .find(|r| r["id"] == id)
        .context("entry missing from day")?;
    ensure!(!row["end"].is_null(), "use stop for a running timer");
    let current = crate::helpers::shape_entry(row, &Default::default());
    for k in [
        "start_utc",
        "end_utc",
        "description",
        "project_id",
        "task_id",
        "tags",
        "billable",
    ] {
        ensure!(
            was.get(k) == current.get(k),
            "entry {id} changed or missing {k}, refresh the day"
        );
    }
    Ok(id)
}

// Include existing entries in the day totals. Only flag conflicts involving a proposed change.
fn summary(kept: &[&Value], proposed: &[Value]) -> Result<Value> {
    let mut spans: Vec<(_, _, &Value)> = Vec::new();
    let mut overlaps = Vec::new();
    let mut total = 0;
    let mut billable = 0;
    for (i, row) in kept.iter().copied().chain(proposed).enumerate() {
        let start = t::parse_utc(row["start"].as_str().context("missing start")?)?;
        let end = t::parse_utc(
            row["end"]
                .as_str()
                .context("day has a running timer, reconcile it first")?,
        )?;
        ensure!(end > start, "invalid interval");
        let seconds = (end - start).num_seconds();
        total += seconds;
        if row["billable"] == true {
            billable += seconds;
        }
        if i >= kept.len() {
            for &(a, b, other) in &spans {
                if start < b && a < end {
                    ensure!(
                        start != a
                            || end != b
                            || row["project_id"] != other["project_id"]
                            || row["task_id"] != other["task_id"],
                        "duplicate interval on the same project and task at {}",
                        t::fmt_local_hm(start)
                    );
                    overlaps.push(json!({"start":t::fmt_local_hm(start.max(a)), "end":t::fmt_local_hm(end.min(b)),
                        "descriptions":[other["description"],row["description"]]}));
                }
            }
        }
        spans.push((start, end, row));
    }
    spans.sort_by_key(|s| s.0);
    let mut elapsed = 0;
    let mut last = None;
    for (a, b, _) in spans {
        let from = last.unwrap_or(a).max(a);
        elapsed += (b - from).num_seconds().max(0);
        last = Some(from.max(b));
    }
    Ok(
        json!({"logged_hours":t::hours(total),"elapsed_hours":t::hours(elapsed),
        "billable_hours":t::hours(billable),"overlaps":overlaps}),
    )
}

fn backup(date: chrono::NaiveDate, live: &[Value]) -> Result<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("HOME").context("HOME not set")?)
        .join(".config/worklog/backups");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!(
        "{date}-{}.json",
        Utc::now().format("%Y%m%dT%H%M%S%.9fZ")
    ));
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.create_new(true).write(true).open(&path)?;
    file.write_all(&serde_json::to_vec_pretty(live)?)?;
    file.sync_all()?;
    Ok(path)
}

pub(super) async fn run(
    api: &Solidtime,
    file: &Path,
    confirm: bool,
    allow_overlap: bool,
) -> Result<Value> {
    let day: Day = serde_json::from_slice(&fs::read(file).context("cannot read day file")?)?;
    let date = t::parse_date(&day.date)?;
    ensure!(
        !day.entries.is_empty() || !day.update.is_empty() || !day.delete.is_empty(),
        "empty day plan"
    );
    let proposed = day
        .entries
        .iter()
        .chain(day.update.iter().map(|e| &e.replacement))
        .map(|b| b.body(&day.date))
        .collect::<Result<Vec<_>>>()?;
    let projects = api.projects().await?;
    validate_ids(api, &day, &projects).await?;
    let data = api
        .time_entries(
            &t::fmt_utc(t::day_start_utc(date)),
            &t::fmt_utc(t::day_end_utc(date)),
        )
        .await?;
    ensure!(!more(&data), "incomplete day list, refusing to apply");
    let live = rows(&data)?;
    let mut touched = HashSet::new();
    for was in day.update.iter().map(|e| &e.was).chain(&day.delete) {
        check_snapshot(was, live, &mut touched)?;
    }
    let kept = live
        .iter()
        .filter(|r| !touched.contains(r["id"].as_str().unwrap_or("")))
        .collect::<Vec<_>>();
    let totals = summary(&kept, &proposed)?;
    let (new, replacements) = proposed.split_at(day.entries.len());
    let index = crate::helpers::project_index(&projects);
    let preview = |body: &Value| {
        let mut item = body.clone();
        let local = crate::helpers::shape_entry(body, &index);
        for field in ["project", "start_local", "end_local"] {
            item[field] = local[field].clone();
        }
        item
    };
    let adds = new.iter().map(preview).collect::<Vec<_>>();
    let edits = day
        .update
        .iter()
        .zip(replacements)
        .map(|(e, b)| json!({"was":e.was,"replacement":preview(b)}))
        .collect::<Vec<_>>();
    let mut output = json!({"date":day.date,"preview":!confirm,"summary":totals,"add":adds,"update":edits,"delete":day.delete});
    if confirm {
        ensure!(
            allow_overlap || totals["overlaps"] == json!([]),
            "review overlapping entries before using --allow-overlap"
        );
        let path = backup(date, live)?;
        output["backup"] = json!(path);
        let recovery = || {
            format!(
                "check the day before retrying, backup at {}",
                path.display()
            )
        };
        for body in new {
            api.post_entry(body.clone()).await.with_context(recovery)?;
        }
        for (e, body) in day.update.iter().zip(replacements) {
            api.update_entry(e.was["id"].as_str().unwrap(), body)
                .await
                .with_context(recovery)?;
        }
        for was in day.delete {
            api.delete_entry(was["id"].as_str().unwrap())
                .await
                .with_context(recovery)?;
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Value {
        json!({"id":"example","start":"2025-01-02T07:00:00Z","end":"2025-01-02T09:00:00Z",
            "project_id":"p","task_id":null,"tags":["t"],"billable":false,"description":"Review"})
    }

    #[test]
    fn overlaps_count_elapsed_once_and_reject_reworded_duplicates() {
        let existing = row();
        let mut next = row();
        next["description"] = json!("Rephrased");
        assert!(summary(&[&existing], &[next.clone()]).is_err());
        next["start"] = json!("2025-01-02T08:00:00Z");
        next["end"] = json!("2025-01-02T10:00:00Z");
        next["billable"] = json!(true);
        let result = summary(&[&existing], &[next]).unwrap();
        assert_eq!(result["logged_hours"], 4.0);
        assert_eq!(result["elapsed_hours"], 3.0);
        assert_eq!(result["billable_hours"], 2.0);
        assert_eq!(result["overlaps"][0]["start"], "09:00");
    }

    #[test]
    fn stale_fields_and_repeated_edits_fail() {
        let live = [row()];
        let was = crate::helpers::shape_entry(&live[0], &Default::default());
        let mut touched = HashSet::new();
        assert!(check_snapshot(&was, &live, &mut touched).is_ok());
        assert!(check_snapshot(&was, &live, &mut touched).is_err());
        for field in [
            "start_utc",
            "end_utc",
            "tags",
            "task_id",
            "project_id",
            "billable",
            "description",
        ] {
            let mut stale = was.clone();
            stale[field] = json!("changed");
            assert!(check_snapshot(&stale, &live, &mut HashSet::new()).is_err());
        }
    }

    #[test]
    fn batch_requires_explicit_billing_and_a_past_interval() {
        let mut raw = json!({"start":"09:00","end":"10:00","project_id":"p","tag_id":"t","description":"work"});
        assert!(serde_json::from_value::<Block>(raw.clone()).is_err());
        raw["billable"] = json!(false);
        let mut block: Block = serde_json::from_value(raw).unwrap();
        assert!(block.body("2999-01-01").is_err());
        let body = block.body("2025-01-02").unwrap();
        assert_eq!(body["billable"], false);
        assert_eq!(body["tags"], json!(["t"]));
        assert_eq!(body["start"], "2025-01-02T08:00:00Z");
        block.end = "08:00".into();
        assert!(block.body("2025-01-02").is_err());
    }
}
