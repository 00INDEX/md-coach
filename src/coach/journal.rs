//! Durable per-duel diagnostics. Only filtered game data and public agent output.
//! Segments are retained across duel changes and application restarts.
use crate::{catalog::CardCatalog, CardInstance, DuelSnapshot, Error, Visibility};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

const SEGMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
static NEXT: AtomicU64 = AtomicU64::new(0);
static LAST_IO_ERROR_MS: AtomicU64 = AtomicU64::new(0);

pub struct DuelJournal {
    pub marker: String,
    directory: PathBuf,
    writer: Mutex<Writer>,
}

struct Writer {
    file: File,
    segment: u32,
    bytes: usize,
    limit: usize,
    sequence: u64,
    last_snapshot: Option<String>,
    samples: u64,
    read_failures: u64,
    last_success_ms: Option<u64>,
    last_error: Option<String>,
    last_heartbeat_ms: u64,
}

impl DuelJournal {
    pub fn open(root: &Path, game_pid: u32, marker: &str) -> Option<Arc<Self>> {
        match Self::create(root, game_pid, marker, SEGMENT_BYTES) {
            Ok(journal) => Some(Arc::new(journal)),
            Err(error) => {
                report_io("open", &error);
                None
            }
        }
    }

    fn create(root: &Path, game_pid: u32, marker: &str, limit: usize) -> io::Result<Self> {
        let base = root.join("runtime/duels");
        std::fs::create_dir_all(&base)?;
        let directory = base.join(format!(
            "{}-{}-{}",
            crate::timestamp_ms(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory)?;
        let file = new_segment(&directory, 1)?;
        let journal = Self {
            marker: marker.into(),
            directory,
            writer: Mutex::new(Writer {
                file,
                segment: 1,
                bytes: 0,
                limit,
                sequence: 0,
                last_snapshot: None,
                samples: 0,
                read_failures: 0,
                last_success_ms: None,
                last_error: None,
                last_heartbeat_ms: 0,
            }),
        };
        journal.event("duel_started",json!({"schema_version":1,"game_pid":game_pid,"session_marker":marker,
            "poll_interval_ms":500,"coverage":"Samples begin when the assistant detects the duel; transient states between polls may be missed. Hidden opponent identities are excluded.",
            "application_sha256":std::env::current_exe().ok().and_then(|path|file_hash(&path)),
            "card_catalog_sha256":file_hash(&root.join("data/cards.json")),
            "reader_build":{"assembly_sha256":crate::profile::ASSEMBLY_SHA256,"duel_sha256":crate::profile::DUEL_SHA256}}));
        crate::ui::diagnostics::event(
            "duel_journal_started",
            json!({"directory":journal.directory}),
        );
        Ok(journal)
    }

    pub fn event(&self, name: &str, detail: Value) {
        if let Ok(mut writer) = self.writer.lock() {
            if let Err(error) = writer.append(&self.directory, name, detail) {
                report_io("append", &error);
            }
        }
    }

    pub fn read_error(&self, origin: &str, error: &Error) {
        // Error's display contains only bounded static reasons / OS codes for
        // readers, never memory buffers or hidden card identities.
        let signature = format!("{origin}: {error}");
        if let Ok(mut writer) = self.writer.lock() {
            writer.read_failures += 1;
            if writer.last_error.as_deref() != Some(&signature) {
                writer.last_error = Some(signature.clone());
                if let Err(error) = writer.append(
                    &self.directory,
                    "read_error",
                    json!({"origin":origin,"reason":signature}),
                ) {
                    report_io("read_error", &error);
                }
            }
        }
    }

    pub fn snapshot(&self, snapshot: &DuelSnapshot, catalog: &CardCatalog, origin: &str) {
        let mut state = super::payload::public_state(snapshot, catalog);
        state.as_object_mut().unwrap().remove("captured_at_unix_ms");
        let identities = visible_identities(snapshot, catalog);
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(
                    &json!({"state":state,"cards":identities,"lifecycle":snapshot.lifecycle})
                )
                .unwrap()
            )
        );
        if let Ok(mut writer) = self.writer.lock() {
            writer.samples += 1;
            writer.last_success_ms = Some(snapshot.captured_at_unix_ms);
            if writer.last_error.take().is_some() {
                let _ = writer.append(&self.directory, "read_recovered", json!({"origin":origin}));
            }
            if writer.last_snapshot.as_deref() != Some(&fingerprint) {
                state["captured_at_unix_ms"] = snapshot.captured_at_unix_ms.into();
                let detail = json!({"origin":origin,"current_state":state,"card_identities":identities,"lifecycle":snapshot.lifecycle,"read_attempts":snapshot.read_attempts});
                match writer.append(&self.directory, "snapshot", detail) {
                    Ok(()) => {
                        writer.last_snapshot = Some(fingerprint);
                        writer.last_heartbeat_ms = snapshot.captured_at_unix_ms;
                    }
                    Err(error) => report_io("snapshot", &error),
                }
            } else if snapshot
                .captured_at_unix_ms
                .saturating_sub(writer.last_heartbeat_ms)
                >= 30_000
            {
                let samples = writer.samples;
                let _ = writer.append(
                    &self.directory,
                    "unchanged_samples",
                    json!({"samples":samples,"last_success_ms":snapshot.captured_at_unix_ms}),
                );
                writer.last_heartbeat_ms = snapshot.captured_at_unix_ms;
            }
        }
    }

    pub fn boundary(&self, reason: &str) {
        if let Ok(mut writer) = self.writer.lock() {
            let detail = json!({"reason":reason,"successful_samples":writer.samples,"read_failures":writer.read_failures,"last_success_ms":writer.last_success_ms});
            if let Err(error) = writer.append(&self.directory, "duel_boundary", detail) {
                report_io("boundary", &error);
            }
            if let Err(error) = writer.file.sync_data() {
                report_io("sync", &error);
            }
        }
    }

    pub fn request(
        &self,
        id: u64,
        mode: &str,
        packet: &Value,
        memory_sha256: &str,
        snapshot: Option<&Value>,
        prompts: &super::prompts::PromptSet,
    ) {
        let mut packet = packet.clone();
        packet.as_object_mut().unwrap().remove("cached_deck_notes");
        self.event("request",json!({"job_id":id,"mode":mode,"packet":packet,"memory_sha256":memory_sha256,
            "request_snapshot":snapshot,"prompt_files":{"system":prompts.system,"interaction":prompts.interaction,
            "guide":prompts.guide,"quick":prompts.quick,"continue":prompts.continuation}}));
    }
}

impl Writer {
    fn append(&mut self, directory: &Path, name: &str, detail: Value) -> io::Result<()> {
        self.sequence += 1;
        let event = json!({"sequence":self.sequence,"at_unix_ms":crate::timestamp_ms(),"pid":std::process::id(),"event":name,"detail":detail});
        let mut bytes = serde_json::to_vec(&event)?;
        if bytes.len() > MAX_EVENT_BYTES {
            bytes = serde_json::to_vec(
                &json!({"sequence":self.sequence,"at_unix_ms":crate::timestamp_ms(),"event":"oversized_event","detail":{"event":name,"bytes":bytes.len()}}),
            )?;
        }
        bytes.push(b'\n');
        if self.bytes > 0 && self.bytes + bytes.len() > self.limit {
            self.file.sync_data()?;
            self.segment += 1;
            self.file = new_segment(directory, self.segment)?;
            self.bytes = 0;
        }
        self.file.write_all(&bytes)?;
        self.bytes += bytes.len();
        Ok(())
    }
}

fn new_segment(directory: &Path, number: u32) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(directory.join(format!("events-{number:04}.jsonl")))
}

fn file_hash(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > 128 * 1024 * 1024 {
        return None;
    }
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut total = 0usize;
    loop {
        let count = file.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        total += count;
        if total > 128 * 1024 * 1024 {
            return None;
        }
        hash.update(&buffer[..count]);
    }
    Some(format!("{:x}", hash.finalize()))
}

fn report_io(operation: &str, error: &io::Error) {
    let now = crate::timestamp_ms();
    if now.saturating_sub(LAST_IO_ERROR_MS.load(Ordering::Relaxed)) < 5000 {
        return;
    }
    LAST_IO_ERROR_MS.store(now, Ordering::Relaxed);
    crate::ui::diagnostics::event(
        "duel_journal_error",
        json!({"operation":operation,"kind":format!("{:?}",error.kind()),"os_code":error.raw_os_error()}),
    );
}

fn visible_identities(snapshot: &DuelSnapshot, catalog: &CardCatalog) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut add = |side: &str,
                   zone: &str,
                   index: usize,
                   field_zone: Option<u8>,
                   card: &CardInstance| {
        if side == "opponent" && card.visibility != Visibility::FaceUp {
            return;
        }
        let canonical = catalog.lookup_base(card.identity.base_cid);
        let input = u16::try_from(card.identity.cid)
            .ok()
            .and_then(|cid| catalog.lookup_input(cid));
        rows.push(json!({"side":side,"zone":zone,"index":index,"field_zone":field_zone,"instance_id":card.instance_id,
            "base_cid":card.identity.base_cid,"cid":card.identity.cid,"variant":card.identity.variant,"visibility":card.visibility,
            "canonical_name":canonical.map(|c|&c.display_name),"canonical_match":canonical.is_some(),
            "input_lookup":input.map(|c|json!({"base_cid":c.base_cid,"name":c.display_name}))}));
    };
    for (side, player) in [
        ("myself", &snapshot.myself),
        ("opponent", &snapshot.opponent),
    ] {
        for card in &player.field.cards {
            add(side, "field", 0, Some(card.zone), &card.card);
        }
        for (zone, cards) in [
            ("graveyard", &player.graveyard.cards),
            ("banished", &player.banished.cards),
        ] {
            for (index, card) in cards.iter().enumerate() {
                add(side, zone, index, None, card);
            }
        }
    }
    for (zone, cards) in [
        ("hand", &snapshot.my_hand),
        ("extra_deck", &snapshot.my_extra_deck),
    ] {
        for (index, card) in cards.iter().enumerate() {
            add("myself", zone, index, None, card);
        }
    }
    if let Some(selection) = &snapshot.pending_chain_selection {
        for c in &selection.candidates {
            if c.controller == crate::Side::Opponent && c.position > 12 {
                continue;
            }
            add(
                if c.controller == crate::Side::Myself {
                    "myself"
                } else {
                    "opponent"
                },
                "response_candidate",
                usize::from(c.index),
                Some(c.position),
                &c.card,
            );
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join("md-coach-tests/journal")
                .join(format!(
                    ".test-{}-{}-{}",
                    std::process::id(),
                    timestamp_ms(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if let (Ok(root), Ok(base)) = (
                self.0.canonicalize(),
                std::env::temp_dir()
                    .join("md-coach-tests/journal")
                    .canonicalize(),
            ) {
                if root.starts_with(&base)
                    && root != base
                    && root
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".test-")
                {
                    let _ = std::fs::remove_dir_all(root);
                }
            }
        }
    }
    fn events(directory: &Path) -> Vec<Value> {
        let mut files = std::fs::read_dir(directory)
            .unwrap()
            .map(|p| p.unwrap().path())
            .collect::<Vec<_>>();
        files.sort();
        files
            .iter()
            .flat_map(|path| {
                std::fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .map(|s| serde_json::from_str::<Value>(s).unwrap())
                    .collect::<Vec<_>>()
            })
            .collect()
    }
    fn snapshot() -> DuelSnapshot {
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
        let mut s = DuelSnapshot {
            session_marker: "fixture".into(),
            captured_at_unix_ms: 1000,
            lifecycle: Lifecycle {
                status: DuelStatus::Playing,
                client_step: 16,
                result_code: 0,
                finish_code: 0,
            },
            phase: Phase::Main1,
            battle_step: BattleStep::None,
            damage_step_code: 0,
            turn_number: 1,
            turn_player: Side::Myself,
            myself: player.clone(),
            opponent: player,
            my_hand: vec![],
            my_extra_deck: vec![],
            pending_chain_selection: None,
            restrictions: RestrictionState::default(),
            read_attempts: 1,
        };
        s.my_hand.push(CardInstance {
            instance_id: 42,
            identity: CardIdentity {
                base_cid: 4007,
                cid: 4007,
                variant: 0,
            },
            visibility: Visibility::PrivateToSelf,
        });
        let hidden = CardInstance {
            instance_id: 99,
            identity: CardIdentity {
                base_cid: 60001,
                cid: 60001,
                variant: 0,
            },
            visibility: Visibility::FaceDown,
        };
        s.opponent.field.cards.push(FieldCard {
            zone: 0,
            area: FieldArea::MainMonster,
            card: hidden.clone(),
        });
        s.opponent.banished = ZoneState {
            total_count: 1,
            cards: vec![hidden],
            ..Default::default()
        };
        s
    }
    #[test]
    fn changed_cards_are_traceable_and_hidden_opponent_identities_are_never_persisted() {
        let f = Fixture::new();
        let journal = DuelJournal::create(&f.0, 1, "fixture", SEGMENT_BYTES).unwrap();
        let mut catalog=CardCatalog::from_json_str(r#"{"a":{"cid":4007,"cn_name":"测试可见卡","text":{"types":"[怪兽]","desc":"公开效果"}},"b":{"cid":60001,"cn_name":"HIDDEN_CARD_TITLE","text":{"desc":"HIDDEN_EFFECT"}}}"#).unwrap();
        catalog.set_aliases(std::collections::BTreeMap::from([(20570, 4007)]));
        let mut state = snapshot();
        journal.snapshot(&state, &catalog, "poll");
        state.captured_at_unix_ms += 500;
        journal.snapshot(&state, &catalog, "poll");
        let mut moved = state.my_hand.remove(0);
        moved.identity.base_cid = 50000;
        moved.identity.cid = 20570;
        moved.visibility = Visibility::FaceUp;
        state.myself.field.cards.push(FieldCard {
            zone: 2,
            area: FieldArea::MainMonster,
            card: moved,
        });
        state.captured_at_unix_ms += 500;
        journal.snapshot(&state, &catalog, "request");
        journal.boundary("duel_ended");
        let all = events(&journal.directory);
        let snapshots = all
            .iter()
            .filter(|e| e["event"] == "snapshot")
            .collect::<Vec<_>>();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(
            snapshots[0]["detail"]["card_identities"][0]["instance_id"],
            42
        );
        let moved = &snapshots[1]["detail"]["card_identities"][0];
        assert_eq!(moved["instance_id"], 42);
        assert_eq!(moved["zone"], "field");
        assert_eq!(moved["canonical_match"], false);
        assert_eq!(moved["input_lookup"]["name"], "测试可见卡");
        let encoded = serde_json::to_string(&all).unwrap();
        assert!(!encoded.contains("HIDDEN_CARD_TITLE"));
        assert!(!encoded.contains("HIDDEN_EFFECT"));
        for s in snapshots {
            assert!(s["detail"]["card_identities"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["instance_id"] != 99));
        }
        assert_eq!(all.last().unwrap()["detail"]["successful_samples"], 3);
    }
    #[test]
    fn segments_and_old_duels_are_retained_and_requests_do_not_duplicate_private_notes() {
        let f = Fixture::new();
        let first = DuelJournal::create(&f.0, 1, "first", 300).unwrap();
        let path = first.directory.clone();
        let packet = json!({"cached_deck_notes":"PRIVATE_NOTE_SENTINEL","user_query":"这张卡为什么识别不到？","current_state":{"my_hand":[]}});
        first.request(
            1,
            "Ask",
            &packet,
            "note-hash",
            Some(&packet["current_state"]),
            &super::super::prompts::PromptSet::builtin(),
        );
        first.read_error("capture", &Error::UnstableSnapshot);
        first.read_error("capture", &Error::UnstableSnapshot);
        first.boundary("next_duel");
        drop(first);
        let second = DuelJournal::create(&f.0, 1, "second", 300).unwrap();
        second.event("answer_published", json!({"answer_markdown":"第二局"}));
        let old = events(&path);
        assert!(std::fs::read_dir(&path).unwrap().count() > 1);
        assert!(old
            .windows(2)
            .all(|p| p[0]["sequence"].as_u64() < p[1]["sequence"].as_u64()));
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("PRIVATE_NOTE_SENTINEL"));
        assert!(!text.contains("第二局"));
        assert_eq!(old.iter().filter(|e| e["event"] == "read_error").count(), 1);
        assert_eq!(old.last().unwrap()["detail"]["read_failures"], 2);
        assert_eq!(
            old.iter().find(|e| e["event"] == "request").unwrap()["detail"]["memory_sha256"],
            "note-hash"
        );
    }
}
