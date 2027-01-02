use pumpkin_util::math::vector2::Vector2;
use std::{
    num::NonZero,
    sync::{Arc, atomic::Ordering},
};

use pumpkin_protocol::{
    bedrock::client::network_chunk_publisher_update::CNetworkChunkPublisherUpdate,
    java::client::play::{CCenterChunk, CSetChunkCacheRadius},
    packet::Packet,
};
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;

use crate::{
    entity::{EntityBase, player::Player},
    net::ClientPlatform,
    world::World,
};

/// Base view distance: the client-requested value clamped to the configured
/// maximum. Entity visibility uses this; chunk sending may exceed it via
/// [`get_send_view_distance`].
pub fn get_view_distance(player: &Player) -> NonZero<u8> {
    let fallback = NonZero::new(2).unwrap_or(NonZero::<u8>::MIN);
    let Some(server) = player.world().server.upgrade() else {
        return fallback;
    };
    let max_view_distance = match player.client.as_ref() {
        ClientPlatform::Java(_) => server.advanced_config.networking.java.view_distance,
        ClientPlatform::Bedrock(_) => server.advanced_config.networking.bedrock.view_distance,
        ClientPlatform::SimulatedPlayer(_) => fallback,
    };
    player
        .config
        .load()
        .view_distance
        .clamp(fallback, max_view_distance)
}

/// Highest additional view distance granted to the player by permission
/// (`additional_view_distance` config), cached against the permission
/// manager version. Java only; other platforms get no bonus.
fn get_additional_view_distance(player: &Player, server: &crate::server::Server) -> u8 {
    let epoch = server.permission_manager.version.load(Ordering::Relaxed);
    if player.cached_additional_view_epoch.load(Ordering::Relaxed) == epoch {
        return player
            .cached_additional_view_distance
            .load(Ordering::Relaxed);
    }
    let level = player.permission_lvl.load();
    let bonus = server
        .advanced_config
        .networking
        .java
        .additional_view_distance
        .iter()
        .filter(|(node, _)| {
            server
                .permission_manager
                .has_permission(&player.gameprofile.id, node, level)
        })
        .map(|(_, value)| *value)
        .max()
        .unwrap_or(0);
    player
        .cached_additional_view_distance
        .store(bonus, Ordering::Relaxed);
    player
        .cached_additional_view_epoch
        .store(epoch, Ordering::Relaxed);
    bonus
}

/// Chunk-send view distance: like [`get_view_distance`], plus any additional
/// distance granted by permission. Only widens the watched section (and its
/// load ticket); entity visibility and simulation are unchanged.
pub fn get_send_view_distance(player: &Player) -> NonZero<u8> {
    let fallback = NonZero::new(2).unwrap_or(NonZero::<u8>::MIN);
    let Some(server) = player.world().server.upgrade() else {
        return fallback;
    };
    let max_view_distance = match player.client.as_ref() {
        ClientPlatform::Java(_) => {
            let base = server.advanced_config.networking.java.view_distance;
            if server
                .advanced_config
                .networking
                .java
                .additional_view_distance
                .is_empty()
            {
                base
            } else {
                let total = base
                    .get()
                    .saturating_add(get_additional_view_distance(player, &server))
                    .min(pumpkin_config::MAX_VIEW_DISTANCE);
                NonZero::new(total).unwrap_or(base)
            }
        }
        ClientPlatform::Bedrock(_) => server.advanced_config.networking.bedrock.view_distance,
        ClientPlatform::SimulatedPlayer(_) => fallback,
    };
    player
        .config
        .load()
        .view_distance
        .clamp(fallback, max_view_distance)
}

// Checks if the target chunk is within Chebyshev distance (L_infinity) of the center chunk.
#[must_use]
#[inline]
pub fn is_within_chebyshev_distance(
    center: Vector2<i32>,
    target: Vector2<i32>,
    distance: i32,
) -> bool {
    (target.x - center.x).abs().max((target.y - center.y).abs()) <= distance
}

#[allow(clippy::too_many_lines)]
pub fn update_position(player: &Arc<Player>) {
    if matches!(player.client.as_ref(), ClientPlatform::SimulatedPlayer(_)) {
        return;
    }
    let entity = &player.get_entity();
    let new_chunk_center = entity.chunk_pos.load();

    // Vanilla `ChunkMap.move` -> re-pair on every move, not only on a view change.
    let world = player.world();
    world.entity_tracker.update_player_position(player, &world);

    // Chunk sending uses the send distance (base + permission bonus); entity
    // visibility keeps using the base distance in the entity tracker.
    let view_distance = get_send_view_distance(player);
    let new_cylindrical = Cylindrical::new(new_chunk_center, view_distance);

    if player.watched_section.load() == new_cylindrical {
        return;
    }

    let lock_current_view = || {
        let sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (!entity.is_removed()
            && player
                .client
                .java()
                .is_none_or(|client| client.world_transfers.is_empty())
            && entity.chunk_pos.load() == new_chunk_center
            && Arc::ptr_eq(&player.world(), &world)
            && get_send_view_distance(player) == view_distance)
            .then_some(sender)
    };

    // Bedrock packet handlers can call back into the player synchronously.
    if let ClientPlatform::Bedrock(client) = player.client.as_ref()
        && let Ok(data) = client.serialize_packet(&CNetworkChunkPublisherUpdate::new(
            entity.block_pos.load(),
            u32::from(view_distance.get()) * 16,
        ))
    {
        client.try_enqueue_packet_data_filtering(
            data,
            |_| lock_current_view(),
            |extra| {
                let stale = crate::net::bedrock::split_raw_packet(&extra).is_some_and(|(id, _)| {
                    i32::from(id) == CNetworkChunkPublisherUpdate::PACKET_ID
                });
                (!stale).then_some(extra)
            },
        );
    }

    let Some(mut sender) = lock_current_view() else {
        return;
    };
    let old_cylindrical = player.watched_section.load();
    if old_cylindrical == new_cylindrical {
        return;
    }

    if let Some(client) = player.client.java() {
        client.try_send_packet(&CCenterChunk {
            chunk_x: new_chunk_center.x.into(),
            chunk_z: new_chunk_center.y.into(),
        });
        // The login packet only advertises the base view distance, so tell
        // the client the effective send radius when it changes (or first).
        if player.last_sent_chunk_radius.load(Ordering::Relaxed) != view_distance.get()
            && client.try_send_packet(&CSetChunkCacheRadius::new(
                i32::from(view_distance.get()).into(),
            ))
        {
            player
                .last_sent_chunk_radius
                .store(view_distance.get(), Ordering::Relaxed);
        }
    }
    let level = &world.level;

    let is_spectator = player.is_spectator();
    let spectators_generate_chunks = world
        .level_info
        .load()
        .game_rules
        .spectators_generate_chunks;

    let new_view_level = (!is_spectator || spectators_generate_chunks).then(|| {
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_view_distance(
            u8::from(view_distance) + 1,
        )
    });

    let new_sim_level = (!is_spectator || spectators_generate_chunks).then(|| {
        let sim_dist = world.server.upgrade().map_or(16, |s| {
            s.advanced_config.networking.java.simulation_distance.get()
        });
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_simulation_distance(sim_dist)
    });

    {
        let mut lock = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut held_tickets = player
            .held_chunk_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(view) = new_view_level {
            lock.add_ticket(new_chunk_center, view);
        }
        if let Some(sim) = new_sim_level {
            lock.add_ticket(new_chunk_center, sim);
        }

        if let Some((held_center, held_view, held_sim)) =
            held_tickets.replace((new_chunk_center, new_view_level, new_sim_level))
        {
            if let Some(view) = held_view {
                lock.remove_ticket(held_center, view);
            }
            if let Some(sim) = held_sim {
                lock.remove_ticket(held_center, sim);
            }
        }
        lock.send_change();
    };

    let (loading, unloading) = Cylindrical::changed_chunks(old_cylindrical, new_cylindrical);
    let loading_chunks: Vec<_> = loading.collect();
    let unloading_chunks: Vec<_> = unloading.collect();
    for pos in &unloading_chunks {
        sender.unload_chunk(&player.client, *pos);
    }
    for pos in &loading_chunks {
        // The sender lock also guards draining the player's publication listener.
        // Missing map positions enter the queue only if terrain actually loads.
        if !level.prebuilt_only() || level.is_chunk_loaded(pos) {
            sender.enqueue_chunk(*pos);
        }
    }
    level.mark_chunks_as_newly_watched(&loading_chunks);
    let chunks_to_clean = level.mark_chunks_as_not_watched(&unloading_chunks);
    player.watched_section.store(new_cylindrical);
    drop(sender);

    schedule_chunk_cleanup(&world, chunks_to_clean);

    if !loading_chunks.is_empty() {
        world.spawn_world_entity_chunks(player.clone(), loading_chunks);
    }
}

pub(crate) fn schedule_chunk_cleanup(world: &Arc<World>, chunks_to_clean: Vec<Vector2<i32>>) {
    if !chunks_to_clean.is_empty()
        && let Some(server) = world.server.upgrade()
    {
        let world = world.clone();
        server.spawn_task(async move {
            clean_unwatched_chunks(&world, chunks_to_clean).await;
        });
    }
}

pub(crate) async fn clean_unwatched_chunks(world: &Arc<World>, mut chunks: Vec<Vector2<i32>>) {
    world.retain_active_raid_entity_chunks(&mut chunks);
    if !chunks.is_empty() {
        world.remove_entities_in_chunks(&chunks).await;
        world.level.clean_entity_chunks(&chunks);
    }
}
