use std::{borrow::Cow, fmt::Write, ops::Range};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

struct Table<'a> {
    range: Range<usize>,
    rows: Vec<Vec<&'a str>>,
    last_cell_end: usize,
    overflow: bool,
}

/// Keep Discord-compatible markup intact and replace Markdown tables in place.
pub fn render_markdown(source: &str) -> Cow<'_, str> {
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
