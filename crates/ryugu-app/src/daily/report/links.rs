//! Only URLs the worker reported become targets, and only of known
//! kinds: GitHub pull requests and issues, Jira Cloud issues, and Slack
//! messages. Digest text can reference a number or an issue key but
//! cannot supply an arbitrary URI or GTK markup.
use super::Panel;
use gtk4::{glib::markup_escape_text as escape, prelude::*};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const SCHEME: &str = "https://";

fn name(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && part
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn digits(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit())
}

/// A Jira issue key such as `ABC-123`.
fn issue_key(part: &str) -> bool {
    part.split_once('-').is_some_and(|(project, number)| {
        project.len() >= 2
            && project.starts_with(|c: char| c.is_ascii_uppercase())
            && project
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && digits(number)
    })
}

enum Target<'a> {
    /// A digest may refer to the URL by this number or key.
    Referable(&'a str),
    /// Linked only where the URL is written out in full.
    FullOnly,
}

fn classify<'a>(host: &str, path: &'a str) -> Option<Target<'a>> {
    let parts = path.split('/').collect::<Vec<_>>();
    let subdomain = |domain: &str| host.strip_suffix(domain).is_some_and(name);
    match parts[..] {
        [owner, repo, "pull" | "issues", id]
            if host == "github.com" && name(owner) && name(repo) && digits(id) =>
        {
            Some(Target::Referable(id))
        }
        ["browse", key] if subdomain(".atlassian.net") && issue_key(key) => {
            Some(Target::Referable(key))
        }
        ["archives", channel, message]
            if subdomain(".slack.com")
                && name(channel)
                && message.strip_prefix('p').is_some_and(digits) =>
        {
            Some(Target::FullOnly)
        }
        _ => None,
    }
}

/// Recognized URLs as (offset, reference, URL without query or
/// fragment, full URL).
fn urls(text: &str) -> impl Iterator<Item = (usize, Option<&str>, &str, &str)> {
    text.match_indices(SCHEME).filter_map(move |(i, _)| {
        if text[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || "/=&".contains(c)) {
            return None;
        }
        let url = text[i..]
            // Non-ASCII ends a URL: Japanese text often follows one
            // without a space.
            .split(|c: char| c.is_whitespace() || !c.is_ascii() || ")]}>,<>\"'".contains(c))
            .next()?
            .trim_end_matches(['.', ':', ';', '!', '?']);
        if url[SCHEME.len()..].contains("://") || url.contains(['\\', '\0']) {
            return None;
        }
        let base = url.split(['#', '?']).next()?;
        let (host, path) = base[SCHEME.len()..].split_once('/')?;
        let key = match classify(host, path)? {
            Target::Referable(key) => Some(key),
            Target::FullOnly => None,
        };
        Some((i, key, base, url))
    })
}

pub(super) struct Links<'a>(BTreeMap<&'a str, Option<&'a str>>);

impl<'a> Links<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        let mut map = BTreeMap::new();
        for (_, key, base, url) in urls(source) {
            let Some(key) = key else { continue };
            map.entry(key)
                .and_modify(|target: &mut Option<&str>| {
                    if let Some(old) = *target
                        && old != url
                    {
                        *target = (old.split(['#', '?']).next() == Some(base)).then_some(base);
                    }
                })
                .or_insert(Some(url));
        }
        Self(map)
    }

    pub(super) fn ambiguous(&self, id: &str) -> bool {
        self.0.get(id) == Some(&None)
    }

    pub(super) fn markup(&self, text: &str, original: bool) -> String {
        let mut out = String::new();
        let mut cursor = 0;
        let mut anchor = |start: usize, end: usize, url: &str| {
            out.push_str(&escape(&text[cursor..start]));
            let _ = write!(
                out,
                "<a href=\"{}\" title=\"{}\">{}</a>",
                escape(url),
                escape(url),
                escape(&text[start..end])
            );
            cursor = end;
        };
        if original {
            for (start, _, _, url) in urls(text) {
                anchor(start, start + url.len(), url);
            }
        } else {
            for (start, end, url) in self.references(text) {
                anchor(start, end, url);
            }
        }
        out.push_str(&escape(&text[cursor..]));
        out
    }

    /// Where digest text refers to a reported URL: `#42` for a GitHub
    /// number, or a Jira key written as a whole word.
    fn references(&self, text: &str) -> Vec<(usize, usize, &'a str)> {
        let mut found = vec![];
        for (start, _) in text.match_indices('#') {
            // `owner/repo#7` names another repository than the one a
            // bare `#7` was reported for.
            if text[..start].ends_with(|c: char| c.is_ascii_alphanumeric() || "/_.-".contains(c)) {
                continue;
            }
            let digits = &text[start + 1..];
            let n = digits.bytes().take_while(u8::is_ascii_digit).count();
            if let Some(Some(url)) = self.0.get(&digits[..n]) {
                found.push((start, start + 1 + n, *url));
            }
        }
        let word = |c: char| c.is_ascii_alphanumeric() || c == '-';
        for (key, url) in &self.0 {
            let Some(url) = url.filter(|_| issue_key(key)) else {
                continue;
            };
            for (start, _) in text.match_indices(key) {
                let end = start + key.len();
                if !text[..start].ends_with(word) && !text[end..].starts_with(word) {
                    found.push((start, end, url));
                }
            }
        }
        found.sort_unstable();
        found
    }

    pub(super) fn label(&self, p: &Panel, text: &str, style: &str, original: bool) {
        if text.is_empty() {
            return;
        }
        let l = gtk4::Label::new(None);
        l.set_markup(&self.markup(text, original));
        l.set_xalign(0.);
        l.set_wrap(true);
        l.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        l.set_selectable(true);
        if !style.is_empty() {
            l.add_css_class(style);
        }
        p.append(&l);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_comment_targets_and_escape_all_text() {
        let src = "https://github.com/org/repo/pull/42?a=b&c=d#discussion_r1";
        let links = Links::new(src);
        let html = links.markup("<b>#42</b> #420", false);
        assert!(html.contains("?a=b&amp;c=d#discussion_r1"));
        assert!(html.contains("&lt;b&gt;"));
        assert_eq!(html.matches("<a ").count(), 1);
        assert!(links.markup(src, true).contains("<a "));
    }
    #[test]
    fn ambiguity_and_untrusted_uris() {
        let src = "https://github.com/a/b/pull/1#one https://github.com/a/b/pull/1#two";
        assert_eq!(
            Links::new(src).0["1"],
            Some("https://github.com/a/b/pull/1")
        );
        let cross = format!("{src} https://github.com/b/c/pull/1");
        assert_eq!(Links::new(&cross).markup("#1", false), "#1");
        for bad in [
            "https://github.com.evil/a/b/pull/1",
            "file:///tmp",
            "#1",
            "https://github.com/../b/pull/1",
            "https://github.com/a/b/pulls/1",
            "https://github.com/a/b/issues/1/x",
            "https://evilatlassian.net/browse/ABC-1",
            "https://evilslack.com/archives/C1/p1",
            "https://atlassian.net/browse/ABC-1",
            "https://team.atlassian.net.evil.example/browse/ABC-1",
            "https://team.atlassian.net/browse/abc-1",
            "https://team.slack.com.evil.example/archives/C1/p1",
            "http://team.atlassian.net/browse/ABC-1",
        ] {
            assert!(Links::new(bad).0.is_empty(), "{bad}");
            assert!(!Links::new(bad).markup(bad, true).contains("<a "), "{bad}");
        }
    }
    #[test]
    fn issues_jira_keys_and_slack_messages() {
        let src = "https://github.com/a/b/issues/7 https://team.atlassian.net/browse/ABC-12?focusedCommentId=3 \
                   https://team.slack.com/archives/C01AB/p1700000000000100?thread_ts=1.2&cid=C01AB";
        let links = Links::new(src);
        assert_eq!(links.markup(src, true).matches("<a ").count(), 3);
        let html = links.markup("#7 と ABC-12 を確認。ABC-123 と XABC-12 は別件", false);
        assert_eq!(html.matches("<a ").count(), 2);
        assert!(html.contains(">#7</a>"));
        assert!(html.contains("focusedCommentId=3\">ABC-12</a>"));
        // The same key on two sites cannot be told apart from the text.
        let two = "https://a.atlassian.net/browse/ABC-1 https://b.atlassian.net/browse/ABC-1";
        assert_eq!(Links::new(two).markup("ABC-1", false), "ABC-1");
    }
}
