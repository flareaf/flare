//! Format v1 beside literal text through a real cell: one source for every
//! reader, a marker only its sender sets, inert code, and the T2 budget on
//! grapheme boundaries (docs/guidelines/text.md T2, T4, T5;
//! docs/guidelines/envelopes.md E6).

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{
    ChatLink, DraftText, Edit, Forward, Message, Messages, Retract, Send, SetTimer, TextBlock,
    TextFormat, TextMode,
};
use flare_core::text::MAX_TEXT_BYTES;
use flare_core::text::format::{MAX_BLOCKS, draft};
use support::people::{connect, make_account};
use support::{Cell, eventually};

const V1: Option<TextFormat> = Some(TextFormat::V1);
const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
const FLAG: &str = "\u{1F1EB}\u{1F1F7}";

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    match core.messages(chat, None, None).await {
        Messages::Ok { messages, .. } => messages,
        other => panic!("cannot read {chat}: {other:?}"),
    }
}

async fn send(core: &Core, chat: &str, text: &str, format: Option<TextFormat>) -> Message {
    match core.send_formatted(chat, text.into(), format).await {
        Send::Queued { message } => message,
        other => panic!("could not send {text:?}: {other:?}"),
    }
}

async fn seen(
    core: &Core,
    chat: &str,
    id: &str,
    what: &str,
    check: impl Fn(&Message) -> bool,
) -> Message {
    let check = &check;
    eventually(what, || async move {
        timeline(core, chat)
            .await
            .into_iter()
            .find(|message| message.id == id && check(message))
    })
    .await
}

fn destinations(message: &Message) -> Vec<&str> {
    message
        .links
        .iter()
        .map(|link| link.target.destination.as_str())
        .collect()
}

fn kinds(message: &Message) -> Vec<&'static str> {
    message
        .blocks
        .iter()
        .map(|block| match block {
            TextBlock::Paragraph { .. } => "paragraph",
            TextBlock::Heading { .. } => "heading",
            TextBlock::Quote { .. } => "quote",
            TextBlock::List { .. } => "list",
            TextBlock::Code { .. } => "code",
            TextBlock::Table { .. } => "table",
            TextBlock::Image { .. } => "image",
            TextBlock::Omitted { .. } => "omitted",
        })
        .collect()
}

/// An unmarked person's text is literal for every reader; a marked one is
/// v1 for sender and receiver alike, over the same source. A later edit
/// replaces source and marker together, a format-only edit included; a
/// forward carries the known marker; retraction and expiry take it away
/// with the words.
#[tokio::test]
async fn mixed_version_text_lifecycle() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    let (ana_ben, ben_ana) = connect(&ana, &ben).await;
    let (ana_cy, cy_ana) = connect(&ana, &cy).await;

    // As an older sender writes: no marker, so its syntax is words.
    let plain = "**as written** and [site](https://example.org/p)";
    let old = send(&ana.core, &ana_ben, plain, None).await;
    let got = seen(&ben.core, &ben_ana, &old.id, "the unmarked text", |_| true).await;
    assert_eq!(got.text, plain);
    assert_eq!(got.text_mode, TextMode::Literal);
    assert!(got.blocks.is_empty());
    // The address is readable in the words, but a label construct is no
    // link in literal text (T4).
    assert!(got.links.is_empty(), "{:?}", got.links);

    let source = format!(
        "## Plan {FAMILY}\n\n  indented **bold** and [the site](https://example.org/a)\n\n\
         ```\nhttps://fence.example/\n```\n- `https://span.example/`\n\
         - \\[x](https://escaped.example/)"
    );
    let marked = send(&ana.core, &ana_ben, &source, V1).await;
    assert_eq!(
        (marked.text.as_str(), marked.text_mode),
        (source.as_str(), TextMode::V1)
    );
    for (core, chat) in [(&ana.core, &ana_ben), (&ben.core, &ben_ana)] {
        let got = seen(core, chat, &marked.id, "the v1 text", |_| true).await;
        assert_eq!(got.text, source, "the source is what every reader keeps");
        assert_eq!(got.text_mode, TextMode::V1);
        assert_eq!(got.text_format, V1);
        assert_eq!(kinds(&got), ["heading", "paragraph", "code", "list"]);
        assert!(matches!(got.blocks[0], TextBlock::Heading { level: 2, .. }));
        assert_eq!(destinations(&got), ["https://example.org/a"]);
        assert!(matches!(
            core.chat_link(&got.links[0].target).await,
            ChatLink::Current { .. }
        ));
    }

    // Format only: the same words without the marker are literal again.
    let Edit::Ok { message } = ana
        .core
        .edit_formatted(&ana_ben, &marked.id, &source, None)
        .await
    else {
        panic!("a format-only edit is an edit");
    };
    assert_eq!(message.text_mode, TextMode::Literal);
    let got = seen(
        &ben.core,
        &ben_ana,
        &marked.id,
        "the format-only edit",
        |m| m.edited && m.text_mode == TextMode::Literal,
    )
    .await;
    assert_eq!(got.text, source);
    assert!(got.blocks.is_empty());
    assert!(got.links.is_empty(), "literal again: {:?}", got.links);
    assert_eq!(got.text_format, None);

    let edited = "**new** words";
    assert!(matches!(
        ana.core
            .edit_formatted(&ana_ben, &marked.id, edited, V1)
            .await,
        Edit::Ok { .. }
    ));
    let got = seen(&ben.core, &ben_ana, &marked.id, "the marked edit", |m| {
        m.text == edited
    })
    .await;
    assert_eq!(
        (got.text_mode, kinds(&got)),
        (TextMode::V1, vec!["paragraph"])
    );

    // Over the block bound a v1 text is drawn literally, yet still says
    // its sender chose v1, so an edit or a forward can keep that choice.
    let long = "# h\n".repeat(MAX_BLOCKS + 1);
    let over = send(&ana.core, &ana_ben, &long, V1).await;
    let got = seen(&ben.core, &ben_ana, &over.id, "the long v1 text", |_| true).await;
    assert_eq!((got.text_mode, got.text_format), (TextMode::Literal, V1));
    assert!(got.blocks.is_empty());

    // A forward is a new send of the current source and its known marker.
    for (id, text, mode) in [
        (&marked.id, edited, TextMode::V1),
        (&old.id, plain, TextMode::Literal),
    ] {
        assert_eq!(
            ana.core
                .forward(&ana_ben, id, std::slice::from_ref(&ana_cy))
                .await,
            Forward::Sent { count: 1 }
        );
        let copy = eventually("the forwarded copy", || async {
            timeline(&cy.core, &cy_ana)
                .await
                .into_iter()
                .find(|message| message.text == text)
        })
        .await;
        assert!(copy.forwarded);
        assert_eq!(copy.text_mode, mode);
    }

    assert_eq!(
        ana.core
            .retract(&ana_ben, std::slice::from_ref(&marked.id))
            .await,
        Retract::Ok { count: 1 }
    );
    let got = seen(&ben.core, &ben_ana, &marked.id, "the retraction", |m| {
        m.retracted
    })
    .await;
    assert_eq!((got.text.as_str(), got.text_mode), ("", TextMode::Literal));
    assert!(got.blocks.is_empty() && got.links.is_empty());

    assert!(matches!(
        ana.core.set_timer(&ana_ben, Some(5)).await,
        SetTimer::Ok { .. }
    ));
    eventually("Ben's chat has the timer", || async {
        match ben.core.messages(&ben_ana, None, None).await {
            Messages::Ok { chat, .. } => (chat.timer == Some(5)).then_some(()),
            _ => None,
        }
    })
    .await;
    let brief = send(&ana.core, &ana_ben, "# gone soon", V1).await;
    let got = seen(
        &ben.core,
        &ben_ana,
        &brief.id,
        "the disappearing text",
        |_| true,
    )
    .await;
    assert!(got.expires_at.is_some());
    assert_eq!(got.text_mode, TextMode::V1);
    for (core, chat) in [(&ana.core, &ana_ben), (&ben.core, &ben_ana)] {
        eventually("the text expires with its marker", || async {
            let rows = timeline(core, chat).await;
            (!rows.iter().any(|message| message.id == brief.id)).then_some(())
        })
        .await;
    }
}

/// A joined family or flag at the limit is sent and received whole; a byte
/// more is refused, never cut on the sender. Code, an escaped label and a
/// hidden character hold no link in literal or v1 text, and indentation,
/// tabs and joined emoji survive the round trip.
#[tokio::test]
async fn grapheme_budget_and_literal_code() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_ben, ben_ana) = connect(&ana, &ben).await;

    for (cluster, total) in [(FAMILY, MAX_TEXT_BYTES), (FLAG, MAX_TEXT_BYTES - 1)] {
        let full = format!("{}{cluster}", "x".repeat(total - cluster.len()));
        let sent = send(&ana.core, &ana_ben, &full, V1).await;
        let got = seen(
            &ben.core,
            &ben_ana,
            &sent.id,
            "the text at the limit",
            |_| true,
        )
        .await;
        assert_eq!(got.text, full, "received whole");
        let over = format!(
            "{}{cluster}",
            "x".repeat(MAX_TEXT_BYTES + 1 - cluster.len())
        );
        assert_eq!(
            ana.core
                .send_formatted(&ana_ben, over.as_str().into(), V1)
                .await,
            Send::TooLong
        );
        assert_eq!(
            ana.core.edit_formatted(&ana_ben, &sent.id, &over, V1).await,
            Edit::TooLong
        );
        assert_eq!(
            draft(&over, V1),
            DraftText::TooLong {
                bytes: MAX_TEXT_BYTES as u32 + 1
            }
        );
    }

    let code = "see `https://span.example/a` and\n```\nhttps://fence.example/b\n```\n\
                \\[x](https://escaped.example/c) https://plain.example/d";
    for format in [None, V1] {
        let sent = send(&ana.core, &ana_ben, code, format).await;
        let got = seen(&ben.core, &ben_ana, &sent.id, "the code sample", |_| true).await;
        assert_eq!(got.text, code);
        assert_eq!(
            destinations(&got),
            ["https://plain.example/d"],
            "{format:?}"
        );
        assert!(matches!(
            ben.core.chat_link(&got.links[0].target).await,
            ChatLink::Current { .. }
        ));
    }

    let hidden = send(
        &ana.core,
        &ana_ben,
        "[site](https://exa\u{200B}mple.org/)",
        V1,
    )
    .await;
    assert_eq!(hidden.text, "[site](https://exa\u{FFFD}mple.org/)");
    let got = seen(
        &ben.core,
        &ben_ana,
        &hidden.id,
        "the hidden address",
        |_| true,
    )
    .await;
    assert_eq!(got.text, hidden.text);
    assert!(got.links.is_empty(), "no prefix of it is salvaged");

    let indented = send(
        &ana.core,
        &ana_ben,
        &format!("\n  def f():\n\treturn \"{FAMILY}\"  \n"),
        None,
    )
    .await;
    let got = seen(
        &ben.core,
        &ben_ana,
        &indented.id,
        "the indented text",
        |_| true,
    )
    .await;
    // The last line keeps its trailing spaces; only the blank tail goes.
    assert_eq!(got.text, format!("  def f():\n\treturn \"{FAMILY}\"  "));
}
