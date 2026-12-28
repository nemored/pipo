//! Mumble text messages are HTML. This turns one into the plain text the other
//! transports expect.

/// Elements that start and end on their own line.
const BLOCKS: &[&str] = &[
    "blockquote",
    "div",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "li",
    "ol",
    "p",
    "pre",
    "table",
    "tr",
    "ul",
];
/// Elements whose content is not text.
const HIDDEN: &[&str] = &["script", "style", "title"];

pub(super) fn to_plain_text(html: &str) -> String {
    // Entities stay encoded until the end, so that `&lt;br&gt;` is not markup.
    let mut out = String::new();
    // The address of each open link, and where its text starts in `out`.
    let mut links = Vec::new();
    let mut preformatted = 0usize;
    let mut rest = html;

    while let Some(c) = rest.chars().next() {
        if let Some((tag, after)) = parse_tag(rest) {
            rest = after;
            match (tag.name.as_str(), tag.closing) {
                (name, false) if HIDDEN.contains(&name) => rest = skip_element(rest, name),
                ("br", _) => out.push('\n'),
                ("a", false) => {
                    if let Some(href) = tag.attribute("href") {
                        links.push((href.to_string(), out.len()));
                    }
                }
                ("a", true) => {
                    if let Some((href, start)) = links.pop() {
                        push_address(&mut out, &href, start);
                    }
                }
                ("img", false) => match tag.attribute("src") {
                    Some(src) if !src.starts_with("data:") => out.push_str(src),
                    _ => out.push_str("[image]"),
                },
                (name, closing) if BLOCKS.contains(&name) => {
                    end_line(&mut out);
                    if name == "pre" {
                        preformatted = if closing {
                            preformatted.saturating_sub(1)
                        } else {
                            preformatted + 1
                        };
                    }
                }
                // Other elements only style their text.
                _ => (),
            }
            continue;
        }

        rest = &rest[c.len_utf8()..];
        if preformatted == 0 && c.is_ascii_whitespace() {
            // White space, line breaks included, only separates words.
            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    // Links that were never closed.
    while let Some((href, start)) = links.pop() {
        push_address(&mut out, &href, start);
    }

    html_escape::decode_html_entities(out.trim()).replace('\u{a0}', " ")
}

struct Tag<'a> {
    /// Lowercase; empty for comments and declarations.
    name: String,
    closing: bool,
    attributes: &'a str,
}

impl<'a> Tag<'a> {
    fn attribute(&self, wanted: &str) -> Option<&'a str> {
        let mut rest = self.attributes;
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
            if rest.is_empty() {
                return None;
            }
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '=')
                .unwrap_or(rest.len());
            let (name, after) = rest.split_at(end);
            let mut value = "";
            rest = after.trim_start();
            if let Some(after) = rest.strip_prefix('=') {
                let after = after.trim_start();
                (value, rest) = match after.chars().next() {
                    Some(quote @ ('"' | '\'')) => {
                        after[1..].split_once(quote).unwrap_or((&after[1..], ""))
                    }
                    _ => after.split_at(
                        after
                            .find(|c: char| c.is_ascii_whitespace())
                            .unwrap_or(after.len()),
                    ),
                };
            }
            if name.eq_ignore_ascii_case(wanted) {
                return Some(value);
            }
        }
    }
}

/// The tag `input` starts with, and what follows it. `None` if this is just
/// text, such as the `<` in `1 < 2`.
fn parse_tag(input: &str) -> Option<(Tag<'_>, &str)> {
    let inner = input.strip_prefix('<')?;
    if let Some(comment) = inner.strip_prefix("!--") {
        // As in browsers, an unclosed comment runs to the end.
        let after = comment.split_once("-->").map_or("", |(_, after)| after);
        return Some((
            Tag {
                name: String::new(),
                closing: false,
                attributes: "",
            },
            after,
        ));
    }
    let (closing, inner) = match inner.strip_prefix('/') {
        Some(inner) => (true, inner),
        None => (false, inner),
    };
    if !inner.starts_with(|c: char| c.is_ascii_alphabetic() || c == '!') {
        return None;
    }

    // A `>` inside a quoted attribute value does not end the tag. A `<`
    // outside one means this was not a tag after all.
    let mut quote = None;
    let mut previous = ' ';
    let (end, last) = inner.char_indices().find(|&(_, c)| {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => (),
            None if (c == '"' || c == '\'') && previous == '=' => quote = Some(c),
            None => (),
        }
        if !c.is_ascii_whitespace() {
            previous = c;
        }
        quote.is_none() && (c == '>' || c == '<')
    })?;
    if last != '>' {
        return None;
    }

    let tag = &inner[..end];
    let name_end = tag
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(tag.len());
    Some((
        Tag {
            name: tag[..name_end].to_ascii_lowercase(),
            closing,
            attributes: &tag[name_end..],
        },
        &inner[end + 1..],
    ))
}

/// What follows the closing tag of the element `name`.
fn skip_element<'a>(mut input: &'a str, name: &str) -> &'a str {
    while let Some(start) = input.find('<') {
        input = &input[start..];
        match parse_tag(input) {
            Some((tag, after)) if tag.closing && tag.name == name => return after,
            _ => input = &input[1..],
        }
    }
    ""
}

fn end_line(out: &mut String) {
    out.truncate(out.trim_end_matches(' ').len());
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Follow a link's text with its address, unless the text already is that.
fn push_address(out: &mut String, href: &str, start: usize) {
    let decode = |s: &str| html_escape::decode_html_entities(s).into_owned();
    let text = decode(out.get(start..).unwrap_or("").trim());
    let address = decode(href);
    if text.is_empty() {
        out.push_str(href);
    } else if !href.is_empty() && text != address && Some(&*text) != address.strip_prefix("mailto:")
    {
        out.push_str(&format!(" ({})", href));
    }
}
