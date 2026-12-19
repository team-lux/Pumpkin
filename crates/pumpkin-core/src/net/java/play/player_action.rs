#[allow(clippy::wildcard_imports)]
use super::*;
use crate::net::java::play::use_item::remove_hand_on_interaction;

/// Vanilla `ServerPlayerGameMode.handleBlockBreakAction` accepts a finished dig once the
/// break progress reaches 0.7, so a client finish that arrives a little early still counts.
const FINISHED_DIGGING_PROGRESS_THRESHOLD: f32 = 0.7;

impl JavaClient {
    #[expect(clippy::too_many_lines)]
    pub fn handle_player_action(
        &self,
        player: &Arc<Player>,
        player_action: &SPlayerAction,
        server: &Server,
    ) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();
        match Status::try_from(player_action.status.0) {
            Ok(status) => match status {
                Status::DropItem | Status::DropItemStack | Status::SwapItem
                    if player.protected_plugin_screen() =>
                {
                    player.sync_inventory_to_client()
                }
                Status::StartedDigging => {
                    if !player.can_interact_with_block_at(&player_action.position, 1.0) {
                        warn!(
                            "Player {0} tried to interact with block out of reach at {1}",
                            player.gameprofile.name, player_action.position
                        );
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }
                    let position = player_action.position;
                    let entity = &player.get_entity();
                    let world = entity.world.load_full();
                    if remove_hand_on_interaction(player, server, Hand::Right) {
                        player.mark_cancelled_creative_dig_start(position);
                        self.cancel_mining_and_resync(player, &world, position);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }
                    player.clear_cancelled_creative_dig_start();
                    let (block, state) = world.get_block_and_state(&position);

                    if let Some(server_arc) = world.server.upgrade() {
                        let mut interact_event = PlayerInteractEvent::new(
                            player,
                            InteractAction::LeftClickBlock,
                            block,
                            Some(position),
                            BlockDirection::try_from(i32::from(player_action.face)).ok(),
                            Hand::Right,
                        );
                        interact_event = server_arc
                            .plugin_manager
                            .fire_blocking(&server_arc, interact_event);
                        if interact_event.cancelled {
                            self.sync_block_state_to_client(&world, position);
                            self.update_sequence(player_action.sequence.0);
                            return;
                        }

                        let mut event =
                            crate::plugin::api::events::block::block_damage::BlockDamageEvent::new(
                                player.clone(),
                                block,
                                position,
                                false,
                            );
                        event = server_arc.plugin_manager.fire_blocking(&server_arc, event);
                        if event.cancelled {
                            self.update_sequence(player_action.sequence.0);
                            return;
                        }
                    }

                    let gamemode = player.gamemode.load();
                    let cannot_mine = player.cannot_mine_block(Some(server), block, gamemode);
                    if cannot_mine {
                        self.sync_block_state_to_client(&world, position);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    // TODO: do validation
                    // TODO: Config
                    if gamemode == GameMode::Creative {
                        // Block break & play sound
                        let new_state = world.break_block(
                            &position,
                            Some(player),
                            BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
                        );
                        if new_state.is_some() {
                            server
                                .block_registry
                                .broken(&world, block, player, &position, server, state);
                        }
                        self.sync_block_state_to_client(&world, position);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }
                    // The attack callback can mutate the block (dragon egg teleport),
                    // so hold the break reservation across it. Registration covering
                    // this position cannot complete until the permit drops.
                    let _break_permit = if state.is_air() {
                        None
                    } else {
                        let Some(permit) = world.acquire_break_permit(&position) else {
                            self.sync_block_state_to_client(&world, position);
                            self.update_sequence(player_action.sequence.0);
                            return;
                        };
                        Some(permit)
                    };
                    player.start_mining_time.store(
                        player.tick_counter.load(Ordering::Relaxed),
                        Ordering::Relaxed,
                    );
                    if !state.is_air() {
                        server
                            .block_registry
                            .attack(&world, block, state, &position, player);
                        let speed = block::calc_block_breaking(player, state, block);
                        // Instant break
                        if speed >= 1.0 {
                            let broken_state = world.get_block_state(&position);
                            let can_harvest = player.can_harvest(broken_state, block);
                            let flags = if can_harvest {
                                BlockFlags::NOTIFY_ALL
                            } else {
                                BlockFlags::SKIP_DROPS | BlockFlags::NOTIFY_ALL
                            };
                            let new_state = world.break_block(&position, Some(player), flags);
                            if new_state.is_some() {
                                server.block_registry.broken(
                                    &world,
                                    block,
                                    player,
                                    &position,
                                    server,
                                    broken_state,
                                );
                                player.apply_tool_damage_for_block_break(broken_state);
                                if can_harvest {
                                    player.add_exhaustion(MINE_BLOCK_EXHAUSTION);
                                }
                                let item_id = player.inventory().held_item().item.id;
                                player.increment_stat(StatisticCategory::Used, item_id as i32, 1);
                                player.increment_stat(
                                    StatisticCategory::Mined,
                                    block.id.as_u16() as i32,
                                    1,
                                );
                            }
                            self.sync_block_state_to_client(&world, position);
                        } else {
                            player.mining.store(true, Ordering::Relaxed);
                            player
                                .mining_face
                                .store(player_action.face, Ordering::Relaxed);
                            *player
                                .mining_pos
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = position;
                            let progress = (speed * 10.0) as i32;
                            player
                                .current_block_breaking_speed
                                .store(speed.to_bits(), Ordering::Relaxed);
                            world.set_block_breaking(
                                entity,
                                position,
                                BlockBreakingProgress::Start {
                                    stage: progress,
                                    speed,
                                },
                            );
                            player
                                .current_block_destroy_stage
                                .store(progress, Ordering::Relaxed);
                        }
                    }
                    self.update_sequence(player_action.sequence.0);
                }
                Status::CancelledDigging => {
                    if !player.can_interact_with_block_at(&player_action.position, 1.0) {
                        warn!(
                            "Player {0} tried to interact with block out of reach at {1}",
                            player.gameprofile.name, player_action.position
                        );
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }
                    let entity = &player.get_entity();
                    let world = entity.world.load_full();
                    if let Some(server_arc) = world.server.upgrade() {
                        let abort_event = crate::plugin::api::events::block::block_damage_abort::BlockDamageAbortEvent::new(
                            player.clone(),
                            player_action.position,
                            world.clone(),
                            player.inventory().held_item(),
                        );
                        server_arc
                            .plugin_manager
                            .fire_blocking(&server_arc, abort_event);
                    }

                    player.mining.store(false, Ordering::Relaxed);
                    world.set_block_breaking(
                        entity,
                        player_action.position,
                        BlockBreakingProgress::Stop,
                    );
                    self.update_sequence(player_action.sequence.0);
                }
                Status::FinishedDigging => {
                    let location = player_action.position;
                    if !player.can_interact_with_block_at(&location, 1.0) {
                        let _ = player.take_cancelled_creative_dig_start(location);
                        warn!(
                            "Player {0} tried to interact with block out of reach at {1}",
                            player.gameprofile.name, player_action.position
                        );
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }
                    let entity = &player.get_entity();
                    let world = entity.world.load_full();
                    if player.take_cancelled_creative_dig_start(location) {
                        self.cancel_mining_and_resync(player, &world, location);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }
                    let gamemode = player.gamemode.load();
                    // Vanilla STOP_DESTROY_BLOCK only applies to the current destroy target.
                    let is_mining_target = player.mining.load(Ordering::Relaxed)
                        && *player
                            .mining_pos
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            == location;
                    if gamemode != GameMode::Creative && !is_mining_target {
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    let Some(state) = world.get_block_state_if_loaded(&location) else {
                        self.update_sequence(player_action.sequence.0);
                        return;
                    };
                    let block = Block::from_state_id(state.id);
                    // Vanilla `getDestroyProgress`, which returns 0 for unbreakable blocks.
                    let speed = block::calc_block_breaking(player, state, block);
                    if state.is_air()
                        || speed <= 0.0
                        || player.cannot_mine_block(Some(server), block, gamemode)
                    {
                        player.stop_mining();
                        self.sync_block_state_to_client(&world, location);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    if remove_hand_on_interaction(player, server, Hand::Right) {
                        self.cancel_mining_and_resync(player, &world, location);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    if gamemode == GameMode::Creative {
                        player.stop_mining();
                        player.break_block(&location);
                        self.sync_block_state_to_client(&world, location);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    let progress = speed
                        * (player.tick_counter.load(Ordering::Relaxed)
                            - player.start_mining_time.load(Ordering::Relaxed)
                            + 1) as f32;
                    if progress >= FINISHED_DIGGING_PROGRESS_THRESHOLD {
                        player.stop_mining();
                        player.break_block(&location);
                        self.sync_block_state_to_client(&world, location);
                    } else {
                        // Vanilla `hasDelayedDestroy`: a finish can arrive before the server
                        // tick has caught up, so keep mining until progress reaches 1.0.
                        player.start_delayed_destroy(location);
                    }

                    self.update_sequence(player_action.sequence.0);
                }
                Status::DropItem => {
                    player.drop_held_item(false);
                }
                Status::DropItemStack => {
                    player.drop_held_item(true);
                }
                Status::ReleaseItemInUse => {
                    match player.living_entity.active_use_for_release(player) {
                        Some((generation, Some(stack), _)) => {
                            server
                                .item_registry
                                .on_stopped_using_with_generation(&stack, player, generation);
                            player
                                .living_entity
                                .clear_active_hand_if_generation(generation);
                        }
                        Some((generation, None, slot)) => {
                            if player
                                .living_entity
                                .clear_active_hand_if_generation(generation)
                                && let Some(slot) = slot
                            {
                                crate::net::java::play::use_item::force_inventory_slot(
                                    player, slot,
                                );
                            }
                        }
                        None => player.living_entity.clear_active_hand(),
                    }
                }
                Status::CancelUseItem => {
                    player.living_entity.clear_active_hand();
                }
                Status::SwapItem => {
                    player.swap_item();
                }
                Status::SpearJab => {
                    if player.gamemode.load() == GameMode::Spectator {
                        return;
                    }
                    if remove_hand_on_interaction(player, server, Hand::Right) {
                        return;
                    }

                    let stack = player.inventory().held_item();
                    server.item_registry.on_spear_jab(&stack, player);
                }
                // Only the face changes; it is the data of the mining world events.
                Status::ChangeDestroyDirection => {
                    player
                        .mining_face
                        .store(player_action.face, Ordering::Relaxed);
                }
            },
            Err(_) => self.try_kick(&TextComponent::text("Invalid status")),
        }
    }

    pub fn update_sequence(&self, sequence: i32) {
        if sequence < 0 {
            error!("Expected packet sequence >= 0");
        }
        self.packet_sequence.store(
            self.packet_sequence.load(Ordering::Relaxed).max(sequence),
            Ordering::Relaxed,
        );
    }

    fn cancel_mining_and_resync(&self, player: &Player, world: &World, clicked: BlockPos) {
        for target in player.cancel_mining().into_iter().flatten() {
            if target != clicked {
                self.sync_block_state_to_client(world, target);
            }
        }
        self.sync_block_state_to_client(world, clicked);
    }

    pub(super) fn sync_block_state_to_client(&self, world: &World, position: BlockPos) {
        let real_state_id = world.get_block_state_id(&position);
        let player = self.player.load_full();
        let player = player.as_ref().as_ref();
        let synced_state_id = player.map_or(real_state_id, |player| {
            world.visible_block_state_for_player(player, position, real_state_id)
        });
        self.try_send_packet(&CBlockUpdate::new(
            position,
            VarInt(i32::from(synced_state_id.as_u16())),
        ));
        // A predicted break removed the client's block entity; the block update alone recreates
        // it empty (sign text, banner patterns, skull profile... vanish). Re-send its data after
        // the block-change ACK so the client applies it to the restored block. Hidden blocks were
        // replaced by a filler state above, so they have no client-visible entity to resync.
        let visible = player.is_none_or(|player| {
            let server = world.server.upgrade();
            world.block_entity_visible_to_player(server.as_deref(), player, position, real_state_id)
        });
        if visible && world.get_block_entity(&position).is_some() {
            self.pending_block_entity_resync
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(position);
        }
    }
}
