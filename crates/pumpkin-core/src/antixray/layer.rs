//! Layer sweep and randomized preset choice for anti-xray.
//!
//! Ports Paper's `obfuscateLayer` and its `LayeredIntSupplier` random source.

use super::EngineMode;
use super::bit_storage::BitStorage;

const SECTION_SIZE: usize = 16;

/// Visibility masks for the current layer, the layer below and the one below that.
pub(super) struct LayerSweeper {
    pub(super) current: [[bool; SECTION_SIZE]; SECTION_SIZE],
    pub(super) next: [[bool; SECTION_SIZE]; SECTION_SIZE],
    next_next: [[bool; SECTION_SIZE]; SECTION_SIZE],
    pub(super) force_solid_zero: bool,
}

impl LayerSweeper {
    pub(super) const fn new() -> Self {
        Self {
            current: [[false; SECTION_SIZE]; SECTION_SIZE],
            next: [[false; SECTION_SIZE]; SECTION_SIZE],
            next_next: [[false; SECTION_SIZE]; SECTION_SIZE],
            force_solid_zero: false,
        }
    }

    pub(super) const fn rotate(&mut self) {
        std::mem::swap(&mut self.current, &mut self.next);
        std::mem::swap(&mut self.next, &mut self.next_next);
    }

    /// Rewrites one 16x16 layer of the packed buffer in place.
    ///
    /// `solid` and `obfuscate` are palette-local flags; an empty slice means the section uses
    /// the global palette and the matching `*_global` table is indexed by block state id.
    #[expect(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(super) fn obfuscate_layer(
        &mut self,
        y: i32,
        storage: &mut BitStorage<'_>,
        solid: &[bool],
        obfuscate: &[bool],
        preset_bits: &[u32],
        planes: &NeighborPlanes,
        solid_global: &[bool],
        obfuscate_global: &[bool],
        random: &mut LayerRandom,
    ) {
        let force_solid = self.force_solid_zero;

        // First block of the first line.
        let mut bits = storage.read();
        let not_solid = !is_solid(solid, solid_global, bits, force_solid);
        self.next_next[0][0] = not_solid;
        if not_solid {
            storage.skip();
            self.next[0][1] = true;
            self.next[1][0] = true;
        } else if self.current[0][0]
            || planes.is_transparent(2, 0, y, 15, solid_global)
            || planes.is_transparent(0, 15, y, 0, solid_global)
        {
            storage.skip();
        } else {
            storage.write(preset_bits[random.choose() as usize]);
        }
        if !is_obfuscated(obfuscate, obfuscate_global, bits) {
            self.next[0][0] = true;
        }

        // First line.
        for x in 1..15 {
            bits = storage.read();
            let not_solid = !is_solid(solid, solid_global, bits, force_solid);
            self.next_next[0][x] = not_solid;
            if not_solid {
                storage.skip();
                self.next[0][x - 1] = true;
                self.next[0][x + 1] = true;
                self.next[1][x] = true;
            } else if self.current[0][x] || planes.is_transparent(2, x, y, 15, solid_global) {
                storage.skip();
            } else {
                storage.write(preset_bits[random.choose() as usize]);
            }
            if !is_obfuscated(obfuscate, obfuscate_global, bits) {
                self.next[0][x] = true;
            }
        }

        // Last block of the first line.
        bits = storage.read();
        let not_solid = !is_solid(solid, solid_global, bits, force_solid);
        self.next_next[0][15] = not_solid;
        if not_solid {
            storage.skip();
            self.next[0][14] = true;
            self.next[1][15] = true;
        } else if self.current[0][15]
            || planes.is_transparent(2, 15, y, 15, solid_global)
            || planes.is_transparent(1, 0, y, 0, solid_global)
        {
            storage.skip();
        } else {
            storage.write(preset_bits[random.choose() as usize]);
        }
        if !is_obfuscated(obfuscate, obfuscate_global, bits) {
            self.next[0][15] = true;
        }

        // All inner lines.
        for z in 1..15 {
            // First block.
            bits = storage.read();
            let not_solid = !is_solid(solid, solid_global, bits, force_solid);
            self.next_next[z][0] = not_solid;
            if not_solid {
                storage.skip();
                self.next[z][1] = true;
                self.next[z - 1][0] = true;
                self.next[z + 1][0] = true;
            } else if self.current[z][0] || planes.is_transparent(0, 15, y, z, solid_global) {
                storage.skip();
            } else {
                storage.write(preset_bits[random.choose() as usize]);
            }
            if !is_obfuscated(obfuscate, obfuscate_global, bits) {
                self.next[z][0] = true;
            }

            // All inner blocks.
            for x in 1..15 {
                bits = storage.read();
                let not_solid = !is_solid(solid, solid_global, bits, force_solid);
                self.next_next[z][x] = not_solid;
                if not_solid {
                    storage.skip();
                    self.next[z][x - 1] = true;
                    self.next[z][x + 1] = true;
                    self.next[z - 1][x] = true;
                    self.next[z + 1][x] = true;
                } else if self.current[z][x] {
                    storage.skip();
                } else {
                    storage.write(preset_bits[random.choose() as usize]);
                }
                if !is_obfuscated(obfuscate, obfuscate_global, bits) {
                    self.next[z][x] = true;
                }
            }

            // Last block.
            bits = storage.read();
            let not_solid = !is_solid(solid, solid_global, bits, force_solid);
            self.next_next[z][15] = not_solid;
            if not_solid {
                storage.skip();
                self.next[z][14] = true;
                self.next[z - 1][15] = true;
                self.next[z + 1][15] = true;
            } else if self.current[z][15] || planes.is_transparent(1, 0, y, z, solid_global) {
                storage.skip();
            } else {
                storage.write(preset_bits[random.choose() as usize]);
            }
            if !is_obfuscated(obfuscate, obfuscate_global, bits) {
                self.next[z][15] = true;
            }
        }

        // First block of the last line.
        bits = storage.read();
        let not_solid = !is_solid(solid, solid_global, bits, force_solid);
        self.next_next[15][0] = not_solid;
        if not_solid {
            storage.skip();
            self.next[15][1] = true;
            self.next[14][0] = true;
        } else if self.current[15][0]
            || planes.is_transparent(3, 0, y, 0, solid_global)
            || planes.is_transparent(0, 15, y, 15, solid_global)
        {
            storage.skip();
        } else {
            storage.write(preset_bits[random.choose() as usize]);
        }
        if !is_obfuscated(obfuscate, obfuscate_global, bits) {
            self.next[15][0] = true;
        }

        // Last line.
        for x in 1..15 {
            bits = storage.read();
            let not_solid = !is_solid(solid, solid_global, bits, force_solid);
            self.next_next[15][x] = not_solid;
            if not_solid {
                storage.skip();
                self.next[15][x - 1] = true;
                self.next[15][x + 1] = true;
                self.next[14][x] = true;
            } else if self.current[15][x] || planes.is_transparent(3, x, y, 0, solid_global) {
                storage.skip();
            } else {
                storage.write(preset_bits[random.choose() as usize]);
            }
            if !is_obfuscated(obfuscate, obfuscate_global, bits) {
                self.next[15][x] = true;
            }
        }

        // Last block of the last line.
        bits = storage.read();
        let not_solid = !is_solid(solid, solid_global, bits, force_solid);
        self.next_next[15][15] = not_solid;
        if not_solid {
            storage.skip();
            self.next[15][14] = true;
            self.next[14][15] = true;
        } else if self.current[15][15]
            || planes.is_transparent(3, 15, y, 0, solid_global)
            || planes.is_transparent(1, 0, y, 15, solid_global)
        {
            storage.skip();
        } else {
            storage.write(preset_bits[random.choose() as usize]);
        }
        if !is_obfuscated(obfuscate, obfuscate_global, bits) {
            self.next[15][15] = true;
        }
    }
}

fn is_solid(solid: &[bool], solid_global: &[bool], bits: u32, force_solid_zero: bool) -> bool {
    if force_solid_zero && bits == 0 {
        return true;
    }
    if solid.is_empty() {
        solid_global.get(bits as usize).copied().unwrap_or(false)
    } else {
        solid.get(bits as usize).copied().unwrap_or(false)
    }
}

fn is_obfuscated(obfuscate: &[bool], obfuscate_global: &[bool], bits: u32) -> bool {
    if obfuscate.is_empty() {
        obfuscate_global
            .get(bits as usize)
            .copied()
            .unwrap_or(false)
    } else {
        obfuscate.get(bits as usize).copied().unwrap_or(false)
    }
}

/// Boundary plane of the four horizontally adjacent chunk sections.
pub(super) struct NeighborPlanes {
    planes: [Option<[u16; 256]>; 4],
}

impl NeighborPlanes {
    /// Directions follow Paper: 0 west, 1 east, 2 north, 3 south.
    pub(super) fn load(
        level: &pumpkin_world::level::Level,
        chunk_x: i32,
        chunk_z: i32,
        section_index: usize,
    ) -> Self {
        let positions = [
            pumpkin_util::math::vector2::Vector2::new(chunk_x - 1, chunk_z),
            pumpkin_util::math::vector2::Vector2::new(chunk_x + 1, chunk_z),
            pumpkin_util::math::vector2::Vector2::new(chunk_x, chunk_z - 1),
            pumpkin_util::math::vector2::Vector2::new(chunk_x, chunk_z + 1),
        ];
        let mut planes = [None; 4];
        for (direction, position) in positions.iter().enumerate() {
            planes[direction] = level
                .read_chunk_sync(position, |chunk| {
                    let sections = chunk.section.block_sections.read().ok()?;
                    let section = sections.get(section_index)?;
                    let mut plane = [0u16; 256];
                    for y in 0..SECTION_SIZE {
                        for other in 0..SECTION_SIZE {
                            let (x, z) = match direction {
                                0 => (15, other),
                                1 => (0, other),
                                2 => (other, 15),
                                _ => (other, 0),
                            };
                            plane[y * SECTION_SIZE + other] = section.get(x, y, z).as_u16();
                        }
                    }
                    Some(plane)
                })
                .flatten();
        }
        Self { planes }
    }

    /// A missing plane stays masked until the neighbor publishes.
    pub(super) fn is_transparent(
        &self,
        direction: usize,
        x: usize,
        y: i32,
        z: usize,
        solid_global: &[bool],
    ) -> bool {
        if !(0..16).contains(&y) {
            return true;
        }
        let Some(plane) = self.planes.get(direction).and_then(Option::as_ref) else {
            return false;
        };
        let index = match direction {
            0 | 1 => y as usize * SECTION_SIZE + z,
            _ => y as usize * SECTION_SIZE + x,
        };
        let state = plane.get(index).copied().unwrap_or(0);
        !solid_global.get(state as usize).copied().unwrap_or(false)
    }
}

/// Paper's xorshift source. Mode 3 keeps one value per layer, mode 2 one per block.
pub(super) struct LayerRandom {
    mode: EngineMode,
    state: u32,
    next: u32,
    count: u32,
}

impl LayerRandom {
    pub(super) fn new(mode: EngineMode, count: u32) -> Self {
        let mut state = rand::random::<u32>();
        while state == 0 {
            state = rand::random::<u32>();
        }
        Self {
            mode,
            state,
            next: 0,
            count,
        }
    }

    pub(super) fn next_layer(&mut self) {
        if self.mode == EngineMode::ObfuscateLayer {
            self.advance();
            self.next = self.bounded();
        }
    }

    pub(super) fn choose(&mut self) -> u32 {
        if self.count <= 1 {
            return 0;
        }
        if self.mode == EngineMode::ObfuscateLayer {
            self.next
        } else {
            self.advance();
            self.bounded()
        }
    }

    const fn advance(&mut self) {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 17;
        self.state ^= self.state << 5;
    }

    const fn bounded(&self) -> u32 {
        ((self.state as u64 * self.count as u64) >> 32) as u32
    }
}
