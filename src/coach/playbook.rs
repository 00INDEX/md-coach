//! The route library: structured knowledge the large model writes once per
//! deck, so that in-duel decisions need only a local lookup and a small,
//! fast model instead of a full analysis under the turn timer.
//!
//! It is stored inside the deck notes as one fenced block. Anything that does
//! not parse and validate is ignored, and the caller falls back to analysis.

use super::plan;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_ROUTES: usize = 40;
const MAX_RESPONSES: usize = 40;
const MAX_CANDIDATES: usize = 4;
const OPEN: &str = "```json playbook";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub name: String,
    /// Exact card names that must be in the player's hand or on their field.
    pub requires: Vec<String>,
    /// The route as step lines (see `plan`), ready to display.
    pub steps: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    /// What the opponent does, in a short phrase.
    pub when: String,
    /// The card to respond with, or `不响应`.
    pub play: String,
    #[serde(default)]
    pub why: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playbook {
    #[serde(default)]
    pub routes: Vec<Route>,
    #[serde(default)]
    pub responses: Vec<Response>,
}

fn clean(text: &str, limit: usize) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()
        && text.chars().count() <= limit
        && !text.contains("```")
        && !text.chars().any(|ch| ch.is_control() && ch != '\n'))
    .then(|| text.to_owned())
}

impl Playbook {
    /// Keep well-formed entries only. `None` when nothing usable remains.
    pub fn from_value(value: &Value) -> Option<Self> {
        let parsed: Self = serde_json::from_value(value.clone()).ok()?;
        let routes: Vec<_> = parsed
            .routes
            .into_iter()
            .filter_map(|route| {
                let requires: Vec<_> = route
                    .requires
                    .iter()
                    .filter_map(|name| clean(name, 80))
                    .collect();
                let steps = clean(&route.steps, 4000)?;
                // A route is only useful if the board can draw and track it.
                let drawable = plan::parse(&steps, false).is_some();
                ((1..=6).contains(&requires.len())
                    && requires.len() == route.requires.len()
                    && drawable)
                    .then_some(Route {
                        name: clean(&route.name, 60)?,
                        requires,
                        steps,
                    })
            })
            .take(MAX_ROUTES)
            .collect();
        let responses: Vec<_> = parsed
            .responses
            .into_iter()
            .filter_map(|response| {
                Some(Response {
                    when: clean(&response.when, 120)?,
                    play: clean(&response.play, 80)?,
                    why: clean(&response.why, 160).unwrap_or_default(),
                })
            })
            .take(MAX_RESPONSES)
            .collect();
        (!routes.is_empty() || !responses.is_empty()).then_some(Self { routes, responses })
    }

    /// The section appended to the saved deck notes.
    pub fn to_notes_section(&self) -> String {
        format!(
            "\n\n## 路线库\n以下代码块由程序读取，对局中用于快速匹配路线，请勿手动改动其格式。\n{OPEN}\n{}\n```\n",
            serde_json::to_string(self).unwrap_or_default()
        )
    }

    pub fn from_notes(notes: &str) -> Option<Self> {
        let start = notes.rfind(OPEN)? + OPEN.len();
        let body = &notes[start..];
        let end = body.find("```")?;
        Self::from_value(&serde_json::from_str(body[..end].trim()).ok()?)
    }

    /// Routes whose required cards are all in the player's hand or on their
    /// field, most specific first. Duplicated names need that many copies.
    pub fn candidates(&self, state: &Value) -> Vec<&Route> {
        let mut available: BTreeMap<&str, usize> = BTreeMap::new();
        let field = state["myself"]["field"]["cards"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| &entry["card"]);
        for card in state["my_hand"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(field)
        {
            if let Some(name) = card["name"].as_str() {
                *available.entry(name).or_default() += 1;
            }
        }
        let mut matches: Vec<_> = self
            .routes
            .iter()
            .filter(|route| {
                let mut needed: BTreeMap<&str, usize> = BTreeMap::new();
                for name in &route.requires {
                    *needed.entry(name).or_default() += 1;
                }
                needed
                    .iter()
                    .all(|(name, count)| available.get(name).is_some_and(|have| have >= count))
            })
            .collect();
        matches.sort_by_key(|route| std::cmp::Reverse(route.requires.len()));
        matches.truncate(MAX_CANDIDATES);
        matches
    }
}

/// The state for a small model: the player's own cards by name and type only.
/// Text of the opponent's public cards and of response-window candidates is
/// kept, because that is what the decision turns on.
pub fn compact_state(state: &Value) -> Value {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.remove("effect");
                fields.remove("pendulum_effect");
                fields.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut compact = state.clone();
    for key in ["my_hand", "myself", "my_current_extra_deck"] {
        if let Some(own) = compact.get_mut(key) {
            strip(own);
        }
    }
    if let Some(fields) = compact.as_object_mut() {
        fields.remove("restriction_knowledge");
    }
    compact
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({"routes":[
            {"name":"单卡启动","requires":["甲"],"steps":"1. 【召唤】[[card:甲]]\n2. 【发动】[[card:甲]]：检索[[card:乙]]"},
            {"name":"两卡展开","requires":["甲","乙"],"steps":"**终场：2 阻抗**\n1. 【召唤】[[card:甲]]\n2. 【发动】[[card:乙]]"},
            {"name":"双甲","requires":["甲","甲"],"steps":"1. 【召唤】[[card:甲]]"},
            {"name":"不是步骤行","requires":["甲"],"steps":"先召唤，再看情况"},
            {"name":"","requires":["甲"],"steps":"1. 【召唤】[[card:甲]]"},
            {"name":"没有条件","requires":[],"steps":"1. 【召唤】[[card:甲]]"},
            {"name":"含空卡名","requires":["甲"," "],"steps":"1. 【召唤】[[card:甲]]"}],
          "responses":[
            {"when":"对方发动检索效果","play":"灰流丽","why":"断启动点"},
            {"when":"对方通常召唤","play":"不响应"},
            {"when":"","play":"灰流丽"}],
          "unknown":true})
    }

    #[test]
    fn only_drawable_bounded_entries_survive_and_round_trip_through_notes() {
        let playbook = Playbook::from_value(&sample()).unwrap();
        let names: Vec<_> = playbook.routes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["单卡启动", "两卡展开", "双甲"]);
        assert_eq!(playbook.responses.len(), 2);
        assert_eq!(playbook.responses[1].why, "");
        let notes = format!("# 笔记\n正文{}", playbook.to_notes_section());
        assert_eq!(Playbook::from_notes(&notes).as_ref(), Some(&playbook));
        // Missing, damaged or empty blocks mean "no library", never a panic.
        for broken in [
            "# 笔记\n没有路线库",
            "```json playbook\n{\"routes\":",
            "```json playbook\n不是 JSON\n```",
            "```json playbook\n{\"routes\":[],\"responses\":[]}\n```",
        ] {
            assert_eq!(Playbook::from_notes(broken), None, "{broken}");
        }
        assert_eq!(Playbook::from_value(&json!({"routes":"x"})), None);
        let fenced =
            json!({"routes":[{"name":"x","requires":["甲"],"steps":"1. 【召唤】甲\n```"}]});
        assert_eq!(
            Playbook::from_value(&fenced),
            None,
            "cannot break out of the block"
        );
    }

    #[test]
    fn candidates_need_every_required_copy_in_hand_or_on_field() {
        let playbook = Playbook::from_value(&sample()).unwrap();
        let state = |hand: &[&str], field: &[&str]| {
            json!({"my_hand":hand.iter().map(|n|json!({"name":n})).collect::<Vec<_>>(),
                "myself":{"field":{"cards":field.iter().map(|n|json!({"card":{"name":n}})).collect::<Vec<_>>()},
                    "graveyard":{"cards":[{"name":"乙"}]}},
                "opponent":{"field":{"cards":[{"card":{"name":"乙"}}]}}})
        };
        let names = |state: &Value| -> Vec<String> {
            playbook
                .candidates(state)
                .iter()
                .map(|r| r.name.clone())
                .collect()
        };
        assert!(names(&state(&["丙"], &[])).is_empty());
        // The graveyard and the opponent's field do not satisfy a requirement.
        assert_eq!(names(&state(&["甲"], &[])), ["单卡启动"]);
        assert_eq!(names(&state(&["甲"], &["乙"])), ["两卡展开", "单卡启动"]);
        assert_eq!(names(&state(&["甲", "甲"], &[])), ["双甲", "单卡启动"]);
        assert!(names(&json!({})).is_empty());
    }

    #[test]
    fn compact_state_drops_own_card_text_and_keeps_what_decisions_need() {
        let state = json!({"turn_number":2,
            "my_hand":[{"name":"甲","types":"[怪兽]","effect":"OWN_TEXT","pendulum_effect":"OWN_TEXT"}],
            "myself":{"life_points":8000,"field":{"cards":[{"zone":1,"card":{"name":"乙","effect":"OWN_TEXT"}}]}},
            "my_current_extra_deck":{"cards":[{"name":"丙","effect":"OWN_TEXT"}]},
            "opponent":{"field":{"cards":[{"card":{"name":"丁","effect":"THEIR_TEXT"}}]}},
            "pending_chain_selection":{"options":[{"index":0,"card":{"name":"甲","effect":"OPTION_TEXT"}}]},
            "restriction_knowledge":{"warning":"long"}});
        let compact = compact_state(&state);
        let text = compact.to_string();
        assert!(!text.contains("OWN_TEXT") && !text.contains("restriction_knowledge"));
        assert!(text.contains("THEIR_TEXT") && text.contains("OPTION_TEXT"));
        assert_eq!(compact["my_hand"][0], json!({"name":"甲","types":"[怪兽]"}));
        assert_eq!(compact["myself"]["life_points"], 8000);
        assert!(text.len() < state.to_string().len());
    }
}
