//! Deterministic PR-review trigger. The daemon extracts pull request
//! URLs from the raw worker result, so the independent review gate
//! does not depend on the worker's summary mentioning the PR. The
//! manager route stays as a second path (it also covers re-review
//! after new commits, which this trigger deliberately does not: one
//! daemon-enqueued review per PR URL, deduplicated by idempotency
//! key, which also stops the reviewer's own result from looping).

/// Strict `https://github.com/<owner>/<repo>/pull/<number>` URLs.
/// Owner and repo allow GitHub's name characters; the number is
/// digits only and not followed by another name character, so a
/// quoted or truncated URL does not match.
pub fn extract_pr_urls(text: &str) -> Vec<String> {
    const PREFIX: &str = "https://github.com/";
    let mut urls = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(PREFIX) {
        let tail = &rest[at + PREFIX.len()..];
        rest = tail;
        let Some((owner, tail)) = split_name(tail) else {
            continue;
        };
        let Some(tail) = tail.strip_prefix('/') else {
            continue;
        };
        let Some((repo, tail)) = split_name(tail) else {
            continue;
        };
        let Some(tail) = tail.strip_prefix("/pull/") else {
            continue;
        };
        let digits: usize = tail.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            continue;
        }
        let after = tail[digits..].chars().next();
        if after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            continue;
        }
        let url = format!("{PREFIX}{owner}/{repo}/pull/{}", &tail[..digits]);
        if !urls.contains(&url) {
            urls.push(url);
        }
        rest = &tail[digits..];
    }
    urls
}

fn split_name(text: &str) -> Option<(&str, &str)> {
    let len = text
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        .count();
    (len > 0).then(|| text.split_at(len))
}

#[cfg(test)]
mod tests {
    use super::extract_pr_urls;

    #[test]
    fn extracts_strict_pr_urls_once() {
        let text = "opened https://github.com/yoshitsugu/ryugu/pull/22 and \
                    again https://github.com/yoshitsugu/ryugu/pull/22. \
                    See https://github.com/a-b/c.d_e/pull/7/files";
        assert_eq!(
            extract_pr_urls(text),
            [
                "https://github.com/yoshitsugu/ryugu/pull/22",
                "https://github.com/a-b/c.d_e/pull/7",
            ]
        );
    }

    #[test]
    fn rejects_lookalikes() {
        for text in [
            "http://github.com/o/r/pull/1",
            "https://github.com/o/r/pull/",
            "https://github.com/o/r/pull/1x",
            "https://github.com/o/r/issues/1",
            "https://evil.example/github.com/o/r/pull/1",
            "https://github.com/o//pull/1",
        ] {
            assert!(extract_pr_urls(text).is_empty(), "{text}");
        }
    }
}
