#[tokio::main]
async fn main() -> anyhow::Result<()> {
    worklog_mcp::serve().await
}
