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

    // --- v0.6.0 Planetary Vector, Bitfield, Parsing, Math, Scratch & Superinstructions ---
    BitGet = 50,      // pops (width, bit_off) -> reads 1..=32 bits from pkt byte stream
    BitSet = 51,      // pops (val, width, bit_off) -> writes 1..=32 bits into pkt byte stream
    RegLoad = 52,     // pops (len, pkt_off, reg_off) -> bulk copy pkt -> @reg (<=16 B)
    RegStore = 53,    // pops (len, pkt_off, reg_off) -> bulk copy @reg -> pkt (<=16 B)
    SortRange = 54,   // pops (len, start) -> in-place sort pkt[start..start+len]
    BSearch = 55,     // pops (target, len, start) -> index or -1
    Find = 56,        // pops (val, len, start) -> first index or -1
    Count = 57,       // pops (val, len, start) -> count of matches
    Sum = 58,         // pops (len, start) -> wrapping sum
    Fill = 59,        // pops (val, len, start) -> fill range
    Copy = 60,        // pops (len, src, dst) -> overlap-safe copy within pkt
    Hash = 61,        // pops (len, start) -> FNV-1a 64-bit hash
    ParseInt = 62,    // pops (start) -> parse optional '-' + base-10 ASCII int
    IntEnd = 63,      // pops (start) -> end index of optional '-' + base-10 ASCII int
    PopCnt = 64,      // pops (x) -> count_ones
    Ctz = 65,         // pops (x) -> trailing_zeros
    Clz = 66,         // pops (x) -> leading_zeros
    Gcd = 67,         // pops (b, a) -> Euclidean GCD(|a|, |b|)
    ModPow = 68,      // pops (m, e, b) -> (b^e) mod m via u128
    Clamp = 69,       // pops (hi, lo, x) -> x.clamp(lo, hi)
    ScratchGet = 70,  // pops (idx) -> ephemeral scratch[idx] (0 if OOB)
    ScratchSet = 71,  // pops (val, idx) -> ephemeral scratch[idx] = val
    ScratchFill = 72, // pops (val, len, start) -> fill ephemeral scratch range
    ScratchSort = 73, // pops (len, start) -> sort ephemeral scratch range
    ScratchBSearch = 74, // pops (target, len, start) -> binary search in scratch
    Call = 75,        // +2 B u16 target, +1 B argc, +1 B caller_locals
    Ret = 76,         // pop return value, restore caller frame
    DecLocal = 77,    // +1 byte (slot): locals[slot] -= 1
    AddLocalImm = 78, // +1 byte (slot), +1 byte (i8): locals[slot] += imm
    LoadLocal0 = 79,
    LoadLocal1 = 80,
    LoadLocal2 = 81,
    LoadLocal3 = 82,
    LoadLocal4 = 83,
    LoadLocal5 = 84,
    LoadLocal6 = 85,
    LoadLocal7 = 86,
    StoreLocal0 = 87,
    StoreLocal1 = 88,
    StoreLocal2 = 89,
    StoreLocal3 = 90,
    StoreLocal4 = 91,
    StoreLocal5 = 92,
    StoreLocal6 = 93,
    StoreLocal7 = 94,
    LoadPktLocal = 95,   // +1 byte (slot): push pkt[locals[slot]]
    JmpIfGe = 96,        // +2 B u16: pop b, a; jump if a >= b
    JmpIfGt = 97,        // +2 B u16: pop b, a; jump if a > b
    JmpIfLe = 98,        // +2 B u16: pop b, a; jump if a <= b
    JmpIfLt = 99,        // +2 B u16: pop b, a; jump if a < b
    JmpIfNe = 100,       // +2 B u16: pop b, a; jump if a != b
    JmpIfEq = 101,       // +2 B u16: pop b, a; jump if a == b
    JmpIfTrue = 102,     // +2 B u16: pop a; jump if a != 0
    ScratchBitGet = 103, // pops (bit) -> 1 bit from 65,536-bit ephemeral scratch bitset
    ScratchBitSet = 104, // pops (val, bit) -> write 1 bit into 65,536-bit ephemeral scratch bitset
    Pop = 105,           // discard top of stack

    // --- v0.7.0 Atomic AoC Co-Processor & Bytecode Compression ISA ---
    ScratchBfs = 106, // pops (goal, start, h, w) -> 4-nbr BFS shortest dist on sbit walls (-1 unreachable; goal<0 => reachable count)
    ScratchFlood = 107, // pops (start, h, w) -> flood-fill sbit region, flip bits, return (area << 32) | perimeter
    ScratchNbr4 = 108,  // pops (c, r, h, w) -> live 4-neighbor count in sbit
    ScratchNbr8 = 109,  // pops (c, r, h, w) -> live 8-neighbor count in sbit
    ScratchLifeStep = 110, // pops (survive_mask, birth_mask, h, w) -> 1 atomic CA step on sbit, returns changed count
    HeapPush = 111, // pops (val, len, base) -> min-heap push in scratch[base..], returns len+1
    HeapPop = 112,  // pops (len, base) -> min-heap pop in scratch[base..base+len], returns min val
    DsuInit = 113,  // pops (n, base) -> scratch[base..base+n] = -1
    DsuFind = 114,  // pops (x, base) -> path-compressed root
    DsuUnion = 115, // pops (b, a, base) -> union-by-size, returns 1 if merged else 0
    ParseAllInts = 116, // pops (len, start, dst_scratch) -> extract all signed ints from pkt into scratch, returns count
    FindSeq = 117, // pops (s_len, s_off, len, start) -> find scratch pattern in pkt, returns index or -1
    PackBits = 118, // pops (match_val) -> pack ASCII grid in pkt into sbit, returns (cells << 16) | width
    ISqrt = 119,    // pops (x) -> floor(sqrt(x))
    Lcm = 120,      // pops (b, a) -> overflow-safe LCM(|a|, |b|)
    ModInv = 121,   // pops (m, a) -> modular inverse a^-1 mod m (-1 if not coprime)
    MulMod = 122,   // pops (m, b, a) -> u128 (a * b) % m
    BitRev = 123,   // pops (bits, x) -> reverse low `bits` of x
    MinRange = 124, // pops (len, start) -> min element in pkt[start..start+len]
    MaxRange = 125, // pops (len, start) -> max element in pkt[start..start+len]
    LoadLocal8 = 126,
    LoadLocal9 = 127,
    LoadLocal10 = 128,
    LoadLocal11 = 129,
    LoadLocal12 = 130,
    LoadLocal13 = 131,
    LoadLocal14 = 132,
    LoadLocal15 = 133,
    StoreLocal8 = 134,
    StoreLocal9 = 135,
    StoreLocal10 = 136,
    StoreLocal11 = 137,
    StoreLocal12 = 138,
    StoreLocal13 = 139,
    StoreLocal14 = 140,
    StoreLocal15 = 141,
    LoadRegFast = 142,  // +1 B: off(4b) | size_code(2b) | signed(1b)
    StoreRegFast = 143, // +1 B: off(4b) | size_code(2b)
    PushU16 = 144,      // +2 B u16 (0..=65535)
    Push2 = 145,
    Push3 = 146,
    Push4 = 147,
    Push5 = 148,
    Push6 = 149,
    Push7 = 150,
    Push8 = 151,
    JmpBack = 152,          // +1 B u8: pc -= offset (2 B loop back-edge!)
    LoadScratchLocal = 153, // +1 B slot: push scratch[locals[slot]]
    ScratchBitCount = 154,  // pops (len_bits, start_bit) -> popcount of sbit slice (64 bits/iter!)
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
