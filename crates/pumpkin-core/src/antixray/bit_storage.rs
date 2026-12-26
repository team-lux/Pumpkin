//! Bit-level cursor over a packed block-state array.
//!
//! Minecraft packs palette indices into `i64`s, least significant entry first, and writes
//! those longs big-endian. This mirrors Paper's `BitStorageReader`/`BitStorageWriter` so the
//! obfuscation pass can rewrite entries in place without unpacking a whole section.

pub(super) struct BitStorage<'a> {
    buffer: &'a mut [u8],
    reader_bits: u32,
    reader_mask: u64,
    reader_long_index: usize,
    reader_bit_index: u32,
    reader_current: u64,
    writer_bits: u32,
    writer_mask: u64,
    writer_long_index: usize,
    writer_bit_index: u32,
    writer_current: u64,
    writer_dirty: bool,
    /// Position of the next entry in the current layer, `z * 16 + x`.
    cursor: usize,
    /// Entries the sweep replaced in the current layer.
    written: [u64; 4],
}

impl<'a> BitStorage<'a> {
    pub(super) const fn new(buffer: &'a mut [u8]) -> Self {
        Self {
            buffer,
            reader_bits: 0,
            reader_mask: 0,
            reader_long_index: 0,
            reader_bit_index: 0,
            reader_current: 0,
            writer_bits: 0,
            writer_mask: 0,
            writer_long_index: 0,
            writer_bit_index: 0,
            writer_current: 0,
            writer_dirty: false,
            cursor: 0,
            written: [0; 4],
        }
    }

    pub(super) const fn set_reader_bits(&mut self, bits: u32) {
        self.reader_bits = bits;
        self.reader_mask = if bits == 0 { 0 } else { (1u64 << bits) - 1 };
    }

    pub(super) fn set_reader_index(&mut self, index: usize) {
        self.reader_long_index = index;
        self.reader_bit_index = 0;
        self.reader_current = read_long(self.buffer, index);
    }

    pub(super) fn read(&mut self) -> u32 {
        // A zero-bit storage is read for its boundary side effects only.
        if self.reader_bits == 0 {
            return 0;
        }
        if self.reader_bit_index + self.reader_bits > 64 {
            self.reader_bit_index = 0;
            self.reader_long_index += 8;
            self.reader_current = read_long(self.buffer, self.reader_long_index);
        }
        let value = ((self.reader_current >> self.reader_bit_index) & self.reader_mask) as u32;
        self.reader_bit_index += self.reader_bits;
        value
    }

    pub(super) const fn set_writer_bits(&mut self, bits: u32) {
        self.writer_bits = bits;
        self.writer_mask = if bits == 0 { 0 } else { (1u64 << bits) - 1 };
    }

    pub(super) fn set_writer_index(&mut self, index: usize) {
        self.writer_long_index = index;
        self.writer_bit_index = 0;
        self.writer_current = read_long(self.buffer, index);
        self.writer_dirty = false;
    }

    /// Starts a new layer, resetting the position bookkeeping.
    pub(super) fn start_layer(&mut self) {
        self.cursor = 0;
        self.written = [0; 4];
    }

    /// Entry positions replaced since [`Self::start_layer`].
    pub(super) fn written(&self) -> [u64; 4] {
        self.written
    }

    pub(super) fn write(&mut self, value: u32) {
        self.written[self.cursor / 64] |= 1 << (self.cursor % 64);
        self.cursor += 1;
        if self.writer_bit_index + self.writer_bits > 64 {
            self.flush();
            self.writer_bit_index = 0;
            self.writer_long_index += 8;
            self.writer_current = read_long(self.buffer, self.writer_long_index);
        }
        self.writer_current = self.writer_current & !(self.writer_mask << self.writer_bit_index)
            | (u64::from(value) & self.writer_mask) << self.writer_bit_index;
        self.writer_dirty = true;
        self.writer_bit_index += self.writer_bits;
    }

    pub(super) fn skip(&mut self) {
        self.cursor += 1;
        self.writer_bit_index += self.writer_bits;
        if self.writer_bit_index > 64 {
            self.flush();
            self.writer_bit_index = self.writer_bits;
            self.writer_long_index += 8;
            self.writer_current = read_long(self.buffer, self.writer_long_index);
        }
    }

    pub(super) fn flush(&mut self) {
        if self.writer_dirty && self.buffer.len() > self.writer_long_index + 7 {
            let bytes = self.writer_current.to_be_bytes();
            self.buffer[self.writer_long_index..self.writer_long_index + 8].copy_from_slice(&bytes);
        }
    }
}

fn read_long(buffer: &[u8], index: usize) -> u64 {
    if buffer.len() <= index + 7 {
        return 0;
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&buffer[index..index + 8]);
    u64::from_be_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::BitStorage;

    #[test]
    fn entries_round_trip_across_long_boundaries() {
        let mut buffer = [0u8; 16];
        let mut storage = BitStorage::new(&mut buffer);
        storage.set_writer_bits(5);
        storage.set_writer_index(0);
        for value in 0..16u32 {
            storage.write(value);
        }
        storage.flush();

        storage.set_reader_bits(5);
        storage.set_reader_index(0);
        for value in 0..16u32 {
            assert_eq!(storage.read(), value);
        }
    }
}
