//! HTML consent and navigation assertions for wireframe 10.4
//! (docs/guidelines/app.md F4; docs/guidelines/text.md T3).

use super::wire::Response;

pub(super) fn text_after<'a>(body: &'a str, prefix: &str, end: char) -> &'a str {
    body.split_once(prefix)
        .and_then(|(_, tail)| tail.split_once(end))
        .expect("missing HTML marker")
        .0
}

pub(super) fn wait_path(page: &Response) -> &str {
    assert_eq!(page.status, 200);
    assert_eq!(
        page.header("content-type").split(';').next(),
        Some("text/html")
    );
    let policy = page.header("content-security-policy");
    for required in [
        "default-src 'none'",
        "style-src 'unsafe-inline'",
        "img-src data:",
        "frame-ancestors 'none'",
        "base-uri 'none'",
        "form-action 'none'",
    ] {
        assert!(
            policy.split(';').any(|part| part.trim() == required),
            "{required}"
        );
    }
    assert!(
        !policy
            .split(';')
            .any(|part| part.trim().starts_with("script-src"))
    );
    assert_eq!(page.header("x-frame-options"), "DENY");
    assert_eq!(page.header("referrer-policy"), "no-referrer");
    assert!(!page.body.contains("<script"));
    let path = text_after(
        &page.body,
        "<meta http-equiv=\"refresh\" content=\"2;url=",
        '"',
    );
    assert!(path.starts_with("/authorize/wait?sid="));
    path
}
