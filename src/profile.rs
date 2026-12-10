use crate::memory::{Module, ReadMemory, ReadSet};
use crate::{Error, Result};
use sha2::{Digest, Sha256};

pub const DUEL_SHA256: &str = "3699498f96d0a6ccbdfe3c2c8d423936132d4c997a7ca325f6d3a759f3b7f997";
pub const ASSEMBLY_SHA256: &str =
    "9248d99205f6a35a53b53076d53e06fa4c353e07052fd41277cab18f370740f6";

// Addresses that move with each game build (Steam build 26285703, files of
// 2026-10-29). Everything else the reader uses is a structure offset that the
// verified code ranges below pin to this build.
/// duel.dll: number of card alias rows, and the table of 6-byte rows.
pub(crate) const DUEL_CARD_COUNT: u64 = 0x1253B4C;
pub(crate) const DUEL_CARD_TABLE: u64 = 0x1253BC8;
/// duel.dll: the duel configuration ("Q": result, finish, decks) and state.
pub(crate) const DUEL_Q: u64 = 0x1253C48;
pub(crate) const DUEL_STATE: u64 = 0x1253C50;
/// GameAssembly.dll: Il2CppClass pointers of DuelClient and Engine.
pub(crate) const DUEL_CLIENT_CLASS: u64 = 0x3D41B68;
pub(crate) const ENGINE_CLASS: u64 = 0x3CAB758;
/// PvpDuelInfo.Pos (zone array); a field added before it in this build.
pub(crate) const PVP_INFO_POS: u64 = 0x58;

type ModuleSpecification = (&'static str, &'static str, &'static [(u64, usize)]);

/// Can only be constructed by verifying the on-disk build and relevant live instructions.
/// No caller-provided offsets or unchecked build fallback are accepted.
pub struct VerifiedProfile {
    pub(crate) duel: u64,
    pub(crate) assembly: u64,
    code: Vec<(u64, Vec<u8>)>,
}

impl VerifiedProfile {
    pub fn verify<M: ReadMemory>(memory: &M, modules: &[Module]) -> Result<Self> {
        let mut code = Vec::new();
        let mut bases = Vec::new();
        let specifications: [ModuleSpecification; 2] = [
            (
                "duel.dll",
                DUEL_SHA256,
                &[
                    (0xEED350, 0x8E), // Q+0x330/0x334 result/finish; state+0x3C08..0x3C24 turn, phase, steps
                    (0xEED410, 0x1F), // player block stride 0xDDC (LP)
                    (0xEED110, 0x81), // card alias count, table and 6-byte rows
                    (0xEED430, 0x61), // state+0x1BEC unique-id table
                    (0x5B5AB0, 0x3E), // zone slot stride 0x1C, card count +0x5C
                    (0x5B54B0, 0x3D), // zone unique id +0x5E
                    (0x5B5600, 0x39), // zone face +0x63
                    (0xEECD50, 0xCF), // Q deck lists: player stride 0xC0, +0x2C/+0x34/+0x38/+0xCE
                    (0x2BF10, 0x1B0), // hand/graveyard/banished lists +0x1E6/+0x7FE/+0xA56
                ],
            ),
            (
                "GameAssembly.dll",
                ASSEMBLY_SHA256,
                &[
                    (0x10B3C9A, 29),   // DuelClient class -> statics[0] instance -> m_Step +0x1C4
                    (0x10B9930, 8),    // DuelClient.get_step
                    (0x10B98A0, 9),    // DuelClient.get_IsEngineInitialized +0x1F8
                    (0x111C1B0, 0x7B), // Engine.get_IsOnline: class, statics+8, isOnlineMode +0xC9
                    (0x7324D0, 8),     // DuelClient.effectWorker
                    (0x4870C0, 8),     // DuelClient.duelHUD
                    (0x4C9F10, 8),     // DuelHUD.cardSelectionList
                    (0x51C030, 4),     // RunEffectWorker.currentViewType
                    (0x628570, 8),     // RunEffectWorker.inputting
                    (0x5A6650, 8),     // Selector.isActivated
                    (0x4B3C90, 8),     // CardSelectionList.isCancelable
                    (0x4B3CA0, 0x38),  // CardSelectionList closing/open/opening flags
                    (0x4F8810, 21),    // ListCard.CardId
                    (0x466EF0, 0x50),  // CardStatus getters
                    (0x2537980, 28),   // BitVector32 section value extraction
                    (0x4AF06C, 6),     // selection list type
                    (0x4AF932, 17),    // active display-list replacement
                    (0x466B70, 19),    // CachedParam.Myself
                    (0x10FC7A2, 34),   // per-duel PvpWork allocation / finished flag
                    (0x10F63E7, 16),   // online turn number
                    (0x10F4717, 16),   // online phase
                    (0x10F9017, 17),   // online turn player
                    (0x10F537C, 31),   // online life points
                    (0x10F4118, 59),   // online zone array (Pos +0x58) and dimensions
                    (0x10F5B2F, 14),   // online Xyz material count
                    (0x10F62BF, 14),   // online field top-card index
                    (0x111B3E1, 47),   // position to UID dictionary
                    (0x111B44D, 49),   // UID to record index dictionary
                    (0x1C2B08B, 29),   // uint -> ushort dictionary layout
                    (0x1C18FBB, 25),   // ushort -> ushort dictionary layout
                    (0x111B641, 19),   // record array lookup
                    (0x10F3FCD, 26),   // online CardProp ID
                    (0x10F3CCD, 20),   // online face visibility
                    (0x46A0AB, 27),    // InitEngine sets retained own deck configuration
                    (0x110B16C, 61),   // SysSetDeck forwards configured lists
                ],
            ),
        ];
        for (name, hash, ranges) in specifications {
            let module = modules
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(name))
                .ok_or(Error::ProcessUnavailable)?;
            let disk = std::fs::read(&module.path)?;
            if format!("{:x}", Sha256::digest(&disk)) != hash {
                return Err(Error::UnsupportedBuild {
                    module: name.into(),
                });
            }
            for &(rva, len) in ranges {
                if rva
                    .checked_add(len as u64)
                    .is_none_or(|end| end > module.size)
                {
                    return Err(Error::InvalidData("module range"));
                }
                let expected = pe_bytes(&disk, rva, len)?.to_vec();
                let address = module
                    .base
                    .checked_add(rva)
                    .ok_or(Error::InvalidData("module address"))?;
                let mut live = vec![0; len];
                memory.read_exact(address, &mut live)?;
                if live != expected {
                    return Err(Error::UnsupportedBuild {
                        module: name.into(),
                    });
                }
                code.push((address, expected));
            }
            bases.push(module.base);
        }
        Ok(Self {
            duel: bases[0],
            assembly: bases[1],
            code,
        })
    }

    pub(crate) fn check<M: ReadMemory>(&self, reads: &mut ReadSet<M>) -> Result<()> {
        for (address, bytes) in &self.code {
            if reads.bytes(*address, bytes.len())? != *bytes {
                return Err(Error::UnsupportedBuild {
                    module: "live instructions".into(),
                });
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fixture(duel: u64, assembly: u64) -> Self {
        Self {
            duel,
            assembly,
            code: Vec::new(),
        }
    }
}

fn pe_bytes(file: &[u8], rva: u64, len: usize) -> Result<&[u8]> {
    let u16at = |at: usize| -> Result<u16> {
        Ok(u16::from_le_bytes(
            file.get(at..at + 2)
                .ok_or(Error::InvalidData("PE header"))?
                .try_into()
                .unwrap(),
        ))
    };
    let u32at = |at: usize| -> Result<u32> {
        Ok(u32::from_le_bytes(
            file.get(at..at + 4)
                .ok_or(Error::InvalidData("PE header"))?
                .try_into()
                .unwrap(),
        ))
    };
    let pe = u32at(0x3C)? as usize;
    if file.get(pe..pe + 4) != Some(b"PE\0\0") {
        return Err(Error::InvalidData("PE signature"));
    }
    let count = u16at(pe + 6)? as usize;
    let optional_len = u16at(pe + 20)? as usize;
    let section_start = pe + 24 + optional_len;
    for index in 0..count.min(96) {
        let section = section_start + index * 40;
        let virtual_address = u32at(section + 12)? as u64;
        let raw_size = u32at(section + 16)? as u64;
        let raw_offset = u32at(section + 20)? as u64;
        if rva >= virtual_address
            && rva
                .checked_add(len as u64)
                .is_some_and(|end| end <= virtual_address + raw_size)
        {
            let start = usize::try_from(raw_offset + rva - virtual_address)
                .map_err(|_| Error::InvalidData("PE range"))?;
            return file
                .get(start..start + len)
                .ok_or(Error::InvalidData("PE range"));
        }
    }
    Err(Error::InvalidData("PE RVA not backed by file"))
}
