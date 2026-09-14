//! Histograms of the configured local-player deck, independent of current zones.
//!
//! Offsets are accepted only for the binary fingerprints in `profile.rs`.
//! The caller must verify the build, roots, active duel and supported ordinary
//! two-player mode before calling, then validate the complete `ReadSet` before
//! publishing. A raw player value of zero or one alone does not establish mode.
//! Input CIDs are retained as configured; alternate CID normalization is not
//! performed here. No current deck slots, UID records, side deck or RNG are read.

use crate::memory::{ReadMemory, ReadSet};
use crate::{DeckEntry, Error, InitialDeck, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const PLAYER_STRIDE: u64 = 0xC0;
const SOURCE: &str = "duel.dll Q configured local deck; counts by input CID";

pub(crate) fn read_initial<M: ReadMemory>(
    reads: &mut ReadSet<M>,
    q: u64,
    local_player: u8,
) -> Result<InitialDeck> {
    if local_player > 1 {
        return Err(Error::UnsupportedMode);
    }
    if !(0x10000..0x0000_8000_0000_0000).contains(&q) {
        return Err(Error::InvalidData("initial deck configuration pointer"));
    }
    let player_raw = reads.u32(offset(q, 4)?)?;
    if player_raw > 1 {
        return Err(Error::UnsupportedMode);
    }
    if player_raw != u32::from(local_player) {
        return Err(Error::UnstableSnapshot);
    }

    read_configured_player(reads, q, local_player)
}

/// The caller supplies the verified participant from the active backend.
/// SysSetDeck indexes these retained lists by that participant. In online
/// matches Q.myself is an offline-engine value and need not match CachedParam.
/// Never derive the online player from Q or enumerate the rival's configuration.
pub(crate) fn read_configured_player<M: ReadMemory>(
    reads: &mut ReadSet<M>,
    q: u64,
    local_player: u8,
) -> Result<InitialDeck> {
    if local_player > 1 {
        return Err(Error::UnsupportedMode);
    }
    if !(0x10000..0x0000_8000_0000_0000).contains(&q) {
        return Err(Error::InvalidData("initial deck configuration pointer"));
    }
    let deck = offset(q, u64::from(local_player) * PLAYER_STRIDE)?;
    // Read these separately: the intervening +0x30 word is the side count.
    let main_count = reads.i32(offset(deck, 0x2C)?)?;
    let extra_count = reads.i32(offset(deck, 0x34)?)?;
    if main_count == 0 {
        return Err(Error::InvalidData("initial deck configuration unavailable"));
    }
    if !(1..=60).contains(&main_count) || !(0..=15).contains(&extra_count) {
        return Err(Error::InvalidData(
            "initial deck count outside storage bounds",
        ));
    }

    let main = histogram(reads, offset(deck, 0x38)?, main_count as usize)?;
    let extra = histogram(reads, offset(deck, 0xCE)?, extra_count as usize)?;
    let fingerprint = fingerprint(&main, &extra);
    Ok(InitialDeck {
        captured_at_unix_ms: crate::timestamp_ms(),
        main,
        extra,
        fingerprint,
        source: SOURCE.into(),
    })
}

fn offset(base: u64, displacement: u64) -> Result<u64> {
    base.checked_add(displacement)
        .ok_or(Error::InvalidData("initial deck address overflow"))
}

fn histogram<M: ReadMemory>(
    reads: &mut ReadSet<M>,
    address: u64,
    count: usize,
) -> Result<Vec<DeckEntry>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut bytes = reads.bytes(address, count * 2)?;
    let mut counts = BTreeMap::<u16, u32>::new();
    let mut contains_uninitialized_cid = false;
    for word in bytes.chunks_exact(2) {
        let cid = u16::from_le_bytes([word[0], word[1]]);
        contains_uninitialized_cid |= cid == 0;
        *counts.entry(cid).or_default() += 1;
    }
    // Only unordered counts escape this helper. ReadSet retains private guards
    // for the outer consistency check and clears those buffers when dropped.
    bytes.fill(0);
    if contains_uninitialized_cid {
        return Err(Error::InvalidData(
            "initial deck contains an uninitialized card",
        ));
    }
    Ok(counts
        .into_iter()
        .map(|(cid, count)| DeckEntry { cid, count })
        .collect())
}

fn fingerprint(main: &[DeckEntry], extra: &[DeckEntry]) -> String {
    let mut hash = Sha256::new();
    // Canonical format v1: domain, zone marker, distinct-entry count (u32 LE),
    // then sorted (input CID u16 LE, multiplicity u32 LE) entries for each zone.
    // Neither capture time, source order, player number nor address is included.
    hash.update(b"md-state:initial-deck:input-cid-counts:v1\0");
    for (zone, entries) in [(b'M', main), (b'E', extra)] {
        hash.update([zone]);
        hash.update((entries.len() as u32).to_le_bytes());
        for entry in entries {
            hash.update(entry.cid.to_le_bytes());
            hash.update(entry.count.to_le_bytes());
        }
    }
    format!("{:x}", hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Memory {
        bytes: RefCell<BTreeMap<u64, u8>>,
        requests: RefCell<Vec<(u64, usize)>>,
    }

    impl Memory {
        fn put(&self, address: u64, bytes: &[u8]) {
            for (i, value) in bytes.iter().enumerate() {
                self.bytes.borrow_mut().insert(address + i as u64, *value);
            }
        }

        fn deck(q: u64, player: u8, main: &[u16], extra: &[u16]) -> Self {
            let memory = Self::default();
            let base = q + u64::from(player) * PLAYER_STRIDE;
            memory.put(q + 4, &u32::from(player).to_le_bytes());
            memory.put(base + 0x2C, &(main.len() as i32).to_le_bytes());
            memory.put(base + 0x34, &(extra.len() as i32).to_le_bytes());
            for (start, cards) in [(base + 0x38, main), (base + 0xCE, extra)] {
                for (i, card) in cards.iter().enumerate() {
                    memory.put(start + i as u64 * 2, &card.to_le_bytes());
                }
            }
            // Side data, the other player's deck and runtime zones are absent:
            // any attempt to read them makes the fixture fail closed.
            memory
        }

        fn sample(&self, q: u64, player: u8) -> Result<InitialDeck> {
            let mut reads = ReadSet::new(self);
            let deck = read_initial(&mut reads, q, player)?;
            reads.validate()?;
            Ok(deck)
        }
    }

    impl ReadMemory for Memory {
        fn read_exact(&self, address: u64, output: &mut [u8]) -> Result<()> {
            self.requests.borrow_mut().push((address, output.len()));
            let bytes = self.bytes.borrow();
            for (i, value) in output.iter_mut().enumerate() {
                *value = *bytes
                    .get(&(address + i as u64))
                    .ok_or(Error::MemoryRead { os_code: 299 })?;
            }
            Ok(())
        }
    }

    #[test]
    fn aggregates_repeated_input_cids_and_exposes_no_order_or_uid_fields() {
        let q = 0x10_0000;
        let deck = Memory::deck(q, 0, &[4007, 9279, 4007], &[15286, 15286])
            .sample(q, 0)
            .unwrap();
        assert_eq!(
            deck.main,
            vec![
                DeckEntry {
                    cid: 4007,
                    count: 2
                },
                DeckEntry {
                    cid: 9279,
                    count: 1
                },
            ]
        );
        assert_eq!(
            deck.extra,
            vec![DeckEntry {
                cid: 15286,
                count: 2
            }]
        );
        let serialized = serde_json::to_value(&deck).unwrap();
        for entry in serialized["main"]
            .as_array()
            .unwrap()
            .iter()
            .chain(serialized["extra"].as_array().unwrap())
        {
            let object = entry.as_object().unwrap();
            assert_eq!(object.len(), 2);
            assert!(object.contains_key("cid") && object.contains_key("count"));
        }
        assert!(serialized.get("side").is_none());
        assert_eq!(deck.fingerprint.len(), 64);
    }

    #[test]
    fn fingerprint_is_independent_of_order_player_and_memory_address() {
        let a = Memory::deck(0x10_0000, 0, &[4007, 9279, 4007], &[15286, 17767])
            .sample(0x10_0000, 0)
            .unwrap();
        let b = Memory::deck(0x30_0000, 1, &[9279, 4007, 4007], &[17767, 15286])
            .sample(0x30_0000, 1)
            .unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.main, b.main);
        assert_eq!(a.extra, b.extra);
    }

    #[test]
    fn fingerprint_distinguishes_card_counts_and_zone_membership() {
        let q = 0x10_0000;
        let a = Memory::deck(q, 0, &[4007, 4007], &[9279])
            .sample(q, 0)
            .unwrap();
        let b = Memory::deck(q, 0, &[4007], &[9279]).sample(q, 0).unwrap();
        let c = Memory::deck(q, 0, &[9279], &[4007, 4007])
            .sample(q, 0)
            .unwrap();
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_ne!(a.fingerprint, c.fingerprint);
    }

    #[test]
    fn reads_only_requested_player_main_and_extra_ranges() {
        let q = 0x10_0000;
        let base = q + PLAYER_STRIDE;
        let memory = Memory::deck(q, 1, &[4007], &[9279]);
        let mut reads = ReadSet::new(&memory);
        read_initial(&mut reads, q, 1).unwrap();
        assert_eq!(
            *memory.requests.borrow(),
            vec![
                (q + 4, 4),
                (base + 0x2C, 4),
                (base + 0x34, 4),
                (base + 0x38, 2),
                (base + 0xCE, 2),
            ]
        );
        reads.validate().unwrap();
    }

    #[test]
    fn accepts_empty_extra_but_rejects_cleared_or_out_of_bounds_counts() {
        let q = 0x10_0000;
        let valid = Memory::deck(q, 0, &[4007; 60], &[]).sample(q, 0).unwrap();
        assert!(valid.extra.is_empty());
        assert_eq!(
            valid.main,
            vec![DeckEntry {
                cid: 4007,
                count: 60
            }]
        );
        for (main, extra) in [(0, 0), (-1, 0), (61, 0), (1, -1), (1, 16)] {
            let memory = Memory::deck(q, 0, &[4007], &[]);
            memory.put(q + 0x2C, &i32::to_le_bytes(main));
            memory.put(q + 0x34, &i32::to_le_bytes(extra));
            assert!(matches!(memory.sample(q, 0), Err(Error::InvalidData(_))));
        }
    }

    #[test]
    fn rejects_partial_configuration_and_zero_cid_without_partial_result() {
        let q = 0x10_0000;
        let memory = Memory::deck(q, 0, &[4007, 9279], &[]);
        memory.bytes.borrow_mut().remove(&(q + 0x3B));
        assert!(matches!(memory.sample(q, 0), Err(Error::MemoryRead { .. })));
        let zero = Memory::deck(q, 0, &[4007, 0], &[]);
        assert!(matches!(zero.sample(q, 0), Err(Error::InvalidData(_))));
    }

    #[test]
    fn rejects_uncovered_raw_player_values_and_detects_player_change() {
        let q = 0x10_0000;
        let memory = Memory::deck(q, 0, &[4007], &[]);
        memory.put(q + 4, &2u32.to_le_bytes());
        assert!(matches!(memory.sample(q, 0), Err(Error::UnsupportedMode)));
        memory.put(q + 4, &1u32.to_le_bytes());
        assert!(matches!(memory.sample(q, 0), Err(Error::UnstableSnapshot)));
        assert!(matches!(memory.sample(q, 2), Err(Error::UnsupportedMode)));
    }

    #[test]
    fn readset_detects_configuration_replacement_after_capture() {
        let q = 0x10_0000;
        let memory = Memory::deck(q, 0, &[4007], &[]);
        let mut reads = ReadSet::new(&memory);
        read_initial(&mut reads, q, 0).unwrap();
        memory.put(q + 0x38, &9279u16.to_le_bytes());
        assert!(matches!(reads.validate(), Err(Error::UnstableSnapshot)));
    }

    #[test]
    fn rejects_invalid_configuration_pointer_without_memory_access() {
        let memory = Memory::default();
        for q in [0, 0xFFFF, u64::MAX, 0x0000_8000_0000_0000] {
            assert!(matches!(memory.sample(q, 0), Err(Error::InvalidData(_))));
        }
        assert!(memory.requests.borrow().is_empty());
    }
}
