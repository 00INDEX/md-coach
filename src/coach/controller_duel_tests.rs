//! Behaviour of the controller's main loop over whole duels: a scripted game
//! and scripted model services drive the real `service` loop, so a refactor
//! of the loop can be checked against what a player sees.

use super::*;
use crate::{
    BattleStep, CardIdentity, CardInstance, DeckCounts, DeckEntry, DuelSnapshot, FieldState,
    InitialDeck, Lifecycle, Phase, PlayerState, RestrictionState, Side, StateCapture, Visibility,
    ZoneState,
};
use provider::testing::{Call, FakeProvider};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;

const CARD: &str = "测试卡";

struct Script {
    running: bool,
    marker: String,
    turn: u32,
}

#[derive(Clone)]
struct Shared(Arc<Mutex<Script>>);

struct ScriptedGame(Shared);
struct ScriptedDuel(Shared);

impl GameSource for ScriptedGame {
    fn find_game(&mut self) -> Option<u32> {
        self.0 .0.lock().unwrap().running.then_some(4242)
    }
    fn is_running(&mut self) -> bool {
        self.0 .0.lock().unwrap().running
    }
    fn attach(&mut self, _pid: u32) -> crate::Result<Box<dyn DuelSource>> {
        Ok(Box::new(ScriptedDuel(self.0.clone())))
    }
}

impl DuelSource for ScriptedDuel {
    fn presence(&self) -> crate::Result<DuelPresence> {
        let script = self.0 .0.lock().unwrap();
        Ok(DuelPresence {
            session_marker: script.marker.clone(),
            turn_number: script.turn,
            status: DuelStatus::Playing,
        })
    }
    fn snapshot(&self) -> crate::Result<DuelSnapshot> {
        let script = self.0 .0.lock().unwrap();
        Ok(snapshot(&script.marker, script.turn))
    }
    fn capture(&self) -> crate::Result<StateCapture> {
        Ok(StateCapture {
            initial_deck: deck(),
            snapshot: self.snapshot()?,
        })
    }
    fn card_aliases(&self) -> crate::Result<BTreeMap<u16, u16>> {
        Ok(BTreeMap::new())
    }
}

fn deck() -> InitialDeck {
    InitialDeck {
        captured_at_unix_ms: 0,
        main: vec![DeckEntry {
            cid: 4007,
            count: 3,
        }],
        extra: vec![],
        fingerprint: "duel-loop-fixture".into(),
        source: "fixture".into(),
    }
}

fn catalog() -> CardCatalog {
    CardCatalog::from_json_str(&format!(
        r#"{{"4007":{{"cid":4007,"cn_name":"{CARD}","text":{{"types":"[怪兽|效果]","desc":"测试效果"}}}}}}"#
    ))
    .unwrap()
}

fn snapshot(marker: &str, turn: u32) -> DuelSnapshot {
    let player = PlayerState {
        life_points: 8000,
        remaining: DeckCounts {
            main: 35,
            extra: 15,
        },
        field: FieldState::default(),
        graveyard: ZoneState::default(),
        banished: ZoneState::default(),
    };
    DuelSnapshot {
        session_marker: marker.into(),
        captured_at_unix_ms: crate::timestamp_ms(),
        lifecycle: Lifecycle {
            status: DuelStatus::Playing,
            client_step: 16,
            result_code: 0,
            finish_code: 0,
        },
        phase: Phase::Main1,
        battle_step: BattleStep::None,
        damage_step_code: 0,
        turn_number: turn,
        turn_player: Side::Myself,
        myself: player.clone(),
        opponent: player,
        my_hand: vec![CardInstance {
            instance_id: 42,
            identity: CardIdentity {
                base_cid: 4007,
                cid: 4007,
                variant: 0,
            },
            visibility: Visibility::PrivateToSelf,
        }],
        my_extra_deck: vec![],
        pending_chain_selection: None,
        restrictions: RestrictionState::default(),
        read_attempts: 1,
    }
}

/// A route library whose only route needs the card in hand.
fn notes_with_library() -> String {
    let library = Playbook::from_value(&serde_json::json!({
        "routes":[{"name":"基本展开","requires":[CARD],
            "steps":format!("1. 【召唤】[[card:{CARD}]]\n2. 【结束】回合结束")}],
        "responses":[]
    }))
    .unwrap();
    format!(
        "# 心得\n{}{}",
        "构筑要点说明。".repeat(60),
        library.to_notes_section()
    )
}

fn envelope(answer: &str) -> String {
    serde_json::json!({"answer_markdown":answer,"memory":{"decision":"keep"}}).to_string()
}

fn plan_answer() -> String {
    format!("**终场：测试**\n1. 【召唤】[[card:{CARD}]]\n2. 【结束】回合结束")
}

struct Harness {
    root: PathBuf,
    controller: Controller,
    script: Shared,
    large: Arc<Mutex<Vec<Call>>>,
    fast: Option<Arc<Mutex<Vec<Call>>>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.controller.commands.send(Command::Exit);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn harness(notes: Option<&str>, large: FakeProvider, fast: Option<FakeProvider>) -> Harness {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "md-coach-duel-loop-{}-{}-{}",
        std::process::id(),
        crate::timestamp_ms(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let prompts_dir = root.join("prompts");
    std::fs::create_dir_all(&prompts_dir).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("prompts");
    for entry in std::fs::read_dir(source).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, prompts_dir.join(path.file_name().unwrap())).unwrap();
    }
    let prompts = PromptSet::load(&root).unwrap();
    let context = build_deck_context_with_prompts(&deck(), &catalog(), &prompts).unwrap();
    if let Some(notes) = notes {
        CacheStore::new(root.join("runtime/cache/decks"))
            .save(&context, notes, "fixture")
            .unwrap();
    }
    let large_calls = large.calls.clone();
    let fast_calls = fast.as_ref().map(|fast| fast.calls.clone());
    let mut options = super::tests_support::options(root.clone());
    options.provider = Arc::new(large);
    options.fast_provider = fast.map(|fast| Arc::new(fast) as Arc<dyn AgentProvider>);
    let script = Shared(Arc::new(Mutex::new(Script {
        running: true,
        marker: "duel-1".into(),
        turn: 1,
    })));
    let controller = Controller::start_with_game(
        options,
        catalog(),
        Arc::new(|| {}),
        Box::new(ScriptedGame(script.clone())),
    );
    Harness {
        root,
        controller,
        script,
        large: large_calls,
        fast: fast_calls,
    }
}

impl Harness {
    fn wait_for(&self, what: &str, condition: impl Fn(&View) -> bool) -> View {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let view = self.controller.snapshot();
            if condition(&view) {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: stage={:?} status={}",
                view.stage,
                view.status
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn ready(&self) -> View {
        self.wait_for("a ready duel", |v| {
            v.active && v.has_memory && v.stage == Stage::Ready
        })
    }

    fn send(&self, command: Command) {
        self.controller.commands.send(command).unwrap();
    }

    fn answers(view: &View) -> Vec<String> {
        view.messages
            .iter()
            .filter(|message| message.role == "assistant")
            .map(|message| message.text.clone())
            .collect()
    }

    fn calls(calls: &Arc<Mutex<Vec<Call>>>) -> Vec<(ConversationScope, u64)> {
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| (call.scope, call.session))
            .collect()
    }
}

#[test]
fn a_cached_deck_becomes_ready_and_a_large_model_plan_builds_the_step_board() {
    let h = harness(
        Some(&format!("# 心得\n{}", "构筑要点说明。".repeat(60))),
        FakeProvider::with_replies([envelope(&plan_answer())]),
        None,
    );
    let view = h.ready();
    assert!(view.messages.is_empty());
    h.send(Command::Guide);
    let view = h.wait_for("the plan", |v| v.plan.is_some() && v.stage == Stage::Ready);
    assert_eq!(Harness::answers(&view), [plan_answer()]);
    let plan = view.plan.unwrap();
    assert_eq!(plan.total, 2);
    assert!(!view.last_latency.unwrap().fast);
    let calls = h.large.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].scope, ConversationScope::Duel);
    assert!(calls[0].prompt.contains("展开指导"));
}

#[test]
fn a_matching_route_is_answered_by_the_small_model_and_quick_answers_stay_small() {
    let h = harness(
        Some(&notes_with_library()),
        FakeProvider::default(),
        Some(FakeProvider::with_replies([
            envelope(&plan_answer()),
            format!("【发动】[[card:{CARD}]]：无效这次检索"),
        ])),
    );
    h.ready();
    h.send(Command::Guide);
    let view = h.wait_for("the small model's plan", |v| {
        v.plan.is_some() && v.stage == Stage::Ready
    });
    assert!(view.last_latency.unwrap().fast);
    let fast = h.fast.as_ref().unwrap();
    {
        let calls = fast.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].scope, ConversationScope::Judge);
        assert!(calls[0].prompt.contains("candidate_routes"));
    }
    h.send(Command::QuickAnswer);
    let view = h.wait_for("the quick answer", |v| Harness::answers(v).len() == 2);
    assert!(Harness::answers(&view)[1].contains("无效这次检索"));
    assert!(view.last_latency.unwrap().fast);
    assert_eq!(fast.lock().unwrap().len(), 2);
    assert!(
        h.large.lock().unwrap().is_empty(),
        "the large model stays idle"
    );
}

#[test]
fn the_small_model_can_hand_a_guide_back_to_the_large_model() {
    let h = harness(
        Some(&notes_with_library()),
        FakeProvider::with_replies([envelope(&plan_answer())]),
        Some(FakeProvider::with_replies(["ESCALATE"])),
    );
    h.ready();
    h.send(Command::Guide);
    let view = h.wait_for("the large model's plan", |v| {
        v.plan.is_some() && v.stage == Stage::Ready
    });
    assert_eq!(Harness::answers(&view), [plan_answer()]);
    assert!(!view.last_latency.unwrap().fast);
    assert_eq!(h.fast.as_ref().unwrap().lock().unwrap().len(), 1);
    let large = h.large.lock().unwrap();
    assert_eq!(large.len(), 1);
    assert_eq!(large[0].scope, ConversationScope::Duel);
}

#[test]
fn a_new_duel_clears_the_conversation_and_starts_a_new_model_session() {
    let h = harness(
        Some(&format!("# 心得\n{}", "构筑要点说明。".repeat(60))),
        FakeProvider::default(),
        None,
    );
    h.ready();
    h.send(Command::Ask("第一局的问题".into()));
    h.wait_for("the first answer", |v| Harness::answers(v).len() == 1);
    {
        let mut script = h.script.0.lock().unwrap();
        script.marker = "duel-2".into();
        script.turn = 1;
    }
    let view = h.wait_for("the second duel", |v| {
        v.messages.is_empty() && v.has_memory && v.stage == Stage::Ready
    });
    assert!(view.active);
    h.send(Command::Ask("第二局的问题".into()));
    h.wait_for("the second answer", |v| Harness::answers(v).len() == 1);
    let calls = Harness::calls(&h.large);
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].1, calls[1].1, "each duel has its own conversation");
}

#[test]
fn an_unknown_deck_is_learned_first_and_its_route_library_is_saved() {
    let report = serde_json::json!({
        "complete": true,
        "notes_markdown": format!("# 心得\n{}", "仅依据卡文归纳的构筑要点。".repeat(30)),
        "sources": [],
        "playbook": {"routes":[{"name":"基本展开","requires":[CARD],
            "steps":format!("1. 【召唤】[[card:{CARD}]]\n2. 【结束】回合结束")}],"responses":[]}
    });
    let mut large = FakeProvider::with_replies([report.to_string()]);
    large.web_search = false;
    let h = harness(None, large, None);
    let view = h.ready();
    assert!(view.memory_path.is_some());
    let calls = h.large.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].scope, ConversationScope::Research);
    let notes = std::fs::read_to_string(view.memory_path.unwrap()).unwrap();
    assert!(notes.contains("未经外部资料核对"));
    assert!(Playbook::from_notes(&notes).is_some());
}
