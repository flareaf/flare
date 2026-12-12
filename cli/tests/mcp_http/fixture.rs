//! Drive the real Task 30 host and the sponsor's encrypted 1:1 (agents.md A5; ARCHITECTURE.md §6).

use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

use flare_core::outcome::{
    AgentSummary, Agents, AnswerAsk, DecidePairing, NeedsYou, NeedsYouItem, PairingDecision,
    PairingDetails, Roles, Scope,
};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

use super::html::{text_after, wait_path};
use crate::pairing_fixture::{Host, Sponsor};
use crate::support::{Cell, Terminal};
use crate::wire::{Client, DEADLINE, Response, form, request};

pub const REVISION: &str = "2026-07-28";
// RFC 7636 Appendix B, so the test vector does not share the issuer's hash implementation.
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
pub const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
pub const NAME: &str = "Test Client <QA> & Ops";
pub const ALL_ROLES: Roles = Roles {
    read: true,
    send: true,
    react: true,
    ask: true,
    send_files: false,
};
static START: Mutex<()> = Mutex::const_new(());

pub struct Issuer {
    _host: Host,
    _terminal: Terminal,
    pub addr: SocketAddr,
    pub origin: String,
    pub resource: String,
}

impl Issuer {
    pub async fn start(cell: &Cell) -> Self {
        Self::start_with(cell, &[]).await
    }

    /// With more `flare mcp` flags, such as `--files`.
    pub async fn start_with(cell: &Cell, extra: &[&str]) -> Self {
        let _start = START.lock().await;
        let terminal = Terminal::new(cell);
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let origin = format!("http://{addr}");
        let listen = addr.to_string();
        let mut args = vec![
            "--agent",
            "http-test",
            "mcp",
            "--http",
            "--listen",
            &listen,
            "--public-url",
            &origin,
        ];
        args.extend_from_slice(extra);
        let host = Host::start(&terminal, &args);
        eventually(|| async { TcpStream::connect(addr).await.ok() }).await;
        Self {
            _host: host,
            _terminal: terminal,
            addr,
            resource: format!("{origin}/mcp"),
            origin,
        }
    }

    pub async fn get(&self, path: &str) -> Response {
        request(self.addr, "GET", path, &[], "").await
    }

    pub async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Response {
        request(
            self.addr,
            "POST",
            path,
            &[("Content-Type", "application/x-www-form-urlencoded")],
            &form(fields),
        )
        .await
    }

    pub async fn authorize(&self, id: &str, redirect: &str, resource: &str) -> Response {
        let query = form(&[
            ("client_id", id),
            ("redirect_uri", redirect),
            ("resource", resource),
            ("response_type", "code"),
            ("state", "xyz"),
            ("scope", "read send react ask files"),
            ("code_challenge", CHALLENGE),
            ("code_challenge_method", "S256"),
        ]);
        self.get(&format!("/authorize?{query}")).await
    }

    pub async fn pair(&self, sponsor: &Sponsor, client: &Client, roles: Roles) -> (String, String) {
        let first = self
            .authorize(&client.id, &client.redirect, &self.resource)
            .await;
        let wait = wait_path(&first);
        let code = text_after(&first.body, "data-code=\"", '"');
        assert_eq!(code.len(), 9);
        let qr = flare_core::qr(&format!("flare-pair:{code}")).expect("pairing QR");
        assert!(first.body.contains("<svg"));
        assert!(first.body.contains(&format!("d=\"{}\"", qr.path)));
        assert!(!first.body.contains("data-check-words"));
        assert!(!first.body.contains(NAME));
        assert!(first.body.contains("Test Client &lt;QA&gt; &amp; Ops"));
        assert!(first.body.contains("127.0.0.1"));
        let pairing_id = sponsor.answer(code).await;
        let view = eventually(|| async {
            match sponsor.core.pairing_details(&pairing_id).await {
                PairingDetails::Ready { view } => Some(view),
                PairingDetails::Waiting => None,
                _ => panic!("sponsor refused the verified pairing details"),
            }
        })
        .await;
        assert_eq!(view.proven_url.as_deref(), Some(client.id.as_str()));
        assert_eq!(view.label, NAME);
        let ai = view.ai.unwrap();
        assert_eq!(ai.vendor, "127.0.0.1");
        assert_eq!(ai.name, NAME);
        let words = eventually(|| async {
            let page = self.get(wait).await;
            assert_eq!(page.status, 200);
            page.body
                .split_once("<ol data-check-words>")
                .map(|(_, rest)| rest.split_once("</ol>").unwrap().0.to_owned())
        })
        .await;
        let rendered: Vec<_> = words
            .split("<li>")
            .skip(1)
            .map(|item| item.split_once("</li>").unwrap().0)
            .collect();
        assert_eq!(rendered, view.check_words);
        let DecidePairing::Approved { agent_id, .. } = sponsor
            .core
            .decide_pairing(
                &pairing_id,
                PairingDecision::Approve(Scope {
                    label: view.label,
                    ai,
                    roles,
                    chats: vec![],
                    days: 7,
                }),
            )
            .await
        else {
            panic!("sponsor could not approve the pairing")
        };
        (agent_id, self.code(wait, client).await)
    }

    pub async fn reauthorize(&self, sponsor: &Sponsor, client: &Client, chat: &str) -> String {
        let first = self
            .authorize(&client.id, &client.redirect, &self.resource)
            .await;
        let wait = wait_path(&first);
        assert!(!first.body.contains("data-code="));
        let id = eventually(|| async {
            let NeedsYou::List { items } = sponsor.core.needs_you().await else {
                panic!("could not read sponsor requests");
            };
            items.into_iter().find_map(|item| match item {
                NeedsYouItem::Ask {
                    ask_id,
                    chat_id,
                    question,
                    options,
                    from_agent: true,
                    ..
                } if question.contains("wants to sign in") => {
                    assert_eq!(chat_id, chat);
                    assert_eq!(options, ["Allow", "Refuse"]);
                    assert!(question.contains("127.0.0.1"));
                    Some(ask_id)
                }
                _ => None,
            })
        })
        .await;
        assert_eq!(sponsor.core.answer_ask(chat, &id, 0).await, AnswerAsk::Sent);
        self.code(wait, client).await
    }

    async fn code(&self, wait: &str, client: &Client) -> String {
        let response = eventually(|| async {
            let page = self.get(wait).await;
            match page.status {
                200 => None,
                302 => Some(page),
                status => panic!("unexpected approval response: {status}"),
            }
        })
        .await;
        let path = format!("{}?", client.redirect);
        let query = response
            .header("location")
            .strip_prefix(&path)
            .expect("registered redirect");
        let iss = form(&[("iss", &self.origin)]);
        let parts: Vec<_> = query.split('&').collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.contains(&"state=xyz"));
        assert!(parts.contains(&iss.as_str()));
        parts
            .iter()
            .find_map(|part| part.strip_prefix("code="))
            .filter(|code| !code.is_empty())
            .expect("redirect did not contain an authorization code")
            .to_owned()
    }

    pub async fn exchange(
        &self,
        client: &Client,
        code: &str,
        verifier: &str,
        redirect: &str,
        resource: &str,
    ) -> Response {
        self.post(
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client.id),
                ("code", code),
                ("code_verifier", verifier),
                ("redirect_uri", redirect),
                ("resource", resource),
            ],
        )
        .await
    }

    pub async fn redeem(&self, client: &Client, code: &str) -> Tokens {
        Tokens::read(
            &self
                .exchange(client, code, VERIFIER, &client.redirect, &self.resource)
                .await,
        )
    }

    pub async fn refresh(&self, client: &Client, refresh: &str) -> Response {
        self.post(
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &client.id),
                ("refresh_token", refresh),
                ("resource", &self.resource),
            ],
        )
        .await
    }

    pub async fn rpc(
        &self,
        token: Option<&str>,
        origin: Option<&str>,
        method: &str,
        params: Value,
    ) -> Response {
        let mut headers = vec![
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("MCP-Protocol-Version", REVISION),
            ("Mcp-Method", method),
        ];
        let auth = token.map(|token| format!("Bearer {token}"));
        if let Some(auth) = &auth {
            headers.push(("Authorization", auth));
        }
        if let Some(origin) = origin {
            headers.push(("Origin", origin));
        }
        if let Some(name) = params["name"].as_str() {
            headers.push(("Mcp-Name", name));
        }
        let body = json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}).to_string();
        request(self.addr, "POST", "/mcp", &headers, &body).await
    }

    pub async fn tool(&self, token: &str, name: &str, arguments: Value) -> Response {
        self.rpc(
            Some(token),
            None,
            "tools/call",
            json!({"name":name, "arguments":arguments}),
        )
        .await
    }
}

pub struct Tokens {
    pub access: String,
    pub refresh: String,
    pub scope: String,
}

impl Tokens {
    pub fn read(response: &Response) -> Self {
        let value = response.json(200, "application/json");
        assert_eq!(value["token_type"], "Bearer");
        assert!(
            value["expires_in"]
                .as_u64()
                .is_some_and(|n| (1..=3600).contains(&n))
        );
        let secret = |field: &str, prefix: &str| {
            let token = value[field].as_str().expect("token field missing");
            assert!(
                token.starts_with(prefix) && token.len() == 47,
                "unexpected token format"
            );
            token.to_owned()
        };
        Self {
            access: secret("access_token", "fha_"),
            refresh: secret("refresh_token", "fhr_"),
            scope: value["scope"].as_str().unwrap().to_owned(),
        }
    }
}

pub fn result(response: &Response) -> Value {
    let mut value = response.json(200, "application/json");
    assert_eq!(value["jsonrpc"], "2.0");
    assert_eq!(value["id"], 1);
    assert!(value["error"].is_null(), "unexpected MCP error");
    assert!(!value["result"].is_null());
    value["result"].take()
}

pub async fn agent(sponsor: &Sponsor, id: &str, expected_app: Option<&str>) -> AgentSummary {
    eventually(|| async {
        let Agents::List { agents } = sponsor.core.agents().await else {
            panic!("cannot list agents")
        };
        agents.into_iter().find(|agent| {
            agent.agent_id == id
                && agent.chat_id.is_some()
                && agent.app.as_ref().map(|app| app.client.as_str()) == expected_app
        })
    })
    .await
}

pub async fn eventually<T, F: Future<Output = Option<T>>>(mut probe: impl FnMut() -> F) -> T {
    timeout(DEADLINE, async {
        loop {
            if let Some(item) = probe().await {
                return item;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("expected state not reached before deadline")
}
