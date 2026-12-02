//! Content-defined chunking with bup's rolling checksum, as used by Perkeep
//! (`pkg/rollsum`). Chunk boundaries depend only on nearby bytes, so an edit
//! in a large file changes the chunks around it and leaves the rest shared.

const WINDOW: usize = 64;
const CHAR_OFFSET: u32 = 31;

/// Chunks are at least this big, except the last one in a file.
pub const MIN_CHUNK: usize = 64 << 10;
/// Chunks never exceed this, matching Perkeep's 1 MiB blob size limit.
pub const MAX_CHUNK: usize = 1 << 20;
/// Split when the low bits of the checksum are all ones: past `MIN_CHUNK`,
/// a boundary comes every 2^SPLIT_BITS bytes on average.
const SPLIT_BITS: u32 = 17;

pub struct RollSum {
    s1: u32,
    s2: u32,
    window: [u8; WINDOW],
    wofs: usize,
}

impl Default for RollSum {
    fn default() -> Self {
        RollSum {
            s1: WINDOW as u32 * CHAR_OFFSET,
            s2: WINDOW as u32 * (WINDOW as u32 - 1) * CHAR_OFFSET,
            window: [0; WINDOW],
            wofs: 0,
        }
    }
}

impl RollSum {
    pub fn roll(&mut self, add: u8) {
        let drop = self.window[self.wofs] as u32;
        self.s1 = self.s1.wrapping_add(add as u32).wrapping_sub(drop);
        self.s2 = self
            .s2
            .wrapping_add(self.s1)
            .wrapping_sub(WINDOW as u32 * (drop + CHAR_OFFSET));
        self.window[self.wofs] = add;
        self.wofs = (self.wofs + 1) % WINDOW;
    }

    pub fn on_split(&self) -> bool {
        let mask = (1 << SPLIT_BITS) - 1;
        self.s2 & mask == mask
    }
}

/// Splits a byte stream into chunks fed in arbitrary pieces.
#[derive(Default)]
pub struct Chunker {
    rs: RollSum,
    buf: Vec<u8>,
}

impl Chunker {
    /// Feeds bytes and returns the chunks completed by them.
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &b in data {
            self.buf.push(b);
            self.rs.roll(b);
            let n = self.buf.len();
            if n >= MAX_CHUNK || (n >= MIN_CHUNK && self.rs.on_split()) {
                out.push(std::mem::take(&mut self.buf));
            }
        }
        out
    }

    /// Returns the final partial chunk, if any.
    pub fn finish(self) -> Option<Vec<u8>> {
        (!self.buf.is_empty()).then_some(self.buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(data: &[u8]) -> Vec<Vec<u8>> {
        let mut c = Chunker::default();
        // Feed in uneven pieces: boundaries must not depend on them.
        let mut out: Vec<_> = data.chunks(7919).flat_map(|p| c.push(p)).collect();
        out.extend(c.finish());
        out
    }

    fn pseudo_random(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn boundaries_are_content_defined() {
        let data = pseudo_random(4 << 20, 1);
        let a = chunks(&data);
        assert!(a.len() > 4, "{} chunks", a.len());
        assert!(a.iter().all(|c| c.len() <= MAX_CHUNK));
        assert!(a[..a.len() - 1].iter().all(|c| c.len() >= MIN_CHUNK));
        assert_eq!(a.concat(), data);

        // Inserting bytes near the start only disturbs the first chunks.
        let mut edited = data[..1000].to_vec();
        edited.extend_from_slice(b"inserted");
        edited.extend_from_slice(&data[1000..]);
        let b = chunks(&edited);
        let shared = a.iter().filter(|c| b.contains(c)).count();
        assert!(shared >= a.len() - 2, "{shared} of {} chunks shared", a.len());
    }
}
