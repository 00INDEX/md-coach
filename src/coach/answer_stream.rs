//! Provisional public text from a cumulative, possibly incomplete JSON response.
//!
//! Only the outer object's `answer_markdown` string can be displayed. Nothing is
//! recovered from malformed JSON, nested fields, memory, or an unrecognized envelope.
//! This validates the available prefix, not the future response or its semantics.
//! Callers must clear provisional output on error, and still require their strict
//! final schema and successful request status before accepting an answer or memory.

use std::collections::BTreeSet;

const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_VALUES: usize = 65_536;
type ParseResult<T> = Result<T, &'static str>;

/// Input is the full accumulated JSON text, not a single delta. The caller must
/// buffer an incomplete UTF-8 byte sequence before constructing this `&str`.
/// `None` means the outer answer string has not been reached. `Some("")` can mean
/// it has started but no safely displayable text is complete yet.
///
/// The returned text is already sanitized *after* JSON escape decoding: ANSI,
/// controls, bidi controls and explicit reasoning blocks are not exposed.
pub fn public_answer_prefix(text: &str) -> Result<Option<String>, String> {
    parse_prefix(text).map_err(str::to_owned)
}

fn parse_prefix(text: &str) -> ParseResult<Option<String>> {
    if text.len() > MAX_INPUT_BYTES {
        return Err("response exceeds streaming JSON size bound");
    }
    let mut parser = Parser {
        text,
        at: 0,
        values: 0,
        answer: None,
        answer_closed: false,
    };
    parser.whitespace();
    if parser.end() {
        return Ok(None);
    }
    if parser.peek() != Some(b'{') {
        return Err("response must start with a JSON object");
    }
    let complete = parser.object(0, true)?;
    if complete {
        parser.whitespace();
        if !parser.end() {
            return Err("extra text after the response object");
        }
    }
    Ok(parser
        .answer
        .map(|answer| sanitize_answer_text(&answer, parser.answer_closed)))
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    values: usize,
    answer: Option<String>,
    answer_closed: bool,
}

impl Parser<'_> {
    fn end(&self) -> bool {
        self.at == self.text.len()
    }
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }
    fn whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn object(&mut self, depth: usize, root: bool) -> ParseResult<bool> {
        if depth > MAX_DEPTH {
            return Err("streaming JSON nesting bound exceeded");
        }
        self.at += 1; // '{', already checked by the caller.
        self.whitespace();
        if self.end() {
            return Ok(false);
        }
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(true);
        }
        let mut keys = BTreeSet::new();
        loop {
            if self.peek() != Some(b'"') {
                return Err("JSON object requires a quoted key");
            }
            let (key, complete) = self.string()?;
            if !complete {
                return Ok(false);
            }
            let capture = root && key == "answer_markdown";
            if !keys.insert(key) {
                return Err("duplicate JSON object key");
            }
            self.whitespace();
            if self.end() {
                return Ok(false);
            }
            if self.peek() != Some(b':') {
                return Err("JSON key requires a colon");
            }
            self.at += 1;
            self.whitespace();
            if self.end() {
                return Ok(false);
            }
            if capture {
                if self.peek() != Some(b'"') {
                    return Err("public answer must be a JSON string");
                }
                let (answer, closed) = self.string()?;
                self.answer = Some(answer);
                self.answer_closed = closed;
                if !closed {
                    return Ok(false);
                }
            } else if !self.value(depth + 1)? {
                return Ok(false);
            }
            self.whitespace();
            match self.peek() {
                Some(b'}') => {
                    self.at += 1;
                    return Ok(true);
                }
                Some(b',') => {
                    self.at += 1;
                    self.whitespace();
                    if self.end() {
                        return Ok(false);
                    }
                }
                None => return Ok(false),
                _ => return Err("JSON object requires a comma or closing brace"),
            }
        }
    }

    fn array(&mut self, depth: usize) -> ParseResult<bool> {
        if depth > MAX_DEPTH {
            return Err("streaming JSON nesting bound exceeded");
        }
        self.at += 1;
        self.whitespace();
        if self.end() {
            return Ok(false);
        }
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(true);
        }
        loop {
            if !self.value(depth + 1)? {
                return Ok(false);
            }
            self.whitespace();
            match self.peek() {
                Some(b']') => {
                    self.at += 1;
                    return Ok(true);
                }
                Some(b',') => {
                    self.at += 1;
                    self.whitespace();
                    if self.end() {
                        return Ok(false);
                    }
                }
                None => return Ok(false),
                _ => return Err("JSON array requires a comma or closing bracket"),
            }
        }
    }

    fn value(&mut self, depth: usize) -> ParseResult<bool> {
        self.values += 1;
        if self.values > MAX_VALUES {
            return Err("streaming JSON value bound exceeded");
        }
        if depth > MAX_DEPTH {
            return Err("streaming JSON nesting bound exceeded");
        }
        self.whitespace();
        match self.peek() {
            Some(b'{') => self.object(depth, false),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(|(_, closed)| closed),
            Some(b't') => self.literal(b"true"),
            Some(b'f') => self.literal(b"false"),
            Some(b'n') => self.literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.number(),
            None => Ok(false),
            _ => Err("invalid JSON value"),
        }
    }

    fn literal(&mut self, expected: &[u8]) -> ParseResult<bool> {
        let remaining = &self.text.as_bytes()[self.at..];
        let available = remaining.len().min(expected.len());
        if remaining[..available] != expected[..available] {
            return Err("invalid JSON literal");
        }
        self.at += available;
        Ok(available == expected.len())
    }

    fn number(&mut self) -> ParseResult<bool> {
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek() {
            None => return Ok(false),
            Some(b'0') => {
                self.at += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err("leading zero in JSON number");
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.at += 1;
                }
            }
            _ => return Err("invalid JSON number"),
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            if self.end() {
                return Ok(false);
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid JSON fraction");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.at += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if self.end() {
                return Ok(false);
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid JSON exponent");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.at += 1;
            }
        }
        Ok(true)
    }

    /// Return only fully decoded scalar values. Incomplete escapes and surrogate
    /// pairs remain withheld; malformed ones reject the entire available prefix.
    fn string(&mut self) -> ParseResult<(String, bool)> {
        self.at += 1; // opening quote
        let mut decoded = String::new();
        loop {
            match self.peek() {
                None => return Ok((decoded, false)),
                Some(b'"') => {
                    self.at += 1;
                    return Ok((decoded, true));
                }
                Some(b'\\') => {
                    self.at += 1;
                    let Some(escape) = self.peek() else {
                        return Ok((decoded, false));
                    };
                    self.at += 1;
                    match escape {
                        b'"' => decoded.push('"'),
                        b'\\' => decoded.push('\\'),
                        b'/' => decoded.push('/'),
                        b'b' => decoded.push('\u{08}'),
                        b'f' => decoded.push('\u{0c}'),
                        b'n' => decoded.push('\n'),
                        b'r' => decoded.push('\r'),
                        b't' => decoded.push('\t'),
                        b'u' => {
                            let Some(first) = self.hex_quad()? else {
                                return Ok((decoded, false));
                            };
                            let scalar = if (0xD800..=0xDBFF).contains(&first) {
                                if self.end() {
                                    return Ok((decoded, false));
                                }
                                if self.peek() != Some(b'\\') {
                                    return Err("unpaired JSON high surrogate");
                                }
                                self.at += 1;
                                if self.end() {
                                    return Ok((decoded, false));
                                }
                                if self.peek() != Some(b'u') {
                                    return Err("unpaired JSON high surrogate");
                                }
                                self.at += 1;
                                let Some(second) = self.hex_quad()? else {
                                    return Ok((decoded, false));
                                };
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return Err("invalid JSON surrogate pair");
                                }
                                0x10000
                                    + ((u32::from(first) - 0xD800) << 10)
                                    + (u32::from(second) - 0xDC00)
                            } else if (0xDC00..=0xDFFF).contains(&first) {
                                return Err("unpaired JSON low surrogate");
                            } else {
                                u32::from(first)
                            };
                            decoded
                                .push(char::from_u32(scalar).ok_or("invalid JSON Unicode scalar")?);
                        }
                        _ => return Err("invalid JSON string escape"),
                    }
                }
                Some(0..=0x1F) => return Err("unescaped control in JSON string"),
                Some(_) => {
                    let ch = self.text[self.at..]
                        .chars()
                        .next()
                        .ok_or("invalid JSON string")?;
                    decoded.push(ch);
                    self.at += ch.len_utf8();
                }
            }
        }
    }

    fn hex_quad(&mut self) -> ParseResult<Option<u16>> {
        let mut value = 0u16;
        for _ in 0..4 {
            let Some(byte) = self.peek() else {
                return Ok(None);
            };
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => return Err("invalid JSON Unicode escape"),
            };
            self.at += 1;
            value = (value << 4) | u16::from(digit);
        }
        Ok(Some(value))
    }
}

/// Sanitize an already decoded public field, including the final accepted answer.
/// `complete` means this string cannot grow, not that its schema/status succeeded.
/// Reasoning blocks and unfinished recognized markers are dropped even when final.
/// A trailing lone '<' is withheld while streaming, but safe to keep once complete.
/// This cannot classify unmarked prose by meaning; never pass memory/reasoning fields.
pub fn sanitize_answer_text(decoded: &str, complete: bool) -> String {
    let text = clean_controls(decoded);
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut hidden = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        match marker(&lower[cursor..]) {
            Marker::Open(tag, len) => {
                hidden.push(tag);
                cursor += len;
            }
            Marker::Close(tag, len) => {
                if hidden.last() == Some(&tag) {
                    hidden.pop();
                }
                cursor += len;
            }
            Marker::Incomplete => {
                if complete && &text[cursor..] == "<" && hidden.is_empty() {
                    out.push('<');
                }
                break;
            }
            Marker::Other => {
                let ch = text[cursor..].chars().next().unwrap();
                if hidden.is_empty() {
                    out.push(ch);
                }
                cursor += ch.len_utf8();
            }
        }
    }
    out
}

enum Marker {
    Open(&'static str, usize),
    Close(&'static str, usize),
    Incomplete,
    Other,
}

fn marker(text: &str) -> Marker {
    if !text.starts_with('<') {
        return Marker::Other;
    }
    let closing = text.as_bytes().get(1) == Some(&b'/');
    let start = if closing { 2 } else { 1 };
    let mut end = start;
    while text
        .as_bytes()
        .get(end)
        .is_some_and(u8::is_ascii_alphabetic)
    {
        end += 1;
    }
    let name = &text[start.min(text.len())..end.min(text.len())];
    let names = ["analysis", "reasoning", "think"];
    if end == text.len() && names.iter().any(|known| known.starts_with(name)) {
        return Marker::Incomplete;
    }
    let Some(tag) = names.into_iter().find(|known| *known == name) else {
        return Marker::Other;
    };
    let Some(next) = text.as_bytes().get(end).copied() else {
        return Marker::Incomplete;
    };
    if next != b'>' && next != b'/' && !next.is_ascii_whitespace() {
        return Marker::Other;
    }
    if closing {
        let tail = &text[end..];
        let whitespace = tail.bytes().take_while(u8::is_ascii_whitespace).count();
        return match tail.as_bytes().get(whitespace) {
            Some(b'>') => Marker::Close(tag, end + whitespace + 1),
            None => Marker::Incomplete,
            _ => Marker::Other, // Mismatched/malformed closers cannot end a hidden block.
        };
    }
    let mut quote = None;
    for (offset, ch) in text[end..].char_indices() {
        if let Some(expected) = quote {
            if ch == expected {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == '>' {
            // Treat even a self-closing reasoning marker conservatively as hidden.
            return Marker::Open(tag, end + offset + 1);
        }
    }
    Marker::Incomplete
}

fn clean_controls(input: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Text,
        Escape,
        Intermediate,
        Csi,
        Control,
        ControlEscape,
    }
    let mut state = State::Text;
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match state {
            State::Text => match ch {
                '\u{1b}' => state = State::Escape,
                '\u{9b}' => state = State::Csi,
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => state = State::Control,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push('\n');
                }
                '\n' | '\u{2028}' | '\u{2029}' => out.push('\n'),
                '\t' => out.push('\t'),
                '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}' => {}
                ch if ch.is_control() => {}
                ch => out.push(ch),
            },
            State::Escape => {
                state = match ch {
                    '[' => State::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => State::Control,
                    '\u{20}'..='\u{2f}' => State::Intermediate,
                    '\u{1b}' => State::Escape,
                    _ => State::Text,
                }
            }
            State::Intermediate => match ch {
                '\u{20}'..='\u{2f}' => {}
                '\u{1b}' => state = State::Escape,
                _ => state = State::Text,
            },
            State::Csi => match ch {
                '\u{40}'..='\u{7e}' => state = State::Text,
                '\u{1b}' => state = State::Escape,
                _ => {}
            },
            State::Control => match ch {
                '\u{07}' | '\u{9c}' => state = State::Text,
                '\u{1b}' => state = State::ControlEscape,
                _ => {}
            },
            State::ControlEscape => match ch {
                '\\' | '\u{07}' | '\u{9c}' => state = State::Text,
                '\u{1b}' => {}
                _ => state = State::Control,
            },
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_byte_prefix(text: &str, expected: &str) {
        let mut previous = String::new();
        for end in 0..=text.len() {
            // Transport buffers a split UTF-8 scalar; the &str API cannot receive
            // invalid UTF-8. Every byte boundary is exercised at this boundary.
            match std::str::from_utf8(&text.as_bytes()[..end]) {
                Ok(prefix) => {
                    if let Some(answer) = public_answer_prefix(prefix).unwrap() {
                        assert!(
                            expected.starts_with(&answer),
                            "unexpected public text at byte {end}"
                        );
                        assert!(
                            answer.starts_with(&previous),
                            "public prefix shrank at byte {end}"
                        );
                        assert!(!answer.contains("PRIVATE"));
                        previous = answer;
                    }
                }
                Err(error) => assert!(error.error_len().is_none()),
            }
        }
        assert_eq!(previous, expected);
    }

    #[test]
    fn every_byte_boundary_handles_chinese_escapes_and_utf16_pairs() {
        let json = r#"{"memory":{"notes_markdown":"PRIVATE"},"answer_markdown":"你好 \u4E16\u754C \uD83D\uDE80\n引号\"、斜线\\\/、制表\t。"}"#;
        every_byte_prefix(json, "你好 世界 🚀\n引号\"、斜线\\/、制表\t。");
    }

    #[test]
    fn arbitrary_order_and_nested_same_names_never_disclose_memory() {
        every_byte_prefix(
            r#"{"memory":{"answer_markdown":"PRIVATE","notes":[{"x":[null,false,true,-1.25e+2]},"PRIVATE"]},"answer_markdown":"公开"}"#,
            "公开",
        );
        every_byte_prefix(
            r#"{"answer_markdown":"公开","memory":{"answer_markdown":"PRIVATE"}}"#,
            "公开",
        );
        assert_eq!(
            public_answer_prefix(r#"{"memory":{"answer_markdown":"PRIVATE"}}"#).unwrap(),
            None
        );
    }

    #[test]
    fn incomplete_keys_values_and_unicode_never_guess_a_string() {
        for text in ["", " ", "{", r#"{"answer_mark"#, r#"{"answer_markdown":"#] {
            assert_eq!(public_answer_prefix(text).unwrap(), None);
        }
        for text in [
            r#"{"answer_markdown":"ok\"#,
            r#"{"answer_markdown":"ok\u12"#,
            r#"{"answer_markdown":"ok\uD83D"#,
            r#"{"answer_markdown":"ok\uD83D\uDE"#,
        ] {
            assert_eq!(public_answer_prefix(text).unwrap(), Some("ok".into()));
        }
    }

    #[test]
    fn invalid_syntax_duplicate_decoded_keys_and_trailing_text_are_errors() {
        for text in [
            "plain answer",
            "```json\n{}\n```",
            "[]",
            "{\"answer_markdown\":null}",
            r#"{"answer_markdown":"ok"} trailing"#,
            r#"{"answer_markdown":"ok"}{}"#,
            r#"{"answer_markdown":"ok","answer_markdown":"PRIVATE"}"#,
            r#"{"answer_markdown":"ok","\u0061nswer_markdown":"PRIVATE"}"#,
            r#"{"answer_markdown":"ok","memory":{"x":1,"x":2}}"#,
            r#"{"memory":[1,],"answer_markdown":"ok"}"#,
            r#"{"answer_markdown":"ok",}"#,
            r#"{"answer_markdown":"ok\q"}"#,
            r#"{"answer_markdown":"ok\u12xz"}"#,
            r#"{"answer_markdown":"ok\uD800x"}"#,
            r#"{"answer_markdown":"ok\uDC00"}"#,
            r#"{"answer_markdown":"ok\uD800\u0000"}"#,
            "{\"answer_markdown\":\"bad\ntext\"}",
            r#"{"memory":01,"answer_markdown":"ok"}"#,
            r#"{"memory":1.,"answer_markdown":"ok"}"#,
            r#"{"memory":1e+,"answer_markdown":"ok"}"#,
            r#"{"memory":truX,"answer_markdown":"ok"}"#,
        ] {
            let error = public_answer_prefix(text).unwrap_err();
            assert!(!error.contains("PRIVATE"));
            assert!(!error.contains(text));
        }
    }

    #[test]
    fn escaped_reasoning_markers_are_withheld_at_every_json_byte_boundary() {
        let json = r#"{"answer_markdown":"前\u003canalysis>PRIVATE\u003c/analysis>中<think>PRIVATE<reasoning>PRIVATE</reasoning></think>后","memory":{"notes_markdown":"PRIVATE"}}"#;
        every_byte_prefix(json, "前中后");
        every_byte_prefix(r#"{"answer_markdown":"公开<ana","memory":null}"#, "公开");
        every_byte_prefix(
            r#"{"answer_markdown":"公开<analysis>PRIVATE","memory":null}"#,
            "公开",
        );
    }

    #[test]
    fn duplicates_become_errors_before_their_values_can_stream() {
        for text in [
            r#"{"answer_markdown":"公开","\u0061nswer_markdown":"PRIVATE"}"#,
            r#"{"memory":{"x":"PRIVATE","x":"PRIVATE"},"answer_markdown":"公开"}"#,
        ] {
            let mut rejected = false;
            for end in 0..=text.len() {
                if !text.is_char_boundary(end) {
                    continue;
                }
                match public_answer_prefix(&text[..end]) {
                    Ok(answer) => {
                        assert!(!rejected);
                        if let Some(answer) = answer {
                            assert!("公开".starts_with(&answer));
                        }
                    }
                    Err(error) => {
                        rejected = true;
                        assert!(!error.contains("PRIVATE"));
                    }
                }
            }
            assert!(rejected);
        }
    }

    #[test]
    fn controls_are_cleaned_before_reasoning_detection_and_incomplete_ansi_is_held() {
        every_byte_prefix(
            r#"{"answer_markdown":"前<an\u202aalysis>PRIVATE</analysis>后\u001b[31m红\u001b[0m\u001b]PRIVATE\u0007。"}"#,
            "前后红。",
        );
        assert_eq!(
            sanitize_answer_text("前\u{1b}]unfinished PRIVATE", false),
            "前"
        );
        assert_eq!(
            sanitize_answer_text("A\r\nB\tC\u{2028}D", true),
            "A\nB\tC\nD"
        );
    }

    #[test]
    fn tag_attributes_case_and_mismatched_closers_fail_closed() {
        assert_eq!(
            sanitize_answer_text("前<Analysis x=\">\">PRIVATE</analysis>后", true),
            "前后"
        );
        assert_eq!(
            sanitize_answer_text("前<think>PRIVATE</analysis>PRIVATE", true),
            "前"
        );
        assert_eq!(
            sanitize_answer_text("前<analysis>PRIVATE</analysis x>PRIVATE", true),
            "前"
        );
        assert_eq!(sanitize_answer_text("前<reasoning x=\"PRIVATE", true), "前");
        assert_eq!(sanitize_answer_text("1 < 2，结尾<", false), "1 < 2，结尾");
        assert_eq!(sanitize_answer_text("1 < 2，结尾<", true), "1 < 2，结尾<");
    }

    #[test]
    fn a_finished_string_can_stream_while_private_memory_is_still_incomplete() {
        assert_eq!(
            public_answer_prefix(
                r#"{"answer_markdown":"公开","memory":{"notes_markdown":"PRIVATE"#
            )
            .unwrap(),
            Some("公开".into())
        );
        assert!(public_answer_prefix(r#"{"answer_markdown":"公开"} \t"#).is_err());
        assert_eq!(
            public_answer_prefix("{\"answer_markdown\":\"公开\"} \t\r\n").unwrap(),
            Some("公开".into())
        );
    }

    #[test]
    fn nesting_and_size_limits_return_redacted_errors() {
        let nested = format!("{{\"memory\":{}", "[".repeat(MAX_DEPTH + 1));
        assert!(public_answer_prefix(&nested).is_err());
        assert!(public_answer_prefix(&" ".repeat(MAX_INPUT_BYTES + 1)).is_err());
    }
}
