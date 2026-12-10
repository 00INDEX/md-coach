//! Step-line answers: a line-oriented plan carried inside `answer_markdown`,
//! plus local progress tracking against polled duel snapshots.
//!
//! The format degrades gracefully: text that contains no `【动作】` step line is
//! not a plan and is rendered as ordinary rich text. Tracking only observes
//! already-filtered public state; it never reads the game or calls a model.

use serde_json::Value;
use std::collections::BTreeMap;

const MAX_STEPS: usize = 64;
const MAX_TAG_CHARS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailKind {
    /// `↳ 若被……无效：……` — a conditional line for an interruption.
    Branch,
    /// Any other indented continuation of the step.
    Note,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detail {
    pub kind: DetailKind,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub number: Option<u32>,
    pub tag: String,
    pub body: String,
    pub details: Vec<Detail>,
    /// Exact `[[card:名称]]` names of the body, in order of appearance.
    pub cards: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// The first line before any step, without whole-line bold markers.
    pub headline: Option<String>,
    /// Further lines before the first step.
    pub intro: Vec<String>,
    pub steps: Vec<Step>,
    /// Unindented lines after the first step (`> ` quotes included).
    pub notes: Vec<String>,
}

/// `streaming` holds back a trailing line that is still an unfinished step
/// prefix, so a half-written `3. 【发` never flashes as ordinary text.
pub fn parse(text: &str, streaming: bool) -> Option<Plan> {
    let mut plan = Plan::default();
    let mut code_block = false;
    let complete = !streaming || text.ends_with('\n');
    let lines: Vec<&str> = text.split('\n').collect();
    for (index, raw) in lines.iter().enumerate() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            code_block = !code_block;
            continue;
        }
        if trimmed.is_empty() || code_block {
            continue;
        }
        let last = index + 1 == lines.len();
        if last && !complete && unfinished_step_prefix(trimmed) {
            break;
        }
        if let Some(step) = step_line(trimmed) {
            if plan.steps.len() < MAX_STEPS {
                plan.steps.push(step);
            }
            continue;
        }
        if plan.steps.is_empty() {
            if plan.headline.is_none() && plan.intro.is_empty() {
                plan.headline = Some(strip_bold(strip_quote(trimmed)).to_owned());
            } else {
                plan.intro.push(trimmed.to_owned());
            }
            continue;
        }
        let indented = line.starts_with([' ', '\t', '\u{3000}']);
        if let Some(branch) = trimmed
            .strip_prefix("- ")
            .unwrap_or(trimmed)
            .strip_prefix('↳')
        {
            plan.steps.last_mut().unwrap().details.push(Detail {
                kind: DetailKind::Branch,
                text: branch.trim().to_owned(),
            });
        } else if indented {
            let text = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .unwrap_or(trimmed);
            plan.steps.last_mut().unwrap().details.push(Detail {
                kind: DetailKind::Note,
                text: text.to_owned(),
            });
        } else if !strip_quote(trimmed).is_empty() {
            plan.notes.push(strip_quote(trimmed).to_owned());
        }
    }
    (!plan.steps.is_empty()).then_some(plan)
}

fn strip_quote(line: &str) -> &str {
    line.strip_prefix('>').map(str::trim_start).unwrap_or(line)
}

fn strip_bold(line: &str) -> &str {
    line.strip_prefix("**")
        .and_then(|rest| rest.strip_suffix("**"))
        .filter(|inner| !inner.contains("**"))
        .unwrap_or(line)
}

/// Split an optional `12. ` / `12、` / `12) ` list marker from a line.
fn numbered(line: &str) -> (Option<u32>, &str) {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 2 {
        return (None, line);
    }
    let rest = &line[digits..];
    let rest = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix('.'))
        .or_else(|| rest.strip_prefix('、'))
        .or_else(|| rest.strip_prefix(") "))
        .or_else(|| rest.strip_prefix('）'));
    match rest {
        Some(rest) => (line[..digits].parse().ok(), rest.trim_start()),
        None => (None, line),
    }
}

fn step_line(line: &str) -> Option<Step> {
    let (number, rest) = numbered(line);
    let rest = rest.strip_prefix("**").unwrap_or(rest);
    let rest = rest.strip_prefix('【')?;
    let (tag, body) = rest.split_once('】')?;
    let tag = tag.trim();
    if tag.is_empty() || tag.chars().count() > MAX_TAG_CHARS || tag.contains(['[', ']', '【']) {
        return None;
    }
    let body = body.strip_prefix("**").unwrap_or(body);
    let body = body.trim().trim_start_matches(['：', ':']).trim_start();
    Some(Step {
        number,
        tag: tag.to_owned(),
        body: body.to_owned(),
        details: Vec::new(),
        cards: card_names(body),
    })
}

fn unfinished_step_prefix(line: &str) -> bool {
    let (_, rest) = numbered(line);
    let digits_only = line
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b' ' | b')'));
    let rest = rest.strip_prefix("**").unwrap_or(rest);
    digits_only || rest == "*" || (rest.starts_with('【') && !rest.contains('】'))
}

pub fn card_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("[[card:") {
        let after = &rest[start + "[[card:".len()..];
        let Some(end) = after.find("]]") else { break };
        let name = &after[..end];
        if !name.is_empty() && !name.contains('\n') {
            names.push(name.to_owned());
        }
        rest = &after[end + 2..];
    }
    names
}

/// Own-side copies of each card name: hand, field, graveyard, banished.
pub type Distribution = BTreeMap<String, [u32; 4]>;

pub fn distribution(state: &Value) -> Distribution {
    let mut counts = Distribution::new();
    let mut add = |cards: Option<&Vec<Value>>, zone: usize, nested: bool| {
        for entry in cards.into_iter().flatten() {
            let card = if nested { &entry["card"] } else { entry };
            if let Some(name) = card["name"].as_str() {
                counts.entry(name.to_owned()).or_default()[zone] += 1;
            }
        }
    };
    add(state["my_hand"].as_array(), 0, false);
    add(state["myself"]["field"]["cards"].as_array(), 1, true);
    add(state["myself"]["graveyard"]["cards"].as_array(), 2, false);
    add(state["myself"]["banished"]["cards"].as_array(), 3, false);
    counts
}

#[derive(Clone, Debug)]
struct Probe {
    primary: Option<String>,
    result: Option<String>,
    summon: bool,
}

fn is_summon(tag: &str) -> bool {
    [
        "召唤", "特召", "连接", "同调", "超量", "融合", "仪式", "灵摆",
    ]
    .iter()
    .any(|word| tag.contains(word))
}

/// Advances the current step when the named cards visibly change location.
/// Effects that move no card cannot be observed; the player advances those by
/// hand. A later step that is observed also completes the steps before it.
#[derive(Clone, Debug)]
pub struct Tracker {
    probes: Vec<Probe>,
    current: usize,
    baseline: Option<Distribution>,
}

impl Tracker {
    pub fn new(plan: &Plan, state: Option<&Value>) -> Self {
        Self {
            probes: plan
                .steps
                .iter()
                .map(|step| Probe {
                    primary: step.cards.first().cloned(),
                    result: step
                        .cards
                        .last()
                        .filter(|last| step.cards.len() > 1 && Some(*last) != step.cards.first())
                        .cloned(),
                    summon: is_summon(&step.tag),
                })
                .collect(),
            current: 0,
            baseline: state.map(distribution),
        }
    }

    pub fn current(&self) -> usize {
        self.current
    }

    pub fn total(&self) -> usize {
        self.probes.len()
    }

    /// Manual correction. The next observation re-bases on what it sees.
    pub fn set(&mut self, step: usize) {
        self.current = step.min(self.probes.len());
        self.baseline = None;
    }

    /// Returns true when the current step changed.
    pub fn observe(&mut self, state: &Value) -> bool {
        if self.current >= self.probes.len() {
            return false;
        }
        let now = distribution(state);
        let Some(base) = self.baseline.as_ref() else {
            self.baseline = Some(now);
            return false;
        };
        let moved = |name: &Option<String>| {
            name.as_ref()
                .is_some_and(|name| base.get(name) != now.get(name))
        };
        let entered_field = |name: &Option<String>| {
            name.as_ref().is_some_and(|name| {
                now.get(name).map_or(0, |c| c[1]) > base.get(name).map_or(0, |c| c[1])
            })
        };
        let strict = |probe: &Probe| {
            if probe.summon {
                entered_field(&probe.primary)
            } else {
                moved(&probe.primary)
            }
        };
        let mut consumed: Vec<&String> = Vec::new();
        let mut current = self.current;
        // Several steps can finish between two polls. Each further step must
        // be proven by a card that no earlier step of this pass already used.
        'advance: while current < self.probes.len() {
            let here = &self.probes[current];
            let fresh =
                |name: &Option<String>| name.as_ref().is_some_and(|name| !consumed.contains(&name));
            let done = (fresh(&here.primary) && strict(here))
                || (!here.summon && fresh(&here.result) && moved(&here.result));
            if done {
                consumed.extend(here.primary.iter().chain(&here.result));
                current += 1;
                continue;
            }
            if current == self.current {
                for ahead in current + 1..(current + 3).min(self.probes.len()) {
                    let probe = &self.probes[ahead];
                    let distinct = probe.primary.is_some()
                        && probe.primary != here.primary
                        && probe.primary != here.result;
                    if distinct && strict(probe) {
                        for skipped in &self.probes[current..=ahead] {
                            consumed.extend(skipped.primary.iter().chain(&skipped.result));
                        }
                        current = ahead + 1;
                        continue 'advance;
                    }
                }
            }
            break;
        }
        if current == self.current {
            return false;
        }
        self.current = current;
        self.baseline = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const GUIDE: &str = "**终场：[[card:甲]]＋[[card:乙]]，2 无效**\n1. 【召唤】[[card:丙]]\n2. 【发动】[[card:丙]]：检索[[card:丁]]\n   ↳ 被[[card:灰流丽]]无效：改走第 4 步\n   费用是丢弃 1 张手牌\n3. 【连接】[[card:甲]]（素材：[[card:丙]]＋[[card:丁]]）\n> 之后保留手坑";

    #[test]
    fn step_lines_parse_into_headline_steps_branches_and_notes() {
        let plan = parse(GUIDE, false).unwrap();
        assert_eq!(
            plan.headline.as_deref(),
            Some("终场：[[card:甲]]＋[[card:乙]]，2 无效")
        );
        assert_eq!(plan.steps.len(), 3);
        assert_eq!(plan.steps[0].number, Some(1));
        assert_eq!(plan.steps[0].tag, "召唤");
        assert_eq!(plan.steps[1].body, "[[card:丙]]：检索[[card:丁]]");
        assert_eq!(plan.steps[1].cards, ["丙", "丁"]);
        assert_eq!(
            plan.steps[1].details,
            [
                Detail {
                    kind: DetailKind::Branch,
                    text: "被[[card:灰流丽]]无效：改走第 4 步".into()
                },
                Detail {
                    kind: DetailKind::Note,
                    text: "费用是丢弃 1 张手牌".into()
                }
            ]
        );
        assert_eq!(plan.notes, ["之后保留手坑"]);
    }

    #[test]
    fn quick_answers_and_marker_variants_are_single_steps() {
        let plan = parse(
            "【发动】[[card:灰流丽]]：无效这次检索。\n这是关键启动点。",
            false,
        )
        .unwrap();
        assert_eq!(plan.headline, None);
        assert_eq!(plan.steps[0].number, None);
        assert_eq!(plan.steps[0].body, "[[card:灰流丽]]：无效这次检索。");
        assert_eq!(plan.notes, ["这是关键启动点。"]);
        for line in [
            "2、【盖放】[[card:无限泡影]]",
            "2) 【盖放】[[card:无限泡影]]",
            "2. **【盖放】**[[card:无限泡影]]",
        ] {
            let plan = parse(line, false).unwrap();
            assert_eq!(plan.steps[0].number, Some(2), "{line}");
            assert_eq!(plan.steps[0].tag, "盖放");
            assert_eq!(plan.steps[0].cards, ["无限泡影"]);
        }
    }

    #[test]
    fn ordinary_markdown_is_not_a_plan() {
        for text in [
            "",
            "先处理当前威胁。\n1. 保留[[card:灰流丽]]\n2. 检查墓地",
            "【这是一个超过八个字的很长的标签】正文",
            "```\n1. 【发动】代码块里的内容\n```",
            "1. 【】空标签",
        ] {
            assert_eq!(parse(text, false), None, "{text}");
        }
    }

    #[test]
    fn every_streaming_prefix_is_stable_and_never_shows_a_half_step() {
        let mut seen = 0;
        for (end, _) in GUIDE.char_indices().chain([(GUIDE.len(), ' ')]) {
            let prefix = &GUIDE[..end];
            let Some(plan) = parse(prefix, true) else {
                continue;
            };
            assert!(plan.steps.len() >= seen, "steps never disappear");
            seen = plan.steps.len();
            for line in plan.notes.iter().chain(&plan.intro) {
                assert!(!line.contains('【'), "half step leaked: {line}");
                assert!(!line.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
            }
        }
        assert_eq!(seen, 3);
        assert_eq!(parse(GUIDE, true), parse(GUIDE, false));
    }

    fn state(hand: &[&str], field: &[&str], grave: &[&str]) -> Value {
        let cards = |names: &[&str]| names.iter().map(|n| json!({"name":n})).collect::<Vec<_>>();
        json!({"my_hand":cards(hand),
            "myself":{"field":{"cards":field.iter().map(|n|json!({"zone":1,"card":{"name":n}})).collect::<Vec<_>>()},
                "graveyard":{"cards":cards(grave)},"banished":{"cards":[]}},
            "opponent":{"field":{"cards":[{"zone":1,"card":{"name":"丙"}}]}}})
    }

    #[test]
    fn tracker_follows_card_movement_and_ignores_unrelated_changes() {
        let plan = parse(GUIDE, false).unwrap();
        let mut tracker = Tracker::new(&plan, Some(&state(&["丙", "戊"], &[], &[])));
        assert_eq!((tracker.current(), tracker.total()), (0, 3));
        // An unrelated card moving, or the opponent's copy, proves nothing.
        assert!(!tracker.observe(&state(&["丙"], &[], &["戊"])));
        assert_eq!(tracker.current(), 0);
        assert!(tracker.observe(&state(&[], &["丙"], &["戊"])));
        assert_eq!(
            tracker.current(),
            1,
            "the summoned card cannot also prove its own effect"
        );
        // The search result arriving completes an effect whose source stays put.
        assert!(!tracker.observe(&state(&[], &["丙"], &["戊"])));
        assert!(tracker.observe(&state(&["丁"], &["丙"], &["戊"])));
        assert_eq!(tracker.current(), 2);
        // Materials leaving is not the summon; the link monster arriving is.
        assert!(!tracker.observe(&state(&[], &[], &["戊", "丙", "丁"])));
        assert!(tracker.observe(&state(&[], &["甲"], &["戊", "丙", "丁"])));
        assert_eq!(tracker.current(), 3);
        assert!(!tracker.observe(&state(&[], &[], &[])));
    }

    #[test]
    fn tracker_recovers_from_missed_steps_and_manual_correction() {
        let plan = parse(GUIDE, false).unwrap();
        // Steps 1 and 2 are both finished between two polls: the later step's
        // own evidence carries the tracker past the one it could not observe.
        let mut tracker = Tracker::new(&plan, Some(&state(&["丙"], &[], &[])));
        assert!(tracker.observe(&state(&["丁"], &["丙"], &[])));
        assert_eq!(tracker.current(), 2, "summon and its search were both seen");
        assert!(tracker.observe(&state(&[], &["甲"], &["丙", "丁"])));
        assert_eq!(tracker.current(), 3);
        // Step 1 moved nothing observable; step 2's own card still proves it.
        let mut tracker = Tracker::new(&plan, Some(&state(&[], &["丙"], &[])));
        tracker.set(1);
        assert!(!tracker.observe(&state(&[], &["丙"], &[])));
        assert!(tracker.observe(&state(&[], &["甲"], &["丙"])));
        assert_eq!(tracker.current(), 3);

        let mut tracker = Tracker::new(&plan, None);
        assert!(
            !tracker.observe(&state(&["丙"], &[], &[])),
            "first sight is the baseline"
        );
        tracker.set(2);
        assert!(!tracker.observe(&state(&[], &["丙"], &[])));
        assert!(tracker.observe(&state(&[], &["甲"], &["丙"])));
        assert_eq!(tracker.current(), 3);
        tracker.set(99);
        assert_eq!(tracker.current(), 3);
    }
}
