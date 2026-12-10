//! What the controller needs from the running game, behind two small traits.
//! The Windows implementation finds the game window and reads it with
//! `DuelReader`; tests replace it with scripted duels, so the controller's
//! main loop can be exercised without a game.

use crate::{memory::ReadMemory, DuelPresence, DuelReader, DuelSnapshot, Result, StateCapture};
use std::collections::BTreeMap;

/// One attached game process.
pub trait DuelSource {
    /// Lightweight duel detection.
    fn presence(&self) -> Result<DuelPresence>;
    /// The current public state.
    fn snapshot(&self) -> Result<DuelSnapshot>;
    /// The initial deck together with a consistent first snapshot.
    fn capture(&self) -> Result<StateCapture>;
    /// Card id aliases defined by the running client.
    fn card_aliases(&self) -> Result<BTreeMap<u16, u16>>;
}

/// Finding and attaching to the game.
pub trait GameSource: Send {
    /// The process id of the game when its client window is found.
    fn find_game(&mut self) -> Option<u32>;
    /// Whether a game process runs, even without a visible window.
    fn is_running(&mut self) -> bool;
    fn attach(&mut self, pid: u32) -> Result<Box<dyn DuelSource>>;
}

impl<M: ReadMemory> DuelSource for DuelReader<M> {
    fn presence(&self) -> Result<DuelPresence> {
        DuelReader::presence(self)
    }
    fn snapshot(&self) -> Result<DuelSnapshot> {
        DuelReader::snapshot(self)
    }
    fn capture(&self) -> Result<StateCapture> {
        DuelReader::capture(self)
    }
    fn card_aliases(&self) -> Result<BTreeMap<u16, u16>> {
        DuelReader::card_aliases(self)
    }
}

/// The real game on this machine.
pub struct WindowsGame;

impl GameSource for WindowsGame {
    fn find_game(&mut self) -> Option<u32> {
        super::platform::find_game().map(|(pid, _window)| pid)
    }
    fn is_running(&mut self) -> bool {
        super::platform::is_game_running()
    }
    fn attach(&mut self, pid: u32) -> Result<Box<dyn DuelSource>> {
        Ok(Box::new(DuelReader::attach(pid)?))
    }
}
