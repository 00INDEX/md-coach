use crate::memory::{Module, ReadMemory, ReadSet};
use crate::{Error, Result};
use sha2::{Digest, Sha256};

pub const DUEL_SHA256: &str = "97bd4d136e39b0872e4a8a9171632f1f0bd9bb04d69af08e836c56e684d43c44";
pub const ASSEMBLY_SHA256: &str =
    "ca24a284a86dc394f6b0cbeaad455d29e5f6b95fc8db8fc42812b29de3c7620c";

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
                    (0xEA9BC0, 32),
                    (0xEA9CB0, 256),
                    (0x59A300, 512),
                    (0x599D00, 768),
                    (0xEA9D90, 112),
                    (0xEA9700, 128),
                ],
            ),
            (
                "GameAssembly.dll",
                ASSEMBLY_SHA256,
                &[
                    (0x1041DC0, 32),
                    (0x100DF33, 32),
                    (0x4F9829, 32),
                    (0x4F985C, 32),
                    (0xFD9C90, 16),
                    (0xFD9C00, 16),
                    (0xFCDF91, 48),
                    (0xFD5324, 32),
                    (0x697580, 8),   // DuelClient.effectWorker
                    (0x44A530, 8),   // DuelClient.duelHUD
                    (0x445F50, 8),   // DuelHUD.cardSelectionList
                    (0x498A60, 4),   // RunEffectWorker.currentViewType
                    (0x5A1BC0, 8),   // RunEffectWorker.inputting
                    (0x506A60, 8),   // Selector.isActivated
                    (0x10816E0, 8),  // CardSelectionList.isCancelable
                    (0x10816F0, 40), // CardSelectionList closing/opening flags
                    (0x474BB0, 21),  // ListCard.CardId
                    (0x1055030, 80), // CardStatus getters
                    (0x23C5A10, 28), // BitVector32 value extraction
                    (0x107CB8C, 6),  // selection list type
                    (0x107D451, 17), // active display-list replacement
                    (0x10443F0, 16), // Engine.IsOnline
                    (0x10478F0, 19), // CachedParam.Myself
                    (0x1024C82, 34), // per-duel PvpWork allocation / finished flag
                    (0x101EA07, 16), // online turn number
                    (0x101CD37, 16), // online phase
                    (0x10214F7, 17), // online turn player
                    (0x101D99C, 28), // online life points
                    (0x101C738, 59), // online zone counts and array dimensions
                    (0x101E14F, 14), // online Xyz material count
                    (0x101E8DF, 14), // online field top-card index
                    (0x1043621, 46), // position to UID dictionary
                    (0x104368D, 49), // UID to record index dictionary
                    (0x1043881, 19), // record array lookup
                    (0x1ABDEEB, 29), // uint -> ushort dictionary layout
                    (0x1AAE28B, 25), // ushort -> ushort dictionary layout
                    (0x101C5ED, 25), // online CardProp ID
                    (0x101C2ED, 20), // online face visibility
                    (0x10582CC, 27), // InitEngine sets retained own deck configuration
                    (0x103352C, 61), // SysSetDeck forwards configured lists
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
