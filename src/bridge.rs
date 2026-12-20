//! `faymail mcp --url URL`: a stdio MCP server for desktop assistants that
//! forwards each message to a FayMail server's /mcp with the key in
//! FAYMAIL_KEY. It writes only protocol messages to stdout.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub async fn run(url: &str) -> Result<()> {
    let base = url.trim_end_matches('/');
    ensure!(
        base.starts_with("https://")
            || base.starts_with("http://localhost")
            || base.starts_with("http://127.0.0.1"),
        "the URL must use https"
    );
    let endpoint = format!("{base}/mcp");
    let key = std::env::var("FAYMAIL_KEY").context("set FAYMAIL_KEY to a FayMail key")?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()?;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let id = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|m| m.get("id").cloned());
        let answer = match client
            .post(&endpoint)
            .bearer_auth(&key)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(line)
            .send()
            .await
        {
            Ok(res) if res.status() == reqwest::StatusCode::ACCEPTED => continue,
            Ok(res) if res.status().is_success() => res.text().await?,
            Ok(res) => {
                let status = res.status();
                let text = res.text().await.unwrap_or_default();
                eprintln!("FayMail answered {status}: {text}");
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    bail!("FAYMAIL_KEY was not accepted");
                }
                failure(id, &format!("FayMail answered {status}"))
            }
            Err(e) => {
                eprintln!("Cannot reach {endpoint}: {e}");
                failure(id, "cannot reach FayMail")
            }
        };
        // A request without an id needs no answer.
        if answer.is_empty() {
            continue;
        }
        out.write_all(answer.trim().as_bytes()).await?;
        out.write_all(b"\n").await?;
        out.flush().await?;
    }
    Ok(())
}

fn failure(id: Option<Value>, message: &str) -> String {
    match id {
        Some(id) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":message}}).to_string()
        }
        None => String::new(),
    }
}
