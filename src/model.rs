use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Myself,
    Opponent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    FaceUp,
    FaceDown,
    PrivateToSelf,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardIdentity {
    pub base_cid: u16,
    pub cid: u32,
    pub variant: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardInstance {
    pub instance_id: u16,
    pub identity: CardIdentity,
    pub visibility: Visibility,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldArea {
    MainMonster,
    ExtraMonster,
    SpellTrap,
    FieldSpell,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldCard {
    pub zone: u8,
    pub area: FieldArea,
    pub card: CardInstance,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldCounts {
    pub front: u32,
    pub back: u32,
    pub field: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldState {
    pub cards: Vec<FieldCard>,
    pub hidden_counts: FieldCounts,
    pub unknown_visibility_counts: FieldCounts,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneState {
    pub total_count: u32,
    pub cards: Vec<CardInstance>,
    /// Includes conservatively withheld banished cards even if temporarily revealed by an override.
    pub hidden_or_withheld_count: u32,
    pub unknown_visibility_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckCounts {
    pub main: u32,
    pub extra: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerState {
    pub life_points: u32,
    pub remaining: DeckCounts,
    pub field: FieldState,
    pub graveyard: ZoneState,
    pub banished: ZoneState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Draw,
    Standby,
    Main1,
    Battle,
    Main2,
    End,
    None,
    Unknown(u32),
}
impl From<u32> for Phase {
    fn from(v: u32) -> Self {
        match v {
            0 => Self::Draw,
            1 => Self::Standby,
            2 => Self::Main1,
            3 => Self::Battle,
            4 => Self::Main2,
            5 => Self::End,
            7 => Self::None,
            n => Self::Unknown(n),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BattleStep {
    None,
    Start,
    Battle,
    Damage,
    End,
    Unknown(u32),
}
impl From<u32> for BattleStep {
    fn from(v: u32) -> Self {
        match v {
            0 => Self::None,
            1 => Self::Start,
            2 => Self::Battle,
            3 => Self::Damage,
            4 => Self::End,
            n => Self::Unknown(n),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuelStatus {
    Playing,
    Ending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub status: DuelStatus,
    pub client_step: i32,
    pub result_code: i32,
    pub finish_code: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestrictionCoverage {
    Partial,
    Unknown,
}

/// A display hint produced by the engine, not a complete rule or prohibition list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedEffectHint {
    pub display_flags: u32,
    pub parameter_format: u8,
    pub parameter: Option<i32>,
    pub source_cid: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictionState {
    pub coverage: RestrictionCoverage,
    pub can_normal_summon_now: Option<bool>,
    pub can_special_summon_now: Option<bool>,
    pub attached_effect_hints: Vec<AppliedEffectHint>,
    pub complete_rule_explanations_available: bool,
    pub note: String,
}

impl Default for RestrictionState {
    fn default() -> Self {
        Self {
            coverage: RestrictionCoverage::Unknown,
            can_normal_summon_now: None,
            can_special_summon_now: None,
            attached_effect_hints: Vec::new(),
            complete_rule_explanations_available: false,
            note: "Complete active self-restrictions cannot be inferred from an empty hint list."
                .into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuelSnapshot {
    #[serde(default)]
    pub session_marker: String,
    pub captured_at_unix_ms: u64,
    pub lifecycle: Lifecycle,
    pub phase: Phase,
    pub battle_step: BattleStep,
    pub damage_step_code: u32,
    pub turn_number: u32,
    pub turn_player: Side,
    pub myself: PlayerState,
    pub opponent: PlayerState,
    pub my_hand: Vec<CardInstance>,
    /// Cards currently in the local player's extra deck, not its initial list.
    /// PrivateToSelf describes access, not a guess about Pendulum face orientation.
    /// Missing data in older serialized snapshots defaults to an empty list;
    /// freshly read snapshots always match `myself.remaining.extra`.
    #[serde(default)]
    pub my_extra_deck: Vec<CardInstance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_chain_selection: Option<PendingChainSelection>,
    pub restrictions: RestrictionState,
    pub read_attempts: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainSelectionKind {
    ChainResponse,
    ActivationWindow,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainCandidate {
    pub index: u16,
    pub controller: Side,
    pub position: u8,
    pub card: CardInstance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingChainSelection {
    pub kind: ChainSelectionKind,
    pub prompt: String,
    pub can_decline: bool,
    pub candidates: Vec<ChainCandidate>,
    pub unavailable_candidate_count: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckEntry {
    pub cid: u16,
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialDeck {
    pub captured_at_unix_ms: u64,
    pub main: Vec<DeckEntry>,
    pub extra: Vec<DeckEntry>,
    pub fingerprint: String,
    pub source: String,
}

/// Initial configuration and live state checked under the same read-consistency guard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateCapture {
    pub initial_deck: InitialDeck,
    pub snapshot: DuelSnapshot,
}

/// Lightweight duel detection. The opaque marker is not a memory address or a deck ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuelPresence {
    pub session_marker: String,
    pub turn_number: u32,
    pub status: DuelStatus,
}
