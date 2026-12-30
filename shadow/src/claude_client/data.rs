//! The dashboard's data with this machine's key, through the pool's gateway: for a machine that
//! knows only the pool's public name, where the dashboard itself asks for a sign-in. The splitter
//! reads the advice so, and agents run `pool work`, a launcher that never shows them the key.

use std::path::Path;
use std::time::Duration;

use pools_gateway::DASHBOARD_DATA;

use super::bridge::Settings;

/// `/api/<name>` of the dashboard. A refused key is `PermissionDenied`.
pub(super) async fn read(profile: &Path, name: &str) -> std::io::Result<Vec<u8>> {
    let key = Settings::read(profile)?.key(profile);
    let path = format!("/v1/agent-pools/dashboard/{name}");
    let (status, bytes) = super::models::pool_call(profile, &key, reqwest::Method::GET, &path, None, 16 * 1024 * 1024, Duration::from_secs(30)).await?;
    match status {
        200 => Ok(bytes),
        401 | 403 | 429 => Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("the pool answered HTTP {status}"))),
        _ => Err(std::io::Error::other(format!("the pool answered HTTP {status}"))),
    }
}

/// `pool-data <client-dir> <name>`: prints it.
pub async fn command(args: &[String]) -> std::io::Result<()> {
    let [profile, name] = args else { return Err(usage()) };
    if !DASHBOARD_DATA.contains(&name.as_str()) {
        return Err(usage());
    }
    let bytes = read(&std::path::absolute(profile)?, name).await?;
    std::io::Write::write_all(&mut std::io::stdout(), &bytes)
}

fn usage() -> std::io::Error {
    std::io::Error::other(format!("Usage: pool-data <client-dir> {}", DASHBOARD_DATA.join("|")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A stand-in for the pool's service: answers every request with the path it was asked for.
    async fn service() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = vec![0; 8192];
                let n = socket.read(&mut head).await.unwrap_or(0);
                let path = String::from_utf8_lossy(&head[..n]).split(' ').nth(1).unwrap_or_default().to_string();
                let answer = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{path}", path.len());
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        origin
    }

    #[tokio::test]
    async fn a_machine_reads_the_dashboards_data_with_its_key() {
        let profile = std::env::temp_dir().join(format!("pool-data-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&profile).unwrap();
        let mut config = pools_gateway::Config::new("pool.example.test", "http://127.0.0.1:9", &service().await);
        config.machine_hosts = vec!["127.0.0.1".into()];
        let clients = vec![pools_gateway::Client { name: "laptop".into(), key_sha256: pools_gateway::sha256("laptop-key") }];
        config.clients = Arc::new(move || clients.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = pools_gateway::app(config).unwrap();
        tokio::spawn(async move { corten::serve_on(vec![listener], app).await.unwrap() });
        std::fs::write(profile.join("splitter.json"), json!({"schema":"claude-splitter/v1","poolOrigin":origin,"port":8326}).to_string()).unwrap();
        let key = profile.join(if cfg!(windows) { "pool-key.dpapi" } else { "pool-key" });

        super::super::key::store(&key, "laptop-key");
        assert_eq!(read(&profile, "work").await.unwrap(), b"/api/work");
        assert_eq!(read(&profile, "health").await.unwrap_err().to_string(), "the pool answered HTTP 404");
        super::super::key::store(&key, "another-key");
        assert_eq!(read(&profile, "work").await.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[tokio::test]
    async fn only_the_named_data_is_asked_for() {
        for args in [vec!["dir"], vec!["dir", "refresh"], vec!["dir", "work", "more"]] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            assert!(command(&args).await.unwrap_err().to_string().starts_with("Usage:"));
        }
    }
}
