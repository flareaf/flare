//! Loopback HTTP/1.1 fixtures for the OAuth and MCP bindings (ARCHITECTURE.md §6).

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

pub const DEADLINE: Duration = Duration::from_secs(25);

pub struct Response {
    pub status: u16,
    headers: String,
    pub body: String,
}

impl Response {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.trim()))
            .unwrap_or_else(|| panic!("missing HTTP header: {name}"))
    }

    pub fn json(&self, status: u16, content_type: &str) -> Value {
        assert_eq!(self.status, status);
        assert_eq!(
            self.header("content-type").split(';').next(),
            Some(content_type)
        );
        serde_json::from_str(&self.body).expect("response body was not JSON")
    }
}

pub async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len(),
    );
    for (name, value) in headers {
        write!(request, "{name}: {value}\r\n").unwrap();
    }
    request.push_str("\r\n");
    request.push_str(body);
    let response = timeout(DEADLINE, async {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .expect("HTTP response deadline elapsed");
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .expect("HTTP response framing");
    Response {
        status: headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
        headers: headers.to_owned(),
        body: body.to_owned(),
    }
}

pub fn form(fields: &[(&str, &str)]) -> String {
    let mut form = String::new();
    for (key, value) in fields {
        if !form.is_empty() {
            form.push('&');
        }
        write!(form, "{key}=").unwrap();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                form.push(char::from(byte));
            } else {
                write!(form, "%{byte:02X}").unwrap();
            }
        }
    }
    form
}

pub struct Client {
    pub origin: String,
    pub id: String,
    pub redirect: String,
    task: tokio::task::JoinHandle<()>,
}

impl Client {
    pub async fn start(name: &str) -> Self {
        Self::start_with(name, &[]).await
    }

    /// Registers `also` beside its own loopback callback, e.g. an https one.
    pub async fn start_with(name: &str, also: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let id = format!("{origin}/client.json");
        let redirect = format!("{origin}/cb");
        let mut redirects = vec![redirect.as_str()];
        redirects.extend_from_slice(also);
        let document = json!({"client_id": id, "client_name": name, "redirect_uris": redirects});
        let normal = document.to_string();
        let oversized = json!({
            "client_id": format!("{origin}/oversized.json"), "redirect_uris": [&redirect],
            "padding": "x".repeat(16 * 1024),
        })
        .to_string();
        // If redirects were followed, this target would satisfy the original
        // client_id and redirect_uri checks. A 400 must come from fetch policy.
        let redirected = json!({
            "client_id": format!("{origin}/redirect.json"),
            "redirect_uris": [&redirect],
        })
        .to_string();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).expect("metadata GET path");
                let (status, extra, body) = match path {
                    "/client.json" => ("200 OK", "", normal.as_str()),
                    "/redirect.json" => ("302 Found", "Location: /redirect-target.json\r\n", ""),
                    "/redirect-target.json" => ("200 OK", "", redirected.as_str()),
                    "/oversized.json" => ("200 OK", "", oversized.as_str()),
                    _ => panic!("unexpected metadata GET"),
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                loop {
                    let mut header = String::new();
                    if stream.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                }
                // A client rejecting a response at its headers may close while we write.
                let _ = stream.get_mut().write_all(reply.as_bytes()).await;
            }
        });
        Self {
            origin,
            id,
            redirect,
            task,
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.task.abort();
    }
}
