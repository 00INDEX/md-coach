//! PVP display cache for the pinned build. No game methods are invoked.
//! Getter RVAs and checked live instructions are recorded in profile.rs.
//! Position -> UID -> record mirrors getPvpCardProp; hidden identities are
//! filtered before reading CardProp. Native current-zone buffers are never used.
use super::*;

pub(super) struct OnlineRoots {
    pub q: u64,
    pub local: u8,
    client: u64,
    step: i32,
    engine: u64,
    work: u64,
    data: u64,
    info: u64,
    finished: bool,
}

pub(super) fn roots<M: ReadMemory>(
    r: &mut ReadSet<M>,
    profile: &VerifiedProfile,
) -> Result<Option<OnlineRoots>> {
    let class = optional_pointer(r, profile.assembly + ENGINE_CLASS)?;
    if class == 0 {
        return Ok(None);
    }
    let statics = optional_pointer(r, class + 0xB8)?;
    if statics == 0 {
        return Ok(None);
    }
    let engine = optional_pointer(r, statics + 8)?;
    if engine == 0 {
        return Ok(None);
    }
    match r.u8(engine + 0xC9)? {
        0 => return Ok(None),
        1 => {}
        _ => return Err(Error::UnsupportedMode),
    }
    let class = r.pointer(profile.assembly + DUEL_CLIENT_CLASS)?;
    let statics = r.pointer(class + 0xB8)?;
    let client = optional_pointer(r, statics)?;
    if client == 0 {
        return Err(Error::NotInDuel { client_step: None });
    }
    let step = r.i32(client + 0x1C4)?;
    if r.u8(client + 0x1F8)? != 1 || !(16..=19).contains(&step) {
        return Err(Error::NotInDuel {
            client_step: Some(step),
        });
    }
    // CachedParam.Myself uses the low bit; reject spectator/partner encodings
    // rather than masking them into an apparently valid participant.
    let param = r.pointer(engine + 0x10)?;
    let local = r.u32(param + 0x10)?;
    if local > 1 {
        return Err(Error::UnsupportedMode);
    }
    let work = r.pointer(engine + 0x118)?;
    let data = r.pointer(work + 0x18)?;
    let info = r.pointer(data + 0x10)?;
    let finished = match r.u8(engine + 0x120)? {
        0 => false,
        1 => true,
        _ => return Err(Error::UnstableSnapshot),
    };
    // InitEngine calls SysSetDeck for the configured decks in both backends.
    // Q is used ONLY for the retained configuration, never for live state.
    // Q.myself is offline-only; CachedParam is authoritative online even when
    // its participant differs from the native engine's retained player number.
    let q = r.pointer(profile.duel + DUEL_Q)?;
    Ok(Some(OnlineRoots {
        q,
        local: local as u8,
        client,
        step,
        engine,
        work,
        data,
        info,
        finished,
    }))
}

fn marker(roots: &OnlineRoots) -> String {
    let mut hash = Sha256::new();
    hash.update(b"md-state-online-session-v1");
    // currentEngineData/duelInfo change with updates; PvpWork lives for a duel.
    for value in [roots.client, roots.engine, roots.work] {
        hash.update(value.to_le_bytes());
    }
    format!("{:x}", hash.finalize())
}

pub(super) fn presence<M: ReadMemory>(
    r: &mut ReadSet<M>,
    roots: &OnlineRoots,
) -> Result<DuelPresence> {
    Ok(DuelPresence {
        session_marker: marker(roots),
        turn_number: r.u32(roots.info + 0x14)?,
        status: if roots.step == 16 && !roots.finished {
            DuelStatus::Playing
        } else {
            DuelStatus::Ending
        },
    })
}

fn array_len<M: ReadMemory>(r: &mut ReadSet<M>, array: u64, maximum: u64) -> Result<u64> {
    let len = r.u64(array + 0x18)?;
    if len > maximum {
        return Err(Error::InvalidData("online array bound"));
    }
    Ok(len)
}

fn dictionary<M: ReadMemory>(
    r: &mut ReadSet<M>,
    object: u64,
    wide_key: bool,
) -> Result<BTreeMap<u32, u16>> {
    let entries = r.pointer(object + 0x18)?;
    let len = array_len(r, entries, 2048)?;
    let count = r.u32(object + 0x20)? as u64;
    r.u32(object + 0x2C)?; // dictionary version joins consistency guards
    if count > len {
        return Err(Error::UnstableSnapshot);
    }
    let stride = if wide_key { 16 } else { 12 };
    let bytes = r.bytes(entries + 0x20, count as usize * stride)?;
    let mut result = BTreeMap::new();
    for entry in bytes.chunks_exact(stride) {
        if i32::from_le_bytes(entry[0..4].try_into().unwrap()) < 0 {
            continue;
        }
        let (key, value_at) = if wide_key {
            (u32::from_le_bytes(entry[8..12].try_into().unwrap()), 12)
        } else {
            (
                u16::from_le_bytes(entry[8..10].try_into().unwrap()) as u32,
                10,
            )
        };
        let value = u16::from_le_bytes(entry[value_at..value_at + 2].try_into().unwrap());
        if result.insert(key, value).is_some() {
            return Err(Error::UnstableSnapshot);
        }
    }
    Ok(result)
}

struct Cards {
    counts: [[u32; 18]; 2],
    field_top: [[u32; 13]; 2],
    positions: BTreeMap<u32, u16>,
    indices: BTreeMap<u32, u16>,
    records: u64,
    records_len: u64,
}

impl Cards {
    fn load<M: ReadMemory>(r: &mut ReadSet<M>, roots: &OnlineRoots) -> Result<Self> {
        let array = r.pointer(roots.info + PVP_INFO_POS)?;
        if array_len(r, array, 38)? != 38 {
            return Err(Error::UnsupportedMode);
        }
        let bounds = r.pointer(array + 0x10)?;
        if r.u64(bounds)? != 2
            || r.u64(bounds + 8)? != 0
            || r.u64(bounds + 16)? != 19
            || r.u64(bounds + 24)? != 0
        {
            return Err(Error::UnsupportedMode);
        }
        let mut counts = [[0; 18]; 2];
        let mut field_top = [[0; 13]; 2];
        for player in 0..2u64 {
            for position in 0..18u64 {
                let value = r.pointer(array + 0x20 + (player * 19 + position) * 8)?;
                let count = u32::from(r.u16(value + 0x28)?);
                if count > 150 {
                    return Err(Error::InvalidData("online zone count"));
                }
                if position < 13 && count > 0 {
                    // PVP CardNum includes attached Xyz materials. Read the
                    // displayed card using GetTopCardIndex, not a fixed index.
                    let materials = u32::from(r.u16(value + 0x26)?);
                    let top = u32::from(r.u8(value + 0x18)?);
                    if materials.checked_add(1) != Some(count) || top >= count {
                        return Err(Error::UnstableSnapshot);
                    }
                    field_top[player as usize][position as usize] = top;
                }
                counts[player as usize][position as usize] = count;
            }
        }
        let pos = r.pointer(roots.data + 0x18)?;
        let uid = r.pointer(roots.data + 0x20)?;
        let records = r.pointer(roots.data + 0x28)?;
        let records_len = array_len(r, records, 1024)?;
        Ok(Self {
            counts,
            field_top,
            positions: dictionary(r, pos, true)?,
            indices: dictionary(r, uid, false)?,
            records,
            records_len,
        })
    }

    fn record<M: ReadMemory>(
        &self,
        r: &mut ReadSet<M>,
        player: u8,
        position: u8,
        index: u32,
    ) -> Result<u64> {
        let key = u32::from(player) | (u32::from(position) << 8) | (index << 16);
        let uid = *self.positions.get(&key).ok_or(Error::UnstableSnapshot)?;
        let slot = *self
            .indices
            .get(&u32::from(uid))
            .ok_or(Error::UnstableSnapshot)?;
        if u64::from(slot) >= self.records_len {
            return Err(Error::UnstableSnapshot);
        }
        let record = r.pointer(self.records + 0x20 + u64::from(slot) * 8)?;
        if r.u32(record + 0x14)? != key || r.u16(record + 0x18)? != uid {
            return Err(Error::UnstableSnapshot);
        }
        Ok(record)
    }

    fn card<M: ReadMemory>(
        &self,
        r: &mut ReadSet<M>,
        record: u64,
        visibility: Visibility,
    ) -> Result<CardInstance> {
        let cid = r.u16(record + 0x1A)?;
        if cid == 0 {
            return Err(Error::UnstableSnapshot);
        }
        Ok(CardInstance {
            instance_id: r.u16(record + 0x18)?,
            identity: CardIdentity {
                base_cid: cid,
                cid: u32::from(cid),
                variant: 0,
            },
            visibility,
        })
    }

    fn own_zone<M: ReadMemory>(
        &self,
        r: &mut ReadSet<M>,
        player: u8,
        position: u8,
    ) -> Result<Vec<CardInstance>> {
        (0..self.counts[player as usize][position as usize])
            .map(|index| {
                let record = self.record(r, player, position, index)?;
                self.card(r, record, Visibility::PrivateToSelf)
            })
            .collect()
    }

    fn player<M: ReadMemory>(
        &self,
        r: &mut ReadSet<M>,
        roots: &OnlineRoots,
        player: u8,
    ) -> Result<PlayerState> {
        let hidden = player != roots.local;
        let mut field = FieldState::default();
        for zone in 0..13u8 {
            if self.counts[player as usize][zone as usize] == 0 {
                continue;
            }
            let record = self.record(
                r,
                player,
                zone,
                self.field_top[player as usize][zone as usize],
            )?;
            let face = r.u8(record + 0x20)?;
            if hidden && face != 1 {
                increment(
                    if face == 0 {
                        &mut field.hidden_counts
                    } else {
                        &mut field.unknown_visibility_counts
                    },
                    zone,
                );
                continue;
            }
            let visibility = match face {
                0 => Visibility::FaceDown,
                1 => Visibility::FaceUp,
                _ => Visibility::Unknown,
            };
            let card = self.card(r, record, visibility)?;
            let area = match zone {
                0..=4 => FieldArea::MainMonster,
                5..=6 => FieldArea::ExtraMonster,
                7..=11 => FieldArea::SpellTrap,
                _ => FieldArea::FieldSpell,
            };
            field.cards.push(FieldCard { zone, area, card });
        }
        let mut zone = |position: u8| -> Result<ZoneState> {
            let mut result = ZoneState {
                total_count: self.counts[player as usize][position as usize],
                ..Default::default()
            };
            for index in 0..result.total_count {
                let record = self.record(r, player, position, index)?;
                let face = r.u8(record + 0x20)?;
                if hidden && face != 1 {
                    if face == 0 {
                        result.hidden_or_withheld_count += 1;
                    } else {
                        result.unknown_visibility_count += 1;
                    }
                    continue;
                }
                result.cards.push(self.card(
                    r,
                    record,
                    match face {
                        0 => Visibility::FaceDown,
                        1 => Visibility::FaceUp,
                        _ => Visibility::Unknown,
                    },
                )?);
            }
            Ok(result)
        };
        let graveyard = zone(16)?;
        let banished = zone(17)?;
        let lp = r.pointer(roots.info + 0x30)?;
        if array_len(r, lp, 2)? != 2 {
            return Err(Error::UnsupportedMode);
        }
        let life_points = r.u32(lp + 0x20 + u64::from(player) * 4)?;
        if life_points > i32::MAX as u32 {
            return Err(Error::InvalidData("online life points"));
        }
        Ok(PlayerState {
            life_points,
            remaining: DeckCounts {
                main: self.counts[player as usize][15],
                extra: self.counts[player as usize][14],
            },
            field,
            graveyard,
            banished,
        })
    }
}

pub(super) fn capture<M: ReadMemory>(
    r: &mut ReadSet<M>,
    roots: &OnlineRoots,
    include_initial: bool,
    attempt: u8,
) -> Result<(DuelSnapshot, Option<InitialDeck>)> {
    let presence = presence(r, roots)?;
    let turn = r.u8(roots.info + 0x24)?;
    if turn > 1 {
        return Err(Error::UnsupportedMode);
    }
    let initial = if include_initial {
        Some(crate::initial::read_configured_player(
            r,
            roots.q,
            roots.local,
        )?)
    } else {
        None
    };
    let cards = Cards::load(r, roots)?;
    let myself = cards.player(r, roots, roots.local)?;
    let opponent = cards.player(r, roots, roots.local ^ 1)?;
    let my_hand = cards.own_zone(r, roots.local, 13)?;
    let my_extra_deck = cards.own_zone(r, roots.local, 14)?;
    let choice_roots = Roots {
        q: roots.q,
        state: 0,
        local: roots.local,
        client_step: roots.step,
        client: roots.client,
    };
    let pending_chain_selection = choices::read(
        r,
        &choice_roots,
        &myself,
        &opponent,
        &my_hand,
        &my_extra_deck,
    )?;
    let snapshot = DuelSnapshot {
        session_marker: presence.session_marker,
        captured_at_unix_ms: crate::timestamp_ms(),
        lifecycle: Lifecycle {
            status: presence.status,
            client_step: roots.step,
            result_code: 0,
            finish_code: 0,
        },
        phase: Phase::from(r.u32(roots.info + 0x18)?),
        battle_step: BattleStep::from(r.u32(roots.info + 0x1C)?),
        damage_step_code: r.u32(roots.info + 0x20)?,
        turn_number: presence.turn_number,
        turn_player: if turn == roots.local {
            Side::Myself
        } else {
            Side::Opponent
        },
        myself,
        opponent,
        my_hand,
        my_extra_deck,
        pending_chain_selection,
        // Offline hints are not evidence for online restrictions.
        restrictions: RestrictionState::default(),
        read_attempts: attempt,
    };
    r.validate()?;
    Ok((snapshot, initial))
}
