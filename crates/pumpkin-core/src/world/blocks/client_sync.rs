//! Collects block changes and sends them to the players who watch the chunk.
//!
//! Vanilla `ChunkHolder.broadcastChanges`.

use crate::entity::player::Player;
use crate::net::ClientPlatform;
use crate::server::Server;
use crate::world::PendingBlockChanges;
use crate::world::World;
use pumpkin_data::{BlockState, BlockStateId};
use pumpkin_protocol::bedrock::client::CUpdateBlock;
use pumpkin_protocol::bedrock::client::block_actor_data::CBlockActorData;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{CBlockEntityData, CBlockUpdate, CMultiBlockUpdate};
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::{BlockPos, chunk_section_from_pos};
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::chunk::palette::bedrock_water_state;
use rustc_hash::FxHashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

impl World {
    pub(in crate::world) fn send_block_updated(
        &self,
        position: &BlockPos,
        old_state: BlockStateId,
        new_state: BlockStateId,
    ) {
        {
            let mut changes = self
                .unsent_block_changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            changes.edits.insert(*position, new_state);
            if let Some(anti_xray) = &self.anti_xray {
                anti_xray.on_block_change(*position, old_state, new_state, |pos| {
                    changes.refreshes.insert(pos, true);
                });
            }
        }
        // Extracted collision lists are canonical VoxelShape.toAabbs() geometry.
        if old_state.to_state().collision_shapes == new_state.to_state().collision_shapes {
            return;
        }
        let ticking = {
            let active = self
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active.contains(&position.chunk_position())
        };
        if !ticking {
            return;
        }
        let sequence = self
            .navigation_change_sequence
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        let reach = self.current_navigation_path_reach();
        if reach == 0 {
            return;
        }
        let reach_f = f64::from(reach);
        let origin = position.0.to_f64();
        let area =
            BoundingBox::new(origin, origin + Vector3::new(1.0, 1.0, 1.0)).expand_all(reach_f);
        for entity in self.entity_index.query(&self.entities, area) {
            if let Some(mob) = entity.get_mob() {
                mob.get_mob_entity()
                    .on_navigation_block_changed(*position, self.uuid, sequence);
            }
        }
    }

    pub fn register_block_change(&self, position: BlockPos, block_state_id: BlockStateId) {
        self.unsent_block_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .edits
            .insert(position, block_state_id);
    }

    /// Queues block state changes for broadcast to nearby players.
    ///
    /// Call [`flush_block_updates`](Self::flush_block_updates) afterward to send the packets.
    pub fn queue_block_updates(&self, changes: &[(BlockPos, BlockStateId)]) {
        let mut guard = self
            .unsent_block_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pos, state_id) in changes {
            guard.edits.insert(*pos, *state_id);
        }
    }

    pub(crate) fn reveal_mining_neighbors(&self, position: BlockPos) {
        if let Some(mask) = &self.anti_xray {
            let mut changes = self
                .unsent_block_changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mask.refresh_nearby(position, |pos| {
                changes.refreshes.insert(pos, true);
            });
        }
    }

    /// Sends the queued block changes, one packet per chunk section.
    pub fn flush_block_updates(&self) {
        let mut changes = std::mem::take(
            &mut *self
                .block_change_buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let PendingBlockChanges {
            mut edits,
            refreshes,
        } = {
            let _order = self
                .chunk_send_order
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut guard = self
                .unsent_block_changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut reveals = FxHashSet::default();
        for (position, reveal) in refreshes {
            if reveal {
                reveals.insert(position);
            }
            if let std::collections::hash_map::Entry::Vacant(entry) = edits.entry(position)
                && let Some(state) = self.reveal_state(position)
            {
                entry.insert(state);
            }
        }
        changes.extend(edits);
        let players = self.players.load();
        if !changes.is_empty() && !players.is_empty() {
            self.send_block_changes(&players, &mut changes, &reveals);
        }
        changes.clear();
        *self
            .block_change_buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = changes;
    }

    fn reveal_state(&self, position: BlockPos) -> Option<BlockStateId> {
        let state = self.get_block_state_id_if_loaded(&position)?;
        self.anti_xray
            .as_ref()?
            .is_obfuscated(state)
            .then_some(state)
    }

    pub(in crate::world) fn send_tick_blocks(
        &self,
        mut pending: Vec<(BlockPos, Option<BlockStateId>)>,
    ) {
        let reveals = self.take_tick_blocks(&mut pending);
        // Read reveal-only positions after claiming the region and releasing the queue lock.
        let mut changes: Vec<_> = pending
            .into_iter()
            .filter_map(|(pos, edit)| Some((pos, edit.or_else(|| self.reveal_state(pos))?)))
            .collect();
        let players = self.players.load();
        if !changes.is_empty() && !players.is_empty() {
            self.send_block_changes(&players, &mut changes, &reveals);
        }
    }

    fn send_block_changes(
        &self,
        players: &[Arc<Player>],
        changes: &mut [(BlockPos, BlockStateId)],
        reveals: &FxHashSet<BlockPos>,
    ) {
        let section_key = |(pos, _): &(BlockPos, BlockStateId)| {
            let section = chunk_section_from_pos(pos);
            (section.x, section.z, section.y)
        };
        changes.sort_unstable_by_key(section_key);
        let has_bedrock = players
            .iter()
            .any(|player| matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)));

        // TODO: only send packet to players who have the chunks loaded
        // TODO: Send light updates to update the wire directly next to a broken block
        for updates in changes.chunk_by(|a, b| section_key(a) == section_key(b)) {
            let section = chunk_section_from_pos(&updates[0].0);
            let chunk_pos = Vector2::new(section.x, section.z);
            let in_range = |player: &&Arc<Player>| {
                player
                    .watched_section
                    .load()
                    .is_within_distance(chunk_pos.x, chunk_pos.y)
            };
            let hidden_updates = self.anti_xray.as_ref().and_then(|anti_xray| {
                let mut changed = false;
                let mut filtered = Vec::with_capacity(updates.len());
                for &(position, state) in updates {
                    let visible = if !reveals.contains(&position)
                        && anti_xray.is_hidden_at(&self.level, position, state)
                    {
                        changed = true;
                        anti_xray.client_state_for(position)
                    } else {
                        state
                    };
                    filtered.push((position, visible));
                }
                changed.then_some(filtered)
            });
            self.broadcast_block_updates_to_java_viewers(
                chunk_pos,
                updates,
                self.anti_xray.as_ref().zip(hidden_updates.as_deref()),
            );
            if let [(block_pos, block_state_id)] = updates {
                self.broadcast_to_chunk_bedrock(
                    chunk_pos,
                    &CUpdateBlock::new(*block_pos, BlockState::to_be_network_id(*block_state_id)),
                );
            } else if has_bedrock {
                for player in players.iter().filter(in_range) {
                    if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                        for (block_pos, block_state_id) in updates {
                            let packet = CUpdateBlock::new(
                                *block_pos,
                                BlockState::to_be_network_id(*block_state_id),
                            );
                            if let Ok(data) = client.serialize_packet(&packet) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                }
            }

            // Vanilla `broadcastBlockEntityIfNeeded`: only states with a block entity.
            for (block_pos, block_state_id) in updates {
                if !block_state_id.to_block().has_block_entity() {
                    continue;
                }
                let Some(block_entity) = self.get_block_entity(block_pos) else {
                    continue;
                };
                self.broadcast_block_entity_update(chunk_pos, *block_pos, block_entity.as_ref());
                if has_bedrock
                    && let Some(data) = block_entity.bedrock_block_actor_data(*block_state_id)
                {
                    self.broadcast_to_chunk_bedrock(
                        chunk_pos,
                        &CBlockActorData::new(*block_pos, data),
                    );
                }
            }

            if has_bedrock {
                self.for_each_chunk_watcher(chunk_pos, |player| {
                    if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                        for (block_pos, block_state_id) in updates {
                            let packet = CUpdateBlock::with_layer(
                                *block_pos,
                                BlockState::to_be_network_id(bedrock_water_state(*block_state_id)),
                                1,
                            );
                            if let Ok(data) = client.serialize_packet(&packet) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                });
            }
        }
    }

    fn broadcast_block_updates_to_java_viewers(
        &self,
        chunk_pos: Vector2<i32>,
        updates: &[(BlockPos, BlockStateId)],
        filtered: Option<(&crate::antixray::AntiXray, &[(BlockPos, BlockStateId)])>,
    ) {
        let players = self.players.load();
        let watched = |player: &Arc<Player>| {
            player
                .watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        };
        let Some((anti_xray, filtered_updates)) = filtered else {
            if updates.len() == 1 {
                let (position, state) = updates[0];
                let packet = CBlockUpdate::new(position, VarInt(i32::from(state.as_u16())));
                let recipients = players.iter().filter(|player| watched(player)).filter_map(
                    |player| match player.client.as_ref() {
                        ClientPlatform::Java(client) => Some(client),
                        ClientPlatform::Bedrock(_) | ClientPlatform::SimulatedPlayer(_) => None,
                    },
                );
                Self::broadcast_java_clients(&packet, recipients);
            } else {
                let packet = CMultiBlockUpdate::new(updates);
                let recipients = players.iter().filter(|player| watched(player)).filter_map(
                    |player| match player.client.as_ref() {
                        ClientPlatform::Java(client) => Some(client),
                        ClientPlatform::Bedrock(_) | ClientPlatform::SimulatedPlayer(_) => None,
                    },
                );
                Self::broadcast_java_clients(&packet, recipients);
            }
            return;
        };

        let server = self.server.upgrade();
        let mut bypass_clients = Vec::new();
        let mut hidden_clients = Vec::new();
        for player in players.iter().filter(|player| watched(player)) {
            let ClientPlatform::Java(client) = player.client.as_ref() else {
                continue;
            };
            let modifies = server
                .as_deref()
                .is_none_or(|server| anti_xray.should_modify(server, player));
            if modifies {
                hidden_clients.push(client);
            } else {
                bypass_clients.push(client);
            }
        }

        if updates.len() == 1 {
            let (position, state) = updates[0];
            Self::broadcast_java_clients(
                &CBlockUpdate::new(position, VarInt(i32::from(state.as_u16()))),
                bypass_clients.into_iter(),
            );
            let (_, filtered_state) = filtered_updates[0];
            Self::broadcast_java_clients(
                &CBlockUpdate::new(position, VarInt(i32::from(filtered_state.as_u16()))),
                hidden_clients.into_iter(),
            );
        } else {
            Self::broadcast_java_clients(
                &CMultiBlockUpdate::new(updates),
                bypass_clients.into_iter(),
            );
            Self::broadcast_java_clients(
                &CMultiBlockUpdate::new(filtered_updates),
                hidden_clients.into_iter(),
            );
        }
    }

    fn anti_xray_hides_block(
        &self,
        server: Option<&Server>,
        player: &Arc<Player>,
        position: BlockPos,
        state: BlockStateId,
    ) -> bool {
        let Some(anti_xray) = &self.anti_xray else {
            return false;
        };
        if !anti_xray.is_hidden_at(&self.level, position, state) {
            return false;
        }
        server.is_none_or(|server| anti_xray.should_modify(server, player))
    }

    /// State safe to send to a Java viewer at `position`; hidden blocks are replaced by a
    /// configured anti-xray filler state.
    pub(crate) fn visible_block_state_for_player(
        &self,
        player: &Arc<Player>,
        position: BlockPos,
        state: BlockStateId,
    ) -> BlockStateId {
        let server = self.server.upgrade();
        if !self.anti_xray_hides_block(server.as_deref(), player, position, state) {
            return state;
        }
        self.anti_xray
            .as_ref()
            .map_or(state, |anti_xray| anti_xray.client_state_for(position))
    }

    pub(crate) fn block_entity_visible_to_player(
        &self,
        server: Option<&Server>,
        player: &Arc<Player>,
        position: BlockPos,
        state: BlockStateId,
    ) -> bool {
        !self.anti_xray_hides_block(server, player, position, state)
    }

    /// Sends Java block entity data only to viewers whose chunk state shows the block.
    pub(in crate::world) fn broadcast_block_entity_data_to_viewers(
        &self,
        position: BlockPos,
        state: BlockStateId,
        packet: &CBlockEntityData,
    ) {
        let chunk_pos = position.chunk_position();
        let Some(anti_xray) = &self.anti_xray else {
            self.broadcast_to_chunk(chunk_pos, packet);
            return;
        };
        if !anti_xray.is_hidden_at(&self.level, position, state) {
            self.broadcast_to_chunk(chunk_pos, packet);
            return;
        }
        let server = self.server.upgrade();
        let players = self.players.load();
        let recipients = players.iter().filter(|player| {
            player
                .watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
                && server
                    .as_deref()
                    .is_some_and(|server| !anti_xray.should_modify(server, player))
        });
        Self::broadcast_java_players(packet, recipients);
    }
}
