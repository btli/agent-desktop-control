//! Short-lived DevTools connections for ownership changes. Page automation stays in MCP.
use crate::{STOP, paused, runtime_dir};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    net::{SocketAddr, TcpStream},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tungstenite::Message;

const CHROME: &str = "127.0.0.1:9222";
const TIMEOUT: Duration = Duration::from_secs(4);

pub fn chrome(method: &str, params: Value) -> Result<Value> {
    request(CHROME.parse()?, method, params)
}

fn request(addr: SocketAddr, method: &str, params: Value) -> Result<Value> {
    ensure!(addr.ip().is_loopback(), "Expected loopback Chrome");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(TIMEOUT))
        .build()
        .into();
    let version = agent
        .get(format!("http://{addr}/json/version"))
        .call()?
        .body_mut()
        .read_to_string()?;
    let info: Value = serde_json::from_str(&version)?;
    let endpoint = info["webSocketDebuggerUrl"].as_str().unwrap_or_default();
    ensure!(
        endpoint.starts_with(&format!("ws://{addr}/devtools/browser/")),
        "Expected the local Chrome browser endpoint"
    );
    let stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let (mut socket, _) = tungstenite::client(endpoint, stream)?;
    ensure!(
        !paused(&runtime_dir()) && !STOP.load(Ordering::Relaxed),
        "Desktop paused or stopping"
    );
    socket.send(Message::text(
        json!({"id":1,"method":method,"params":params}).to_string(),
    ))?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        ensure!(Instant::now() < deadline, "Chrome response timed out");
        if let Message::Text(text) = socket.read()? {
            let mut response: Value = serde_json::from_str(&text)?;
            if response["id"] != 1 {
                continue;
            }
            ensure!(
                response.get("result").is_some(),
                "Chrome rejected {method}: {}",
                response["error"]["message"]
            );
            return Ok(response["result"].take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn connects_to_local_endpoint_and_ignores_notifications() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stub = thread::spawn(move || {
            let (mut http, _) = listener.accept().unwrap();
            let mut request = BufReader::new(&http).lines();
            assert!(
                request
                    .next()
                    .unwrap()
                    .unwrap()
                    .starts_with("GET /json/version ")
            );
            for line in request {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let body = json!({"webSocketDebuggerUrl":format!("ws://{addr}/devtools/browser/test")})
                .to_string();
            write!(
                http,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            drop(http);
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let command: Value =
                serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(command["method"], "Target.getTargets");
            socket
                .send(Message::text(r#"{"method":"Target.targetCreated"}"#))
                .unwrap();
            socket
                .send(Message::text(r#"{"id":1,"result":{"targetInfos":[]}}"#))
                .unwrap();
        });
        assert_eq!(
            request(addr, "Target.getTargets", json!({})).unwrap(),
            json!({"targetInfos":[]})
        );
        stub.join().unwrap();
    }
}
