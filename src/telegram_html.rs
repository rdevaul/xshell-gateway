//! Markdown, as models write it, turned into the HTML Telegram renders.
//!
//! Telegram's `parse_mode: "HTML"` takes a small set of tags: bold,
//! italic, underline, strikethrough, inline code, preformatted blocks with
//! an optional language, links and block quotes. There are no headings,
//! lists or tables, so headings become bold lines, list items become `•` or
//! `1.` lines, and a table becomes a monospaced block. Every other character
//! is escaped, so text can never open a tag.
//!
//! An answer is cut into messages between blocks, never inside a tag; a
//! block too long for one message is split on its own: a code block into
//! several, anything else as plain text.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// One message's worth of HTML, and the Markdown it came from, to send as
/// plain text if Telegram refuses the HTML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub html: String,
    pub plain: String,
}

/// `markdown` as Telegram messages of at most `limit` characters each.
pub fn messages(markdown: &str, limit: usize) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::new();
    let mut html = String::new();
    let mut plain = String::new();
    let mut flush = |html: &mut String, plain: &mut String| {
        if !html.trim().is_empty() {
            messages.push(Message {
                html: std::mem::take(html).trim_end().to_owned(),
                plain: std::mem::take(plain).trim_end().to_owned(),
            });
        }
        html.clear();
        plain.clear();
    };
    for block in blocks(markdown) {
        for piece in fit(block, limit) {
            let separator = if html.is_empty() { 0 } else { 2 };
            if html.chars().count() + separator + piece.html.chars().count() > limit {
                flush(&mut html, &mut plain);
            }
            if !html.is_empty() {
                html.push_str("\n\n");
                plain.push_str("\n\n");
            }
            html.push_str(&piece.html);
            plain.push_str(&piece.plain);
        }
    }
    flush(&mut html, &mut plain);
    messages
}

/// A top-level block: its HTML, its Markdown source, and, for a code block,
/// its language and text, so that a long one can be split.
struct Block {
    html: String,
    source: String,
    code: Option<(String, String)>,
}

/// `block` in pieces that each fit in `limit`.
fn fit(block: Block, limit: usize) -> Vec<Message> {
    if block.html.chars().count() <= limit {
        return vec![Message {
            html: block.html,
            plain: block.source,
        }];
    }
    if let Some((language, code)) = &block.code {
        // Room for the tags around each piece; escaping can only lengthen.
        let room = limit.saturating_sub(pre(language, "").len()).max(1);
        let mut pieces = Vec::new();
        let mut current = String::new();
        for line in code.split_inclusive('\n') {
            let candidate_len = escape(&current).chars().count() + escape(line).chars().count();
            if candidate_len > room && !current.is_empty() {
                pieces.push(std::mem::take(&mut current));
            }
            current.push_str(line);
            while escape(&current).chars().count() > room {
                // One line longer than a message: cut it.
                let cut = current
                    .char_indices()
                    .nth(room / 6)
                    .map_or(current.len(), |(index, _)| index);
                pieces.push(current[..cut].to_owned());
                current = current[cut..].to_owned();
            }
        }
        if !current.is_empty() {
            pieces.push(current);
        }
        return pieces
            .into_iter()
            .map(|piece| Message {
                html: pre(language, piece.trim_end_matches('\n')),
                plain: piece,
            })
            .collect();
    }
    // Anything else that long: its source as plain, escaped text.
    let room = (limit / 6).max(1);
    crate::gateway::chunks(&block.source, room)
        .unwrap_or_default()
        .into_iter()
        .map(|piece| Message {
            html: escape(piece),
            plain: piece.to_owned(),
        })
        .collect()
}

fn pre(language: &str, code: &str) -> String {
    match language.is_empty() {
        true => format!("<pre>{}</pre>", escape(code)),
        false => format!(
            "<pre><code class=\"language-{}\">{}</code></pre>",
            escape(language),
            escape(code)
        ),
    }
}

/// `&`, `<` and `>` escaped: all Telegram's HTML needs outside attributes.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

fn escape_attribute(text: &str) -> String {
    escape(text).replace('"', "&quot;")
}

/// Links Telegram opens; anything else is shown as text.
fn safe_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "tg://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

/// A table, collected as plain text and drawn when it ends.
#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
    cell: Option<String>,
}

impl Table {
    fn draw(&self) -> String {
        let columns = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        let widths: Vec<usize> = (0..columns)
            .map(|column| {
                self.rows
                    .iter()
                    .filter_map(|row| row.get(column))
                    .map(|cell| cell.chars().count())
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let line = |row: &Vec<String>| {
            (0..columns)
                .map(|column| {
                    let cell = row.get(column).map_or("", String::as_str);
                    format!("{cell:width$}", width = widths[column])
                })
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned()
        };
        let mut text = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            text.push(line(row));
            if index == 0 && self.rows.len() > 1 {
                text.push(
                    widths
                        .iter()
                        .map(|width| "─".repeat(*width))
                        .collect::<Vec<_>>()
                        .join("  "),
                );
            }
        }
        format!("<pre>{}</pre>", escape(&text.join("\n")))
    }
}

/// The top-level blocks of `markdown`, rendered.
fn blocks(markdown: &str) -> Vec<Block> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut blocks = Vec::new();
    let mut html = String::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    // Ordered lists' next numbers, `None` for a bulleted list.
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut table: Option<Table> = None;
    let mut code: Option<(String, String)> = None;
    // For each open link or image, whether it was written as a link (a
    // scheme Telegram opens) or only as its text.
    let mut links: Vec<bool> = Vec::new();
    for (event, range) in Parser::new_ext(markdown, options).into_offset_iter() {
        if depth == 0 {
            start = range.start;
        }
        // Inside a table, text goes to the cell, unformatted.
        if let Some(table) = table.as_mut() {
            match &event {
                Event::Start(Tag::TableRow | Tag::TableHead) => table.rows.push(Vec::new()),
                Event::Start(Tag::TableCell) => table.cell = Some(String::new()),
                Event::End(TagEnd::TableCell) => {
                    let cell = table.cell.take().unwrap_or_default();
                    if let Some(row) = table.rows.last_mut() {
                        row.push(cell.trim().to_owned());
                    }
                }
                Event::Text(text) | Event::Code(text) => {
                    if let Some(cell) = table.cell.as_mut() {
                        cell.push_str(text);
                    }
                }
                _ => {}
            }
        }
        match event {
            Event::Start(tag) => {
                depth += 1;
                if table.is_some() && !matches!(tag, Tag::Table(_)) {
                    continue;
                }
                match tag {
                    Tag::Paragraph => {
                        if !lists.is_empty() && !html.is_empty() && !html.ends_with(' ') {
                            // A later paragraph in a list item.
                            if !html.ends_with('\n') {
                                html.push('\n');
                            }
                        }
                    }
                    Tag::Heading { level, .. } => {
                        html.push_str(match level {
                            HeadingLevel::H1 | HeadingLevel::H2 => "<b>",
                            _ => "<b><i>",
                        });
                    }
                    Tag::BlockQuote(_) => html.push_str("<blockquote>"),
                    Tag::CodeBlock(kind) => {
                        let language = match kind {
                            CodeBlockKind::Fenced(info) => info
                                .split_whitespace()
                                .next()
                                .unwrap_or_default()
                                .to_owned(),
                            CodeBlockKind::Indented => String::new(),
                        };
                        code = Some((language, String::new()));
                    }
                    Tag::List(first) => {
                        if !lists.is_empty() && !html.ends_with('\n') {
                            html.push('\n');
                        }
                        lists.push(first);
                    }
                    Tag::Item => {
                        if !html.is_empty() && !html.ends_with('\n') {
                            html.push('\n');
                        }
                        let indent = "  ".repeat(lists.len().saturating_sub(1));
                        let marker = match lists.last_mut() {
                            Some(Some(number)) => {
                                let marker = format!("{number}. ");
                                *number += 1;
                                marker
                            }
                            _ => "• ".to_owned(),
                        };
                        html.push_str(&indent);
                        html.push_str(&marker);
                    }
                    Tag::Emphasis => html.push_str("<i>"),
                    Tag::Strong => html.push_str("<b>"),
                    Tag::Strikethrough => html.push_str("<s>"),
                    Tag::Link { dest_url, .. } => {
                        let safe = safe_link(&dest_url);
                        if safe {
                            html.push_str(&format!("<a href=\"{}\">", escape_attribute(&dest_url)));
                        }
                        links.push(safe);
                    }
                    Tag::Image { dest_url, .. } => {
                        // Telegram shows no inline images in text: link it.
                        if safe_link(&dest_url) {
                            html.push_str(&format!("<a href=\"{}\">", escape_attribute(&dest_url)));
                            links.push(true);
                        } else {
                            links.push(false);
                        }
                    }
                    Tag::Table(_) => table = Some(Table::default()),
                    _ => {}
                }
            }
            Event::End(tag) => {
                depth = depth.saturating_sub(1);
                if table.is_some() && !matches!(tag, TagEnd::Table) {
                    // Rows and cells are handled above.
                } else {
                    match tag {
                        TagEnd::Paragraph => {
                            if !lists.is_empty() {
                                html.push('\n');
                            }
                        }
                        TagEnd::Heading(level) => html.push_str(match level {
                            HeadingLevel::H1 | HeadingLevel::H2 => "</b>",
                            _ => "</i></b>",
                        }),
                        TagEnd::BlockQuote(_) => {
                            let trimmed = html.trim_end().len();
                            html.truncate(trimmed);
                            html.push_str("</blockquote>");
                        }
                        TagEnd::CodeBlock => {
                            if let Some((language, text)) = &code {
                                html.push_str(&pre(language, text.trim_end_matches('\n')));
                            }
                        }
                        TagEnd::List(_) => {
                            lists.pop();
                        }
                        TagEnd::Item => {
                            let trimmed = html.trim_end().len();
                            html.truncate(trimmed);
                        }
                        TagEnd::Emphasis => html.push_str("</i>"),
                        TagEnd::Strong => html.push_str("</b>"),
                        TagEnd::Strikethrough => html.push_str("</s>"),
                        TagEnd::Link | TagEnd::Image => {
                            if links.pop() == Some(true) {
                                html.push_str("</a>");
                            }
                        }
                        TagEnd::Table => {
                            if let Some(table) = table.take() {
                                html.push_str(&table.draw());
                            }
                        }
                        _ => {}
                    }
                }
                if depth == 0 {
                    blocks.push(Block {
                        html: std::mem::take(&mut html).trim_end().to_owned(),
                        source: markdown[start..range.end].trim_end().to_owned(),
                        code: code.take(),
                    });
                }
            }
            Event::Text(text) => {
                if table.is_some() {
                    continue;
                }
                match code.as_mut() {
                    Some((_, code)) => code.push_str(&text),
                    None => html.push_str(&escape(&text)),
                }
            }
            Event::Code(text) => {
                if table.is_none() {
                    html.push_str(&format!("<code>{}</code>", escape(&text)));
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if table.is_none() {
                    html.push('\n');
                }
            }
            Event::Rule => {
                blocks.push(Block {
                    html: "──────────".to_owned(),
                    source: "---".to_owned(),
                    code: None,
                });
            }
            Event::TaskListMarker(done) => html.push_str(if done { "☑ " } else { "☐ " }),
            Event::Html(text) | Event::InlineHtml(text) => {
                // Shown as written, never as markup.
                if table.is_none() {
                    html.push_str(&escape(&text));
                }
            }
            Event::FootnoteReference(name) => html.push_str(&escape(&format!("[{name}]"))),
            _ => {}
        }
    }
    blocks.retain(|block| !block.html.is_empty());
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(markdown: &str) -> String {
        let messages = messages(markdown, 4096);
        assert_eq!(messages.len(), 1, "{messages:?}");
        messages[0].html.clone()
    }

    #[test]
    fn inline_formatting_becomes_telegram_tags() {
        assert_eq!(
            one("This is **bold**, *italic*, ~~gone~~ and `code`."),
            "This is <b>bold</b>, <i>italic</i>, <s>gone</s> and <code>code</code>."
        );
        assert_eq!(
            one("See [the docs](https://example.com/a?b=1&c=\"2\")."),
            "See <a href=\"https://example.com/a?b=1&amp;c=&quot;2&quot;\">the docs</a>."
        );
    }

    #[test]
    fn text_can_never_open_a_tag() {
        assert_eq!(
            one("if a < b && c > d then <b>not bold</b>"),
            "if a &lt; b &amp;&amp; c &gt; d then &lt;b&gt;not bold&lt;/b&gt;"
        );
        // A link to anything but the web is shown, not followed.
        assert_eq!(one("[click](javascript:alert(1))"), "click");
    }

    #[test]
    fn headings_lists_and_quotes_become_lines() {
        assert_eq!(
            one("## Plan\n\n1. Measure\n2. Cut\n   - twice\n\n> Careful"),
            "<b>Plan</b>\n\n1. Measure\n2. Cut\n  • twice\n\n<blockquote>Careful</blockquote>"
        );
        assert_eq!(one("- [x] done\n- [ ] todo"), "• ☑ done\n• ☐ todo");
    }

    #[test]
    fn code_blocks_keep_their_language_and_are_escaped() {
        assert_eq!(
            one("```rust\nfn main() { println!(\"<hi>\"); }\n```"),
            "<pre><code class=\"language-rust\">fn main() { println!(\"&lt;hi&gt;\"); }</code></pre>"
        );
    }

    #[test]
    fn a_table_becomes_an_aligned_monospaced_block() {
        assert_eq!(
            one("| Part | Mass |\n|---|---|\n| fin | 12 g |\n| nosecone | 140 g |"),
            "<pre>Part      Mass\n────────  ─────\nfin       12 g\nnosecone  140 g</pre>"
        );
    }

    #[test]
    fn long_answers_are_split_between_blocks_and_long_code_on_its_own() {
        let paragraph = "word ".repeat(150);
        let markdown = format!("{paragraph}\n\n{paragraph}\n\n{paragraph}");
        // Two 750-character paragraphs fit in 1600; one more does not.
        assert_eq!(messages(&markdown, 1600).len(), 2);
        let split = messages(&markdown, 1000);
        assert_eq!(split.len(), 3, "{split:?}");
        assert!(
            split
                .iter()
                .all(|message| message.html.chars().count() <= 1000)
        );

        let code: String = (0..400)
            .map(|line| format!("let x{line} = {line};\n"))
            .collect();
        let split = messages(&format!("```rust\n{code}```"), 1000);
        assert!(split.len() > 1);
        for message in &split {
            assert!(
                message.html.chars().count() <= 1000,
                "{}",
                message.html.len()
            );
            assert!(
                message
                    .html
                    .starts_with("<pre><code class=\"language-rust\">")
            );
            assert!(message.html.ends_with("</code></pre>"));
        }
        let lines: usize = split
            .iter()
            .map(|message| message.plain.lines().count())
            .sum();
        assert_eq!(lines, 400, "no line is lost or repeated");
    }

    #[test]
    fn each_message_keeps_its_markdown_for_a_plain_text_retry() {
        let split = messages("**One**\n\nTwo", 4096);
        assert_eq!(split[0].plain, "**One**\n\nTwo");
    }
}
