//! Only worker-provided GitHub PR URLs become targets. Digest text can
//! reference a number but cannot supply an arbitrary URI or GTK markup.
use super::Panel;
use gtk4::{glib::markup_escape_text as escape, prelude::*};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const PREFIX: &str = "https://github.com/";

fn urls(text: &str) -> impl Iterator<Item = (usize, &str, &str, &str)> {
    text.match_indices(PREFIX).filter_map(move |(i, _)| {
        if text[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || "/=&".contains(c)) {
            return None;
        }
        let url = text[i..]
            .split(|c: char| c.is_whitespace() || ")]}>、。）」】,<>\"'".contains(c))
            .next()?
            .trim_end_matches('.');
        let base = url.split(['#', '?']).next()?;
        let mut parts = base[PREFIX.len()..].split('/');
        for name in [parts.next()?, parts.next()?] {
            if name.is_empty()
                || matches!(name, "." | "..")
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            {
                return None;
            }
        }
        if parts.next()? != "pull" {
            return None;
        }
        let id = parts.next()?;
        if parts.next().is_some()
            || id.is_empty()
            || !id.bytes().all(|c| c.is_ascii_digit())
            || url[PREFIX.len()..].contains("://")
            || !url.is_ascii()
            || url.contains(['\\', '\0'])
        {
            return None;
        }
        Some((i, id, base, url))
    })
}

pub(super) struct Links<'a>(BTreeMap<&'a str, Option<&'a str>>);

impl<'a> Links<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        let mut map = BTreeMap::new();
        for (_, id, base, url) in urls(source) {
            map.entry(id)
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
            for (start, _) in text.match_indices('#') {
                let digits = &text[start + 1..];
                let n = digits.bytes().take_while(u8::is_ascii_digit).count();
                if let Some(Some(url)) = self.0.get(&digits[..n]) {
                    anchor(start, start + 1 + n, url);
                }
            }
        }
        out.push_str(&escape(&text[cursor..]));
        out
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
        ] {
            assert!(Links::new(bad).0.is_empty());
        }
    }
}
