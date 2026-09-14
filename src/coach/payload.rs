use crate::catalog::CardCatalog;
use crate::{CardInstance, DuelSnapshot, FieldState, Visibility, ZoneState};
use serde_json::{json, Value};

fn card(card: &CardInstance, catalog: &CardCatalog) -> Value {
    let text = catalog.lookup_base(card.identity.base_cid);
    json!({"name":text.map(|t|t.display_name.as_str()).unwrap_or("卡库未收录"),
        "types":text.map(|t|t.types.as_str()),"effect":text.map(|t|t.desc.as_str()),
        "pendulum_effect":text.map(|t|t.pdesc.as_str()),"visibility":card.visibility})
}

fn field(field: &FieldState, catalog: &CardCatalog, opponent: bool) -> Value {
    let mut hidden = field.hidden_counts.clone();
    let mut unknown = field.unknown_visibility_counts.clone();
    let mut public = Vec::new();
    for entry in &field.cards {
        if opponent && entry.card.visibility != Visibility::FaceUp {
            let count = if entry.card.visibility == Visibility::FaceDown {
                &mut hidden
            } else {
                &mut unknown
            };
            if entry.zone <= 6 {
                count.front += 1;
            } else if entry.zone <= 11 {
                count.back += 1;
            } else {
                count.field += 1;
            }
            continue;
        }
        public.push(json!({"area":entry.area,"zone":entry.zone,"card":card(&entry.card,catalog)}));
    }
    json!({"cards":public,"hidden_counts":hidden,"unknown_visibility_counts":unknown})
}

fn zone(zone: &ZoneState, catalog: &CardCatalog, opponent: bool) -> Value {
    let mut withheld = zone.hidden_or_withheld_count;
    let mut cards = Vec::new();
    for c in &zone.cards {
        if opponent && c.visibility != Visibility::FaceUp {
            withheld += 1;
        } else {
            cards.push(card(c, catalog));
        }
    }
    json!({"total_count":zone.total_count,"cards":cards,"hidden_or_withheld_count":withheld,
        "unknown_visibility_count":zone.unknown_visibility_count})
}

/// No process addresses, internal IDs, opponent hand or shuffled deck order enter the prompt.
/// Filtering is repeated here so a custom backend cannot accidentally publish hidden identities.
pub fn public_state(snapshot: &DuelSnapshot, catalog: &CardCatalog) -> Value {
    let player = |state: &crate::PlayerState, opponent: bool| {
        json!({
        "life_points":state.life_points,"remaining":state.remaining,
        "field":field(&state.field,catalog,opponent),
        "graveyard":zone(&state.graveyard,catalog,opponent),
        "banished":zone(&state.banished,catalog,opponent)})
    };
    let mut state = json!({"captured_at_unix_ms":snapshot.captured_at_unix_ms,"phase":snapshot.phase,
        "battle_step":snapshot.battle_step,"turn_number":snapshot.turn_number,"turn_player":snapshot.turn_player,
        "myself":player(&snapshot.myself,false),"opponent":player(&snapshot.opponent,true),
        "my_hand":snapshot.my_hand.iter().map(|c|card(c,catalog)).collect::<Vec<_>>(),
        "my_current_extra_deck":{"available":snapshot.my_extra_deck.len()==snapshot.myself.remaining.extra as usize,
            "cards":snapshot.my_extra_deck.iter().map(|c|card(c,catalog)).collect::<Vec<_>>()},
        "restriction_knowledge":{"coverage":snapshot.restrictions.coverage,
            "complete_rule_explanations_available":false,"warning":"当前自肃和本回合效果使用次数未完整读取；不能假设无限制或未使用。"}});
    if let Some(selection) = &snapshot.pending_chain_selection {
        let mut withheld = selection.unavailable_candidate_count;
        let options: Vec<_> = selection
            .candidates
            .iter()
            .filter_map(|candidate| {
                if candidate.controller == crate::Side::Opponent
                    && (candidate.card.visibility != Visibility::FaceUp || candidate.position > 12)
                {
                    withheld += 1;
                    return None;
                }
                let location = match candidate.position {
                    0..=6 => "monster_zone",
                    7..=11 => "spell_trap_zone",
                    12 => "field_zone",
                    13 => "hand",
                    14 => "extra_deck",
                    16 => "graveyard",
                    17 => "banished",
                    _ => {
                        withheld += 1;
                        return None;
                    }
                };
                let mut option = json!({"index":candidate.index,"controller":candidate.controller,
                "location":location,"card":card(&candidate.card,catalog)});
                if candidate.position <= 12 {
                    option["zone"] = candidate.position.into();
                }
                Some(option)
            })
            .collect();
        state["pending_chain_selection"] = json!({"kind":selection.kind,"prompt":selection.prompt,
            "can_decline":selection.can_decline,"options":options,"unavailable_option_count":withheld});
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    #[test]
    #[ignore = "Explicit read-only export of the current live duel for user audit"]
    fn export_live_current_state_for_audit() {
        use std::io::Write;
        let pid: u32 = std::env::var("MD_COACH_AUDIT_PID")
            .expect("explicit game PID")
            .parse()
            .unwrap();
        let catalog_path =
            std::env::var_os("MD_COACH_AUDIT_CATALOG").expect("explicit catalog path");
        let output = std::path::PathBuf::from(
            std::env::var_os("MD_COACH_AUDIT_OUTPUT").expect("explicit output path"),
        );
        assert!(output.is_absolute());
        let mut catalog = CardCatalog::load(catalog_path).unwrap();
        let reader = DuelReader::attach(pid).unwrap();
        catalog.set_aliases(reader.card_aliases().unwrap());
        let capture = reader.capture().unwrap();
        eprintln!(
            "Verified initial deck: main={}, extra={}",
            capture
                .initial_deck
                .main
                .iter()
                .map(|c| c.count)
                .sum::<u32>(),
            capture
                .initial_deck
                .extra
                .iter()
                .map(|c| c.count)
                .sum::<u32>()
        );
        let state = public_state(&capture.snapshot, &catalog);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)
            .unwrap();
        serde_json::to_writer_pretty(&mut file, &state).unwrap();
        file.write_all(b"\n").unwrap();
        file.sync_all().unwrap();
    }

    #[test]
    fn hidden_input_is_filtered_even_if_custom_backend_provides_identity() {
        let catalog=CardCatalog::from_json_str(r#"{"1":{"cid":1,"cn_name":"绝不发送的盖卡","text":{"desc":"secret-effect"}},"2":{"cid":2,"cn_name":"公开卡","text":{"desc":"public-effect"}}}"#).unwrap();
        let hidden = CardInstance {
            instance_id: 77,
            identity: CardIdentity {
                base_cid: 1,
                cid: 1,
                variant: 0,
            },
            visibility: Visibility::FaceDown,
        };
        let mut field_state = FieldState::default();
        field_state.cards.push(FieldCard {
            zone: 8,
            area: FieldArea::SpellTrap,
            card: hidden.clone(),
        });
        let f = field(&field_state, &catalog, true).to_string();
        let z = zone(
            &ZoneState {
                total_count: 1,
                cards: vec![hidden],
                hidden_or_withheld_count: 0,
                unknown_visibility_count: 0,
            },
            &catalog,
            true,
        )
        .to_string();
        for text in [f, z] {
            assert!(!text.contains("绝不发送"));
            assert!(!text.contains("secret-effect"));
            assert!(!text.contains("instance_id"));
        }
    }
}
