//! Show the worker's explicit priorities. Never infer urgency from order,
//! author, PR number or the number of comments.
use super::{Panel, card::expandable, label};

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

fn priority(p: &Panel, body: &str) {
    let Some(rows) = priority_rows(body) else {
        label(p, "優先", "heading");
        label(p, body, "");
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
    label(p, &format!("優先　{}件のPR", groups.len()), "brief-head");
    for (id, title, actions) in groups {
        label(p, &format!("PR #{id}　{title}"), "heading");
        for next in actions {
            label(p, &format!("• {next}"), "");
        }
    }
    label(&expandable(p, "優先項目の根拠とリンク"), body, "");
}

pub(super) fn render(p: &Panel, summary: &str, digest: &super::Value) {
    if let Some(lead) = digest["lead"].as_str() {
        label(p, "Manager の要約", "brief-head");
        label(p, lead, "heading");
        for next in super::items(&digest["actions"])
            .iter()
            .filter_map(super::Value::as_str)
        {
            label(p, &format!("• {next}"), "");
        }
        label(p, super::field(digest, "context"), "brief-note");
        label(&expandable(p, "ワーカーの原文と根拠"), summary, "");
        return;
    }
    let mut sections = summary.split("\n■ ");
    let intro = sections.next().unwrap_or_default().trim();
    let rest = sections.collect::<Vec<_>>();
    if !rest
        .iter()
        .any(|section| section.lines().next().is_some_and(|s| s.trim() == "優先"))
    {
        label(p, summary, "");
        return;
    }
    let (lead, context) = intro
        .split_once('\n')
        .or_else(|| intro.split_once("。 "))
        .unwrap_or((intro, ""));
    label(p, lead, "heading");
    if !context.is_empty() {
        label(&expandable(p, "調査の範囲と補足"), context, "");
    }
    for section in rest {
        let (title, body) = section.split_once('\n').unwrap_or((section, ""));
        let body = body.trim();
        match title.trim() {
            "優先" => priority(p, body),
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
                label(&expandable(p, other), body, "");
            }
            other => {
                label(p, other, "heading");
                label(p, body, "");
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
