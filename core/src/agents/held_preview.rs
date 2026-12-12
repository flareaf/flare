//! What a sponsor can approve is what this device shows (ARCHITECTURE.md §6;
//! docs/guidelines/text.md T1–T3; docs/guidelines/envelopes.md E3, E4).

use serde::{Deserialize, Serialize};

use super::asks;
use super::outcome::{FileLine, HeldContent};
use crate::codec::unb64url;
use crate::content::{Attachment, Body};
use crate::media::MAX_SEALED;
use crate::text::{clean_name, clean_received_text};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum PreviewKind {
    FileDraft,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileDraft {
    kind: PreviewKind,
    pub(crate) name: String,
    pub(crate) media_type: String,
    pub(crate) size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) caption: Option<String>,
}

impl FileDraft {
    pub(crate) fn new(
        name: &str,
        media_type: &str,
        size: u64,
        caption: Option<&str>,
    ) -> Option<Self> {
        // As any sender's file name is cleaned (a long form's title of up to
        // 64 characters keeps its `.md`), so staging and review agree.
        let name = crate::media::clean_file_name(name)?;
        // A held file is at most what any cell stores sealed (delivery.md D11).
        if size > MAX_SEALED
            || name.contains(['/', '\\'])
            || matches!(name.as_str(), "." | "..")
            || !crate::media::receive::safe_type(media_type)
        {
            return None;
        }
        Some(Self {
            kind: PreviewKind::FileDraft,
            name,
            media_type: media_type.to_owned(),
            size,
            caption: caption
                .map(clean_received_text)
                .filter(|text| !text.is_empty()),
        })
    }
}

pub(crate) fn preview(value: serde_json::Value) -> Option<HeldContent> {
    if value.get("kind").and_then(serde_json::Value::as_str) == Some("file_draft") {
        let draft: FileDraft = serde_json::from_value(value).ok()?;
        let draft = FileDraft::new(
            &draft.name,
            &draft.media_type,
            draft.size,
            draft.caption.as_deref(),
        )?;
        return Some(HeldContent::Media {
            files: vec![FileLine {
                name: draft.name,
                media_type: draft.media_type,
                size: draft.size,
            }],
            caption: draft.caption,
        });
    }
    match serde_json::from_value::<Body>(value).ok()? {
        Body::Text { body, .. } => {
            let body = clean_received_text(&body);
            if body.is_empty() {
                return None;
            }
            let chars = body.chars().count().try_into().ok()?;
            let links = body
                .split_whitespace()
                .filter(|token| is_link(token))
                .count()
                .try_into()
                .ok()?;
            Some(HeldContent::Text { body, chars, links })
        }
        Body::Ask { question, options } => {
            let (question, options) = asks::clean(&question, &options)?;
            Some(HeldContent::Ask { question, options })
        }
        Body::Media(media) if !media.attachments.is_empty() => Some(HeldContent::Media {
            files: media
                .attachments
                .into_iter()
                .map(file)
                .collect::<Option<Vec<_>>>()?,
            caption: media
                .caption
                .as_deref()
                .map(clean_received_text)
                .filter(|caption| !caption.is_empty()),
        }),
        _ => None,
    }
}

fn is_link(word: &str) -> bool {
    word.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || word
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

pub(crate) fn file(attachment: Attachment) -> Option<FileLine> {
    if !crate::media::receive::safe_type(&attachment.media_type)
        || crate::link::address_host(&attachment.blob_id).is_none()
        || !key(&attachment.key)
        || !key(&attachment.digest)
    {
        return None;
    }
    Some(FileLine {
        name: attachment
            .name
            .as_deref()
            .and_then(clean_name)
            .unwrap_or_else(|| "File".into()),
        media_type: attachment.media_type,
        size: attachment.size,
    })
}

fn key(value: &str) -> bool {
    value.len() == 43 && unb64url(value).is_some_and(|bytes| bytes.len() == 32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_draft_has_display_metadata_only() -> Result<(), Box<dyn std::error::Error>> {
        // A caption is prose (T2): its spaces stay, as the sent caption's.
        let draft = FileDraft::new(" note.txt ", "text/plain", 12, Some(" hello "))
            .ok_or("valid file draft")?;
        let wire = serde_json::to_value(draft)?;
        assert_eq!(
            wire,
            json!({"kind": "file_draft", "name": "note.txt", "media_type": "text/plain",
                   "size": 12, "caption": " hello "})
        );
        assert!(matches!(
            preview(wire.clone()),
            Some(HeldContent::Media { files, caption })
                if files[0].name == "note.txt" && files[0].size == 12
                    && caption.as_deref() == Some(" hello ")
        ));
        let mut wire = wire;
        wire["blob_id"] = json!("unexpected");
        assert!(preview(wire).is_none());
        assert!(FileDraft::new("../note.txt", "text/plain", 12, None).is_none());
        assert!(FileDraft::new("note.txt", "text/plain", MAX_SEALED + 1, None).is_none());
        Ok(())
    }

    #[test]
    fn a_fifty_megabyte_draft_in_the_old_shape_is_shown() {
        // Exactly the fields an older host sends, at a size the old bound refused.
        let wire = json!({"kind": "file_draft", "name": "launch.mp4", "media_type": "video/mp4",
                          "size": 50_000_000});
        assert_eq!(
            preview(wire),
            Some(HeldContent::Media {
                files: vec![FileLine {
                    name: "launch.mp4".into(),
                    media_type: "video/mp4".into(),
                    size: 50_000_000,
                }],
                caption: None,
            })
        );
    }

    #[test]
    fn a_held_send_counts_unicode_and_http_tokens_without_fetching() {
        let body = "Séoul 🌱 HTTPS://example.org not-http://a ftp://b";
        assert_eq!(
            preview(json!({"kind":"text", "body":body})),
            Some(HeldContent::Text {
                body: body.into(),
                chars: 48,
                links: 1
            })
        );
        assert!(preview(json!({"kind":"profile", "name":"Ben"})).is_none());
        assert!(preview(json!({"kind":"ask", "question":"Vote?", "options":["Only"]})).is_none());
    }

    #[test]
    fn a_media_preview_has_all_files_but_no_decryption_or_routing_material() {
        let key = crate::codec::b64url(&[7; 32]);
        let blob_id = "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.test";
        let pointer = json!({"blob_id":blob_id,"key":key,"digest":key,"size":84,
            "name":" Launch\u{200B} notes ","media_type":"text/plain"});
        let mut media =
            json!({"kind":"media","attachments":[pointer.clone(),pointer],"caption":"Both files"});
        let shown = preview(media.clone());
        assert_eq!(
            shown,
            Some(HeldContent::Media {
                files: vec![
                    FileLine {
                        name: "Launch notes".into(),
                        media_type: "text/plain".into(),
                        size: 84,
                    };
                    2
                ],
                caption: Some("Both files".into())
            })
        );
        let display = serde_json::to_string(&shown).unwrap_or_default();
        assert!(!display.contains(&key) && !display.contains(blob_id));
        media["attachments"][1]["media_type"] = json!("text/plain\nignored");
        assert!(preview(media).is_none());
    }
}
