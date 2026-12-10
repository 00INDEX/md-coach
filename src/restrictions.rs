//! Reads already-generated display hints without claiming a complete restriction model.
//!
//! Layout is checked against the binary fingerprints in `profile.rs`. All cache pointers and
//! successful reads join the caller's ReadSet for its final consistency check.

use crate::memory::{ReadMemory, ReadSet};
use crate::{AppliedEffectHint, Error, RestrictionState, Result};
use std::collections::BTreeSet;

const ENGINE_CLASS_RVA: u64 = crate::profile::ENGINE_CLASS;
const MAX_EFFECT_HINTS: u32 = 512;
const KNOWN_DISPLAY_BITS: u32 = 0x7F7F;

fn at(base: u64, offset: u64) -> Result<u64> {
    base.checked_add(offset)
        .ok_or(Error::InvalidData("cache address overflow"))
}

/// This function never establishes cache freshness or complete semantic coverage.
/// Its hints are attributed to the local player, not necessarily applied to them:
/// ShowRival/ShowBoth can change the displayed target. It deliberately leaves both
/// `*_now` capability fields unset, even when the cached hint list is readable.
pub(crate) fn read_restrictions<M: ReadMemory>(
    reads: &mut ReadSet<M>,
    assembly_base: u64,
    local_player: u8,
    known_cids: &BTreeSet<u16>,
) -> RestrictionState {
    let mut state = RestrictionState::default();
    match read_own_cache_hints(reads, assembly_base, local_player, known_cids) {
        Ok(hints) => {
            state.attached_effect_hints = hints;
            state.note = "Own-attributed thread-cache display hints only; they may target the rival or both players and may include ended effects. Cache freshness and complete active self-restrictions are unknown; an empty list does not mean unrestricted. Current summoning capabilities are unavailable.".into();
        }
        Err(_) => {
            // Do not include error payloads, buffers, source IDs, or parameters in logs.
            // In particular, discard any hints accumulated before a failed read.
            state.note = "Attached-effect thread cache is unavailable, uninitialized, online, or invalid. Current summoning capabilities and complete active self-restrictions are unknown; an empty hint list does not mean unrestricted.".into();
        }
    }
    state
}

fn read_own_cache_hints<M: ReadMemory>(
    reads: &mut ReadSet<M>,
    assembly_base: u64,
    local_player: u8,
    known_cids: &BTreeSet<u16>,
) -> Result<Vec<AppliedEffectHint>> {
    if local_player > 1 {
        return Err(Error::InvalidData("unsupported cache player"));
    }

    let class = reads.pointer(at(assembly_base, ENGINE_CLASS_RVA)?)?;
    if reads.u32(at(class, 0xE4)?)? == 0 {
        return Err(Error::InvalidData("engine class is not initialized"));
    }
    let statics = reads.pointer(at(class, 0xB8)?)?;
    let engine = reads.pointer(at(statics, 0x08)?)?;

    // Engine.get_IsOnline, token 0x0600AC62, GameAssembly RVA 0x111C1B0,
    // returns byte [engine + 0xC9]. Do not fall back to a remote/PVP cache.
    // Requiring zero is conservative; it still does not prove freshness.
    if reads.u8(at(engine, 0xC9)?)? != 0 {
        return Err(Error::InvalidData("thread cache is not verified offline"));
    }
    let work = reads.pointer(at(engine, 0x128)?)?;
    let data = reads.pointer(at(work, 0x10)?)?;
    let effects = reads.pointer(at(data, 0x68)?)?;
    let count = reads.u32(at(effects, 0x18)?)?;
    if count > MAX_EFFECT_HINTS {
        return Err(Error::InvalidData(
            "attached-effect cache count exceeds bound",
        ));
    }

    let mut hints = Vec::new();
    for index in 0..count {
        let item = reads.pointer(at(effects, 0x20 + u64::from(index) * 8)?)?;
        let player = reads.i32(at(item, 0x10)?)?;
        if player != i32::from(local_player) {
            // Do not read another player's source or parameter fields at all.
            continue;
        }

        // The native u16 AffectProp.Type is widened into this serial i32 field.
        // Preserve unrecognized bits within that width, without decoding them.
        let display_flags = reads.u32(at(item, 0x18)?)?;
        if display_flags > u32::from(u16::MAX) {
            return Err(Error::InvalidData("invalid attached-effect flag width"));
        }
        let parameter_format = (display_flags & 0xF) as u8;
        let source_raw = reads.i32(at(item, 0x14)?)?;
        let source_cid = u16::try_from(source_raw)
            .ok()
            .filter(|cid| *cid != 0 && known_cids.contains(cid));

        // ShowParam: 1=Type, 2=Attr, 4=Num, 5=AttrMask. These formats do
        // not identify a card. Card (3), Dlg (6), Null (0), unknown formats,
        // and unknown display bits stay redacted; do not even read their payload.
        let parameter = if display_flags & !KNOWN_DISPLAY_BITS == 0
            && matches!(parameter_format, 1 | 2 | 4 | 5)
        {
            let value = reads.i32(at(item, 0x1C)?)?;
            // The serial representation widens an unsigned 16-bit native field.
            u16::try_from(value).ok().map(i32::from)
        } else {
            None
        };

        hints.push(AppliedEffectHint {
            display_flags,
            parameter_format,
            parameter,
            source_cid,
        });
    }
    Ok(hints)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RestrictionCoverage;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    const ASSEMBLY: u64 = 0x1800_0000;
    const CLASS: u64 = 0x4000_0000;
    const STATICS: u64 = CLASS + 0x1000;
    const ENGINE: u64 = CLASS + 0x2000;
    const WORK: u64 = CLASS + 0x3000;
    const DATA: u64 = CLASS + 0x4000;
    const EFFECTS: u64 = CLASS + 0x5000;
    const FIRST_ITEM: u64 = CLASS + 0x6000;

    #[derive(Default)]
    struct Memory {
        bytes: RefCell<BTreeMap<u64, u8>>,
        accesses: RefCell<Vec<(u64, usize)>>,
    }

    impl Memory {
        fn put(&self, address: u64, value: &[u8]) {
            self.bytes.borrow_mut().extend(
                value
                    .iter()
                    .enumerate()
                    .map(|(offset, byte)| (address + offset as u64, *byte)),
            );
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
        fn accessed(&self, address: u64) -> bool {
            self.accesses
                .borrow()
                .iter()
                .any(|(start, len)| address >= *start && address < *start + *len as u64)
        }
    }

    impl ReadMemory for Memory {
        fn read_exact(&self, address: u64, output: &mut [u8]) -> Result<()> {
            self.accesses.borrow_mut().push((address, output.len()));
            let bytes = self.bytes.borrow();
            for (offset, byte) in output.iter_mut().enumerate() {
                *byte = *bytes
                    .get(&(address + offset as u64))
                    .ok_or(Error::InvalidData("missing fixture bytes"))?;
            }
            Ok(())
        }
    }

    fn fixture(count: u32) -> Memory {
        let memory = Memory::default();
        memory.pointer(ASSEMBLY + ENGINE_CLASS_RVA, CLASS);
        memory.u32(CLASS + 0xE4, 1);
        memory.pointer(CLASS + 0xB8, STATICS);
        memory.pointer(STATICS + 8, ENGINE);
        memory.put(ENGINE + 0xC9, &[0]);
        memory.pointer(ENGINE + 0x128, WORK);
        memory.pointer(WORK + 0x10, DATA);
        memory.pointer(DATA + 0x68, EFFECTS);
        memory.u32(EFFECTS + 0x18, count);
        memory
    }

    fn item(memory: &Memory, index: u32, player: i32, source: i32, flags: u32, param: i32) -> u64 {
        let address = FIRST_ITEM + u64::from(index) * 0x100;
        memory.pointer(EFFECTS + 0x20 + u64::from(index) * 8, address);
        memory.i32(address + 0x10, player);
        memory.i32(address + 0x14, source);
        memory.u32(address + 0x18, flags);
        memory.i32(address + 0x1C, param);
        address
    }

    fn assert_unknown(state: &RestrictionState) {
        assert_eq!(state.coverage, RestrictionCoverage::Unknown);
        assert!(!state.complete_rule_explanations_available);
        assert_eq!(state.can_normal_summon_now, None);
        assert_eq!(state.can_special_summon_now, None);
    }

    #[test]
    fn readable_hints_still_do_not_establish_current_or_complete_restrictions() {
        let memory = fixture(2);
        item(&memory, 0, 0, 17066, 0x114, 2); // Own, ended, numeric display.
        let other = item(&memory, 1, 1, 65500, 0x103, 65499);
        let mut reads = ReadSet::new(&memory);
        let state = read_restrictions(&mut reads, ASSEMBLY, 0, &BTreeSet::from([17066]));
        assert_unknown(&state);
        assert_eq!(state.attached_effect_hints.len(), 1);
        let hint = &state.attached_effect_hints[0];
        assert_eq!(hint.source_cid, Some(17066));
        assert_eq!(hint.display_flags, 0x114);
        assert_eq!(hint.parameter, Some(2));
        assert!(!memory.accessed(other + 0x14));
        assert!(!memory.accessed(other + 0x1C));
        reads.validate().unwrap();
    }

    #[test]
    fn unknown_sources_and_identity_bearing_parameters_are_redacted() {
        let memory = fixture(4);
        let addresses = [
            item(&memory, 0, 0, 65500, 0x103, 65499),  // Card parameter.
            item(&memory, 1, 0, 65500, 0x106, 65498),  // Dialog parameter.
            item(&memory, 2, 0, 65500, 0x10F, 65497),  // Unknown format.
            item(&memory, 3, 0, 65500, 0x8104, 65496), // Unknown flag, numeric low nibble.
        ];
        let mut reads = ReadSet::new(&memory);
        let state = read_restrictions(&mut reads, ASSEMBLY, 0, &BTreeSet::new());
        assert_unknown(&state);
        assert_eq!(state.attached_effect_hints.len(), 4);
        assert!(state
            .attached_effect_hints
            .iter()
            .all(|hint| hint.source_cid.is_none() && hint.parameter.is_none()));
        assert!(addresses
            .iter()
            .all(|address| !memory.accessed(address + 0x1C)));
        let serialized = serde_json::to_string(&state).unwrap();
        for hidden in ["65500", "65499", "65498", "65497", "65496"] {
            assert!(!serialized.contains(hidden));
        }
    }

    #[test]
    fn empty_or_unavailable_caches_never_mean_unrestricted() {
        for count in [0, MAX_EFFECT_HINTS + 1] {
            let memory = fixture(count);
            let state =
                read_restrictions(&mut ReadSet::new(&memory), ASSEMBLY, 0, &BTreeSet::new());
            assert_unknown(&state);
            assert!(state.attached_effect_hints.is_empty());
        }
        for online in [1, 2] {
            let memory = fixture(0);
            memory.put(ENGINE + 0xC9, &[online]);
            let state =
                read_restrictions(&mut ReadSet::new(&memory), ASSEMBLY, 0, &BTreeSet::new());
            assert_unknown(&state);
            assert!(!memory.accessed(ENGINE + 0x128));
        }
        let memory = fixture(0);
        memory.u32(CLASS + 0xE4, 0);
        let state = read_restrictions(&mut ReadSet::new(&memory), ASSEMBLY, 0, &BTreeSet::new());
        assert_unknown(&state);
        assert!(!memory.accessed(CLASS + 0xB8));
    }

    #[test]
    fn failed_read_discards_previously_accumulated_hints() {
        let memory = fixture(2);
        item(&memory, 0, 0, 17066, 0x104, 3);
        // Item 1's pointer is intentionally missing.
        let state = read_restrictions(
            &mut ReadSet::new(&memory),
            ASSEMBLY,
            0,
            &BTreeSet::from([17066]),
        );
        assert_unknown(&state);
        assert!(state.attached_effect_hints.is_empty());
    }

    #[test]
    fn guards_detect_a_cache_change_before_snapshot_publication() {
        let memory = fixture(1);
        let address = item(&memory, 0, 1, 17066, 0x104, 2);
        let mut reads = ReadSet::new(&memory);
        let state = read_restrictions(&mut reads, ASSEMBLY, 1, &BTreeSet::from([17066]));
        assert_eq!(state.attached_effect_hints.len(), 1);
        memory.i32(address + 0x1C, 3);
        assert!(matches!(reads.validate(), Err(Error::UnstableSnapshot)));
    }
}
