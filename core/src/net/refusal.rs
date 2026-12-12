//! A refused answer as core keeps it: the status, the problem body's closed
//! `code` and `Retry-After` in whole seconds (RFC 9457; RFC 9110 §10.2.3;
//! docs/guidelines/app.md F3; backend task 27). Match the code, never the detail.

use reqwest::header::{CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use serde::Deserialize;

use super::NetError;

pub(crate) fn refused(status: u16, headers: &HeaderMap, body: &[u8]) -> NetError {
    NetError::Refused {
        status,
        code: code(headers, body),
        retry_after: retry_after(headers),
    }
}

fn code(headers: &HeaderMap, body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Problem {
        code: Option<String>,
    }

    let media_type = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    if !media_type
        .split(';')
        .next()?
        .trim()
        .eq_ignore_ascii_case("application/problem+json")
    {
        return None;
    }
    let problem: Problem = serde_json::from_slice(body).ok()?;
    problem.code.filter(|code| {
        code.len() <= 48
            && code.starts_with(|c: char| c.is_ascii_lowercase())
            && code.split('_').all(|word| {
                !word.is_empty()
                    && word
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
    })
}

fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let seconds = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if !seconds.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    seconds.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn headers(media_type: &'static str, wait: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(media_type));
        headers.insert(RETRY_AFTER, HeaderValue::from_static(wait));
        headers
    }

    #[test]
    fn a_problem_body_gives_its_code_and_wait() {
        let headers = headers("application/problem+json; charset=utf-8", "7");
        assert_eq!(
            refused(
                429,
                &headers,
                br#"{"code":"rate_limited","detail":"try again"}"#
            ),
            NetError::Refused {
                status: 429,
                code: Some("rate_limited".to_owned()),
                retry_after: Some(7),
            },
        );
    }

    #[test]
    fn a_body_that_is_not_a_problem_has_no_code() {
        for media_type in ["text/html", "application/problem+json-other"] {
            let headers = headers(media_type, "7");
            let error = refused(429, &headers, br#"{"code":"rate_limited"}"#);
            assert_eq!(error.code(), None);
            assert!(error.is(429, "rate_limited"));
        }
    }

    #[test]
    fn a_retry_after_date_is_not_read() {
        let headers = headers("application/problem+json", "Fri, 31 Dec 1999 23:59:59 GMT");
        assert_eq!(refused(429, &headers, b"").retry_after(), None);
    }

    #[test]
    fn an_odd_code_is_dropped() {
        let headers = headers("application/problem+json", "7");
        for body in [
            br#"{"code":"Rate-Limited!"}"#.as_slice(),
            br#"{"code":""}"#,
            br#"{"code":"this_code_is_far_longer_than_forty_eight_characters"}"#,
        ] {
            assert_eq!(refused(429, &headers, body).code(), None);
        }
    }
}
