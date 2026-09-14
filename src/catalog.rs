//! Local card text indexed by canonical CID, with explicit Master Duel aliases.
//!
//! Snapshot identities already contain a canonical `base_cid`: use
//! [`CardCatalog::lookup_base`] for those. Initial deck input IDs can be variant
//! IDs: use [`CardCatalog::lookup_input`] after supplying the verified aliases.

use crate::{Error, Result};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;

/// Public card text, sanitized when loaded through `CardCatalog`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CardText {
    pub base_cid: u16,
    pub password: Option<u32>,
    pub display_name: String,
    pub types: String,
    pub desc: String,
    pub pdesc: String,
}

#[derive(Clone, Default)]
pub struct CardCatalog {
    cards: BTreeMap<u16, CardText>,
    aliases: BTreeMap<u16, u16>,
}

impl CardCatalog {
    /// Load a local UTF-8 JSON card database. No network access is performed.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_json_slice(&read_bounded(path.as_ref())?)
    }

    /// Accept a raw ygocdb object or `{ "cards": { ... } }` wrapper.
    ///
    /// Each record must carry its own `cid` (or normalized `base_cid`). Outer
    /// object keys are deliberately not interpreted as a CID or card password.
    /// Records without a usable display name are left unknown rather than named
    /// from an ID, a different record, or a guessed variant relationship.
    pub fn from_json_str(json: &str) -> Result<Self> {
        Self::from_json_slice(json.as_bytes())
    }

    pub fn from_json_slice(json: &[u8]) -> Result<Self> {
        let value = parse_json(json)?;
        let object = value
            .as_object()
            .ok_or(Error::InvalidData("card catalog must be a JSON object"))?;
        let entries = match object.get("cards") {
            Some(value) => value
                .as_object()
                .ok_or(Error::InvalidData("catalog cards must be a JSON object"))?,
            None => object,
        };
        let mut cards = BTreeMap::new();
        for value in entries.values() {
            let record = value
                .as_object()
                .ok_or(Error::InvalidData("catalog card must be a JSON object"))?;
            let cid = record
                .get("cid")
                .or_else(|| record.get("base_cid"))
                .and_then(integer)
                .and_then(|n| u16::try_from(n).ok())
                .ok_or(Error::InvalidData("catalog card has an invalid CID"))?;
            if cid == 0 {
                continue;
            }

            let mut display_name = None;
            for key in ["md_name", "sc_name", "cn_name", "en_name", "display_name"] {
                if let Some(name) = optional_string(record.get(key))? {
                    let name = sanitize_text(name)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !name.is_empty() {
                        display_name = Some(name);
                        break;
                    }
                }
            }
            let Some(display_name) = display_name else {
                continue;
            };

            let text = match record.get("text") {
                None | Some(Value::Null) => None,
                Some(Value::Object(text)) => Some(text),
                _ => return Err(Error::InvalidData("catalog text must be a JSON object")),
            };
            let password = match record.get("id").or_else(|| record.get("password")) {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    integer(value)
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or(Error::InvalidData("catalog card has an invalid password"))?,
                ),
            };
            let card = CardText {
                base_cid: cid,
                password,
                display_name,
                types: text_field(record, text, "types")?,
                desc: text_field(record, text, "desc")?,
                pdesc: text_field(record, text, "pdesc")?,
            };
            if let Some(previous) = cards.get(&cid) {
                if previous != &card {
                    return Err(Error::InvalidData(
                        "catalog contains conflicting canonical CIDs",
                    ));
                }
            } else {
                cards.insert(cid, card);
            }
        }
        Ok(Self {
            cards,
            aliases: BTreeMap::new(),
        })
    }

    /// Replace aliases with a verified input-CID -> canonical-base-CID map.
    ///
    /// Aliases are a single explicit mapping, never a chain or numeric guess.
    /// A target missing from this catalog remains unknown, even if the input
    /// itself collides with an unrelated canonical CID in the catalog.
    pub fn set_aliases(&mut self, aliases: BTreeMap<u16, u16>) {
        self.aliases = aliases;
    }

    /// Atomically replace aliases from a local object such as `{"20570":17767}`.
    pub fn load_aliases(&mut self, path: impl AsRef<Path>) -> Result<()> {
        self.replace_aliases_slice(&read_bounded(path.as_ref())?)
    }

    pub fn load_aliases_json(&mut self, json: &str) -> Result<()> {
        self.replace_aliases_slice(json.as_bytes())
    }

    fn replace_aliases_slice(&mut self, json: &[u8]) -> Result<()> {
        let value = parse_json(json)?;
        let object = value
            .as_object()
            .ok_or(Error::InvalidData("card aliases must be a JSON object"))?;
        let mut aliases = BTreeMap::new();
        for (key, value) in object {
            let input = key
                .parse::<u16>()
                .ok()
                .filter(|&cid| cid != 0)
                .ok_or(Error::InvalidData("card alias has an invalid input CID"))?;
            let target = integer(value)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&cid| cid != 0)
                .ok_or(Error::InvalidData("card alias has an invalid base CID"))?;
            if aliases.insert(input, target).is_some() {
                return Err(Error::InvalidData(
                    "card aliases contain duplicate input CIDs",
                ));
            }
        }
        self.aliases = aliases;
        Ok(())
    }

    /// Resolve an already decoded canonical base CID without applying aliases.
    pub fn lookup_base(&self, base_cid: u16) -> Option<&CardText> {
        self.cards.get(&base_cid)
    }

    /// Resolve a Master Duel input CID, giving explicit aliases precedence.
    pub fn lookup_input(&self, input_cid: u16) -> Option<&CardText> {
        if input_cid == 0 {
            return None;
        }
        let base = self.aliases.get(&input_cid).copied().unwrap_or(input_cid);
        self.lookup_base(base)
    }

    pub fn len(&self) -> usize {
        self.cards.len()
    }

    pub fn cards(&self) -> impl Iterator<Item = &CardText> {
        self.cards.values()
    }

    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }
}

fn integer(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn optional_string(value: Option<&Value>) -> Result<Option<&str>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        _ => Err(Error::InvalidData("catalog text field must be a string")),
    }
}

fn text_field(
    record: &Map<String, Value>,
    text: Option<&Map<String, Value>>,
    name: &str,
) -> Result<String> {
    let value = text
        .and_then(|fields| fields.get(name))
        .or_else(|| record.get(name));
    Ok(sanitize_text(optional_string(value)?.unwrap_or_default()))
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    if file.metadata()?.len() > MAX_JSON_BYTES as u64 {
        return Err(Error::InvalidData("card JSON exceeds the size limit"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_JSON_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_JSON_BYTES {
        return Err(Error::InvalidData("card JSON exceeds the size limit"));
    }
    Ok(bytes)
}

fn parse_json(bytes: &[u8]) -> Result<Value> {
    if bytes.len() > MAX_JSON_BYTES {
        return Err(Error::InvalidData("card JSON exceeds the size limit"));
    }
    serde_json::from_slice(bytes).map_err(|error| {
        // Do not include untrusted input fragments in an error printed to a TUI.
        Error::Json(format!(
            "invalid card JSON at line {}, column {}",
            error.line(),
            error.column()
        ))
    })
}

/// Remove terminal escape sequences, C0/C1 controls, and bidi overrides.
/// Preserve printable Unicode and line breaks; expand tabs and normalize CRLF.
fn sanitize_text(input: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Text,
        Escape,
        EscapeIntermediate,
        Csi,
        ControlString,
        ControlStringEscape,
    }
    let mut state = State::Text;
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match state {
            State::Text => match ch {
                '\u{1b}' => state = State::Escape,
                '\u{9b}' => state = State::Csi,
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                    state = State::ControlString;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    output.push('\n');
                }
                '\n' | '\u{2028}' | '\u{2029}' => output.push('\n'),
                '\t' => output.push_str("    "),
                '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}' => {}
                ch if ch.is_control() => {}
                ch => output.push(ch),
            },
            State::Escape => {
                state = match ch {
                    '[' => State::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => State::ControlString,
                    '\u{20}'..='\u{2f}' => State::EscapeIntermediate,
                    '\u{1b}' => State::Escape,
                    _ => State::Text,
                };
            }
            State::EscapeIntermediate => match ch {
                '\u{20}'..='\u{2f}' => {}
                '\u{1b}' => state = State::Escape,
                _ => state = State::Text,
            },
            State::Csi => match ch {
                '\u{40}'..='\u{7e}' => state = State::Text,
                '\u{1b}' => state = State::Escape,
                _ => {}
            },
            State::ControlString => match ch {
                '\u{07}' | '\u{9c}' => state = State::Text,
                '\u{1b}' => state = State::ControlStringEscape,
                _ => {}
            },
            State::ControlStringEscape => match ch {
                '\\' | '\u{07}' | '\u{9c}' => state = State::Text,
                '\u{1b}' => {}
                _ => state = State::ControlString,
            },
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uses_record_cid_and_official_name_priority_with_utf8_text() {
        let catalog = CardCatalog::from_json_str(
            &json!({
                "89631139": {
                    "cid": 4007, "id": 89631139,
                    "md_name": " 青眼白龙 ", "sc_name": "官方中文名",
                    "cn_name": "民间译名", "en_name": "Blue-Eyes White Dragon",
                    "text": {"types": "通常怪兽 / 光 / 龙", "desc": "第一行。\n第二行：龙 🐉", "pdesc": "灵摆效果。"}
                },
                "other": {"cid": 12345, "md_name": "\u{001b}[31m\u{001b}[0m", "sc_name": "官方译名", "cn_name": "旧译名"}
            })
            .to_string(),
        )
        .unwrap();
        let card = catalog.lookup_base(4007).unwrap();
        assert_eq!(card.password, Some(89631139));
        assert_eq!(card.display_name, "青眼白龙");
        assert_eq!(card.types, "通常怪兽 / 光 / 龙");
        assert_eq!(card.desc, "第一行。\n第二行：龙 🐉");
        assert_eq!(card.pdesc, "灵摆效果。");
        assert_eq!(catalog.lookup_base(12345).unwrap().display_name, "官方译名");
    }

    #[test]
    fn accepts_wrapped_and_flattened_normalized_records() {
        let catalog = CardCatalog::from_json_str(
            r#"{"cards":{"different-key":{"base_cid":"4007","display_name":"青眼白龙","types":"通常怪兽","desc":"效果","pdesc":""}},"source":"fixture"}"#,
        )
        .unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog.lookup_base(4007).unwrap().desc, "效果");
    }

    #[test]
    fn aliases_win_collisions_but_never_rewrite_base_lookup() {
        let mut catalog = CardCatalog::from_json_str(
            r#"{"a":{"cid":17767,"cn_name":"目标卡"},"b":{"cid":20570,"cn_name":"同编号的另一张卡"}}"#,
        )
        .unwrap();
        catalog.set_aliases(BTreeMap::from([(20570, 17767)]));
        assert_eq!(catalog.lookup_input(20570).unwrap().display_name, "目标卡");
        assert_eq!(
            catalog.lookup_base(20570).unwrap().display_name,
            "同编号的另一张卡"
        );

        catalog.set_aliases(BTreeMap::from([(20570, 55555)]));
        assert!(catalog.lookup_input(20570).is_none());
        assert!(catalog.lookup_base(20570).is_some());
        assert!(catalog.lookup_input(0).is_none());
        assert!(catalog.lookup_input(60000).is_none());
    }

    #[test]
    fn alias_json_replacement_is_atomic_and_does_not_follow_chains() {
        let mut catalog = CardCatalog::from_json_str(
            r#"{"a":{"cid":17767,"cn_name":"第一张卡"},"b":{"cid":20569,"cn_name":"第二张卡"}}"#,
        )
        .unwrap();
        catalog.load_aliases_json(r#"{"20570":17767}"#).unwrap();
        assert!(catalog.load_aliases_json(r#"{"20570":0}"#).is_err());
        assert_eq!(catalog.lookup_input(20570).unwrap().base_cid, 17767);
        catalog
            .load_aliases_json(r#"{"20570":20569,"20569":17767}"#)
            .unwrap();
        assert_eq!(catalog.lookup_input(20570).unwrap().base_cid, 20569);
    }

    #[test]
    fn removes_terminal_sequences_controls_and_bidi_without_losing_unicode() {
        let text = "甲\u{1b}[2J乙\u{1b}]52;c;secret\u{7}丙\r\n丁\r戊\t己\u{202e}庚\u{9b}31m辛\u{9b}0m\0\u{7}";
        assert_eq!(sanitize_text(text), "甲乙丙\n丁\n戊    己庚辛");
        assert_eq!(
            sanitize_text("\u{1b}]8;;https://example.test\u{1b}\\链接\u{1b}]8;;\u{1b}\\"),
            "链接"
        );
        assert_eq!(sanitize_text("安全\u{1b}]unterminated payload"), "安全");
    }

    #[test]
    fn missing_names_stay_unknown_and_conflicts_are_rejected() {
        let catalog = CardCatalog::from_json_str(
            r#"{"a":{"cid":4007,"cn_name":"","md_name":null},"b":{"cid":4008,"en_name":"English fallback"}}"#,
        )
        .unwrap();
        assert!(catalog.lookup_base(4007).is_none());
        assert_eq!(
            catalog.lookup_base(4008).unwrap().display_name,
            "English fallback"
        );
        assert!(CardCatalog::from_json_str(
            r#"{"a":{"cid":4007,"cn_name":"甲"},"b":{"cid":4007,"cn_name":"乙"}}"#
        )
        .is_err());
    }

    #[test]
    fn invalid_utf8_and_input_fragments_are_not_echoed_in_errors() {
        let error = CardCatalog::from_json_slice(b"{\"bad\":\"\xff\"}")
            .err()
            .expect("invalid UTF-8 must fail");
        assert!(matches!(error, Error::Json(_)));
        let error = CardCatalog::from_json_str("\u{1b}]52;c;secret\u{7}")
            .err()
            .expect("invalid JSON must fail");
        assert!(!error.to_string().contains("secret"));
        assert!(!error.to_string().contains('\u{1b}'));
    }
}
