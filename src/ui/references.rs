//! Bounded inline reference syntax. Parsing never performs I/O or interprets
//! model-supplied URLs as assets. Classification always comes from the catalog.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inline<'a> {
    Text(&'a str),
    Strong(&'a str),
    Code(&'a str),
    Card(&'a str),
    Zone(Zone),
    Link { label: &'a str, url: &'a str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone {
    pub owner: &'static str,
    pub key: &'static str,
    pub label: &'static str,
}

impl Zone {
    fn parse(value: &str) -> Option<Self> {
        let (owner, key) = match value.split_once('.') {
            Some(("self", key)) => ("我方", key),
            Some(("opponent", key)) => ("对方", key),
            Some(_) => return None,
            None => ("", value),
        };
        let (key, label) = match key {
            "hand" => ("hand", "手牌"),
            "graveyard" => ("graveyard", "墓地"),
            "banished" => ("banished", "除外"),
            "deck" => ("deck", "卡组"),
            "extra" => ("extra", "额外卡组"),
            _ => return None,
        };
        Some(Self { owner, key, label })
    }
}

/// Incomplete trailing tokens are held during streaming, then shown as plain
/// text if still malformed at completion. A partial token never becomes a chip.
pub fn parse(text: &str, streaming: bool) -> Vec<Inline<'_>> {
    let mut parts = Vec::new();
    let mut cursor = 0;
    let mut plain = 0;
    let mut bold = false;
    let append = |parts: &mut Vec<_>, start, end, bold| {
        if start < end {
            parts.push(if bold {
                Inline::Strong(&text[start..end])
            } else {
                Inline::Text(&text[start..end])
            });
        }
    };
    while cursor < text.len() {
        let rest = &text[cursor..];
        if rest.starts_with("**") {
            append(&mut parts, plain, cursor, bold);
            bold = !bold;
            cursor += 2;
            plain = cursor;
            continue;
        }
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                append(&mut parts, plain, cursor, bold);
                parts.push(Inline::Code(&after[..end]));
                cursor += end + 2;
                plain = cursor;
                continue;
            }
        }
        if rest.starts_with("[[") {
            if let Some(end) = bounded(rest, 514).find("]]").filter(|end| *end <= 512) {
                let inner = &rest[2..end];
                let part = if let Some(name) = inner.strip_prefix("card:") {
                    (!name.is_empty()
                        && !name
                            .chars()
                            .any(|c| c.is_control() || matches!(c, '[' | ']')))
                    .then_some(Inline::Card(name))
                } else {
                    inner
                        .strip_prefix("zone:")
                        .and_then(Zone::parse)
                        .map(Inline::Zone)
                };
                if let Some(part) = part {
                    append(&mut parts, plain, cursor, bold);
                    parts.push(part);
                    cursor += end + 2;
                    plain = cursor;
                    continue;
                }
            } else if streaming
                && rest.len() <= 512
                && (["[[card:", "[[zone:"]
                    .iter()
                    .any(|prefix| prefix.starts_with(rest) || rest.starts_with(prefix)))
            {
                append(&mut parts, plain, cursor, bold);
                return parts;
            }
        }
        if rest.starts_with('[') && !rest.starts_with("[[") {
            if let Some(middle) = bounded(rest, 514).find("](").filter(|end| *end < 512) {
                let after = &rest[middle + 2..];
                if let Some(end) = bounded(after, 2049).find(')').filter(|end| *end < 2048) {
                    let url = &after[..end];
                    if url.starts_with("https://")
                        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
                    {
                        append(&mut parts, plain, cursor, bold);
                        parts.push(Inline::Link {
                            label: &rest[1..middle],
                            url,
                        });
                        cursor += middle + 2 + end + 1;
                        plain = cursor;
                        continue;
                    }
                }
            }
        }
        cursor += rest.chars().next().unwrap().len_utf8();
    }
    append(&mut parts, plain, text.len(), bold);
    parts
}

fn bounded(text: &str, maximum: usize) -> &str {
    let mut end = text.len().min(maximum);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_mix_with_bold_code_and_sources_without_changing_card_names() {
        let parts = parse("**先用[[card:灰流丽]]** → [[zone:self.graveyard]]；`[[card:不解析]]` [来源](https://example.org/rule)", false);
        assert!(parts.contains(&Inline::Strong("先用")));
        assert!(parts.contains(&Inline::Card("灰流丽")));
        assert!(parts.contains(&Inline::Code("[[card:不解析]]")));
        assert!(parts.contains(&Inline::Zone(Zone {
            owner: "我方",
            key: "graveyard",
            label: "墓地"
        })));
        assert!(parts
            .iter()
            .any(|p| matches!(p, Inline::Link {url, ..} if *url == "https://example.org/rule")));
    }

    #[test]
    fn every_streaming_prefix_holds_the_incomplete_reference() {
        let text = "发动[[card:死者苏生]]";
        for end in (0..text.len()).filter(|end| text.is_char_boundary(*end)) {
            let parts = parse(&text[..end], true);
            assert!(!parts.iter().any(|p| matches!(p, Inline::Card(_))));
            if end >= "发动[".len() {
                // A single '[' may be a normal Markdown link, so it remains text.
                assert!(!parts
                    .iter()
                    .any(|p| matches!(p, Inline::Text(t) if t.contains("[["))));
            }
        }
        assert!(parse(text, true).contains(&Inline::Card("死者苏生")));
        assert!(parse("[[card:未完成", false).contains(&Inline::Text("[[card:未完成")));
    }

    #[test]
    fn malformed_zones_and_unsafe_links_remain_plain_text() {
        for text in [
            "[[zone:rival.hand]]",
            "[[zone:unknown]]",
            "[[card:]]",
            "[链接](file:///secret)",
            "[链接](javascript:alert)",
        ] {
            assert_eq!(parse(text, false), vec![Inline::Text(text)]);
        }
        assert_eq!(Zone::parse("opponent.banished").unwrap().owner, "对方");
    }
}
