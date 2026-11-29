// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 把来源里的 HTML 片段剥成纯文本。
//!
//! 只有两处需要：TVmaze 的 `summary`（一段带 `<p>` / `<b>` / `<i>` 的 HTML）和
//! Wikimedia `extmetadata.Artist`（可能是一串 `<a href>`）。为此拉一个 HTML 解析器
//! 不值得——这里只需要"丢标签、解实体、收空白"，不保留任何结构。

/// 丢弃 HTML 标签、解码常见实体、把连续空白压成单个空格。
pub(crate) fn strip_html(input: &str) -> String {
    let without_comments = strip_comments(input);

    let mut text = String::with_capacity(without_comments.len());
    let mut in_tag = false;
    let mut tag = String::new();

    let mut chars = without_comments.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '<' if !in_tag => {
                // 只有像标签的 `<` 才开始一个标签（`<p>`、`</p>`、`<a href=…>`）；
                // 裸 `<`（后面不是字母也不是 `/`）是普通字符，原样留着。
                let starts_tag = chars
                    .peek()
                    .is_some_and(|next| next.is_ascii_alphabetic() || *next == '/');
                if starts_tag {
                    in_tag = true;
                    tag.clear();
                } else {
                    text.push('<');
                }
            }
            '>' if in_tag => {
                in_tag = false;
                if tag_breaks_line(&tag) {
                    text.push(' ');
                }
            }
            _ if in_tag => tag.push(ch),
            _ => text.push(ch),
        }
    }

    collapse_whitespace(&decode_entities(&text))
}

/// 去掉 `<!-- … -->`（未闭合时丢到结尾）。
fn strip_comments(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        output.push_str(&rest[..start]);
        match rest[start + 4..].find("-->") {
            Some(end) => rest = &rest[start + 4 + end + 3..],
            None => return output,
        }
    }
    output.push_str(rest);
    output
}

/// `<br>` / `<p>` 这类块级标签在纯文本里要变成空白，否则两段会粘在一起。
fn tag_breaks_line(tag: &str) -> bool {
    let name = tag
        .trim()
        .trim_start_matches('/')
        .split(|ch: char| ch.is_whitespace() || ch == '/' || ch == '>')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "br" | "p"
            | "div"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "td"
            | "th"
            | "table"
            | "blockquote"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "hr"
    )
}

/// 解码命名实体与数字实体。认不出的保持原样（不猜）。
fn decode_entities(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        output.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        match decode_entity(tail) {
            Some((decoded, consumed)) => {
                output.push(decoded);
                rest = &tail[consumed..];
            }
            None => {
                output.push('&');
                rest = &tail[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

/// 尝试解一个以 `&` 开头的实体，返回 `(字符, 消耗字节数)`。
fn decode_entity(input: &str) -> Option<(char, usize)> {
    let end = input[1..].find(';')? + 1;
    let name = &input[1..end];
    let consumed = end + 1;
    let decoded = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" | "ensp" | "emsp" | "thinsp" => ' ',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "middot" => '·',
        "bull" => '•',
        "copy" => '©',
        "deg" => '°',
        "times" => '×',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse::<u32>().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((decoded, consumed))
}

fn collapse_whitespace(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            pending_space = !output.is_empty();
            continue;
        }
        if pending_space {
            output.push(' ');
            pending_space = false;
        }
        output.push(ch);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_and_entities_are_stripped() {
        assert_eq!(
            strip_html("<p>Supernatural is an <b>American</b> dark fantasy drama.</p>"),
            "Supernatural is an American dark fantasy drama."
        );
        assert_eq!(
            strip_html("<p>Sam &amp; Dean <i>Winchester</i>&nbsp;&hellip;</p>"),
            "Sam & Dean Winchester …"
        );
        assert_eq!(strip_html("<p>one<br>two</p>"), "one two");
    }

    #[test]
    fn comments_are_dropped_not_flattened() {
        assert_eq!(strip_html("a<!-- hidden -->b"), "ab");
    }

    #[test]
    fn numeric_entities_and_unknown_entities() {
        assert_eq!(strip_html("&#20320;&#22909;"), "你好");
        assert_eq!(strip_html("&#x4F60;&#x597D;"), "你好");
        assert_eq!(strip_html("&notanentity; &"), "&notanentity; &");
    }

    #[test]
    fn wikimedia_artist_html_becomes_a_name() {
        assert_eq!(
            strip_html("<a href=\"//commons.wikimedia.org/wiki/User:X\">Some&nbsp;User</a>"),
            "Some User"
        );
    }

    #[test]
    fn bare_angle_brackets_are_kept() {
        // `<` 后面不是字母也不是 `/`：普通字符，不是标签。
        assert_eq!(strip_html("1 < 2 and 3 > 2"), "1 < 2 and 3 > 2");
        assert_eq!(strip_html("a<2 b"), "a<2 b");
        // 仍然认正常的标签。
        assert_eq!(strip_html("<p>a &lt; b</p>"), "a < b");
    }

    #[test]
    fn empty_input_stays_empty() {
        assert_eq!(strip_html("  <br> "), "");
    }
}
