//! The API reference generator (docs/threesix-lineage.md "Kept as is"): the
//! two OpenAPI documents as JSON files, and one static page that renders
//! them with Scalar API Reference.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use super::annotate::annotate;
use super::refusals;

/// Scalar API Reference, pinned: the page must not change under a reviewer.
const SCALAR_SCRIPT: &str =
    "https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.86.1/dist/browser/standalone.js";

/// Writes `<slug>.openapi.json` for each document and `index.html` into
/// `out_dir`, creating it if needed.
pub fn write(out_dir: &Path) -> io::Result<()> {
    let (_, delivery) = super::delivery();
    let mut documents = [
        ("delivery", serde_json::to_value(delivery)?),
        ("content", serde_json::to_value(super::content())?),
    ];

    // Before the notes, so the table of every operation ends the
    // introduction.
    super::delivery::agent_switch::document(&mut documents[0].1)?;
    refusals::document(&mut documents[0].1);
    fs::create_dir_all(out_dir)?;
    for (slug, document) in &mut documents {
        annotate(document)?;
        let mut json = serde_json::to_string_pretty(document)?;
        json.push('\n');
        fs::write(out_dir.join(format!("{slug}.openapi.json")), json)?;
    }
    fs::write(out_dir.join("index.html"), index_html(&documents)?)
}

/// One page for all documents. The JSON is inline so the page works from
/// `file://`, where it could not fetch the files beside it. Scalar's chat
/// agent and hosting toolbar are off: both would upload the documents.
/// The request button is off because the page is opened from a file, not
/// from a cell.
fn index_html(documents: &[(&str, Value)]) -> serde_json::Result<String> {
    let sources: Vec<Value> = documents
        .iter()
        .map(|(slug, document)| {
            json!({
                "title": document.pointer("/info/title"),
                "slug": slug,
                "content": document,
            })
        })
        .collect();
    let configuration = inline_script_json(&json!({
        "sources": sources,
        "agent": { "disabled": true },
        "showDeveloperTools": "never",
        "telemetry": false,
        "hideTestRequestButton": true,
        "hideClientButton": true,
    }))?;

    Ok(format!(
        r##"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Flare API reference</title>
  </head>
  <body>
    <div id="app"></div>
    <script src="{SCALAR_SCRIPT}"></script>
    <script>
      Scalar.createApiReference("#app", {configuration})
    </script>
  </body>
</html>
"##
    ))
}

/// JSON that is safe inside a `<script>` element: `<` only occurs inside
/// JSON strings, so escaping it there removes every `</script>` and `<!--`
/// without changing the value.
fn inline_script_json(value: &Value) -> serde_json::Result<String> {
    Ok(serde_json::to_string(value)?.replace('<', "\\u003c"))
}
