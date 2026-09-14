use crate::{Error, Result};
use std::path::PathBuf;

/// Implementations must not log raw buffers: occupancy words may contain hidden IDs.
/// The production Windows implementation requests query and read permissions only.
pub trait ReadMemory {
    fn read_exact(&self, address: u64, output: &mut [u8]) -> Result<()>;
}

#[derive(Clone, Debug)]
pub struct Module {
    pub name: String,
    pub path: PathBuf,
    pub base: u64,
    pub size: u64,
}

pub(crate) struct ReadSet<'a, M: ReadMemory> {
    memory: &'a M,
    // Deliberately private, with no Debug/Serialize implementation.
    guards: Vec<(u64, Vec<u8>)>,
}

impl<'a, M: ReadMemory> ReadSet<'a, M> {
    pub fn new(memory: &'a M) -> Self {
        Self {
            memory,
            guards: Vec::new(),
        }
    }
    pub fn bytes(&mut self, address: u64, len: usize) -> Result<Vec<u8>> {
        if address < 0x10000 || len > 65536 || self.guards.len() >= 8192 {
            return Err(Error::InvalidData("read bound exceeded"));
        }
        address
            .checked_add(len as u64)
            .ok_or(Error::InvalidData("address overflow"))?;
        let mut data = vec![0; len];
        self.memory.read_exact(address, &mut data)?;
        self.guards.push((address, data.clone()));
        Ok(data)
    }
    pub fn u8(&mut self, a: u64) -> Result<u8> {
        Ok(self.bytes(a, 1)?[0])
    }
    pub fn u16(&mut self, a: u64) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(a, 2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self, a: u64) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(a, 4)?.try_into().unwrap()))
    }
    pub fn i32(&mut self, a: u64) -> Result<i32> {
        Ok(i32::from_le_bytes(self.bytes(a, 4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self, a: u64) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(a, 8)?.try_into().unwrap()))
    }
    pub fn pointer(&mut self, a: u64) -> Result<u64> {
        let p = self.u64(a)?;
        if !(0x10000..0x0000_8000_0000_0000).contains(&p) {
            return Err(Error::InvalidData("uninitialized pointer"));
        }
        Ok(p)
    }
    pub fn validate(&self) -> Result<()> {
        // Two passes reduce race windows. This is not a process-freezing atomic snapshot.
        for _ in 0..2 {
            for (address, original) in &self.guards {
                let mut current = vec![0; original.len()];
                self.memory.read_exact(*address, &mut current)?;
                if &current != original {
                    return Err(Error::UnstableSnapshot);
                }
            }
        }
        Ok(())
    }
}

impl<M: ReadMemory> Drop for ReadSet<'_, M> {
    fn drop(&mut self) {
        for (_, bytes) in &mut self.guards {
            bytes.fill(0);
        }
    }
}
