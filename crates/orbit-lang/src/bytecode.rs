//! Compact `.orbc` bytecode format designed to fit inside one UDP stripe (<= 960 B).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    PushI64 = 1,    // +8 bytes (i64 BE)
    LoadLocal = 2,  // +1 byte (slot)
    StoreLocal = 3, // +1 byte (slot)
    LoadReg = 4,    // +3 bytes (offset, size, signed)
    StoreReg = 5,   // +2 bytes (offset, size)
    PktLen = 6,
    PktIdx = 7,
    PktIsLast = 8,
    PktGet = 9,
    PktSet = 10,
    Add = 11,
    Sub = 12,
    Mul = 13,
    Div = 14,
    Mod = 15,
    Neg = 16,
    Not = 17,
    Eq = 18,
    Ne = 19,
    Lt = 20,
    Le = 21,
    Gt = 22,
    Ge = 23,
    And = 24,
    Or = 25,
    Abs = 26,
    Min = 27,
    Max = 28,
    Jmp = 29,        // +2 bytes (u16 BE target)
    JmpIfFalse = 30, // +2 bytes (u16 BE target)
    CommitStar = 31,
    SortChunk = 32,
    SwapPkt = 33,
    Halt = 34,
    BitAnd = 35,
    BitOr = 36,
    BitXor = 37,
    Shl = 38,
    Shr = 39,
    PushZero = 40,    // 0 bytes (pushes 0)
    PushOne = 41,     // 0 bytes (pushes 1)
    PushI8 = 42,      // +1 byte (i8)
    PushI16 = 43,     // +2 bytes (i16 BE)
    PushI32 = 44,     // +4 bytes (i32 BE)
    IncLocal = 45,    // +1 byte (slot): locals[slot] += 1
    UShr = 46,        // logical (unsigned) right shift
    PktTotal = 47,    // pushes total_chunks
    LoadRegIdx = 48,  // +4 bytes (base_off, elem_sz, len, signed)
    StoreRegIdx = 49, // +3 bytes (base_off, elem_sz, len)
}

/// Compiled `.orbc` image: initial 16-byte `@reg` header followed by bytecode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramImage {
    pub init_regs: [u8; 16],
    pub code: Vec<u8>,
}

impl ProgramImage {
    pub const MAGIC: [u8; 4] = *b"ORBC";

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(22 + self.code.len());
        out.extend_from_slice(&Self::MAGIC);
        out.extend_from_slice(&self.init_regs);
        out.extend_from_slice(&(self.code.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.code);
        out
    }

    pub fn from_bytes(inp: &[u8]) -> Option<Self> {
        if inp.len() < 22 || inp[0..4] != Self::MAGIC {
            return None;
        }
        let mut init_regs = [0u8; 16];
        init_regs.copy_from_slice(&inp[4..20]);
        let clen = u16::from_be_bytes([inp[20], inp[21]]) as usize;
        if inp.len() < 22 + clen {
            return None;
        }
        Some(Self {
            init_regs,
            code: inp[22..22 + clen].to_vec(),
        })
    }
}
