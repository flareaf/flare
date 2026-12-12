//! The HTTP consent page, wireframe 10.4 (ARCHITECTURE.md §6;
//! docs/guidelines/app.md F3, F4; docs/guidelines/text.md T3).

use std::fmt::Write;

use flare_core::net::app_metadata::VerifiedClient;

pub(super) fn waiting(
    client: &VerifiedClient,
    issuer: &str,
    sid: &str,
    code: Option<&str>,
    words: Option<&[String; 3]>,
) -> String {
    let name = escape(client.name());
    let host = escape(client.host());
    let origin = escape(issuer);
    let again = format!("/authorize/wait?sid={}", escape(sid));
    let mut body = format!(
        r#"<header><b>Flare</b><span>App sign-in</span></header>
<main><section><p class="label">Sponsor approval</p><h1>{name} wants to connect to Flare</h1>
<p class="muted">Through {origin}</p>
<p class="notice">Only continue if you started this in {name} just now.</p>
<p>Flare has no password. Approve this in the Flare app.</p>"#
    );
    if let Some(code) = code {
        let safe = escape(code);
        let _ = write!(
            body,
            r#"<div class="data"><div><span>Pairing code</span><strong data-code="{safe}">{safe}</strong></div><div><span>Check words</span>"#
        );
        if let Some(words) = words {
            body.push_str("<ol data-check-words>");
            for word in words {
                let _ = write!(body, "<li>{}</li>", escape(word));
            }
            body.push_str("</ol>");
        } else {
            body.push_str(r#"<p class="muted">Shown once the code is entered</p>"#);
        }
        body.push_str("</div></div>");
    } else {
        body.push_str(r#"<p class="data">Open your conversation with this agent in Flare and answer its sign-in question.</p>"#);
    }
    let _ = write!(
        body,
        r#"<p>Everyone in the chats it joins will see it as <b>{name} · {host}</b>.</p>
<p role="status">Waiting for your approval. This page moves on by itself.</p>
<a href="{again}">Check again</a></section><aside>"#
    );
    if let Some(code) = code {
        if let Some(qr) = flare_core::qr(&format!("flare-pair:{code}")) {
            let edge = qr.size + 8;
            let _ = write!(
                body,
                r#"<svg viewBox="-4 -4 {edge} {edge}" role="img" aria-label="Pairing code QR"><path d="{}"/></svg>"#,
                qr.path
            );
        }
        body.push_str(r#"<p>In Flare: <b>Agents › Connect an app › Enter a code</b>, or scan this from that screen.</p>"#);
    } else {
        body.push_str("<p>The app keeps its existing agent membership. It does not get your Flare account.</p>");
    }
    body.push_str("</aside></main>");
    page(
        "Approve app sign-in · Flare",
        &format!(r#"<meta http-equiv="refresh" content="2;url={again}">"#),
        &body,
    )
}

pub(super) fn stopped(title: &str, detail: &str) -> String {
    page(
        "App sign-in · Flare",
        "",
        &format!(
            r#"<header><b>Flare</b><span>App sign-in</span></header><main><section><h1>{}</h1><p>{}</p></section></main>"#,
            escape(title),
            escape(detail)
        ),
    )
}

fn page(title: &str, refresh: &str, body: &str) -> String {
    format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title>{refresh}<style>
:root{{color-scheme:light dark;--ink:#100909;--paper:#f8f1ef;--line:#d0b6b7;--quiet:#6d5f5f;--mark:#ac2439}}
@media(prefers-color-scheme:dark){{:root{{--ink:#f8f1ef;--paper:#100909;--line:#322727;--quiet:#a29594;--mark:#f3898d}}}}
*{{box-sizing:border-box}}
body{{background:var(--paper);color:var(--ink);font:1rem/1.5 system-ui,sans-serif;max-inline-size:60rem;margin:auto;padding:clamp(1.25rem,5vw,4rem);overflow-wrap:anywhere}}
header{{display:flex;justify-content:space-between;gap:1rem;border-bottom:1px solid var(--line);padding-block-end:.75rem}}
header b,.label,a{{color:var(--mark)}}
header span,.muted{{color:var(--quiet)}}
main{{display:grid;grid-template-columns:minmax(0,3fr) minmax(0,2fr);margin-block-start:clamp(1.5rem,5vw,3rem);gap:clamp(1.5rem,5vw,3rem)}}
h1{{font-size:clamp(2rem,4vw,2.5rem);line-height:1.12;letter-spacing:-.02em;margin-block:.3em}}
.label{{font-size:.875rem;font-weight:600}}
.data{{border-block:1px solid var(--line);padding-block:.65rem;margin-block:1.25rem}}
.data div{{padding:.35rem 0}}
.data span{{display:block;color:var(--quiet);font-size:.875rem}}
strong[data-code],li{{font-family:ui-monospace,monospace}}
strong[data-code]{{font-size:1.6rem}}
ol{{display:flex;flex-wrap:wrap;gap:.5rem 1.1rem;padding:0;margin:.4rem 0;list-style:none}}
ol li+li::before{{content:'·';margin-inline-end:.55rem}}
aside{{border-inline-start:1px solid var(--line);padding-inline-start:clamp(1rem,4vw,2.5rem)}}
svg{{display:block;width:min(100%,13rem);background:white;fill:black}}
.notice{{border-inline-start:3px solid var(--mark);padding-inline-start:.75rem}}
@media(max-width:34rem){{main{{grid-template-columns:1fr}}aside{{border:0;border-top:1px solid var(--line);padding:1.25rem 0 0}}}}
</style><body>{body}</body></html>"#
    )
}

fn escape(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            ch => output.push(ch),
        }
    }
    output
}
