//! Offline boundary tests. Fixtures never open a process or load a game module.

use super::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ops::Range;

const DUEL: u64 = 0x180_000000;
const GA: u64 = 0x200_000000;
const STATE: u64 = 0x4000_0000;
const Q: u64 = STATE + 0x2C5CBC;
const CLIENT_CLASS: u64 = 0x4100_0000;
const CLIENT_STATICS: u64 = 0x4100_1000;
const CLIENT: u64 = 0x4100_2000;
const ENGINE_CLASS: u64 = 0x4200_0000;
const ENGINE_STATICS: u64 = 0x4200_1000;
const ENGINE: u64 = 0x4200_2000;
const LP_KEY: u16 = 0x1357;
const HIDDEN_CIDS: [u16; 5] = [65530, 65531, 65532, 65533, 65534];

const CHOICE_WORKER: u64 = 0x7200_0000;
const CHOICE_HUD: u64 = 0x7200_1000;
const CHOICE_LIST: u64 = 0x7200_2000;
const CHOICE_SELECTOR: u64 = 0x7200_3000;
const CHOICE_ROWS: u64 = 0x7200_4000;
const CHOICE_ARRAY: u64 = 0x7200_5000;
const CHOICE_DATA: u64 = 0x7200_6000;

fn response_window(memory: &MockMemory, player: u8, position: u8, face_up: bool, cid: u16) {
    memory.pointer(CLIENT + 0xD8, CHOICE_WORKER);
    memory.pointer(CLIENT + 0xC8, CHOICE_HUD);
    memory.pointer(CHOICE_HUD + 0x1A0, CHOICE_LIST);
    memory.u32(CHOICE_WORKER + 0x30, 4);
    memory.u8(CHOICE_WORKER + 0xD2, 1);
    memory.u32(CHOICE_LIST + 0x248, 7);
    memory.u8(CHOICE_LIST + 0x20, 1);
    memory.u8(CHOICE_LIST + 0x221, 0);
    memory.u8(CHOICE_LIST + 0x222, 0);
    memory.pointer(CHOICE_LIST + 0x240, 0);
    memory.u8(CHOICE_LIST + 0x224, 1);
    memory.pointer(CHOICE_LIST + 0x60, CHOICE_SELECTOR);
    memory.u8(CHOICE_SELECTOR + 0x100, 1);
    memory.pointer(CHOICE_LIST + 0xE8, CHOICE_ROWS);
    memory.pointer(CHOICE_ROWS + 0x10, CHOICE_ARRAY);
    memory.u32(CHOICE_ROWS + 0x18, 1);
    memory.u32(CHOICE_ROWS + 0x1C, 1);
    memory.pointer(CHOICE_ARRAY + 0x18, 1);
    memory.pointer(CHOICE_ARRAY + 0x20, CHOICE_DATA);
    memory.u32(CHOICE_DATA + 0x18, u32::from(cid));
    let values = [
        1,
        0x1001F,
        0x600FF,
        0xE0001,
        0xF01FF,
        u32::from(player) | (u32::from(position) << 1) | (u32::from(face_up) << 14),
    ];
    for (index, value) in values.into_iter().enumerate() {
        memory.u32(CHOICE_DATA + 0x30 + index as u64 * 4, value);
    }
}

#[test]
fn response_window_includes_only_current_candidates_and_omits_itself_when_idle() {
    let memory = fixture(0);
    memory.field_card(0, 9, 20, 4007, 0);
    response_window(&memory, 0, 9, false, 4007);
    // The real compact window uses an active selector while m_Open is false.
    memory.u8(CHOICE_LIST + 0x223, 0);
    let snapshot = memory.reader().snapshot().unwrap();
    let selection = snapshot.pending_chain_selection.as_ref().unwrap();
    assert_eq!(selection.kind, ChainSelectionKind::ActivationWindow);
    assert!(selection.can_decline);
    assert_eq!(selection.candidates.len(), 1);
    assert_eq!(selection.candidates[0].position, 9);
    assert_eq!(selection.candidates[0].card.identity.base_cid, 4007);
    let catalog = crate::catalog::CardCatalog::from_json_str(
        r#"{"x":{"cid":4007,"cn_name":"候选卡","text":{"types":"[魔法]","desc":"完整效果"}}}"#,
    )
    .unwrap();
    let packet = crate::coach::payload::public_state(&snapshot, &catalog);
    assert_eq!(
        packet["pending_chain_selection"]["options"][0]["card"]["name"],
        "候选卡"
    );
    assert_eq!(
        packet["pending_chain_selection"]["options"][0]["location"],
        "spell_trap_zone"
    );
    assert!(!packet.to_string().contains("instance_id"));
    assert!(packet.get("unknown_information").is_none());
    let idle = fixture(0).reader().snapshot().unwrap();
    assert!(crate::coach::payload::public_state(&idle, &catalog)
        .get("pending_chain_selection")
        .is_none());
}

#[test]
fn stale_inactive_or_nonresponse_lists_do_not_read_candidate_identity() {
    for (address, value, is_bool) in [
        (CHOICE_WORKER + 0x30, 5, false),
        (CHOICE_WORKER + 0xD2, 0, true),
        (CHOICE_LIST + 0x20, 0, true),
        (CHOICE_LIST + 0x221, 1, true),
        (CHOICE_LIST + 0x248, 14, false),
        (CHOICE_SELECTOR + 0x100, 0, true),
    ] {
        let memory = fixture(0);
        response_window(&memory, 0, 9, false, 4007);
        if is_bool {
            memory.u8(address, value as u8);
        } else {
            memory.u32(address, value);
        }
        memory.forbid(CHOICE_DATA, 128);
        assert!(memory
            .reader()
            .snapshot()
            .unwrap()
            .pending_chain_selection
            .is_none());
    }
}

#[test]
fn response_ui_never_reveals_an_opponents_facedown_identity() {
    let memory = fixture(0);
    memory.private_field(1, 9, 400, HIDDEN_CIDS[0], 0);
    response_window(&memory, 1, 9, false, HIDDEN_CIDS[0]);
    memory.forbid(CHOICE_DATA + 0x18, 4);
    let snapshot = memory.reader().snapshot().unwrap();
    let selection = snapshot.pending_chain_selection.as_ref().unwrap();
    assert!(selection.candidates.is_empty());
    assert_eq!(selection.unavailable_candidate_count, 1);
    assert_no_hidden_values(&snapshot);
    // Filtering is also repeated at the model boundary for custom readers.
    let mut snapshot = snapshot;
    snapshot
        .pending_chain_selection
        .as_mut()
        .unwrap()
        .candidates
        .push(ChainCandidate {
            index: 1,
            controller: Side::Opponent,
            position: 9,
            card: CardInstance {
                instance_id: 400,
                visibility: Visibility::FaceDown,
                identity: CardIdentity {
                    base_cid: HIDDEN_CIDS[0],
                    cid: u32::from(HIDDEN_CIDS[0]),
                    variant: 0,
                },
            },
        });
    let packet =
        crate::coach::payload::public_state(&snapshot, &crate::catalog::CardCatalog::default());
    assert_eq!(
        packet["pending_chain_selection"]["options"],
        serde_json::json!([])
    );
}

#[test]
fn changed_candidate_identity_is_rejected_instead_of_sent_as_a_stale_choice() {
    let memory = fixture(0);
    memory.field_card(0, 9, 20, 4007, 0);
    response_window(&memory, 0, 9, false, 1234);
    assert!(matches!(
        memory.reader().snapshot(),
        Err(Error::UnstableSnapshot)
    ));
}

#[test]
fn card_definition_aliases_do_not_read_any_duel_zones() {
    let memory = MockMemory::default();
    let table = 0x6000_0000;
    memory.u32(DUEL + crate::profile::DUEL_CARD_COUNT, 4);
    memory.pointer(DUEL + crate::profile::DUEL_CARD_TABLE, table);
    // Two artwork rows, then two separate cards whose names are treated as
    // another card's (kinds 0x100 and 0, as for "Dark Magician" and "Umi").
    let bytes: Vec<u8> = [
        20570i16, 17767, 1, 20568, 16493, 5, 21610, 4041, 0x100, 5387, 4340, 0,
    ]
    .into_iter()
    .flat_map(i16::to_le_bytes)
    .collect();
    memory.put(table, &bytes);
    memory.forbid(STATE, 0x1000_0000);
    let reader = memory.reader();
    let aliases = reader.card_aliases().unwrap();
    assert_eq!(
        aliases,
        BTreeMap::from([(20570, 17767), (20568, 16493)]),
        "same-name links keep their own card text"
    );
}

#[test]
fn conflicting_or_unloaded_alias_tables_are_not_published() {
    let memory = MockMemory::default();
    let table = 0x6000_0000;
    memory.u32(DUEL + crate::profile::DUEL_CARD_COUNT, 2);
    memory.pointer(DUEL + crate::profile::DUEL_CARD_TABLE, table);
    let bytes: Vec<u8> = [20570i16, 17767, 1, 20570, 16493, 1]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    memory.put(table, &bytes);
    let reader = memory.reader();
    assert!(matches!(
        reader.card_aliases(),
        Err(Error::InvalidData("ambiguous card alias"))
    ));
    reader.memory.u32(DUEL + crate::profile::DUEL_CARD_COUNT, 0);
    assert!(matches!(
        reader.card_aliases(),
        Err(Error::InvalidData("card definitions are not loaded"))
    ));
}

#[derive(Default)]
struct MockMemory {
    bytes: RefCell<BTreeMap<u64, u8>>,
    requests: RefCell<Vec<(u64, usize)>>,
    forbidden: RefCell<Vec<Range<u64>>>,
    volatile_address: Cell<Option<u64>>,
    volatile_value: Cell<u32>,
    change_once: RefCell<Option<(u64, u32)>>,
    change_other_once: RefCell<Option<(u64, u64, Vec<u8>)>>,
}

impl MockMemory {
    fn put(&self, address: u64, value: &[u8]) {
        self.bytes.borrow_mut().extend(
            value
                .iter()
                .enumerate()
                .map(|(i, byte)| (address + i as u64, *byte)),
        );
    }

    fn u8(&self, address: u64, value: u8) {
        self.put(address, &[value]);
    }
    fn u16(&self, address: u64, value: u16) {
        self.put(address, &value.to_le_bytes());
    }
    fn u32(&self, address: u64, value: u32) {
        self.put(address, &value.to_le_bytes());
    }
    fn i32(&self, address: u64, value: i32) {
        self.put(address, &value.to_le_bytes());
    }
    fn pointer(&self, address: u64, value: u64) {
        self.put(address, &value.to_le_bytes());
    }

    fn forbid(&self, address: u64, len: u64) {
        self.forbidden.borrow_mut().push(address..address + len);
    }

    fn accessed(&self, address: u64, len: u64) -> bool {
        self.requests
            .borrow()
            .iter()
            .any(|(start, size)| *start < address + len && address < *start + *size as u64)
    }

    fn card(&self, uid: u16, cid: u16) -> u16 {
        let record = STATE + u64::from(uid) * 8 + 0x1BEC;
        self.u16(record, cid);
        self.u16(record + 4, 0);
        ((uid / 2) << 8) | (uid & 1)
    }

    fn field_card(&self, player: u8, zone: u8, uid: u16, cid: u16, face: u8) {
        let slot = player_base(player) + u64::from(zone) * 0x1C;
        let packed = self.card(uid, cid);
        self.u16(slot + 0x5C, cid);
        self.u16(slot + 0x5E, packed);
        self.u8(slot + 0x63, face);
    }

    fn private_field(&self, player: u8, zone: u8, uid: u16, cid: u16, face: u8) {
        self.field_card(player, zone, uid, cid, face);
        self.forbid(player_base(player) + u64::from(zone) * 0x1C + 0x5E, 2);
        self.forbid(STATE + u64::from(uid) * 8 + 0x1BEC, 8);
    }

    fn banished_card(&self, player: u8, index: u32, uid: u16, cid: u16, flags: u8) {
        let packed = self.card(uid, cid);
        let base = player_base(player);
        self.u16(base + 0xA56 + u64::from(index) * 4, packed);
        self.u8(base + 0xCAC + u64::from(index) * 2, flags);
    }

    fn extra_card(&self, player: u8, index: u32, uid: u16, cid: u16) {
        let packed = self.card(uid, cid);
        self.u16(player_base(player) + 0x5A6 + u64::from(index) * 4, packed);
    }

    fn initial_configuration(&self, player: u8, main: &[u16], extra: &[u16]) {
        let base = Q + u64::from(player) * 0xC0;
        self.i32(base + 0x2C, main.len() as i32);
        self.i32(base + 0x34, extra.len() as i32);
        for (start, cards) in [(base + 0x38, main), (base + 0xCE, extra)] {
            for (index, cid) in cards.iter().enumerate() {
                self.u16(start + index as u64 * 2, *cid);
            }
        }
    }

    fn reader(self) -> DuelReader<Self> {
        DuelReader::new(self, VerifiedProfile::fixture(DUEL, GA)).with_options(ReaderOptions {
            maximum_attempts: 1,
        })
    }
}

impl ReadMemory for MockMemory {
    fn read_exact(&self, address: u64, output: &mut [u8]) -> Result<()> {
        self.requests.borrow_mut().push((address, output.len()));
        let end = address + output.len() as u64;
        if self
            .forbidden
            .borrow()
            .iter()
            .any(|range| address < range.end && range.start < end)
        {
            // No address, raw buffer, packed value or hidden CID enters an error.
            return Err(Error::InvalidData("fixture private read was attempted"));
        }
        if self.volatile_address.get() == Some(address) && output.len() == 4 {
            let next = self.volatile_value.get() + 1;
            self.volatile_value.set(next);
            output.copy_from_slice(&next.to_le_bytes());
            return Ok(());
        }
        {
            let bytes = self.bytes.borrow();
            for (i, value) in output.iter_mut().enumerate() {
                *value = *bytes
                    .get(&(address + i as u64))
                    .ok_or(Error::MemoryRead { os_code: 299 })?;
            }
        }
        let change = *self.change_once.borrow();
        if let Some((trigger, next)) = change {
            if trigger == address && output.len() == 4 {
                self.change_once.borrow_mut().take();
                self.u32(trigger, next);
            }
        }
        let change_other = self
            .change_other_once
            .borrow()
            .as_ref()
            .is_some_and(|(trigger, _, _)| *trigger == address);
        if change_other {
            let (_, target, value) = self.change_other_once.borrow_mut().take().unwrap();
            self.put(target, &value);
        }
        Ok(())
    }
}

fn player_base(player: u8) -> u64 {
    STATE + u64::from(player) * STRIDE
}

fn fixture(local: u8) -> MockMemory {
    let memory = MockMemory::default();
    memory.pointer(CLIENT + 0xD8, 0);
    memory.pointer(GA + crate::profile::DUEL_CLIENT_CLASS, CLIENT_CLASS);
    memory.pointer(CLIENT_CLASS + 0xB8, CLIENT_STATICS);
    memory.pointer(CLIENT_STATICS, CLIENT);
    memory.i32(CLIENT + 0x1C4, 16);
    memory.u8(CLIENT + 0x1F8, 1);

    // Satisfy the independently verified offline engine gate. Cache readiness
    // remains false so restriction hints stay explicitly Unknown/unavailable.
    memory.pointer(GA + crate::profile::ENGINE_CLASS, ENGINE_CLASS);
    memory.u32(ENGINE_CLASS + 0xE4, 0);
    memory.pointer(ENGINE_CLASS + 0xB8, ENGINE_STATICS);
    memory.pointer(ENGINE_STATICS + 8, ENGINE);
    memory.u8(ENGINE + 0xC9, 0);
    memory.pointer(DUEL + crate::profile::DUEL_Q, Q);
    memory.pointer(DUEL + crate::profile::DUEL_STATE, STATE);
    memory.u16(Q, LP_KEY);
    memory.u32(Q + 4, u32::from(local));
    memory.u32(Q + 8 + u64::from(local) * 4, 0);
    memory.u32(Q + 8 + u64::from(local ^ 1) * 4, 1);
    memory.i32(Q + 0x330, 0);
    memory.i32(Q + 0x334, 0);
    memory.u32(STATE + 0x3C30, 0);
    memory.u32(STATE + 0x3C38, 0);
    memory.u32(STATE + 0x3C3C, 0);
    memory.u32(STATE + 0x3C1C, 2);
    memory.u32(STATE + 0x3C20, 0);
    memory.u32(STATE + 0x3C24, 0);
    memory.u32(STATE + 0x3C14, 1);
    memory.u32(STATE + 0x3C08, 0);

    for player in 0..2u8 {
        let base = player_base(player);
        let lp = if player == 0 { 8000 } else { 6200 };
        memory.u32(base, lp ^ u32::from(LP_KEY));
        memory.u16(base + 0xDD8, 0);
        for (offset, value) in [(0xC, 0), (0x10, 40), (0x14, 0), (0x18, 15), (0x1C, 0)] {
            memory.i32(base + offset, value);
        }
        for zone in 0..13u64 {
            memory.u16(base + zone * 0x1C + 0x5C, 0);
        }
    }
    // Own extra identities are now part of every live snapshot. Opponent
    // extra slots remain absent and forbidden, even though its count is 15.
    for index in 0..15u16 {
        memory.extra_card(
            local,
            u32::from(index),
            100 + u16::from(local) + index * 2,
            5000 + index,
        );
    }
    let opponent = player_base(local ^ 1);
    // Forbid every opponent hand/main/extra identity slot, including bulk reads.
    memory.forbid(opponent + 0x1E4, 0x1E0);
    memory.forbid(opponent + 0x3C4, 0x1E0);
    memory.forbid(opponent + 0x5A4, 0x258);
    memory
}

fn assert_no_hidden_values(snapshot: &DuelSnapshot) {
    let mut copy = snapshot.clone();
    // A wall-clock timestamp must not accidentally match a sentinel substring.
    copy.captured_at_unix_ms = 0;
    let public = serde_json::to_string(&copy).unwrap();
    let debug = format!("{copy:?}");
    for hidden in HIDDEN_CIDS {
        assert!(!public.contains(&hidden.to_string()));
        assert!(!debug.contains(&hidden.to_string()));
    }
}

fn assert_error_redacted(error: &Error) {
    let public = format!("{error}");
    let debug = format!("{error:?}");
    for hidden in HIDDEN_CIDS {
        assert!(!public.contains(&hidden.to_string()));
        assert!(!debug.contains(&hidden.to_string()));
    }
}

#[test]
fn hidden_opponent_field_and_banishment_are_counts_without_identity_reads() {
    for local in 0..2u8 {
        let memory = fixture(local);
        let opponent = local ^ 1;
        memory.private_field(opponent, 0, 400, HIDDEN_CIDS[0], 0);
        memory.private_field(opponent, 7, 402, HIDDEN_CIDS[1], 0);
        memory.private_field(opponent, 12, 404, HIDDEN_CIDS[2], 0);
        memory.private_field(opponent, 2, 406, HIDDEN_CIDS[3], 7);
        memory.field_card(opponent, 5, 10, 9279, 1);
        memory.i32(player_base(opponent) + 0x1C, 2);
        memory.banished_card(opponent, 0, 408, HIDDEN_CIDS[4], 0x80);
        memory.forbid(player_base(opponent) + 0xA56, 2);
        memory.forbid(STATE + 408 * 8 + 0x1BEC, 8);
        memory.banished_card(opponent, 1, 12, 17066, 0);
        let reader = memory.reader();
        let snapshot = reader.snapshot().unwrap();

        assert_eq!(
            snapshot.opponent.field.hidden_counts,
            FieldCounts {
                front: 1,
                back: 1,
                field: 1
            }
        );
        assert_eq!(
            snapshot.opponent.field.unknown_visibility_counts,
            FieldCounts {
                front: 1,
                back: 0,
                field: 0
            }
        );
        assert_eq!(snapshot.opponent.field.cards.len(), 1);
        assert_eq!(snapshot.opponent.field.cards[0].card.identity.cid, 9279);
        assert_eq!(snapshot.opponent.banished.total_count, 2);
        assert_eq!(snapshot.opponent.banished.hidden_or_withheld_count, 1);
        assert_eq!(snapshot.opponent.banished.cards.len(), 1);
        assert_eq!(snapshot.opponent.banished.cards[0].identity.cid, 17066);
        for range in reader.memory.forbidden.borrow().iter() {
            assert!(!reader.memory.accessed(range.start, range.end - range.start));
        }
        assert_no_hidden_values(&snapshot);
    }
}

#[test]
fn xor_life_phase_and_relative_player_are_correct_for_both_local_players() {
    for local in 0..2u8 {
        let memory = fixture(local);
        memory.u32(STATE + 0x3C1C, 4);
        memory.u32(STATE + 0x3C20, 3);
        memory.u32(STATE + 0x3C24, 6);
        memory.u32(STATE + 0x3C14, 7);
        memory.u32(STATE + 0x3C08, 1);
        memory.i32(player_base(local) + 0xC, 1);
        let packed = memory.card(2 + u16::from(local), 4007);
        memory.u16(player_base(local) + 0x1E6, packed);
        memory.field_card(local, 8, 20 + u16::from(local), 15286, 0);
        let snapshot = memory.reader().snapshot().unwrap();

        assert_eq!(
            snapshot.myself.life_points,
            if local == 0 { 8000 } else { 6200 }
        );
        assert_eq!(
            snapshot.opponent.life_points,
            if local == 0 { 6200 } else { 8000 }
        );
        assert_eq!(snapshot.phase, Phase::Main2);
        assert_eq!(snapshot.battle_step, BattleStep::Damage);
        assert_eq!(snapshot.damage_step_code, 6);
        assert_eq!(snapshot.turn_number, 7);
        assert_eq!(
            snapshot.turn_player,
            if local == 1 {
                Side::Myself
            } else {
                Side::Opponent
            }
        );
        assert_eq!(snapshot.my_hand.len(), 1);
        assert_eq!(snapshot.my_hand[0].identity.cid, 4007);
        assert_eq!(snapshot.myself.field.cards[0].card.identity.cid, 15286);
        assert_eq!(
            snapshot.myself.field.cards[0].card.visibility,
            Visibility::FaceDown
        );
        assert_eq!(snapshot.lifecycle.status, DuelStatus::Playing);
        assert_eq!(snapshot.restrictions.coverage, RestrictionCoverage::Unknown);
        assert!(!snapshot.restrictions.complete_rule_explanations_available);
    }
}

#[test]
fn unknown_opponent_face_never_becomes_a_public_identity() {
    for face in [2, 7, 255] {
        let memory = fixture(0);
        memory.private_field(1, 9, 400, HIDDEN_CIDS[0], face);
        let reader = memory.reader();
        let snapshot = reader.snapshot().unwrap();
        assert!(snapshot.opponent.field.cards.is_empty());
        assert_eq!(snapshot.opponent.field.unknown_visibility_counts.back, 1);
        assert_eq!(snapshot.opponent.field.hidden_counts.back, 0);
        assert!(!reader.memory.accessed(player_base(1) + 9 * 0x1C + 0x5E, 2));
        assert_no_hidden_values(&snapshot);
    }
}

#[test]
fn banished_hidden_bit_remains_private_when_other_flag_bits_are_set() {
    let memory = fixture(0);
    memory.i32(player_base(1) + 0x1C, 1);
    memory.banished_card(1, 0, 400, HIDDEN_CIDS[0], 0xFF);
    // Even a native reveal override cannot justify reading the opponent's UID
    // to discover the match. The API correctly labels this as withheld too.
    memory.u16(player_base(1) + 0xDD8, 400);
    memory.forbid(player_base(1) + 0xDD8, 2);
    memory.forbid(player_base(1) + 0xA56, 2);
    memory.forbid(STATE + 400 * 8 + 0x1BEC, 8);
    let snapshot = memory.reader().snapshot().unwrap();
    assert_eq!(snapshot.opponent.banished.hidden_or_withheld_count, 1);
    assert!(snapshot.opponent.banished.cards.is_empty());
    assert_no_hidden_values(&snapshot);
}

#[test]
fn own_banished_visibility_honors_the_verified_reveal_uid_override() {
    for local in 0..2u8 {
        let memory = fixture(local);
        let revealed = 2 + u16::from(local);
        memory.i32(player_base(local) + 0x1C, 3);
        memory.u16(player_base(local) + 0xDD8, revealed);
        memory.banished_card(local, 0, revealed, 4007, 0x80);
        memory.banished_card(local, 1, revealed + 2, 9279, 0x80);
        memory.banished_card(local, 2, revealed + 4, 17066, 0);
        let snapshot = memory.reader().snapshot().unwrap();
        assert_eq!(snapshot.myself.banished.total_count, 3);
        assert_eq!(snapshot.myself.banished.hidden_or_withheld_count, 0);
        let cards = &snapshot.myself.banished.cards;
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].visibility, Visibility::FaceUp);
        assert_eq!(cards[1].visibility, Visibility::FaceDown);
        assert_eq!(cards[2].visibility, Visibility::FaceUp);
    }
}

#[test]
fn continually_changing_state_is_discarded_after_bounded_retries() {
    let memory = fixture(0);
    memory.volatile_address.set(Some(STATE + 0x3C14));
    let reader = memory.reader().with_options(ReaderOptions {
        maximum_attempts: 2,
    });
    let error = reader.snapshot().unwrap_err();
    assert!(matches!(error, Error::UnstableSnapshot));
    assert_eq!(reader.memory.volatile_value.get(), 4);
    assert_error_redacted(&error);
}

#[test]
fn a_retry_returns_only_the_new_consistent_snapshot() {
    let memory = fixture(0);
    *memory.change_once.borrow_mut() = Some((STATE + 0x3C14, 2));
    let reader = memory.reader().with_options(ReaderOptions {
        maximum_attempts: 2,
    });
    let snapshot = reader.snapshot().unwrap();
    assert_eq!(snapshot.read_attempts, 2);
    assert_eq!(snapshot.turn_number, 2);
}

#[test]
fn null_client_chain_and_preparation_states_do_not_consume_native_state() {
    for null_at in [
        GA + crate::profile::DUEL_CLIENT_CLASS,
        CLIENT_CLASS + 0xB8,
        CLIENT_STATICS,
    ] {
        let memory = fixture(0);
        memory.pointer(null_at, 0);
        let reader = memory.reader();
        let error = reader.snapshot().unwrap_err();
        assert!(matches!(error, Error::NotInDuel { .. }));
        assert!(!reader.memory.accessed(DUEL + crate::profile::DUEL_Q, 16));
        assert_error_redacted(&error);
    }
    for (step, initialized) in [(0, 0), (15, 1), (16, 0), (20, 1)] {
        let memory = fixture(0);
        memory.i32(CLIENT + 0x1C4, step);
        memory.u8(CLIENT + 0x1F8, initialized);
        let reader = memory.reader();
        assert!(matches!(reader.snapshot(), Err(Error::NotInDuel { .. })));
        assert!(!reader.memory.accessed(DUEL + crate::profile::DUEL_Q, 16));
    }
}

#[test]
fn zone_counts_are_bounded_before_identity_enumeration() {
    for (offset, value) in [
        (0x10, -1),
        (0x10, 121),
        (0x18, 151),
        (0x14, 151),
        (0x1C, 151),
        (0xC, 121),
        (0xC, -1),
    ] {
        let memory = fixture(0);
        memory.i32(STATE + offset, value);
        let reader = memory.reader();
        let error = reader.snapshot().unwrap_err();
        assert!(matches!(error, Error::InvalidData(_)));
        assert!(!reader.memory.accessed(STATE + 0x1BEC, 0x1000));
        assert_error_redacted(&error);
    }
}

#[test]
fn partial_public_reads_return_a_redacted_error_instead_of_a_partial_snapshot() {
    let memory = fixture(0);
    memory.field_card(1, 0, 400, HIDDEN_CIDS[0], 0);
    memory.field_card(0, 0, 2, 4007, 1);
    memory
        .bytes
        .borrow_mut()
        .remove(&(STATE + 2 * 8 + 0x1BEC + 1));
    let error = memory.reader().snapshot().unwrap_err();
    assert!(matches!(error, Error::MemoryRead { .. }));
    assert_error_redacted(&error);
}

#[test]
fn incomplete_online_caches_and_tag_modes_are_rejected_before_card_enumeration() {
    for (address, value, width) in [(ENGINE + 0xC9, 1, 1), (STATE + 0x3C3C, 1, 4)] {
        let memory = fixture(0);
        if width == 1 {
            memory.u8(address, value as u8);
        } else {
            memory.u32(address, value);
        }
        let reader = memory.reader();
        assert!(reader.snapshot().is_err());
        assert!(!reader.memory.accessed(STATE + 0x5C, 2));
        assert!(!reader.memory.accessed(STATE + 0x1BEC, 0x1000));
    }
}

#[path = "reader_online_tests.rs"]
mod online_tests;

#[test]
fn replay_and_remote_player_types_are_rejected_before_card_enumeration() {
    for local in 0..2u8 {
        for (own_type, rival_type) in [(3, 1), (0, 2), (0, 3), (0, 0)] {
            let memory = fixture(local);
            memory.u32(Q + 8 + u64::from(local) * 4, own_type);
            memory.u32(Q + 8 + u64::from(local ^ 1) * 4, rival_type);
            let reader = memory.reader();
            assert!(matches!(reader.snapshot(), Err(Error::UnsupportedMode)));
            assert!(!reader.memory.accessed(STATE + 0x5C, 2));
            assert!(!reader.memory.accessed(STATE + 0x1BEC, 0x1000));
        }
    }
}

#[test]
fn capture_returns_initial_composition_after_current_decks_have_changed() {
    for local in 0..2u8 {
        let memory = fixture(local);
        let mut main: Vec<u16> = (4000..4040).collect();
        main[1] = 4000;
        let extra: Vec<u16> = (5000..5015).collect();
        memory.initial_configuration(local, &main, &extra);
        memory.u32(STATE + 0x3C1C, 4);
        memory.u32(STATE + 0x3C14, 7);
        memory.i32(player_base(local) + 0x10, 27);
        memory.i32(player_base(local) + 0x18, 12);
        // Capture reads our current extra deck but never the current draw order.
        memory.forbid(player_base(local) + 0x3C4, 0x1E0);
        let capture = memory.reader().capture().unwrap();

        assert_eq!(capture.snapshot.phase, Phase::Main2);
        assert_eq!(capture.snapshot.turn_number, 7);
        assert_eq!(capture.snapshot.myself.remaining.main, 27);
        assert_eq!(capture.snapshot.myself.remaining.extra, 12);
        assert_eq!(capture.snapshot.my_extra_deck.len(), 12);
        assert_eq!(capture.snapshot.my_extra_deck[0].identity.base_cid, 5000);
        assert_eq!(
            capture
                .initial_deck
                .main
                .iter()
                .map(|entry| entry.count)
                .sum::<u32>(),
            40
        );
        assert_eq!(
            capture
                .initial_deck
                .extra
                .iter()
                .map(|entry| entry.count)
                .sum::<u32>(),
            15
        );
        assert_eq!(capture.initial_deck.main.len(), 39);
        assert_eq!(
            capture.initial_deck.main[0],
            DeckEntry {
                cid: 4000,
                count: 2
            }
        );
        assert!(capture
            .initial_deck
            .main
            .windows(2)
            .all(|pair| pair[0].cid < pair[1].cid));
    }
}

#[test]
fn capture_never_publishes_configuration_changed_during_state_reading() {
    for attempts in [1, 2] {
        let memory = fixture(0);
        memory.initial_configuration(0, &[4007; 40], &[]);
        memory.u32(STATE + 0x3C14, 7);
        memory.i32(STATE + 0x10, 27);
        memory.i32(STATE + 0x18, 0);
        // Initial histograms have already been built when the turn is read.
        // Replace one setup CID at that point without changing root pointers.
        *memory.change_other_once.borrow_mut() =
            Some((STATE + 0x3C14, Q + 0x38, 9279u16.to_le_bytes().to_vec()));
        let reader = memory.reader().with_options(ReaderOptions {
            maximum_attempts: attempts,
        });
        let result = reader.capture();
        if attempts == 1 {
            let error = result.unwrap_err();
            assert!(matches!(error, Error::UnstableSnapshot));
            assert_error_redacted(&error);
        } else {
            let capture = result.unwrap();
            assert_eq!(capture.snapshot.read_attempts, 2);
            assert_eq!(capture.snapshot.turn_number, 7);
            assert_eq!(capture.snapshot.myself.remaining.main, 27);
            assert_eq!(
                capture.initial_deck.main,
                vec![
                    DeckEntry {
                        cid: 4007,
                        count: 39
                    },
                    DeckEntry {
                        cid: 9279,
                        count: 1
                    },
                ]
            );
        }
    }
}

#[test]
fn current_own_extra_preserves_instances_and_variants_without_opponent_identity_reads() {
    for local in 0..2u8 {
        let memory = fixture(local);
        let own = player_base(local);
        let opponent = local ^ 1;
        memory.i32(own + 0x18, 3);
        let first_uid = 300 + u16::from(local);
        memory.extra_card(local, 0, first_uid, 17066);
        memory.extra_card(local, 1, first_uid + 2, 17767);
        memory.extra_card(local, 2, first_uid + 4, 17066);
        memory.u16(STATE + u64::from(first_uid + 2) * 8 + 0x1BF0, 1);
        let table = 0x6000_0000;
        memory.u32(DUEL + crate::profile::DUEL_CARD_COUNT, 1);
        memory.pointer(DUEL + crate::profile::DUEL_CARD_TABLE, table);
        memory.put(
            table,
            &[20570i16, 17767, 1]
                .into_iter()
                .flat_map(i16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        memory.extra_card(opponent, 0, 400, HIDDEN_CIDS[0]);
        memory.forbid(STATE + 400 * 8 + 0x1BEC, 8);
        let reader = memory.reader();
        let snapshot = reader.snapshot().unwrap();

        assert_eq!(
            snapshot.my_extra_deck.len() as u32,
            snapshot.myself.remaining.extra
        );
        assert_eq!(
            snapshot
                .my_extra_deck
                .iter()
                .map(|card| card.identity.cid)
                .collect::<Vec<_>>(),
            vec![17066, 20570, 17066]
        );
        assert_eq!(
            snapshot
                .my_extra_deck
                .iter()
                .map(|card| card.instance_id)
                .collect::<Vec<_>>(),
            vec![first_uid, first_uid + 2, first_uid + 4]
        );
        assert!(snapshot
            .my_extra_deck
            .iter()
            .all(|card| card.visibility == Visibility::PrivateToSelf));
        assert_eq!(snapshot.opponent.remaining.extra, 15);
        assert!(!reader.memory.accessed(player_base(opponent) + 0x5A4, 0x258));
        assert!(!reader.memory.accessed(STATE + 400 * 8 + 0x1BEC, 8));
        assert_no_hidden_values(&snapshot);
    }
}

#[test]
fn own_extra_zero_and_full_storage_bound_match_counts_and_do_not_overread() {
    for local in 0..2u8 {
        for count in [0, 150] {
            let memory = fixture(local);
            let own = player_base(local);
            memory.i32(own + 0x18, count);
            if count == 0 {
                memory.forbid(own + 0x5A4, 0x258);
            } else {
                for index in 0..150u16 {
                    memory.extra_card(
                        local,
                        u32::from(index),
                        200 + u16::from(local) + index * 2,
                        5000 + index,
                    );
                }
                // The next packed slot would overlap the graveyard. Its count
                // is zero in this fixture, so no legitimate reader needs it.
                memory.forbid(own + 0x7FE, 2);
            }
            let reader = memory.reader();
            let snapshot = reader.snapshot().unwrap();
            assert_eq!(snapshot.my_extra_deck.len(), count as usize);
            assert_eq!(snapshot.myself.remaining.extra, count as u32);
            assert!(!reader
                .memory
                .accessed(player_base(local ^ 1) + 0x5A4, 0x258));
            if count == 0 {
                assert!(!reader.memory.accessed(own + 0x5A4, 0x258));
            }
        }
    }
}

#[test]
fn changing_extra_count_discards_the_old_list_and_retry_returns_matching_new_count() {
    for attempts in [1, 2] {
        let memory = fixture(0);
        memory.i32(STATE + 0x18, 3);
        // Change the guarded count only after the first old slot was read.
        *memory.change_other_once.borrow_mut() =
            Some((STATE + 0x5A6, STATE + 0x18, 2i32.to_le_bytes().to_vec()));
        let reader = memory.reader().with_options(ReaderOptions {
            maximum_attempts: attempts,
        });
        let result = reader.snapshot();
        if attempts == 1 {
            assert!(matches!(result, Err(Error::UnstableSnapshot)));
        } else {
            let snapshot = result.unwrap();
            assert_eq!(snapshot.read_attempts, 2);
            assert_eq!(snapshot.myself.remaining.extra, 2);
            assert_eq!(snapshot.my_extra_deck.len(), 2);
        }
    }
}

#[test]
fn legacy_snapshot_json_without_current_extra_still_deserializes() {
    let snapshot = fixture(0).reader().snapshot().unwrap();
    let mut value = serde_json::to_value(&snapshot).unwrap();
    value.as_object_mut().unwrap().remove("my_extra_deck");
    let legacy: DuelSnapshot = serde_json::from_value(value).unwrap();
    assert!(legacy.my_extra_deck.is_empty());
    assert_eq!(legacy.myself.remaining.extra, 15);
}

/// Attach to the running game (`MD_COACH_TEST_PID`), verify the pinned build
/// and read a few values. Use after adapting the profile to a new game build.
#[cfg(windows)]
#[test]
#[ignore = "reads a running Master Duel process given by MD_COACH_TEST_PID"]
fn live_attach_verifies_the_running_build() {
    let pid: u32 = std::env::var("MD_COACH_TEST_PID")
        .expect("MD_COACH_TEST_PID")
        .parse()
        .expect("numeric pid");
    let reader = crate::DuelReader::attach(pid).expect("attach and verify the pinned build");
    let aliases = reader.card_aliases().expect("card alias table");
    println!("card aliases: {}", aliases.len());
    assert!(
        !aliases.is_empty(),
        "the alias table at DUEL_CARD_COUNT is empty"
    );
    match reader.presence() {
        Ok(presence) => println!("presence: {presence:?}"),
        Err(error) => println!("presence: {error}"),
    }
    if let Ok(snapshot) = reader.snapshot() {
        println!(
            "snapshot: turn {} phase {:?} my LP {} rival LP {} hand {}",
            snapshot.turn_number,
            snapshot.phase,
            snapshot.myself.life_points,
            snapshot.opponent.life_points,
            snapshot.my_hand.len()
        );
    }
    if let Ok(deck) = reader.initial_deck() {
        for (zone, entries) in [("main", &deck.main), ("extra", &deck.extra)] {
            let listed: Vec<String> = entries
                .iter()
                .map(|entry| match aliases.get(&entry.cid) {
                    Some(base) => format!("{}->{}x{}", entry.cid, base, entry.count),
                    None => format!("{}x{}", entry.cid, entry.count),
                })
                .collect();
            println!("initial {zone}: {}", listed.join(" "));
        }
    }
}
