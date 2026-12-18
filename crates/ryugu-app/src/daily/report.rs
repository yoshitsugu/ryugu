//! Show the worker's explicit priorities. Never infer urgency from order,
//! author, PR number or the number of comments.
mod chart;
mod links;
use super::{Panel, card::expandable, label};
use links::Links;

fn pr_header(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let line = line
        .strip_prefix("- ")
        .or_else(|| {
            let (n, body) = line.split_once(". ")?;
            n.parse::<usize>().ok().map(|_| body)
        })
        .unwrap_or(line);
    let digits = line.strip_prefix("PR #")?;
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    (n > 0).then(|| digits.split_at(n))
}

fn action(line: &str) -> Option<&str> {
    let body = line.trim().strip_prefix("必要な対応")?;
    body.strip_prefix([':', '：'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn priority_rows(body: &str) -> Option<Vec<(&str, &str, &str)>> {
    let mut rows = Vec::new();
    let mut current = None;
    for line in body.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((id, rest)) = pr_header(line) {
            if current.is_some() {
                return None;
            }
            current = Some((id, rest.split("https://").next()?.trim()));
        } else if let Some(next) = action(line) {
            let (id, title) = current.take()?;
            rows.push((id, title, next));
        } else if current.is_none() {
            return None;
        }
    }
    (current.is_none() && !rows.is_empty()).then_some(rows)
}

fn priority(p: &Panel, body: &str, links: &Links) {
    let Some(rows) =
        priority_rows(body).filter(|rows| !rows.iter().any(|(id, _, _)| links.ambiguous(id)))
    else {
        label(p, tr!("優先", "Priority"), "heading");
        links.label(p, body, "", true);
        return;
    };
    let mut groups: Vec<(&str, &str, Vec<&str>)> = vec![];
    for (id, title, next) in rows {
        if let Some(group) = groups.iter_mut().find(|g| g.0 == id) {
            group.2.push(next);
        } else {
            groups.push((id, title, vec![next]));
        }
    }
    label(
        p,
        &tr_format!("優先　{}件のPR", "Priority PRs: {}", groups.len()),
        "brief-head",
    );
    for (id, title, actions) in groups {
        links.label(p, &format!("PR #{id}　{title}"), "heading", false);
        for next in actions {
            links.label(p, &format!("• {next}"), "", false);
        }
    }
    links.label(
        &expandable(p, tr!("優先項目の根拠とリンク", "Evidence and links")),
        body,
        "",
        true,
    );
}

/// A reported field shown as written, with the URLs it contains made
/// clickable.
pub(super) fn linked(p: &Panel, text: &str) {
    Links::new(text).label(p, text, "", true);
}

const REPORTED: [&str; 4] = ["summary", "tests_run", "changed_files", "open_issues"];

/// What the worker reported, so a URL given under open issues or tests
/// can back a reference in the summary or digest.
fn reported_text(result: &super::Value) -> String {
    let mut out = String::new();
    for value in REPORTED.iter().map(|key| &result[*key]) {
        for text in std::iter::once(value)
            .chain(super::items(value))
            .filter_map(super::Value::as_str)
        {
            out.push_str(text);
            out.push('\n');
        }
    }
    out
}

pub(super) fn render(
    p: &Panel,
    result: &super::Value,
    digest: &super::Value,
    digest_pending: bool,
) {
    let summary = super::field(result, "summary");
    let source = reported_text(result);
    let links = Links::new(&source);
    if digest_pending && digest["lead"].as_str().is_none() {
        // Raw output stays readable, dimmed, until the digest
        // replaces it. Not folded: the operator may be reading it.
        label(
            p,
            tr!("Chief が要約中…", "Chief is summarizing…"),
            "brief-note",
        );
        links.label(p, summary, "brief-note", true);
        return;
    }
    if let Some(lead) = digest["lead"].as_str() {
        label(p, tr!("Chief の要約", "Chief summary"), "brief-head");
        links.label(p, lead, "heading", false);
        for next in super::items(&digest["actions"])
            .iter()
            .filter_map(super::Value::as_str)
        {
            links.label(p, &format!("• {next}"), "", false);
        }
        links.label(p, super::field(digest, "context"), "brief-note", false);
        chart::draw(p, summary, &links, false);
        links.label(
            &expandable(p, tr!("ワーカーの原文と根拠", "Worker report and evidence")),
            summary,
            "",
            true,
        );
        return;
    }
    let mut sections = summary.split("\n■ ");
    let intro = sections.next().unwrap_or_default().trim();
    let rest = sections.collect::<Vec<_>>();
    if !rest
        .iter()
        .any(|section| section.lines().next().is_some_and(|s| s.trim() == "優先"))
    {
        if !chart::draw(p, summary, &links, true) {
            links.label(p, summary, "", true);
        }
        return;
    }
    let (lead, context) = intro
        .split_once('\n')
        .or_else(|| intro.split_once("。 "))
        .unwrap_or((intro, ""));
    links.label(p, lead, "heading", false);
    if !context.is_empty() {
        links.label(
            &expandable(p, tr!("調査の範囲と補足", "Scope and notes")),
            context,
            "",
            true,
        );
    }
    for section in rest {
        let (title, body) = section.split_once('\n').unwrap_or((section, ""));
        let body = body.trim();
        match title.trim() {
            "優先" => priority(p, body, &links),
            other
                if ["任意", "bot", "相手の確認待ち", "レビュー依頼", "参考"]
                    .iter()
                    .any(|key| {
                        other.strip_prefix(key).is_some_and(|tail| {
                            tail.is_empty() || tail.starts_with(['（', '(', ':', '：', ' '])
                        })
                    })
                    && other.chars().count() < 52
                    && !body.is_empty() =>
            {
                links.label(&expandable(p, other), body, "", true);
            }
            other => {
                label(p, other, "heading");
                links.label(p, body, "", true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_separate_actions_on_one_pr() {
        let text = "1. PR #42(一覧) https://example.com/42\n要点: 遅い\n必要な対応: 計測\n2. PR #42 https://example.com/42\n必要な対応：修正";
        assert_eq!(
            priority_rows(text).unwrap(),
            vec![("42", "(一覧)", "計測"), ("42", "", "修正")]
        );
    }
    #[test]
    fn links_come_from_every_reported_field() {
        let result = serde_json::json!({
            "summary": "#7 を修正",
            "open_issues": "https://github.com/a/b/issues/7",
            "tests_run": ["cargo test", "https://team.atlassian.net/browse/ABC-1"],
            "nested": {"ignored": "https://github.com/a/b/issues/8"},
        });
        let source = reported_text(&result);
        let links = Links::new(&source);
        assert_eq!(links.markup("#7 ABC-1", false).matches("<a ").count(), 2);
        assert_eq!(links.markup("#8", false), "#8");
        assert_eq!(links.markup("c/d#7 C#7", false), "c/d#7 C#7");
        let japanese = Links::new(
            "https://github.com/a/b/issues/7を修正。確認: https://github.com/a/b/pull/9:",
        );
        assert_eq!(japanese.markup("#7 #9", false).matches("<a ").count(), 2);
    }
    #[test]
    fn keeps_ambiguous_reports_in_full() {
        for text in [
            "PR #1\n未確認",
            "PR #1\nPR #2\n必要な対応: 修正",
            "PR #1\n必要な対応: 修正\nただし保留",
            "PR #\n必要な対応: 確認",
        ] {
            assert!(priority_rows(text).is_none());
        }
    }
}
