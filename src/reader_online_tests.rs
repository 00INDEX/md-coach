use super::*;
const PARAM: u64 = 0x7100_0000;
const WORK: u64 = 0x7100_1000;
const DATA: u64 = 0x7100_2000;
const INFO: u64 = 0x7100_3000;
const POS: u64 = 0x7100_4000;
const BOUNDS: u64 = 0x7100_5000;
const POS_ROWS: u64 = 0x7100_6000;
const LP: u64 = 0x7100_8000;
const POS_DICT: u64 = 0x7100_9000;
const UID_DICT: u64 = 0x7100_A000;
const POS_ENTRIES: u64 = 0x7100_B000;
const UID_ENTRIES: u64 = 0x7100_C000;
const UID_ARRAY: u64 = 0x7100_D000;
const RECORDS: u64 = 0x7101_0000;

fn online_fixture(local: u8) -> MockMemory {
    let m = fixture(local);
    m.u8(ENGINE + 0xC9, 1);
    m.pointer(ENGINE + 0x10, PARAM);
    m.u32(PARAM + 0x10, u32::from(local));
    m.pointer(ENGINE + 0x118, WORK);
    m.u8(ENGINE + 0x120, 0);
    m.pointer(WORK + 0x18, DATA);
    m.pointer(DATA + 0x10, INFO);
    m.u32(INFO + 0x14, 2);
    m.u32(INFO + 0x18, 2);
    m.u32(INFO + 0x1C, 0);
    m.u32(INFO + 0x20, 0);
    m.u8(INFO + 0x24, local ^ 1);
    m.pointer(INFO + crate::profile::PVP_INFO_POS, POS);
    m.pointer(POS + 0x18, 38);
    m.pointer(POS + 0x10, BOUNDS);
    for (off, value) in [(0, 2), (8, 0), (16, 19), (24, 0)] {
        m.pointer(BOUNDS + off, value);
    }
    for i in 0..38 {
        m.pointer(POS + 0x20 + i * 8, POS_ROWS + i * 0x40);
        m.u16(POS_ROWS + i * 0x40 + 0x28, 0);
        m.u16(POS_ROWS + i * 0x40 + 0x26, 0);
        m.u8(POS_ROWS + i * 0x40 + 0x18, 0);
    }
    m.pointer(INFO + 0x30, LP);
    m.pointer(LP + 0x18, 2);
    m.u32(LP + 0x20, 8000);
    m.u32(LP + 0x24, 7500);
    m.pointer(DATA + 0x18, POS_DICT);
    m.pointer(DATA + 0x20, UID_DICT);
    m.pointer(DATA + 0x28, UID_ARRAY);
    let entries = [
        (local, 0, 0, 1, 4007),
        (local, 13, 0, 0, 4008),
        (local, 14, 0, 0, 4009),
        (local, 16, 0, 1, 4010),
        (local ^ 1, 1, 0, 1, 4011),
        (local ^ 1, 8, 0, 0, 60001),
        (local ^ 1, 17, 0, 0, 60002),
        (local ^ 1, 13, 0, 0, 60003),
        (local ^ 1, 14, 0, 0, 60004),
        (local, 15, 0, 0, 60005),
        (local ^ 1, 15, 0, 0, 60006),
    ];
    m.pointer(UID_ARRAY + 0x18, entries.len() as u64);
    for (dict, array, stride) in [(POS_DICT, POS_ENTRIES, 16), (UID_DICT, UID_ENTRIES, 12)] {
        m.pointer(dict + 0x18, array);
        m.u32(dict + 0x20, entries.len() as u32);
        m.u32(dict + 0x2C, 4);
        m.pointer(array + 0x18, entries.len() as u64);
        m.put(array + 0x20, &vec![0; entries.len() * stride]);
    }
    for (i, (player, pos, index, face, cid)) in entries.into_iter().enumerate() {
        let i = i as u64;
        let uid = 100 + i as u16;
        let key = u32::from(player) | (pos << 8) | (index << 16);
        let slot = POS_ROWS + (u64::from(player) * 19 + u64::from(pos)) * 0x40;
        m.u16(slot + 0x28, 1);
        m.u32(POS_ENTRIES + 0x20 + i * 16 + 8, key);
        m.u16(POS_ENTRIES + 0x20 + i * 16 + 12, uid);
        m.u16(UID_ENTRIES + 0x20 + i * 12 + 8, uid);
        m.u16(UID_ENTRIES + 0x20 + i * 12 + 10, i as u16);
        let record = RECORDS + i * 0x80;
        m.pointer(UID_ARRAY + 0x20 + i * 8, record);
        m.u32(record + 0x14, key);
        m.u16(record + 0x18, uid);
        m.u8(record + 0x20, face);
        m.u16(record + 0x1A, cid);
        if cid >= 60000 {
            m.forbid(record + 0x1A, 2);
        }
    }
    m.initial_configuration(local, &[4007, 4008, 4010], &[4009]);
    // Online reads must never fall back to stale native current-zone buffers.
    m.forbid(STATE, 0x10000);
    m
}

#[test]
fn online_snapshot_uses_visible_cache_and_never_reads_hidden_identities_or_deck_order() {
    for local in [0, 1] {
        let reader = online_fixture(local).reader();
        let capture = reader.capture().unwrap();
        let s = capture.snapshot;
        assert_eq!(s.turn_number, 2);
        assert_eq!(s.phase, Phase::Main1);
        assert_eq!(s.turn_player, Side::Opponent);
        assert_eq!(s.myself.life_points, if local == 0 { 8000 } else { 7500 });
        assert_eq!(s.my_hand[0].identity.cid, 4008);
        assert_eq!(s.my_extra_deck[0].identity.cid, 4009);
        assert_eq!(s.opponent.field.cards[0].card.identity.cid, 4011);
        assert_eq!(s.opponent.field.hidden_counts.back, 1);
        assert_eq!(s.opponent.banished.hidden_or_withheld_count, 1);
        assert!(s.opponent.banished.cards.is_empty());
        assert_eq!(
            capture
                .initial_deck
                .main
                .iter()
                .map(|c| c.count)
                .sum::<u32>(),
            3
        );
        for cid in 60001..=60006 {
            assert!(!serde_json::to_string(&s)
                .unwrap()
                .contains(&cid.to_string()));
        }
        assert!(!reader.memory.accessed(STATE, 0x10000));
    }
}

#[test]
fn online_cache_refresh_keeps_session_identity_and_new_work_changes_it() {
    let reader = online_fixture(1).reader();
    let first = reader.presence().unwrap();
    let data = 0x7200_0000;
    let info = 0x7200_1000;
    reader.memory.pointer(WORK + 0x18, data);
    reader.memory.pointer(data + 0x10, info);
    reader.memory.u32(info + 0x14, 3);
    let next = reader.presence().unwrap();
    assert_eq!(next.session_marker, first.session_marker);
    assert_eq!(next.turn_number, 3);
    let work = 0x7200_2000;
    reader.memory.pointer(ENGINE + 0x118, work);
    reader.memory.pointer(work + 0x18, data);
    assert_ne!(
        reader.presence().unwrap().session_marker,
        first.session_marker
    );
}

#[test]
fn online_inconsistent_or_spectator_data_is_rejected() {
    for invalid_player in [2, u32::MAX] {
        let reader = online_fixture(0).reader();
        reader.memory.u32(PARAM + 0x10, invalid_player);
        assert!(reader.capture().is_err());
        assert!(!reader.memory.accessed(RECORDS, 0x1000));
    }
    let reader = online_fixture(0).reader();
    reader.memory.u32(RECORDS + 0x14, 0x100);
    assert!(matches!(reader.snapshot(), Err(Error::UnstableSnapshot)));
    let reader = online_fixture(0).reader();
    reader.memory.volatile_address.set(Some(POS_DICT + 0x2C));
    assert!(matches!(reader.snapshot(), Err(Error::UnstableSnapshot)));
}

#[test]
fn online_player_is_independent_of_native_player_for_presence_snapshot_and_deck() {
    for local in [0, 1] {
        let reader = online_fixture(local).reader();
        reader.memory.u32(Q + 4, u32::from(local ^ 1));
        reader.memory.forbid(Q + 4, 4);
        // The other configuration is deliberately distinct and inaccessible.
        reader
            .memory
            .initial_configuration(local ^ 1, &[60001; 40], &[60002; 15]);
        reader
            .memory
            .forbid(Q + u64::from(local ^ 1) * 0xC0 + 0x2C, 0xA8);
        let presence = reader.presence().unwrap();
        assert_eq!(presence.status, DuelStatus::Playing);
        assert_eq!(reader.snapshot().unwrap().my_hand[0].identity.cid, 4008);
        let deck = reader.initial_deck().unwrap();
        assert_eq!(deck.main.iter().map(|card| card.count).sum::<u32>(), 3);
        assert_eq!(deck.extra[0].cid, 4009);
        let capture = reader.capture().unwrap();
        assert_eq!(capture.initial_deck.fingerprint, deck.fingerprint);
        assert_eq!(capture.snapshot.session_marker, presence.session_marker);
    }
}

#[test]
fn online_response_window_is_matched_against_the_same_visible_snapshot() {
    let m = online_fixture(1);
    response_window(&m, 1, 13, false, 4008);
    let snapshot = m.reader().snapshot().unwrap();
    let choice = snapshot.pending_chain_selection.unwrap();
    assert_eq!(choice.candidates.len(), 1);
    assert_eq!(choice.candidates[0].controller, Side::Myself);
    assert_eq!(choice.candidates[0].card.identity.base_cid, 4008);
}

#[test]
fn xyz_materials_are_not_extra_field_cards_and_only_the_top_identity_is_read() {
    for local in [0, 1] {
        for top in [0, 2] {
            let reader = online_fixture(local).reader();
            let rival = local ^ 1;
            let slot = POS_ROWS + (u64::from(rival) * 19 + 1) * 0x40;
            reader.memory.u16(slot + 0x28, 3);
            reader.memory.u16(slot + 0x26, 2);
            reader.memory.u8(slot + 0x18, top);
            let key = u32::from(rival) | (1 << 8) | (u32::from(top) << 16);
            // Fixture record 4 is the visible rival monster. The materials
            // have no readable identity entries; only the top may be resolved.
            reader.memory.u32(POS_ENTRIES + 0x20 + 4 * 16 + 8, key);
            reader.memory.u32(RECORDS + 4 * 0x80 + 0x14, key);
            let first = reader.snapshot().unwrap();
            assert_eq!(first.opponent.field.cards.len(), 1);
            assert_eq!(first.opponent.field.cards[0].card.identity.cid, 4011);
            reader.memory.u8(RECORDS + 4 * 0x80 + 0x20, 0);
            reader.memory.forbid(RECORDS + 4 * 0x80 + 0x1A, 2);
            let hidden = reader.snapshot().unwrap();
            assert!(hidden.opponent.field.cards.is_empty());
            assert_eq!(hidden.opponent.field.hidden_counts.front, 1);
            assert_eq!(hidden.session_marker, first.session_marker);
        }
    }
}

#[test]
fn inconsistent_xyz_stack_is_rejected_until_material_updates_settle() {
    let slot = POS_ROWS;
    for (count, materials, top) in [(3, 0, 0), (1, 0, 1), (3, 2, 3)] {
        let reader = online_fixture(0).reader();
        reader.memory.u16(slot + 0x28, count);
        reader.memory.u16(slot + 0x26, materials);
        reader.memory.u8(slot + 0x18, top);
        assert!(matches!(reader.snapshot(), Err(Error::UnstableSnapshot)));
    }
    let reader = online_fixture(0).reader();
    let before = reader.snapshot().unwrap();
    reader.memory.u16(slot + 0x28, 3);
    reader.memory.u16(slot + 0x26, 2);
    let attached = reader.snapshot().unwrap();
    reader.memory.u16(slot + 0x28, 1);
    reader.memory.u16(slot + 0x26, 0);
    let detached = reader.snapshot().unwrap();
    assert_eq!(before.session_marker, attached.session_marker);
    assert_eq!(before.session_marker, detached.session_marker);
    assert_eq!(detached.myself.field.cards, before.myself.field.cards);
}
