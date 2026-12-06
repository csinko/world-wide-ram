//! Ocean-hosted HTTP ROM (Ring 2) and 1994 Guestbook (Ring 3) stripe formats.
//!
//! Both structures are fixed-size and zero-allocation so `orbit-alu` can
//! reconstruct, update, and re-emit them strictly on the stack.

pub const ASSET_INDEX_HTML: u8 = 0;
pub const ASSET_RFC: u8 = 1;
pub const ASSET_MAN: u8 = 2;
pub const ASSET_PLAY_HTML: u8 = 3;

pub const WEB_ENC_RAW: u8 = 0;
pub const WEB_ENC_GZIP: u8 = 1;
pub const WEB_ENC_BROTLI: u8 = 2;

pub const WEB_CHUNK_MAX_DATA: usize = 2024;
pub const WEB_CHUNK_HDR_SIZE: usize = 24;

/// One chunk of an ocean-hosted HTTP asset carried inside a Ring 2 stripe.
///
/// Layout (up to 2,048 bytes, fills one 2,048-byte RS stripe with zero wasted padding):
/// ```text
///  0..4    magic ("WEB0")
///  4       asset_id (0 = index.html, 1 = RFC-0001.txt, 2 = orbit.1, 3 = play.html)
///  5       chunk_idx
///  6       total_chunks
///  7       encoding (0 = raw, 1 = gzip, 2 = brotli)
///  8..10   data_len (u16 BE, <= 2024)
///  10..14  total_len (u32 BE)
///  14..16  reserved
///  16..24  visitor_hits (u64 BE, authoritative on asset 0 chunk 0)
///  24..    asset chunk bytes
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebAssetChunk {
    pub asset_id: u8,
    pub chunk_idx: u8,
    pub total_chunks: u8,
    pub encoding: u8,
    pub data_len: u16,
    pub total_len: u32,
    pub visitor_hits: u64,
    pub data: [u8; WEB_CHUNK_MAX_DATA],
}

impl WebAssetChunk {
    pub const MAGIC: [u8; 4] = *b"WEB0";

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let dlen = self.data_len as usize;
        if dlen > WEB_CHUNK_MAX_DATA || out.len() < WEB_CHUNK_HDR_SIZE + dlen {
            return None;
        }
        out[0..4].copy_from_slice(&Self::MAGIC);
        out[4] = self.asset_id;
        out[5] = self.chunk_idx;
        out[6] = self.total_chunks;
        out[7] = self.encoding;
        out[8..10].copy_from_slice(&self.data_len.to_be_bytes());
        out[10..14].copy_from_slice(&self.total_len.to_be_bytes());
        out[14..16].copy_from_slice(&[0u8; 2]);
        out[16..24].copy_from_slice(&self.visitor_hits.to_be_bytes());
        out[24..24 + dlen].copy_from_slice(&self.data[..dlen]);
        Some(WEB_CHUNK_HDR_SIZE + dlen)
    }

    pub fn decode(inp: &[u8]) -> Option<Self> {
        if inp.len() < WEB_CHUNK_HDR_SIZE || inp[0..4] != Self::MAGIC {
            return None;
        }
        let data_len = u16::from_be_bytes([inp[8], inp[9]]);
        let dlen = data_len as usize;
        if dlen > WEB_CHUNK_MAX_DATA || inp.len() < WEB_CHUNK_HDR_SIZE + dlen {
            return None;
        }
        let mut data = [0u8; WEB_CHUNK_MAX_DATA];
        data[..dlen].copy_from_slice(&inp[24..24 + dlen]);
        Some(Self {
            asset_id: inp[4],
            chunk_idx: inp[5],
            total_chunks: inp[6],
            encoding: inp[7],
            data_len,
            total_len: u32::from_be_bytes([inp[10], inp[11], inp[12], inp[13]]),
            visitor_hits: u64::from_be_bytes(inp[16..24].try_into().ok()?),
            data,
        })
    }
}

pub const GUESTBOOK_MAX_ENTRIES: usize = 16;
pub const GUESTBOOK_NAME_MAX: usize = 12;
pub const GUESTBOOK_MSG_MAX: usize = 32;
pub const GUESTBOOK_ENTRY_SIZE: usize = 64;
pub const GUESTBOOK_STRIPE_SIZE: usize = 16 + GUESTBOOK_MAX_ENTRIES * GUESTBOOK_ENTRY_SIZE; // 1040 B

/// Single 64-byte guestbook signature (strictly short ASCII).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestbookEntry {
    pub ts_ms: u64,
    pub lap_signed: u64,
    pub name_len: u8,
    pub msg_len: u8,
    pub name: [u8; GUESTBOOK_NAME_MAX],
    pub msg: [u8; GUESTBOOK_MSG_MAX],
}

impl Default for GuestbookEntry {
    fn default() -> Self {
        Self {
            ts_ms: 0,
            lap_signed: 0,
            name_len: 0,
            msg_len: 0,
            name: [0u8; GUESTBOOK_NAME_MAX],
            msg: [0u8; GUESTBOOK_MSG_MAX],
        }
    }
}

impl GuestbookEntry {
    pub fn sanitized(ts_ms: u64, lap_signed: u64, raw_name: &[u8], raw_msg: &[u8]) -> Option<Self> {
        let mut name = [0u8; GUESTBOOK_NAME_MAX];
        let mut nlen = 0usize;
        for &b in raw_name {
            if nlen >= GUESTBOOK_NAME_MAX {
                break;
            }
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                name[nlen] = b;
                nlen += 1;
            }
        }

        let mut msg = [0u8; GUESTBOOK_MSG_MAX];
        let mut mlen = 0usize;
        for &b in raw_msg {
            if mlen >= GUESTBOOK_MSG_MAX {
                break;
            }
            // Allow printable ASCII except HTML/JSON control characters.
            if (0x20..=0x7E).contains(&b) && !matches!(b, b'<' | b'>' | b'"' | b'\'' | b'\\') {
                msg[mlen] = b;
                mlen += 1;
            }
        }

        // Trim leading/trailing spaces on message.
        while mlen > 0 && msg[mlen - 1] == b' ' {
            mlen -= 1;
        }
        if nlen == 0 || mlen == 0 {
            return None;
        }

        Some(Self {
            ts_ms,
            lap_signed,
            name_len: nlen as u8,
            msg_len: mlen as u8,
            name,
            msg,
        })
    }

    pub fn encode(&self, out: &mut [u8; GUESTBOOK_ENTRY_SIZE]) {
        out.fill(0);
        out[0..8].copy_from_slice(&self.ts_ms.to_be_bytes());
        out[8..16].copy_from_slice(&self.lap_signed.to_be_bytes());
        out[16] = self.name_len;
        out[17] = self.msg_len;
        out[20..32].copy_from_slice(&self.name);
        out[32..64].copy_from_slice(&self.msg);
    }

    pub fn decode(inp: &[u8; GUESTBOOK_ENTRY_SIZE]) -> Self {
        let mut name = [0u8; GUESTBOOK_NAME_MAX];
        let mut msg = [0u8; GUESTBOOK_MSG_MAX];
        name.copy_from_slice(&inp[20..32]);
        msg.copy_from_slice(&inp[32..64]);
        Self {
            ts_ms: u64::from_be_bytes(inp[0..8].try_into().unwrap()),
            lap_signed: u64::from_be_bytes(inp[8..16].try_into().unwrap()),
            name_len: inp[16].min(GUESTBOOK_NAME_MAX as u8),
            msg_len: inp[17].min(GUESTBOOK_MSG_MAX as u8),
            name,
            msg,
        }
    }
}

/// Circular 16-entry guestbook circulating on Ring 3 (1,040 bytes total).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestbookStripe {
    pub total_entries: u32,
    pub head_idx: u8,
    pub count: u8,
    pub entries: [GuestbookEntry; GUESTBOOK_MAX_ENTRIES],
}

impl Default for GuestbookStripe {
    fn default() -> Self {
        Self {
            total_entries: 0,
            head_idx: 0,
            count: 0,
            entries: [GuestbookEntry::default(); GUESTBOOK_MAX_ENTRIES],
        }
    }
}

impl GuestbookStripe {
    pub const MAGIC: [u8; 4] = *b"GBK0";
    pub const COMPACT_MAGIC: [u8; 4] = *b"GBK1";

    pub fn push(&mut self, entry: GuestbookEntry) {
        let slot = (self.head_idx as usize) % GUESTBOOK_MAX_ENTRIES;
        self.entries[slot] = entry;
        self.head_idx = ((slot + 1) % GUESTBOOK_MAX_ENTRIES) as u8;
        if (self.count as usize) < GUESTBOOK_MAX_ENTRIES {
            self.count += 1;
        }
        self.total_entries = self.total_entries.saturating_add(1);
    }

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < GUESTBOOK_STRIPE_SIZE {
            return None;
        }
        out[0..4].copy_from_slice(&Self::MAGIC);
        out[4..8].copy_from_slice(&self.total_entries.to_be_bytes());
        out[8] = self.head_idx;
        out[9] = self.count;
        out[10..16].fill(0);
        for (i, entry) in self.entries.iter().enumerate() {
            let mut ebuf = [0u8; GUESTBOOK_ENTRY_SIZE];
            entry.encode(&mut ebuf);
            let off = 16 + i * GUESTBOOK_ENTRY_SIZE;
            out[off..off + GUESTBOOK_ENTRY_SIZE].copy_from_slice(&ebuf);
        }
        Some(GUESTBOOK_STRIPE_SIZE)
    }

    /// Compact variable-length encoding (`GBK1`): 10 B header + only populated slots,
    /// storing `ts_sec (4 B) + lap_signed (4 B) + name_len (1 B) + msg_len (1 B) + name + msg`.
    /// For 6 entries this is ~180 B instead of 1,040 B (5.8x smaller).
    pub fn encode_compact(&self, out: &mut [u8]) -> Option<usize> {
        let count = (self.count as usize).min(GUESTBOOK_MAX_ENTRIES);
        if out.len() < 10 {
            return None;
        }
        out[0..4].copy_from_slice(&Self::COMPACT_MAGIC);
        out[4..8].copy_from_slice(&self.total_entries.to_be_bytes());
        out[8] = self.head_idx;
        out[9] = count as u8;
        let mut off = 10usize;
        for i in 0..count {
            let e = &self.entries[i];
            let nlen = (e.name_len as usize).min(GUESTBOOK_NAME_MAX);
            let mlen = (e.msg_len as usize).min(GUESTBOOK_MSG_MAX);
            let need = 10 + nlen + mlen;
            if out.len() < off + need {
                return None;
            }
            let ts_sec = (e.ts_ms / 1000).min(u32::MAX as u64) as u32;
            let lap32 = e.lap_signed.min(u32::MAX as u64) as u32;
            out[off..off + 4].copy_from_slice(&ts_sec.to_be_bytes());
            out[off + 4..off + 8].copy_from_slice(&lap32.to_be_bytes());
            out[off + 8] = nlen as u8;
            out[off + 9] = mlen as u8;
            out[off + 10..off + 10 + nlen].copy_from_slice(&e.name[..nlen]);
            out[off + 10 + nlen..off + 10 + nlen + mlen].copy_from_slice(&e.msg[..mlen]);
            off += need;
        }
        Some(off)
    }

    pub fn decode(inp: &[u8]) -> Option<Self> {
        if inp.len() >= 10 && inp[0..4] == Self::COMPACT_MAGIC {
            let total_entries = u32::from_be_bytes(inp[4..8].try_into().ok()?);
            let head_idx = inp[8];
            let count = inp[9].min(GUESTBOOK_MAX_ENTRIES as u8);
            let mut entries = [GuestbookEntry::default(); GUESTBOOK_MAX_ENTRIES];
            let mut off = 10usize;
            for slot in entries.iter_mut().take(count as usize) {
                if inp.len() < off + 10 {
                    return None;
                }
                let ts_sec = u32::from_be_bytes(inp[off..off + 4].try_into().ok()?) as u64;
                let lap_signed = u32::from_be_bytes(inp[off + 4..off + 8].try_into().ok()?) as u64;
                let nlen = (inp[off + 8] as usize).min(GUESTBOOK_NAME_MAX);
                let mlen = (inp[off + 9] as usize).min(GUESTBOOK_MSG_MAX);
                if inp.len() < off + 10 + nlen + mlen {
                    return None;
                }
                let mut name = [0u8; GUESTBOOK_NAME_MAX];
                let mut msg = [0u8; GUESTBOOK_MSG_MAX];
                name[..nlen].copy_from_slice(&inp[off + 10..off + 10 + nlen]);
                msg[..mlen].copy_from_slice(&inp[off + 10 + nlen..off + 10 + nlen + mlen]);
                *slot = GuestbookEntry {
                    ts_ms: ts_sec * 1000,
                    lap_signed,
                    name_len: nlen as u8,
                    msg_len: mlen as u8,
                    name,
                    msg,
                };
                off += 10 + nlen + mlen;
            }
            return Some(Self {
                total_entries,
                head_idx,
                count,
                entries,
            });
        }
        if inp.len() < GUESTBOOK_STRIPE_SIZE || inp[0..4] != Self::MAGIC {
            return None;
        }
        let mut entries = [GuestbookEntry::default(); GUESTBOOK_MAX_ENTRIES];
        for (i, slot) in entries.iter_mut().enumerate() {
            let off = 16 + i * GUESTBOOK_ENTRY_SIZE;
            let ebuf: &[u8; GUESTBOOK_ENTRY_SIZE] =
                inp[off..off + GUESTBOOK_ENTRY_SIZE].try_into().ok()?;
            *slot = GuestbookEntry::decode(ebuf);
        }
        Some(Self {
            total_entries: u32::from_be_bytes(inp[4..8].try_into().ok()?),
            head_idx: inp[8],
            count: inp[9].min(GUESTBOOK_MAX_ENTRIES as u8),
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_chunk_round_trip() {
        let mut chunk = WebAssetChunk {
            asset_id: ASSET_INDEX_HTML,
            chunk_idx: 2,
            total_chunks: 7,
            encoding: WEB_ENC_BROTLI,
            data_len: 11,
            total_len: 6628,
            visitor_hits: 42,
            data: [0u8; WEB_CHUNK_MAX_DATA],
        };
        chunk.data[..11].copy_from_slice(b"hello_ocean");
        let mut buf = [0u8; 2048];
        let len = chunk.encode(&mut buf).unwrap();
        let dec = WebAssetChunk::decode(&buf[..len]).unwrap();
        assert_eq!(dec.encoding, WEB_ENC_BROTLI);
        assert_eq!(dec.visitor_hits, 42);
        assert_eq!(&dec.data[..11], b"hello_ocean");
    }

    #[test]
    fn guestbook_sanitizes_and_wraps_circularly() {
        let mut gb = GuestbookStripe::default();
        for i in 0..20u32 {
            let e = GuestbookEntry::sanitized(
                1000 + i as u64,
                i as u64,
                b"cam<script>",
                b"hello from iowa <b>hi</b>",
            )
            .unwrap();
            gb.push(e);
        }
        assert_eq!(gb.total_entries, 20);
        assert_eq!(gb.count as usize, GUESTBOOK_MAX_ENTRIES);

        let mut buf = [0u8; 2048];
        let len = gb.encode(&mut buf).unwrap();
        let dec = GuestbookStripe::decode(&buf[..len]).unwrap();
        assert_eq!(dec.total_entries, 20);
        let first = dec.entries[0];
        assert_eq!(&first.name[..first.name_len as usize], b"camscript");
        assert_eq!(
            &first.msg[..first.msg_len as usize],
            b"hello from iowa bhi/b"
        );
    }

    #[test]
    fn guestbook_compact_round_trip_saves_bytes() {
        let mut gb = GuestbookStripe::default();
        for (i, (n, m)) in [
            (&b"orbit"[..], &b"first packet around earth"[..]),
            (&b"cam"[..], &b"hello subsea fiber"[..]),
            (&b"jess"[..], &b"hi from orbit"[..]),
        ]
        .iter()
        .enumerate()
        {
            let e = GuestbookEntry::sanitized(
                1_796_000_000_000 + (i as u64) * 5000,
                100 + i as u64,
                n,
                m,
            )
            .unwrap();
            gb.push(e);
        }
        let mut buf = [0u8; 2048];
        let compact_len = gb.encode_compact(&mut buf).unwrap();
        assert!(compact_len < 130, "expected <130 B, got {compact_len}");
        let dec = GuestbookStripe::decode(&buf[..compact_len]).unwrap();
        assert_eq!(dec.total_entries, 3);
        assert_eq!(dec.count, 3);
        assert_eq!(dec.head_idx, 3);
        assert_eq!(
            &dec.entries[1].name[..dec.entries[1].name_len as usize],
            b"cam"
        );
        assert_eq!(
            &dec.entries[1].msg[..dec.entries[1].msg_len as usize],
            b"hello subsea fiber"
        );
        assert_eq!(dec.entries[1].lap_signed, 101);
        assert_eq!(dec.entries[1].ts_ms, 1_796_000_005_000);
    }
}
