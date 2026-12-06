use std::{borrow::Cow, fmt::Write, ops::Range};

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use url::Url;

struct Table<'a> {
    range: Range<usize>,
    rows: Vec<Vec<&'a str>>,
    last_cell_end: usize,
    overflow: bool,
}

/// Translate common Markdown that Discord displays as plain syntax.
pub fn render_markdown(source: &str) -> Cow<'_, str> {
    let tables = render_tables(source);
    match render_chat_markup(&tables) {
        Cow::Borrowed(_) => tables,
        Cow::Owned(rendered) => Cow::Owned(rendered),
    }
}

fn render_tables(source: &str) -> Cow<'_, str> {
    let mut rendered = String::new();
    let mut copied = 0;
    let mut table: Option<Table<'_>> = None;
    for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::Table(_)) => {
                table = Some(Table {
                    range,
                    rows: Vec::new(),
                    last_cell_end: 0,
                    overflow: false,
                });
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                if let Some(table) = &mut table {
                    table.rows.push(Vec::new());
                }
            }
            Event::Start(Tag::TableCell) => {
                if let Some(table) = &mut table
                    && let Some(row) = table.rows.last_mut()
                {
                    row.push(source[range.clone()].trim());
                    table.last_cell_end = range.end;
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(table) = &mut table {
                    // CommonMark ignores extra cells. Leave an overfull row intact
                    // so translating the table cannot silently drop model output.
                    let tail = source[table.last_cell_end..range.end].trim();
                    table.overflow |= !tail.is_empty() && tail != "|";
                }
            }
            Event::End(TagEnd::Table) => {
                if let Some(table) = table.take()
                    && !table.overflow
                    && let Some(replacement) = table.render()
                {
                    rendered.push_str(&source[copied..table.range.start]);
                    let prefix = source[..table.range.start]
                        .rsplit('\n')
                        .next()
                        .unwrap_or_default();
                    let continuation: String = prefix
                        .chars()
                        .map(|ch| if matches!(ch, '>' | '\t') { ch } else { ' ' })
                        .collect();
                    for (index, line) in replacement.lines().enumerate() {
                        if index > 0 {
                            rendered.push('\n');
                            rendered.push_str(if line.is_empty() {
                                continuation.trim_end()
                            } else {
                                &continuation
                            });
                        }
                        rendered.push_str(line);
                    }
                    if source[table.range.clone()].ends_with('\n') {
                        rendered.push('\n');
                    }
                    copied = table.range.end;
                }
            }
            _ => {}
        }
    }
    if copied == 0 {
        Cow::Borrowed(source)
    } else {
        rendered.push_str(&source[copied..]);
        Cow::Owned(rendered)
    }
}

fn render_chat_markup(source: &str) -> Cow<'_, str> {
    let mut rendered = String::new();
    let mut copied = 0;
    let mut image: Option<(Range<usize>, Url, String)> = None;
    let mut setext_underline = None;
    let mut replace = |range: Range<usize>, value: &str| {
        rendered.push_str(&source[copied..range.start]);
        rendered.push_str(value);
        copied = range.end;
    };

    for (event, range) in Parser::new(source).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let raw = &source[range.clone()];
                let hashes = raw.bytes().take_while(|byte| *byte == b'#').count();
                if hashes > 3 {
                    replace(range.start..range.start + hashes, "###");
                } else if hashes == 0
                    && let Some((title, _)) = raw.trim_end_matches(['\r', '\n']).rsplit_once('\n')
                    && !title.contains('\n')
                {
                    replace(
                        range.start..range.start,
                        if level == HeadingLevel::H1 {
                            "# "
                        } else {
                            "## "
                        },
                    );
                    setext_underline = Some(range.start + title.len() + 1..range.end);
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some(underline) = setext_underline.take() {
                    replace(underline, "");
                }
            }
            Event::Rule => {
                let has_blank_line = source[..range.start].ends_with("\n\n")
                    || source[range.end..].starts_with('\n');
                replace(range, if has_blank_line { "" } else { "\n" });
            }
            Event::Start(Tag::Image { dest_url, .. }) if image.is_none() => {
                if let Ok(url) = Url::parse(&dest_url)
                    && matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none()
                {
                    image = Some((range, url, String::new()));
                }
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((_, _, label)) = &mut image {
                    label.push_str(&text);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, _, label)) = &mut image {
                    label.push(' ');
                }
            }
            Event::End(TagEnd::Image) => {
                if image.as_ref().is_some_and(|(span, _, _)| *span == range)
                    && let Some((span, url, label)) = image.take()
                {
                    let label = if label.trim().is_empty() {
                        "Open image".to_owned()
                    } else {
                        escape_link_label(label.trim())
                    };
                    let url = url.as_str().replace('(', "%28").replace(')', "%29");
                    replace(span, &format!("[{label}]({url})"));
                }
            }
            _ => {}
        }
    }
    if rendered.is_empty() && copied == 0 {
        Cow::Borrowed(source)
    } else {
        rendered.push_str(&source[copied..]);
        Cow::Owned(rendered)
    }
}

fn escape_link_label(label: &str) -> String {
    let mut escaped = String::with_capacity(label.len());
    for ch in label.chars() {
        if matches!(ch, '\\' | '[' | ']' | '*' | '_' | '~' | '|' | '`') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

impl Table<'_> {
    fn render(&self) -> Option<String> {
        let (headers, rows) = self.rows.split_first()?;
        if headers.is_empty() {
            return None;
        }
        let ranked = headers.len() >= 2
            && matches!(
                unbold(headers[0]).to_ascii_lowercase().as_str(),
                "#" | "rank"
            );
        let label_column = usize::from(ranked);
        let first_value = label_column + 1;
        let last_header = unbold(headers[headers.len() - 1]).to_ascii_lowercase();
        let has_total = headers.len() > first_value
            && (last_header == "total"
                || last_header.ends_with(" total")
                || last_header.starts_with("total "));
        let end_values = headers.len() - usize::from(has_total);
        let value_headers = &headers[first_value..end_values];
        let mut output = String::new();
        if rows.is_empty() {
            return Some(format!("Columns: {}", headers.join(" · ")));
        }
        if value_headers.len() >= 2 {
            let _ = write!(output, "In order: {}\n\n", value_headers.join(" · "));
        }
        for (index, row) in rows.iter().enumerate() {
            if index > 0 {
                output.push_str("\n\n");
            }
            if !ranked && !headers[label_column].is_empty() {
                let _ = write!(output, "{}: ", headers[label_column]);
            }
            output.push_str("**");
            if ranked {
                let rank = unbold(cell(row, 0));
                let separator = if rank.chars().all(|ch| ch.is_ascii_digit()) {
                    ". "
                } else {
                    " · "
                };
                let _ = write!(output, "{rank}{separator}");
            }
            output.push_str(unbold(cell(row, label_column)));
            output.push_str("**");
            if has_total {
                let _ = write!(
                    output,
                    " · {} **{}**",
                    unbold(headers[end_values]),
                    unbold(cell(row, end_values))
                );
            }
            match value_headers {
                [] => {}
                [header] => {
                    let _ = write!(output, " · {header}: {}", cell(row, first_value));
                }
                _ => {
                    output.push('\n');
                    for column in first_value..end_values {
                        if column > first_value {
                            output.push_str(" · ");
                        }
                        output.push_str(cell(row, column));
                    }
                }
            }
        }
        Some(output)
    }
}

fn cell<'a>(row: &[&'a str], column: usize) -> &'a str {
    row.get(column)
        .copied()
        .filter(|value| !value.is_empty())
        .unwrap_or("—")
}

fn unbold(text: &str) -> &str {
    text.strip_prefix("**")
        .and_then(|text| text.strip_suffix("**"))
        .filter(|text| !text.is_empty())
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_a_ranking_table_with_one_legend_and_readable_rows() {
        let input = "Snapshot 16:28 UTC.\n\n| # | Player | Nov 15–22 | Nov 22–29 | Total |\n| --- | --- | ---: | ---: | ---: |\n| 1 | Alice \\| Bob | `0` | 35 | **35** |\n| 2 | Étoile | 90 | | 90 |\n\nCurrent period is in progress.";
        assert_eq!(
            render_markdown(input),
            "Snapshot 16:28 UTC.\n\nIn order: Nov 15–22 · Nov 22–29\n\n**1. Alice \\| Bob** · Total **35**\n`0` · 35\n\n**2. Étoile** · Total **90**\n90 · —\n\nCurrent period is in progress."
        );
    }

    #[test]
    fn preserves_ordinary_discord_markup_and_tables_inside_code() {
        let input = "## Heading\n\n**Bold** [link](https://example.com) <t:0:R>\n\n```markdown\n| A | B |\n| --- | --- |\n| 1 | 2 |\n```\n\n- A list";
        assert!(matches!(render_markdown(input), Cow::Borrowed(_)));
        assert_eq!(render_markdown(input), input);
    }

    #[test]
    fn normalizes_common_markdown_to_discord_headings_spacing_and_links() {
        let input = "Report\n======\n\n##### Period details\n\nA finding.\n\n---\n\n![Points [chart]](https://example.com/chart(1).png)\n\n[Existing link](https://example.com)\n\n```markdown\n##### Example\n---\n![Example](https://example.com)\n```";
        assert_eq!(
            render_markdown(input),
            "# Report\n\n### Period details\n\nA finding.\n\n\n[Points \\[chart\\]](https://example.com/chart%281%29.png)\n\n[Existing link](https://example.com)\n\n```markdown\n##### Example\n---\n![Example](https://example.com)\n```"
        );
    }

    #[test]
    fn keeps_quoted_table_rows_quoted_and_does_not_discard_extra_cells() {
        let quote = "> | Name | Value |\n> | --- | --- |\n> | Alice | 1 |\n> | Bob | 2 |\n";
        assert_eq!(
            render_markdown(quote),
            "> Name: **Alice** · Value: 1\n>\n> Name: **Bob** · Value: 2\n"
        );
        let overflow = "| Name | Value |\n| --- | --- |\n| Alice | 1 | unexpected |";
        assert_eq!(render_markdown(overflow), overflow);
    }
}
