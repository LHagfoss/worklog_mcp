use std::process::{Command, Output};

fn run(args: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_worklog"))
        .args(args.split_whitespace())
        .env("WORKLOG_ENV_FILE", "/nonexistent/worklog-tests")
        .env("SOLIDTIME_BASE_URL", "http://127.0.0.1:1")
        .output()
        .unwrap()
}

#[test]
fn writes_preview_offline() {
    for args in [
        "start",
        "stop",
        "create --date 2026-12-21 --start 08:00 --end 11:30",
        "update --entry-id example --billable false",
    ] {
        let out = run(args);
        assert!(out.status.success(), "{:?}", out);
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["preview"], args.split_whitespace().next().unwrap());
        if args.starts_with("update") {
            assert_eq!(result["fields"]["billable"], false);
        }
    }
}
#[test]
fn invalid_blocks_fail_before_writing() {
    for args in [
        "create --date 2026-12-21 --start 12:00 --end 11:30",
        "update --entry-id example --start 10:00",
        "update --entry-id example",
    ] {
        let out = run(args);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("WORKLOG_ENV_FILE"));
    }
}
#[test]
fn help_and_usage() {
    assert!(run("--help").status.success());
    assert_eq!(run("create").status.code(), Some(2));
    assert_eq!(run("day --confirm").status.code(), Some(2));
}

#[test]
fn tags_preview_without_credentials() {
    for args in [
        "start --tag-id example",
        "create --date 2025-01-02 --start 08:00 --end 09:00 --tag-id example",
        "update --entry-id e --tag-id example",
    ] {
        let out = run(args);
        assert!(out.status.success(), "{out:?}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["fields"]["tag_id"], "example");
    }
}
