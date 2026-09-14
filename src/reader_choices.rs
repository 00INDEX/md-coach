//! The verified managed response-card window, not guesses from card effects.
//! See the source-linked offsets below and profile live-code checks. No methods
//! on game objects are called; selection rows share the snapshot's ReadSet.

use super::*;

fn optional<M: ReadMemory>(reads: &mut ReadSet<M>, address: u64) -> Result<Option<u64>> {
    let pointer = optional_pointer(reads, address)?;
    Ok((pointer != 0).then_some(pointer))
}

fn boolean<M: ReadMemory>(reads: &mut ReadSet<M>, address: u64) -> Result<bool> {
    match reads.u8(address)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::InvalidData("selection boolean")),
    }
}

fn caption<M: ReadMemory>(reads: &mut ReadSet<M>, address: u64) -> Result<String> {
    let Some(text) = optional(reads, address)? else {
        return Ok(String::new());
    };
    let length = count(reads, text + 0x10, 4096)?;
    let bytes = reads.bytes(text + 0x14, length as usize * 2)?;
    let wide: Vec<_> = bytes
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let text =
        String::from_utf16(&wide).map_err(|_| Error::InvalidData("selection caption encoding"))?;
    let mut plain = String::new();
    let mut in_tag = false;
    for c in text.chars() {
        if c == '<' {
            in_tag = true;
        } else if c == '>' {
            in_tag = false;
        } else if !in_tag && (!c.is_control() || c == '\n') {
            plain.push(c);
        }
    }
    Ok(plain)
}

pub(super) fn read<M: ReadMemory>(
    reads: &mut ReadSet<M>,
    roots: &Roots,
    myself: &PlayerState,
    opponent: &PlayerState,
    hand: &[CardInstance],
    extra: &[CardInstance],
) -> Result<Option<PendingChainSelection>> {
    // DuelClient.get_effectWorker / RunEffectWorker.get_currentViewType and
    // get_inputting. Ordinary actions or animations leave the payload unchanged.
    let Some(worker) = optional(reads, roots.client + 0xD8)? else {
        return Ok(None);
    };
    if reads.i32(worker + 0x30)? != 4 || !boolean(reads, worker + 0xD2)? {
        return Ok(None);
    }
    let Some(hud) = optional(reads, roots.client + 0xC8)? else {
        return Ok(None);
    };
    let Some(list) = optional(reads, hud + 0x1A0)? else {
        return Ok(None);
    };
    let kind = match reads.i32(list + 0x248)? {
        6 => ChainSelectionKind::ChainResponse,
        7 => ChainSelectionKind::ActivationWindow,
        _ => return Ok(None), // No generic deck/hand search or target selection.
    };
    if !boolean(reads, list + 0x20)?
        || boolean(reads, list + 0x221)?
        || boolean(reads, list + 0x222)?
    {
        return Ok(None);
    }
    let Some(selector) = optional(reads, list + 0x60)? else {
        return Ok(None);
    };
    if !boolean(reads, selector + 0x100)? {
        return Ok(None);
    }
    // m_Open is not a validity flag for the compact chain window: the real
    // UI can have m_Open=false while its selector is active and waiting input.
    let rows = reads.pointer(list + 0xE8)?;
    let amount = count(reads, rows + 0x18, 128)?;
    let _version = reads.u32(rows + 0x1C)?;
    if amount == 0 {
        return Ok(None);
    }
    let array = reads.pointer(rows + 0x10)?;
    let capacity = reads.u64(array + 0x18)?;
    if capacity < amount as u64 || capacity > 1024 {
        return Err(Error::InvalidData("selection array capacity"));
    }
    let mut selection = PendingChainSelection {
        kind,
        prompt: caption(reads, list + 0x240)?,
        can_decline: boolean(reads, list + 0x224)?,
        candidates: Vec::new(),
        unavailable_candidate_count: 0,
    };
    for index in 0..amount {
        let data = reads.pointer(array + 0x20 + index as u64 * 8)?;
        // Engine.CardStatus BitVector32 descriptors, established from its
        // getters/metadata. Read visibility/owner before touching the card ID.
        let descriptors = reads.bytes(data + 0x30, 24)?;
        let values: Vec<u32> = descriptors
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        // Only these four sections are decoded. The separate turn section is
        // not needed to identify a choice and is intentionally not inferred.
        if values[..4] != [1, 0x1001F, 0x600FF, 0xE0001] {
            return Err(Error::InvalidData("selection card-status layout"));
        }
        let packed = values[5];
        let player = (packed & 1) as u8;
        let position = ((packed >> 1) & 31) as u8;
        let slot = ((packed >> 6) & 255) as usize;
        let face_up = (packed >> 14) & 1 == 1;
        let is_self = player == roots.local;
        if !is_self && (!face_up || position > 12) {
            selection.unavailable_candidate_count += 1;
            continue; // Never resolve opponent hidden cards from a UI row.
        }
        let state = if is_self { myself } else { opponent };
        let known = match position {
            0..=12 if slot == 0 => state
                .field
                .cards
                .iter()
                .find(|c| c.zone == position)
                .map(|c| &c.card),
            13 if is_self => hand.get(slot),
            14 if is_self => extra.get(slot),
            16 if is_self => state.graveyard.cards.get(slot),
            17 if is_self => state.banished.cards.get(slot),
            _ => None,
        };
        let Some(card) = known else {
            selection.unavailable_candidate_count += 1;
            continue;
        };
        if !is_self && card.visibility != Visibility::FaceUp {
            selection.unavailable_candidate_count += 1;
            continue;
        }
        let cid = reads.u32(data + 0x18)?;
        if cid != card.identity.cid && cid != u32::from(card.identity.base_cid) {
            return Err(Error::UnstableSnapshot);
        }
        selection.candidates.push(ChainCandidate {
            index: index as u16 + 1,
            controller: if is_self {
                Side::Myself
            } else {
                Side::Opponent
            },
            position,
            card: card.clone(),
        });
    }
    Ok(Some(selection))
}
