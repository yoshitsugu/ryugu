//! Markdown as Pango markup for one `Label`. TODO bodies carry text
//! from mail and chat, so every piece of text and every URL is
//! escaped, only http(s) links become targets, and syntax this view
//! does not format (raw HTML, images, tables, quotes) is shown as the
//! source text instead of being dropped.
use gtk4::glib::markup_escape_text as escape;
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd, TextMergeWithOffset};

fn is_web(url: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        url.len() > scheme.len()
            && url
                .get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
}

struct Writer {
    out: String,
    /// Newlines owed before the next output. Deferred so that block
    /// ends never leave trailing blank lines.
    owed: usize,
    lists: Vec<Option<u64>>,
    in_link: bool,
    in_code_block: bool,
}

impl Writer {
    fn push(&mut self, markup: &str) {
        if !self.out.is_empty() {
            for _ in 0..self.owed {
                self.out.push('\n');
            }
        }
        self.owed = 0;
        self.out.push_str(markup);
    }

    fn block_end(&mut self) {
        let gap = if self.lists.is_empty() { 2 } else { 1 };
        self.owed = self.owed.max(gap);
    }

    fn anchor(&mut self, url: &str, text: &str) {
        let url = escape(url);
        self.push(&format!(
            "<a href=\"{url}\" title=\"{url}\">{}</a>",
            escape(text)
        ));
    }

    /// Plain text, with bare http(s) URLs made into links because
    /// pasted and generated bodies rarely use the bracket syntax.
    fn text(&mut self, text: &str) {
        if self.in_link || self.in_code_block {
            self.push(&escape(text));
            return;
        }
        let mut rest = text;
        while let Some(start) = rest
            .match_indices("http")
            .map(|(i, _)| i)
            .find(|&i| is_web(&rest[i..]))
        {
            // Stopping at non-ASCII keeps Japanese text that follows a
            // URL without a space out of the link.
            let end = rest[start..]
                .find(|c: char| c.is_whitespace() || !c.is_ascii() || "<>\"'`".contains(c))
                .map_or(rest.len(), |n| start + n);
            let url = rest[start..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
            if !is_web(url) {
                self.push(&escape(&rest[..end]));
                rest = &rest[end..];
                continue;
            }
            self.push(&escape(&rest[..start]));
            self.anchor(url, url);
            rest = &rest[start + url.len()..];
        }
        self.push(&escape(rest));
    }
}

pub fn to_pango(source: &str) -> String {
    let mut w = Writer {
        out: String::new(),
        owed: 0,
        lists: vec![],
        in_link: false,
        in_code_block: false,
    };
    let options = Options::ENABLE_TASKLISTS | Options::ENABLE_STRIKETHROUGH;
    // Merged so a bare URL is one text event even where the parser
    // splits text at `_`, `~` or `*`.
    let mut events = TextMergeWithOffset::new(Parser::new_ext(source, options).into_offset_iter());
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(tag) => match &tag {
                Tag::Paragraph | Tag::HtmlBlock => {}
                Tag::Heading { level, .. } => w.push(match level {
                    HeadingLevel::H1 => "<span size=\"x-large\" weight=\"bold\">",
                    HeadingLevel::H2 => "<span size=\"large\" weight=\"bold\">",
                    _ => "<span weight=\"bold\">",
                }),
                Tag::List(first) => w.lists.push(*first),
                Tag::Item => {
                    w.owed = w.owed.max(1);
                    let indent = "    ".repeat(w.lists.len().saturating_sub(1));
                    let marker = match w.lists.last_mut() {
                        Some(Some(n)) => {
                            *n += 1;
                            format!("{}. ", *n - 1)
                        }
                        _ => "• ".to_owned(),
                    };
                    w.push(&format!("{indent}{marker}"));
                }
                Tag::CodeBlock(_) => {
                    w.push("<tt>");
                    w.in_code_block = true;
                }
                Tag::Emphasis => w.push("<i>"),
                Tag::Strong => w.push("<b>"),
                Tag::Strikethrough => w.push("<s>"),
                Tag::Link { dest_url, .. } if is_web(dest_url) => {
                    let url = escape(dest_url);
                    w.push(&format!("<a href=\"{url}\" title=\"{url}\">"));
                    w.in_link = true;
                }
                // Everything else keeps its source text: skip the
                // events inside and print the range they came from.
                _ => {
                    let mut depth = 1;
                    for (inner, _) in events.by_ref() {
                        match inner {
                            Event::Start(_) => depth += 1,
                            Event::End(_) => depth -= 1,
                            _ => {}
                        }
                        if depth == 0 {
                            break;
                        }
                    }
                    w.push(&escape(source[range].trim_end()));
                    if !matches!(tag, Tag::Link { .. } | Tag::Image { .. }) {
                        w.block_end();
                    }
                }
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph | TagEnd::HtmlBlock => w.block_end(),
                TagEnd::Heading(_) => {
                    w.push("</span>");
                    w.block_end();
                }
                TagEnd::List(_) => {
                    w.lists.pop();
                    w.block_end();
                }
                TagEnd::Item => w.owed = w.owed.max(1),
                TagEnd::CodeBlock => {
                    w.in_code_block = false;
                    if w.out.ends_with('\n') {
                        w.out.pop();
                    }
                    w.push("</tt>");
                    w.block_end();
                }
                TagEnd::Emphasis => w.push("</i>"),
                TagEnd::Strong => w.push("</b>"),
                TagEnd::Strikethrough => w.push("</s>"),
                TagEnd::Link => {
                    w.in_link = false;
                    w.push("</a>");
                }
                _ => {}
            },
            Event::Text(text) => w.text(&text),
            Event::Code(code) => {
                w.push(&format!("<tt>{}</tt>", escape(&code)));
            }
            Event::InlineHtml(html) => w.push(&escape(&html)),
            // Each line of an HTML block arrives with its newline.
            Event::Html(html) => {
                w.push(&escape(html.trim_end_matches('\n')));
                w.owed = 1;
            }
            Event::SoftBreak | Event::HardBreak => w.push("\n"),
            Event::Rule => {
                w.push("────────────");
                w.block_end();
            }
            Event::TaskListMarker(done) => w.push(if done { "☑ " } else { "☐ " }),
            Event::InlineMath(_) | Event::DisplayMath(_) | Event::FootnoteReference(_) => {
                w.push(&escape(&source[range]));
            }
        }
    }
    if !well_formed(&w.out) {
        eprintln!("ryugu-app: Markdown preview produced invalid markup; showing the source");
        return escape(source).to_string();
    }
    w.out
}

/// Guards against a converter bug blanking the body: `Label` shows
/// nothing when its markup does not parse. Pango does not know the
/// `<a>` element that `Label` adds, so anchors are checked as spans.
/// All text is escaped, so `<a ` can only be an anchor written here.
fn well_formed(markup: &str) -> bool {
    let mut probe = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(start) = rest.find("<a ") {
        let Some(end) = rest[start..].find('>') else {
            return false;
        };
        probe.push_str(&rest[..start]);
        probe.push_str("<span>");
        rest = &rest[start + end + 1..];
    }
    probe.push_str(rest);
    gtk4::pango::parse_markup(&probe.replace("</a>", "</span>"), '\0').is_ok()
}

pub fn label(source: &str) -> gtk4::Label {
    let l = gtk4::Label::new(None);
    l.set_markup(&to_pango(source));
    l.set_xalign(0.);
    l.set_wrap(true);
    l.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    l.set_selectable(true);
    l
}

/// A list of URLs, one per line. Not Markdown: `_` and `*` in a URL
/// must stay literal.
pub fn links(urls: &[&str]) -> gtk4::Label {
    let markup = urls
        .iter()
        .map(|url| {
            let text = escape(url);
            if is_web(url) {
                format!("<a href=\"{text}\" title=\"{text}\">{text}</a>")
            } else {
                text.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let l = label("");
    l.set_markup(&markup);
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_the_supported_subset() {
        let out = to_pango(
            "# Plan\n\nDo **this** and *that* with `code`.\n\n- [ ] open\n- [x] closed\n  - nested\n\n1. one\n2. two\n\n```\nlet a = 1 < 2;\n```\n",
        );
        assert_eq!(
            out,
            "<span size=\"x-large\" weight=\"bold\">Plan</span>\n\n\
             Do <b>this</b> and <i>that</i> with <tt>code</tt>.\n\n\
             • ☐ open\n• ☑ closed\n    • nested\n\n\
             1. one\n2. two\n\n\
             <tt>let a = 1 &lt; 2;</tt>"
        );
    }

    #[test]
    fn only_web_links_become_targets_and_everything_is_escaped() {
        let out = to_pango(
            "[ok](https://example.com/a?b=1&c=2) [bad](javascript:alert(1)) \
             bare https://example.com/x). <a href=\"x\">raw</a> <span size=\"1\">&amp;",
        );
        assert_eq!(out.matches("<a ").count(), 2);
        assert!(out.contains("href=\"https://example.com/a?b=1&amp;c=2\""));
        assert!(out.contains("href=\"https://example.com/x\""));
        assert!(out.contains("[bad](javascript:alert(1))"));
        assert!(out.contains("&lt;a href=&quot;x&quot;&gt;raw&lt;/a&gt;"));
        assert!(out.ends_with("&lt;span size=&quot;1&quot;&gt;&amp;"));
        assert!(well_formed(&out));
    }

    #[test]
    fn unsupported_syntax_keeps_its_source_text() {
        let out =
            to_pango("> quoted <b>\n\n![img](https://example.com/i.png)\n\n<div>\nhtml\n</div>\n");
        assert!(out.contains("&gt; quoted &lt;b&gt;"));
        assert!(out.contains("![img](https://example.com/i.png)"));
        assert!(out.contains("&lt;div&gt;\nhtml\n&lt;/div&gt;"));
        assert!(!out.contains("<a "));
    }

    #[test]
    fn bare_urls_survive_markdown_punctuation_and_stop_at_japanese_text() {
        let out =
            to_pango("httpd を再起動 https://example.com/~user/_next/a*bを確認。httpsあ http://");
        assert_eq!(out.matches("<a ").count(), 1);
        assert!(out.contains(">https://example.com/~user/_next/a*b</a>を確認。"));
    }

    #[test]
    fn link_text_is_escaped_and_code_urls_are_not_linked() {
        let out = to_pango("[<b>&](https://example.com/\"q\") `https://example.com/c`");
        assert!(out.contains("&lt;b&gt;&amp;</a>"));
        assert_eq!(out.matches("<a ").count(), 1);
        assert!(well_formed(&out));
    }
}
