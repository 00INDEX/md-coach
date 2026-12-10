use crate::memory::{ReadMemory, ReadSet};
use crate::model::*;
use crate::profile::{
    DUEL_CARD_COUNT, DUEL_CARD_TABLE, DUEL_CLIENT_CLASS, DUEL_Q, DUEL_STATE, ENGINE_CLASS,
    PVP_INFO_POS,
};
use crate::{Error, Result, VerifiedProfile};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const STRIDE: u64 = 0xDDC;

#[path = "reader_choices.rs"]
mod choices;
#[path = "reader_online.rs"]
mod online;

#[derive(Clone, Copy, Debug)]
pub struct ReaderOptions {
    pub maximum_attempts: u8,
}
impl Default for ReaderOptions {
    fn default() -> Self {
        Self {
            maximum_attempts: 3,
        }
    }
}

pub struct DuelReader<M: ReadMemory> {
    memory: M,
    profile: VerifiedProfile,
    options: ReaderOptions,
}

impl<M: ReadMemory> DuelReader<M> {
    pub fn new(memory: M, profile: VerifiedProfile) -> Self {
        Self {
            memory,
            profile,
            options: ReaderOptions::default(),
        }
    }
    pub fn with_options(mut self, options: ReaderOptions) -> Self {
        self.options.maximum_attempts = options.maximum_attempts.clamp(1, 10);
        self
    }

    /// Observe lifecycle without enumerating card zones or invoking an agent.
    pub fn presence(&self) -> Result<DuelPresence> {
        let mut reads = ReadSet::new(&self.memory);
        self.profile.check(&mut reads)?;
        if let Some(roots) = online::roots(&mut reads, &self.profile)? {
            let presence = online::presence(&mut reads, &roots)?;
            reads.validate()?;
            return Ok(presence);
        }
        let roots = self.roots(&mut reads)?;
        let result = reads.i32(roots.q + 0x330)?;
        let finish = reads.i32(roots.q + 0x334)?;
        let turn_number = reads.u32(roots.state + 0x3C14)?;
        reads.validate()?;
        Ok(DuelPresence {
            session_marker: marker(&roots, self.profile.duel),
            turn_number,
            status: if roots.client_step == 16 && result == 0 && finish == 0 {
                DuelStatus::Playing
            } else {
                DuelStatus::Ending
            },
        })
    }

    /// Alternate-artwork aliases from the public card-definition table. This
    /// reads no hand, deck, field, or hidden identity records. Use these to
    /// resolve input CIDs from the retained initial deck configuration.
    ///
    /// Each 6-byte row is (input CID, original CID, kind). As in duel.dll's
    /// `DLL_CardGetAlterID`, a kind of 1..=0xFF is an artwork index; 0 and
    /// 0x100 link a separate card whose name is treated as the original's
    /// (e.g. a fusion that is always "Dark Magician"). Those cards keep their
    /// own text, so only artwork rows become aliases.
    pub fn card_aliases(&self) -> Result<BTreeMap<u16, u16>> {
        let mut reads = ReadSet::new(&self.memory);
        self.profile.check(&mut reads)?;
        let amount = count(&mut reads, self.profile.duel + DUEL_CARD_COUNT, 10000)?;
        if amount == 0 {
            return Err(Error::InvalidData("card definitions are not loaded"));
        }
        let table = reads.pointer(self.profile.duel + DUEL_CARD_TABLE)?;
        let rows = reads.bytes(table, amount as usize * 6)?;
        let mut aliases = BTreeMap::new();
        for row in rows.chunks_exact(6) {
            let input = i16::from_le_bytes([row[0], row[1]]);
            let original = i16::from_le_bytes([row[2], row[3]]);
            let artwork = u16::from_le_bytes([row[4], row[5]]);
            if input <= 0 || original <= 0 || !(1..=0xFF).contains(&artwork) {
                continue;
            }
            if let Some(previous) = aliases.insert(input as u16, original as u16) {
                if previous != original as u16 {
                    return Err(Error::InvalidData("ambiguous card alias"));
                }
            }
        }
        reads.validate()?;
        Ok(aliases)
    }

    /// Returns a complete filtered snapshot, or an error. Never returns a partial private buffer.
    pub fn snapshot(&self) -> Result<DuelSnapshot> {
        for attempt in 1..=self.options.maximum_attempts {
            match self.read_once(attempt, false).map(|(snapshot, _)| snapshot) {
                Err(Error::UnstableSnapshot) if attempt < self.options.maximum_attempts => continue,
                result => return result,
            }
        }
        Err(Error::UnstableSnapshot)
    }

    /// Capture both parts with one shared consistency check; useful for an initial baseline.
    pub fn capture(&self) -> Result<StateCapture> {
        for attempt in 1..=self.options.maximum_attempts {
            match self.read_once(attempt, true) {
                Err(Error::UnstableSnapshot) if attempt < self.options.maximum_attempts => continue,
                Ok((snapshot, Some(initial_deck))) => {
                    return Ok(StateCapture {
                        initial_deck,
                        snapshot,
                    })
                }
                Ok(_) => return Err(Error::InvalidData("missing initial capture")),
                Err(error) => return Err(error),
            }
        }
        Err(Error::UnstableSnapshot)
    }

    /// Reads the retained setup lists, then emits only sorted card-count histograms.
    /// Call once per duel, or again to detect a new/restored configuration via fingerprint.
    pub fn initial_deck(&self) -> Result<InitialDeck> {
        for attempt in 1..=self.options.maximum_attempts {
            let result = (|| {
                let mut reads = ReadSet::new(&self.memory);
                self.profile.check(&mut reads)?;
                if let Some(roots) = online::roots(&mut reads, &self.profile)? {
                    let deck =
                        crate::initial::read_configured_player(&mut reads, roots.q, roots.local)?;
                    reads.validate()?;
                    return Ok(deck);
                }
                let roots = self.roots(&mut reads)?;
                let deck = crate::initial::read_initial(&mut reads, roots.q, roots.local)?;
                reads.validate()?;
                Ok(deck)
            })();
            match result {
                Err(Error::UnstableSnapshot) if attempt < self.options.maximum_attempts => continue,
                value => return value,
            }
        }
        Err(Error::UnstableSnapshot)
    }

    fn roots(&self, reads: &mut ReadSet<M>) -> Result<Roots> {
        let class = optional_pointer(reads, self.profile.assembly + DUEL_CLIENT_CLASS)?;
        if class == 0 {
            return Err(Error::NotInDuel { client_step: None });
        }
        let statics = optional_pointer(reads, class + 0xB8)?;
        if statics == 0 {
            return Err(Error::NotInDuel { client_step: None });
        }
        let client = optional_pointer(reads, statics)?;
        if client == 0 {
            return Err(Error::NotInDuel { client_step: None });
        }
        let step = reads.i32(client + 0x1C4)?;
        let initialized = reads.u8(client + 0x1F8)?;
        if initialized != 1 || !(16..=19).contains(&step) {
            return Err(Error::NotInDuel {
                client_step: Some(step),
            });
        }
        let q = reads.pointer(self.profile.duel + DUEL_Q)?;
        let state = reads.pointer(self.profile.duel + DUEL_STATE)?;
        let engine_class = reads.pointer(self.profile.assembly + ENGINE_CLASS)?;
        let engine_statics = reads.pointer(engine_class + 0xB8)?;
        let engine = reads.pointer(engine_statics + 8)?;
        // Online/PVP uses a distinct managed backend and must not read a stale native state.
        if reads.u8(engine + 0xC9)? != 0
            || reads.i32(state + 0x3C3C)? != 0
            || reads.i32(state + 0x3C30)? != 0
            || reads.i32(state + 0x3C38)? != 0
        {
            return Err(Error::UnsupportedMode);
        }
        let local = reads.u32(q + 4)?;
        if local > 1 {
            return Err(Error::UnsupportedMode);
        }
        // Only the human-versus-CPU native backend has been validated so far.
        // Remote/replay player types may use another state source.
        if reads.i32(q + 8 + local as u64 * 4)? != 0
            || reads.i32(q + 8 + (local as u64 ^ 1) * 4)? != 1
        {
            return Err(Error::UnsupportedMode);
        }
        Ok(Roots {
            q,
            state,
            local: local as u8,
            client_step: step,
            client,
        })
    }

    fn read_once(
        &self,
        attempt: u8,
        include_initial: bool,
    ) -> Result<(DuelSnapshot, Option<InitialDeck>)> {
        let mut reads = ReadSet::new(&self.memory);
        self.profile.check(&mut reads)?;
        if let Some(roots) = online::roots(&mut reads, &self.profile)? {
            return online::capture(&mut reads, &roots, include_initial, attempt);
        }
        let roots = self.roots(&mut reads)?;
        let initial_deck = if include_initial {
            Some(crate::initial::read_initial(
                &mut reads,
                roots.q,
                roots.local,
            )?)
        } else {
            None
        };
        let key = reads.u16(roots.q)? as u32;
        let result_code = reads.i32(roots.q + 0x330)?;
        let finish_code = reads.i32(roots.q + 0x334)?;
        let lifecycle = Lifecycle {
            status: if roots.client_step == 16 && result_code == 0 && finish_code == 0 {
                DuelStatus::Playing
            } else {
                DuelStatus::Ending
            },
            client_step: roots.client_step,
            result_code,
            finish_code,
        };
        let phase = Phase::from(reads.u32(roots.state + 0x3C1C)?);
        let battle_step = BattleStep::from(reads.u32(roots.state + 0x3C20)?);
        let damage_step_code = reads.u32(roots.state + 0x3C24)?;
        let turn_number = reads.u32(roots.state + 0x3C14)?;
        let turn_raw = reads.u32(roots.state + 0x3C08)?;
        if turn_raw > 1 {
            return Err(Error::InvalidData("turn player"));
        }
        let turn_player = if turn_raw == roots.local as u32 {
            Side::Myself
        } else {
            Side::Opponent
        };
        let mut resolver = Resolver::new(roots.state, self.profile.duel);
        let myself = player(&mut reads, &mut resolver, roots.local, false, key)?;
        let opponent = player(&mut reads, &mut resolver, roots.local ^ 1, true, key)?;
        let hand_count = count(
            &mut reads,
            roots.state + roots.local as u64 * STRIDE + 0xC,
            120,
        )?;
        let mut my_hand = Vec::new();
        for index in 0..hand_count {
            let packed =
                reads.u16(roots.state + roots.local as u64 * STRIDE + 0x1E6 + index as u64 * 4)?;
            my_hand.push(resolver.card(&mut reads, packed, Visibility::PrivateToSelf)?);
        }
        // The count was bounded at 150 and guarded by player(). Use that exact
        // sample, so a count change invalidates the entire shared snapshot.
        // Only our extra-deck slots are read; the opponent remains count-only.
        let mut my_extra_deck = Vec::with_capacity(myself.remaining.extra as usize);
        for index in 0..myself.remaining.extra {
            let packed =
                reads.u16(roots.state + roots.local as u64 * STRIDE + 0x5A6 + index as u64 * 4)?;
            my_extra_deck.push(resolver.card(&mut reads, packed, Visibility::PrivateToSelf)?);
        }
        let mut known = BTreeSet::new();
        for side in [&myself, &opponent] {
            for card in &side.field.cards {
                known.insert(card.card.identity.base_cid);
            }
            for zone in [&side.graveyard, &side.banished] {
                for card in &zone.cards {
                    known.insert(card.identity.base_cid);
                }
            }
        }
        for card in my_hand.iter().chain(&my_extra_deck) {
            known.insert(card.identity.base_cid);
        }
        let restrictions = crate::restrictions::read_restrictions(
            &mut reads,
            self.profile.assembly,
            roots.local,
            &known,
        );
        let pending_chain_selection = choices::read(
            &mut reads,
            &roots,
            &myself,
            &opponent,
            &my_hand,
            &my_extra_deck,
        )?;
        reads.validate()?;
        Ok((
            DuelSnapshot {
                session_marker: marker(&roots, self.profile.duel),
                captured_at_unix_ms: crate::timestamp_ms(),
                lifecycle,
                phase,
                battle_step,
                damage_step_code,
                turn_number,
                turn_player,
                myself,
                opponent,
                my_hand,
                my_extra_deck,
                pending_chain_selection,
                restrictions,
                read_attempts: attempt,
            },
            initial_deck,
        ))
    }
}

impl DuelReader<crate::windows::WindowsProcess> {
    pub fn attach(pid: u32) -> Result<Self> {
        let memory = crate::windows::WindowsProcess::open(pid)?;
        let profile = VerifiedProfile::verify(&memory, &memory.modules()?)?;
        Ok(Self::new(memory, profile))
    }
}

struct Roots {
    q: u64,
    state: u64,
    local: u8,
    client_step: i32,
    client: u64,
}

fn marker(roots: &Roots, duel_base: u64) -> String {
    let mut digest = Sha256::new();
    digest.update(b"md-state-session-instance-v1");
    for value in [roots.client, roots.q, roots.state, duel_base] {
        digest.update(value.to_le_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn optional_pointer<M: ReadMemory>(r: &mut ReadSet<M>, address: u64) -> Result<u64> {
    let value = r.u64(address)?;
    if value != 0 && !(0x10000..0x0000_8000_0000_0000).contains(&value) {
        return Err(Error::InvalidData("invalid optional pointer"));
    }
    Ok(value)
}

fn count<M: ReadMemory>(r: &mut ReadSet<M>, address: u64, maximum: i32) -> Result<u32> {
    let value = r.i32(address)?;
    if value < 0 || value > maximum {
        return Err(Error::InvalidData("zone count exceeds verified storage"));
    }
    Ok(value as u32)
}

struct Resolver {
    state: u64,
    duel: u64,
    mappings: Option<Vec<(i16, i16, i16)>>,
}
impl Resolver {
    fn new(state: u64, duel: u64) -> Self {
        Self {
            state,
            duel,
            mappings: None,
        }
    }
    fn card<M: ReadMemory>(
        &mut self,
        r: &mut ReadSet<M>,
        packed: u16,
        visibility: Visibility,
    ) -> Result<CardInstance> {
        let uid = ((packed >> 8) * 2) + (packed & 1);
        let address = self.state + (uid as u64 & 0x1FF) * 8 + 0x1BEC;
        let base_cid = r.u16(address)?;
        if base_cid == 0 {
            return Err(Error::InvalidData("present card has no identity"));
        }
        let variant = (r.u16(address + 4)? & 255) as u8;
        let mut cid = base_cid as u32;
        if variant != 0 {
            if self.mappings.is_none() {
                let amount = count(r, self.duel + DUEL_CARD_COUNT, 10000)?;
                let table = if amount > 0 {
                    r.pointer(self.duel + DUEL_CARD_TABLE)?
                } else {
                    0
                };
                let bytes = if amount == 0 {
                    Vec::new()
                } else {
                    r.bytes(table, amount as usize * 6)?
                };
                self.mappings = Some(
                    bytes
                        .chunks_exact(6)
                        .map(|row| {
                            (
                                i16::from_le_bytes([row[0], row[1]]),
                                i16::from_le_bytes([row[2], row[3]]),
                                i16::from_le_bytes([row[4], row[5]]),
                            )
                        })
                        .collect(),
                );
            }
            if let Some(&(mapped, _, _)) =
                self.mappings
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|&&(_, original, selector)| {
                        original as i32 == base_cid as i32 && selector as i32 == variant as i32
                    })
            {
                cid = mapped as i32 as u32;
            }
        }
        Ok(CardInstance {
            instance_id: uid,
            identity: CardIdentity {
                base_cid,
                cid,
                variant,
            },
            visibility,
        })
    }
}

fn increment(counts: &mut FieldCounts, zone: u8) {
    if zone <= 6 {
        counts.front += 1;
    } else if zone <= 11 {
        counts.back += 1;
    } else {
        counts.field += 1;
    }
}

fn field<M: ReadMemory>(
    r: &mut ReadSet<M>,
    resolver: &mut Resolver,
    p: u8,
    hide: bool,
) -> Result<FieldState> {
    let base = resolver.state + p as u64 * STRIDE;
    let mut result = FieldState::default();
    for zone in 0..13u8 {
        let slot = base + zone as u64 * 0x1C;
        // Presence contains identity bytes; only its nonzero boolean escapes the private read set.
        if r.u16(slot + 0x5C)? == 0 {
            continue;
        }
        let face = r.u8(slot + 0x63)?;
        if hide && face != 1 {
            if face == 0 {
                increment(&mut result.hidden_counts, zone);
            } else {
                increment(&mut result.unknown_visibility_counts, zone);
            }
            continue; // No hidden packed UID, identity table, inferred previous card, or card name.
        }
        let visibility = match face {
            0 => Visibility::FaceDown,
            1 => Visibility::FaceUp,
            _ => Visibility::Unknown,
        };
        let packed = r.u16(slot + 0x5E)?;
        let card = resolver.card(r, packed, visibility)?;
        let area = match zone {
            0..=4 => FieldArea::MainMonster,
            5..=6 => FieldArea::ExtraMonster,
            7..=11 => FieldArea::SpellTrap,
            _ => FieldArea::FieldSpell,
        };
        result.cards.push(FieldCard { zone, area, card });
    }
    Ok(result)
}

fn zone<M: ReadMemory>(
    r: &mut ReadSet<M>,
    resolver: &mut Resolver,
    p: u8,
    hide: bool,
    banished: bool,
) -> Result<ZoneState> {
    let base = resolver.state + p as u64 * STRIDE;
    let (count_offset, slots_offset) = if banished {
        (0x1C, 0xA56)
    } else {
        (0x14, 0x7FE)
    };
    let total_count = count(r, base + count_offset, 150)?;
    let mut result = ZoneState {
        total_count,
        ..ZoneState::default()
    };
    for index in 0..total_count {
        let face_down = banished && (r.u8(base + 0xCAC + index as u64 * 2)? & 0x80) != 0;
        if hide && face_down {
            result.hidden_or_withheld_count += 1;
            continue;
        }
        let packed = r.u16(base + slots_offset + index as u64 * 4)?;
        let uid = ((packed >> 8) * 2) + (packed & 1);
        let revealed_override = !hide && face_down && uid == r.u16(base + 0xDD8)?;
        let visibility = if face_down && !revealed_override {
            Visibility::FaceDown
        } else {
            Visibility::FaceUp
        };
        result.cards.push(resolver.card(r, packed, visibility)?);
    }
    Ok(result)
}

fn player<M: ReadMemory>(
    r: &mut ReadSet<M>,
    resolver: &mut Resolver,
    p: u8,
    hide: bool,
    lp_key: u32,
) -> Result<PlayerState> {
    let base = resolver.state + p as u64 * STRIDE;
    let life_points = r.u32(base)? ^ lp_key;
    if life_points > i32::MAX as u32 {
        return Err(Error::InvalidData("negative life points"));
    }
    let remaining = DeckCounts {
        main: count(r, base + 0x10, 120)?,
        extra: count(r, base + 0x18, 150)?,
    };
    Ok(PlayerState {
        life_points,
        remaining,
        field: field(r, resolver, p, hide)?,
        graveyard: zone(r, resolver, p, hide, false)?,
        banished: zone(r, resolver, p, hide, true)?,
    })
}

#[cfg(test)]
#[path = "reader_tests.rs"]
mod tests;
