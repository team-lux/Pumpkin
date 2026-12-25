//! Waypoint-specific Java sends that report whether the packet was queued.
//!
//! `try-send-waypoint` is the stateless, event-processed send. `track-waypoint` and
//! `track-waypoint-with-id` are the opt-in lease paths: the host owns the tracked-waypoint
//! identifier (assigned for the former, guest-supplied non-nil for the latter), records the
//! requesting store owner and commit generation, and commits them with the queued track packet.
//! Lease packets bypass `PacketSentEvent`; see the WIT contract for why and what that costs.
//! When an untrack is refused because the outbound queue is full, the connection keeps a bounded
//! pending untrack and retries it when the outbound writer releases capacity or another send path
//! runs. That cleanup remains best effort and is not promised on a full queue.
//!
//! A leased or pending-cleanup/queued-untrack identifier is reserved on that connection. Generic
//! and raw player sends targeting it are refused or dropped. Waypoint extras added by
//! `PacketSentEvent` handlers pass the same identity checks and bounded transition pre-reservation
//! as generic sends: malformed, conflicting, or over-bound extras are dropped, and an accepted
//! extra's transition commits or rolls back with its output, while the lease's own direct packets
//! stay outside that path. Generic Track/Update packets pre-reserve stateless ownership of their
//! identifier (bounded at 1024 per connection) until a generic Untrack, with the final ownership
//! transition applied only when the writer commits or rolls back the packet's actual output; lease
//! admission rejects identifiers that collide with in-flight or committed stateless ownership.
//!
//! A cancelled guest call is not shown to be a prompt release in the retained case. The focused
//! tests in this module use synthetic components, not the full `plugin` world or the exact
//! `track-waypoint` WIT boundary; they exercise the same `add_res` -> return own-resource handoff
//! and a destructor that performs the production table delete. Those tests show Wasmtime can
//! retain a guest-held own resource in the store until store teardown. The exact production
//! handoff is unverified: if it retains the resource, cleanup waits for store teardown; if it does
//! not, normal resource drop performs cleanup. The host therefore claims bounded cleanup at
//! teardown only for a retained resource, not cancellation-safe prompt release. A per-store
//! capacity reservation bounds retained handles across reconnects, where the per-connection limit
//! alone would not. The per-connection bound comes from the server
//! `plugins.waypoint_leases_per_connection` setting or the built-in default of 64, clamped to the
//! supported maximum of 1024. The per-store capacity comes from a positive per-plugin override,
//! then the global `plugins.waypoint_leases_per_store` setting, otherwise the capped default of
//! 256 retained resources; explicit positive overrides are trusted operator configuration and
//! should cover the configured player and core counts with retained-cleanup headroom. A
//! store-limit rejection happens before queueing and drops its reservation; a connection-limit
//! rejection returns the connection-limit error without creating a lease; a full bounded
//! in-flight transition set returns a retryable transition-limit error until queued packets drain.
//! When `plugins.waypoint_owner` names a plugin, only that plugin's store may create leases; all
//! other stores' track calls are refused before reserving capacity or queueing a packet. Generic
//! and stateless waypoint sends are suppressed separately in the Java connection queue.
//!
//! In the stateless path, a guest passes one tracked-waypoint packet and gets the result of the
//! connection's actual enqueue attempt. True means the host accepted the packet into the outbound
//! queue after its normal translation and `PacketSentEvent` processing, not that the client
//! received it. That accepted packet is the translated, event-processed form, so a handler may
//! replace or cancel it. False means it was not queued: the player is not Java, encoding failed, a
//! handler cancelled it, the connection is closed, or the outbound buffer is full.
//!
//! The stateless import is async and performs the enqueue on the blocking pool inside the guest's
//! active context, so `PacketSentEvent` callbacks can reenter the guest instead of borrowing the
//! store for a synchronous host call. Lease packets have no callback, so their path is direct.

use std::sync::Arc;

use crate::state::{FromResource, ResourceCapacity, ResourceCapacityReservation};
use pumpkin_core::net::ClientPlatform;
use pumpkin_core::net::java::{
    WaypointLease as CoreWaypointLease, WaypointLeaseError as CoreWaypointLeaseError,
};
use pumpkin_protocol::ConnectionState;
use pumpkin_protocol::java::client::play::{
    CWaypoint as ProtocolWaypoint, TrackedWaypoint, WaypointIcon, WaypointOperation, WaypointTarget,
};
use pumpkin_protocol::packet::MultiVersionJavaPacket;
use pumpkin_util::version::JavaMinecraftVersion;
use wasmtime::component::{Accessor, HasSelf, Resource};

use crate::{
    AccessorExt,
    pumpkin::plugin::{
        java_packets::{
            CWaypoint, TrackedWaypoint as WitTrackedWaypoint, WaypointIcon as WitWaypointIcon,
            WaypointOperation as WitOperation, WaypointTarget as WitTarget,
        },
        player::JavaPlayer as WitJavaPlayer,
        player_waypoint::{
            Host, HostWaypointLease, HostWaypointLeaseWithStore, HostWithStore,
            WaypointLease as WitWaypointLease,
        },
        uuid::Uuid as WitUuid,
    },
    run_blocking,
    state::PluginHostState,
};

/// Capped default for waypoint-lease resources one plugin store may retain.
///
/// A per-connection limit cannot bound retained resources across reconnects: a guest can hold
/// handles whose connection is gone until the store is torn down. Each admitted resource reserves
/// one slot before its track is queued and releases it when the resource drops, so retained
/// handles left by a cancelled call stay covered. This deliberately small default keeps retained
/// host resources bounded; a trusted operator may set an explicit positive per-plugin or global
/// limit to cover the configured player and core counts.
const DEFAULT_WAYPOINT_LEASES_PER_STORE: usize = 256;

fn positive_limit(limit: Option<u32>) -> Option<usize> {
    limit
        .filter(|limit| *limit > 0)
        .and_then(|limit| usize::try_from(limit).ok())
}

/// Resolves the per-store waypoint-lease capacity from plugin configuration.
///
/// A positive per-plugin override wins over the global setting; otherwise the capped default of
/// 256 retained resources applies. Omitted, zero, or unconvertible values use that default.
pub(crate) fn resolve_store_lease_limit(
    configured_global: Option<u32>,
    configured_override: Option<u32>,
) -> usize {
    positive_limit(configured_override)
        .or_else(|| positive_limit(configured_global))
        .unwrap_or(DEFAULT_WAYPOINT_LEASES_PER_STORE)
}

#[doc(hidden)]
pub struct WaypointLeaseResource {
    lease: Arc<CoreWaypointLease>,
    /// Keeps the store admission slot until this resource is dropped. A cancelled call that
    /// leaves the resource in the store therefore also leaves the slot reserved, which is what
    /// makes the store bound cover retained handles.
    _reservation: ResourceCapacityReservation,
}

#[derive(Debug)]
enum LeaseAdmissionError {
    StoreFull,
    ConnectionFull,
    IdentifierInUse,
    NotQueued,
    TransitionLimitReached,
}

/// Reserves one store slot before the track packet can be queued, then binds the lease to it.
///
/// A failed commit returns after dropping the reservation, so it has no queue or capacity effect.
/// A successful result carries the reservation into the resource table.
fn commit_lease_with_capacity_for_owner(
    client: &Arc<ClientPlatform>,
    capacity: &Arc<ResourceCapacity>,
    packet_data: bytes::Bytes,
    identifier: uuid::Uuid,
    owner: u64,
) -> Result<WaypointLeaseResource, LeaseAdmissionError> {
    let reservation = capacity
        .try_reserve()
        .ok_or(LeaseAdmissionError::StoreFull)?;
    let lease = CoreWaypointLease::try_commit_for_owner(client, packet_data, identifier, owner)
        .map_err(|error| match error {
            CoreWaypointLeaseError::IdentifierInUse => LeaseAdmissionError::IdentifierInUse,
            CoreWaypointLeaseError::LimitReached => LeaseAdmissionError::ConnectionFull,
            CoreWaypointLeaseError::TransitionLimitReached => {
                LeaseAdmissionError::TransitionLimitReached
            }
            CoreWaypointLeaseError::InvalidIdentifier | CoreWaypointLeaseError::NotQueued => {
                LeaseAdmissionError::NotQueued
            }
        })?;
    Ok(WaypointLeaseResource {
        lease: Arc::new(lease),
        _reservation: reservation,
    })
}

#[cfg(test)]
fn commit_lease_with_capacity(
    client: &Arc<ClientPlatform>,
    capacity: &Arc<ResourceCapacity>,
    packet_data: bytes::Bytes,
    identifier: uuid::Uuid,
) -> Result<WaypointLeaseResource, LeaseAdmissionError> {
    commit_lease_with_capacity_for_owner(client, capacity, packet_data, identifier, 0)
}

impl FromResource for WitWaypointLease {
    type Internal = WaypointLeaseResource;
}

impl Host for PluginHostState {}

impl HostWaypointLease for PluginHostState {
    fn drop(&mut self, resource: Resource<WitWaypointLease>) -> wasmtime::Result<()> {
        self.resource_table
            .delete::<WaypointLeaseResource>(Resource::new_own(resource.rep()))?;
        Ok(())
    }
}

impl HostWithStore<PluginHostState> for HasSelf<PluginHostState> {
    #[allow(clippy::unused_async)]
    async fn track_waypoint(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<WitJavaPlayer>,
        icon: Option<WitWaypointIcon>,
        target: WitTarget,
    ) -> wasmtime::Result<Result<Resource<WitWaypointLease>, String>> {
        track_waypoint_impl(accessor, &player, None, icon, target)
    }

    #[allow(clippy::unused_async)]
    async fn track_waypoint_with_id(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<WitJavaPlayer>,
        identifier: WitUuid,
        icon: Option<WitWaypointIcon>,
        target: WitTarget,
    ) -> wasmtime::Result<Result<Resource<WitWaypointLease>, String>> {
        let identifier = uuid::Uuid::from_u64_pair(identifier.high, identifier.low);
        if identifier.is_nil() {
            return Ok(Err("waypoint identifier must not be nil".to_string()));
        }
        track_waypoint_impl(accessor, &player, Some(identifier), icon, target)
    }

    async fn try_send_waypoint(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<WitJavaPlayer>,
        waypoint: CWaypoint,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        if player.client.java().is_none() {
            return Ok(false);
        }
        let Some(bytes) =
            serialize_waypoint_packet(&waypoint, pumpkin_data::packet::CURRENT_MC_VERSION)
        else {
            return Ok(false);
        };
        run_blocking(accessor, move || {
            player
                .client
                .java()
                .is_some_and(|client| client.try_enqueue_packet_data(bytes))
        })
        .await
    }
}

fn track_waypoint_impl(
    accessor: &Accessor<PluginHostState, HasSelf<PluginHostState>>,
    player: &Resource<WitJavaPlayer>,
    identifier: Option<uuid::Uuid>,
    icon: Option<WitWaypointIcon>,
    target: WitTarget,
) -> wasmtime::Result<Result<Resource<WitWaypointLease>, String>> {
    let player = accessor.get_res(player)?;
    let Some(java) = player.client.java() else {
        return Ok(Err("player is not a Java player".to_string()));
    };
    let version = java.version.load();
    if <ProtocolWaypoint<'_> as MultiVersionJavaPacket>::to_id(version) == -1 {
        return Ok(Err(
            "waypoint leases require the current Java protocol version".to_string(),
        ));
    }
    if java.connection_state.load() != ConnectionState::Play {
        return Ok(Err(
            "waypoint leases require a Java play connection".to_string()
        ));
    }
    let (capacity, owner, allowed) = accessor.with(|mut access| {
        let state = access.get();
        (
            Arc::clone(state.waypoint_lease_capacity.get_or_init(|| {
                Arc::new(ResourceCapacity::new(DEFAULT_WAYPOINT_LEASES_PER_STORE))
            })),
            state.waypoint_owner,
            state.waypoint_leases_allowed,
        )
    });
    if !allowed {
        return Ok(Err(
            "waypoint leases are reserved for the configured locator owner plugin".to_string(),
        ));
    }

    let identifier = identifier.unwrap_or_else(uuid::Uuid::new_v4);
    let Some(bytes) =
        serialize_lease_packet(identifier, version, WitOperation::Track, icon, target)
    else {
        return Ok(Err("could not encode waypoint track packet".to_string()));
    };
    let resource = match commit_lease_with_capacity_for_owner(
        &player.client,
        &capacity,
        bytes,
        identifier,
        owner,
    ) {
        Ok(resource) => resource,
        Err(LeaseAdmissionError::StoreFull) => {
            return Ok(Err(
                "waypoint lease limit for this plugin store reached".to_string()
            ));
        }
        Err(LeaseAdmissionError::ConnectionFull) => {
            return Ok(Err(
                "waypoint lease limit for this connection reached".to_string()
            ));
        }
        Err(LeaseAdmissionError::IdentifierInUse) => {
            return Ok(Err(
                "waypoint identifier is already tracked, pending cleanup, or used by a stateless waypoint"
                    .to_string(),
            ));
        }
        Err(LeaseAdmissionError::NotQueued) => {
            return Ok(Err(
                "waypoint lease was not queued; the connection is full or closed".to_string(),
            ));
        }
        Err(LeaseAdmissionError::TransitionLimitReached) => {
            return Ok(Err(
                "waypoint transition limit for this connection reached; retry after queued packets are written or dropped"
                    .to_string(),
            ));
        }
    };
    let resource = accessor.add_res(resource)?;
    Ok(Ok(resource))
}

impl HostWaypointLeaseWithStore<PluginHostState> for HasSelf<PluginHostState> {
    #[allow(clippy::unused_async)]
    async fn update(
        accessor: &Accessor<PluginHostState, Self>,
        resource: Resource<WitWaypointLease>,
        icon: Option<WitWaypointIcon>,
        target: WitTarget,
    ) -> wasmtime::Result<bool> {
        let lease = lease_from_resource(accessor, &resource)?;
        let Some(version) = lease.connection_version() else {
            return Ok(false);
        };
        let Some(bytes) = serialize_lease_packet(
            lease.identifier(),
            version,
            WitOperation::Update,
            icon,
            target,
        ) else {
            return Ok(false);
        };
        Ok(lease.update(bytes))
    }

    #[allow(clippy::unused_async)]
    async fn untrack(
        accessor: &Accessor<PluginHostState, Self>,
        resource: Resource<WitWaypointLease>,
    ) -> wasmtime::Result<bool> {
        let lease = lease_from_resource(accessor, &resource)?;
        Ok(lease.untrack())
    }
}

fn lease_from_resource(
    accessor: &Accessor<PluginHostState, HasSelf<PluginHostState>>,
    resource: &Resource<WitWaypointLease>,
) -> wasmtime::Result<Arc<CoreWaypointLease>> {
    accessor.with(|mut host| -> wasmtime::Result<_> {
        let handle =
            host.get()
                .resource_table
                .get(&Resource::<WaypointLeaseResource>::new_borrow(
                    resource.rep(),
                ))?;
        Ok(Arc::clone(&handle.lease))
    })
}

fn serialize_lease_packet(
    identifier: uuid::Uuid,
    version: JavaMinecraftVersion,
    operation: WitOperation,
    icon: Option<WitWaypointIcon>,
    target: WitTarget,
) -> Option<bytes::Bytes> {
    let packet = CWaypoint {
        operation,
        waypoint: WitTrackedWaypoint {
            identifier: <crate::pumpkin::plugin::uuid::Uuid as crate::uuid::UuidExt>::to_wit(
                &identifier,
            ),
            icon,
            target,
        },
    };
    serialize_waypoint_packet(&packet, version)
}

/// Serializes a `CWaypoint` with the existing protocol `CWaypoint` encoder.
///
/// The generated `serialize_java_packet` has no arm for this packet because the packet-mapping
/// generator cannot express its nested helper types, so this hand-written fallback covers only
/// `CWaypoint`.
pub(crate) fn serialize_waypoint_packet(
    data: &CWaypoint,
    version: JavaMinecraftVersion,
) -> Option<bytes::Bytes> {
    let operation = match data.operation {
        WitOperation::Track => WaypointOperation::Track,
        WitOperation::Untrack => WaypointOperation::Untrack,
        WitOperation::Update => WaypointOperation::Update,
    };
    let identifier =
        uuid::Uuid::from_u64_pair(data.waypoint.identifier.high, data.waypoint.identifier.low);
    let icon = data.waypoint.icon.as_ref().map(|icon| WaypointIcon {
        style: icon.style.as_deref(),
        color: icon.color,
    });
    let target = match &data.waypoint.target {
        WitTarget::Position(pos) => WaypointTarget::Position(
            pumpkin_util::math::position::BlockPos::new(pos.0, pos.1, pos.2),
        ),
        WitTarget::Chunk(chunk) => WaypointTarget::Chunk {
            x: chunk.x,
            z: chunk.z,
        },
        WitTarget::Azimuth(angle) => WaypointTarget::Azimuth(*angle),
        WitTarget::Empty => WaypointTarget::Empty,
    };
    let waypoint = TrackedWaypoint {
        identifier,
        icon,
        target,
    };
    let protocol_packet = ProtocolWaypoint {
        operation,
        waypoint,
    };
    let mut buf = Vec::new();
    if let Err(error) = pumpkin_core::net::java::JavaClient::write_packet_for_version(
        &protocol_packet,
        version,
        &mut buf,
    ) {
        tracing::warn!(?error, "Could not encode plugin waypoint packet");
        return None;
    }
    Some(buf.into())
}

#[cfg(test)]
mod cancellation_tests {
    //! Synthetic component tests for Wasmtime own-resource ownership. They do not instantiate
    //! the full plugin world or the real `track-waypoint` handoff.

    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::sync::Notify;
    use wasm_encoder::{
        CodeSection, ComponentBuilder, ComponentExportKind, ComponentTypeRef, ComponentValType,
        EntityType, ExportKind, ExportSection, Function, FunctionSection, ImportSection,
        Instruction, Module, ModuleArg, PrimitiveValType, TypeBounds, TypeSection, ValType,
    };
    use wasmtime::{
        Config, Engine, Store,
        component::{Component, Linker, Resource, ResourceTable, ResourceType},
    };

    /// Mirrors [`crate::player_waypoint::WaypointLeaseResource`]: the store owns the value and
    /// the linked WIT destructor removes exactly that table entry.
    struct TestResource {
        drops: Arc<AtomicUsize>,
    }

    impl Drop for TestResource {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct CancelState {
        table: ResourceTable,
    }

    /// Guest holds the own resource in a local and blocks in `wait`.
    fn guest_holding_component() -> Vec<u8> {
        let mut module = Module::new();
        let mut types = TypeSection::new();
        types.ty().function([], []); // wait / run
        types.ty().function([], [ValType::I32]); // make
        module.section(&types);

        let mut imports = ImportSection::new();
        imports.import("", "make", EntityType::Function(1));
        imports.import("", "wait", EntityType::Function(0));
        module.section(&imports);

        let mut functions = FunctionSection::new();
        functions.function(0); // run
        module.section(&functions);

        let mut exports = ExportSection::new();
        exports.export("run", ExportKind::Func, 2);
        module.section(&exports);

        let mut body = Function::new([(1, ValType::I32)]);
        body.instruction(&Instruction::Call(0));
        body.instruction(&Instruction::LocalSet(0));
        body.instruction(&Instruction::Call(1));
        body.instruction(&Instruction::End);
        let mut code = CodeSection::new();
        code.function(&body);
        module.section(&code);

        let mut component = ComponentBuilder::default();
        let item = component.import("item", ComponentTypeRef::Type(TypeBounds::SubResource));
        let (owned_item, owned) = component.type_defined(Some("owned-item"));
        owned.own(item);

        let (make_type, mut make_sig) = component.type_function(Some("make-type"));
        make_sig
            .async_(true)
            .params([] as [(&str, PrimitiveValType); 0])
            .result(Some(ComponentValType::Type(owned_item)));
        let make = component.import("make", ComponentTypeRef::Func(make_type));

        let (wait_type, mut wait_sig) = component.type_function(Some("wait-type"));
        wait_sig
            .async_(true)
            .params([] as [(&str, PrimitiveValType); 0])
            .result(None);
        let wait = component.import("wait", ComponentTypeRef::Func(wait_type));

        let (run_type, mut run_sig) = component.type_function(Some("run-type"));
        run_sig
            .async_(true)
            .params([] as [(&str, PrimitiveValType); 0])
            .result(None);

        let lowered_make = component.lower_func(Some("make-lowered"), make, []);
        let lowered_wait = component.lower_func(Some("wait-lowered"), wait, []);
        let module = component.core_module(Some("guest"), &module);
        let host = component.core_instantiate_exports(
            Some("host-instance"),
            [
                ("make", ExportKind::Func, lowered_make),
                ("wait", ExportKind::Func, lowered_wait),
            ],
        );
        let guest = component.core_instantiate(
            Some("guest-instance"),
            module,
            [("", ModuleArg::Instance(host))],
        );
        let run_core =
            component.core_alias_export(Some("run-core"), guest, "run", ExportKind::Func);
        let run = component.lift_func(Some("run"), run_core, run_type, []);
        component.export("run", ComponentExportKind::Func, run, None);
        component.finish()
    }

    /// Guest drops the own resource that the host `make` returned. This is the production
    /// return-then-drop path and exercises the linked WIT destructor.
    fn guest_make_drop_component() -> Vec<u8> {
        let mut module = Module::new();
        let mut types = TypeSection::new();
        types.ty().function([], []); // run
        types.ty().function([], [ValType::I32]); // make
        types.ty().function([ValType::I32], []); // drop
        module.section(&types);

        let mut imports = ImportSection::new();
        imports.import("", "make", EntityType::Function(1));
        imports.import("", "drop", EntityType::Function(2));
        module.section(&imports);

        let mut functions = FunctionSection::new();
        functions.function(0); // run
        module.section(&functions);

        let mut exports = ExportSection::new();
        exports.export("run", ExportKind::Func, 2);
        module.section(&exports);

        let mut body = Function::new([(1, ValType::I32)]);
        body.instruction(&Instruction::Call(0));
        body.instruction(&Instruction::LocalSet(0));
        body.instruction(&Instruction::LocalGet(0));
        body.instruction(&Instruction::Call(1));
        body.instruction(&Instruction::End);
        let mut code = CodeSection::new();
        code.function(&body);
        module.section(&code);

        let mut component = ComponentBuilder::default();
        let item = component.import("item", ComponentTypeRef::Type(TypeBounds::SubResource));
        let resource_drop = component.resource_drop(item);
        let (owned_item, owned) = component.type_defined(Some("owned-item"));
        owned.own(item);

        let (make_type, mut make_sig) = component.type_function(Some("make-type"));
        make_sig
            .async_(true)
            .params([] as [(&str, PrimitiveValType); 0])
            .result(Some(ComponentValType::Type(owned_item)));
        let make = component.import("make", ComponentTypeRef::Func(make_type));

        let (run_type, mut run_sig) = component.type_function(Some("run-type"));
        run_sig
            .async_(true)
            .params([] as [(&str, PrimitiveValType); 0])
            .result(None);

        let lowered_make = component.lower_func(Some("make-lowered"), make, []);
        let module = component.core_module(Some("guest"), &module);
        let host = component.core_instantiate_exports(
            Some("host-instance"),
            [
                ("make", ExportKind::Func, lowered_make),
                ("drop", ExportKind::Func, resource_drop),
            ],
        );
        let guest = component.core_instantiate(
            Some("guest-instance"),
            module,
            [("", ModuleArg::Instance(host))],
        );
        let run_core =
            component.core_alias_export(Some("run-core"), guest, "run", ExportKind::Func);
        let run = component.lift_func(Some("run"), run_core, run_type, []);
        component.export("run", ComponentExportKind::Func, run, None);
        component.finish()
    }

    fn test_engine() -> Engine {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.wasm_component_model_async(true);
        config.concurrency_support(true);
        Engine::new(&config).expect("test engine")
    }

    fn state() -> CancelState {
        CancelState {
            table: ResourceTable::new(),
        }
    }

    fn link_resource(linker: &mut Linker<CancelState>) {
        linker
            .root()
            .resource(
                "item",
                ResourceType::host::<TestResource>(),
                |mut store, rep| {
                    // Production destructor equivalent: delete exactly the guest's entry.
                    store
                        .data_mut()
                        .table
                        .delete::<TestResource>(Resource::<TestResource>::new_own(rep))?;
                    Ok(())
                },
            )
            .expect("link host resource");
    }

    fn link_immediate_make(linker: &mut Linker<CancelState>, drops: Arc<AtomicUsize>) {
        linker
            .root()
            .func_wrap_concurrent("make", move |accessor, ()| {
                let drops = Arc::clone(&drops);
                let resource = accessor.with(move |mut access| {
                    access
                        .data_mut()
                        .table
                        .push(TestResource { drops })
                        .expect("add host resource")
                });
                Box::pin(async move { Ok((resource,)) })
            })
            .expect("link make");
    }

    fn link_pending_make(
        linker: &mut Linker<CancelState>,
        drops: Arc<AtomicUsize>,
        added: Arc<Notify>,
    ) {
        linker
            .root()
            .func_wrap_concurrent("make", move |accessor, ()| {
                let drops = Arc::clone(&drops);
                let added = Arc::clone(&added);
                let resource = accessor.with(move |mut access| {
                    access
                        .data_mut()
                        .table
                        .push(TestResource { drops })
                        .expect("add host resource")
                });
                Box::pin(async move {
                    added.notify_one();
                    std::future::pending::<()>().await;
                    Ok((resource,))
                })
            })
            .expect("link make");
    }

    fn link_wait(linker: &mut Linker<CancelState>, waiting: Arc<Notify>) {
        linker
            .root()
            .func_wrap_concurrent("wait", move |_accessor, ()| {
                let waiting = Arc::clone(&waiting);
                Box::pin(async move {
                    waiting.notify_one();
                    std::future::pending::<()>().await;
                    Ok(())
                })
            })
            .expect("link wait");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guest_drop_runs_the_production_equivalent_destructor() {
        let engine = test_engine();
        let component =
            Component::new(&engine, guest_make_drop_component()).expect("test component");
        let drops = Arc::new(AtomicUsize::new(0));
        let mut linker = Linker::<CancelState>::new(&engine);
        link_resource(&mut linker);
        link_immediate_make(&mut linker, Arc::clone(&drops));
        let mut store = Store::new(&engine, state());
        let instance = linker
            .instantiate_async(&mut store, &component)
            .await
            .expect("instantiate test component");
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .expect("run export");
        run.call_async(&mut store, ()).await.expect("run guest");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(store.data().table.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_after_the_guest_holds_the_resource_defers_to_store_drop() {
        let engine = test_engine();
        let component = Component::new(&engine, guest_holding_component()).expect("test component");
        let drops = Arc::new(AtomicUsize::new(0));
        let waiting = Arc::new(Notify::new());
        let mut linker = Linker::<CancelState>::new(&engine);
        link_resource(&mut linker);
        link_immediate_make(&mut linker, Arc::clone(&drops));
        link_wait(&mut linker, Arc::clone(&waiting));
        let mut store = Store::new(&engine, state());
        let instance = linker
            .instantiate_async(&mut store, &component)
            .await
            .expect("instantiate test component");
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .expect("run export");

        let mut call = Box::pin(run.call_async(&mut store, ()));
        tokio::select! {
            () = waiting.notified() => {}
            result = &mut call => panic!("guest returned before wait: {result:?}"),
        }
        drop(call);

        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(store.data().table.len(), 1);
        drop(store);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_while_the_host_holds_the_added_resource_defers_to_store_drop() {
        let engine = test_engine();
        let component = Component::new(&engine, guest_holding_component()).expect("test component");
        let drops = Arc::new(AtomicUsize::new(0));
        let added = Arc::new(Notify::new());
        let mut linker = Linker::<CancelState>::new(&engine);
        link_resource(&mut linker);
        link_pending_make(&mut linker, Arc::clone(&drops), Arc::clone(&added));
        link_wait(&mut linker, Arc::new(Notify::new()));
        let mut store = Store::new(&engine, state());
        let instance = linker
            .instantiate_async(&mut store, &component)
            .await
            .expect("instantiate test component");
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .expect("run export");

        let mut call = Box::pin(run.call_async(&mut store, ()));
        tokio::select! {
            () = added.notified() => {}
            result = &mut call => panic!("guest returned before make: {result:?}"),
        }
        drop(call);

        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(store.data().table.len(), 1);
        drop(store);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod store_limit_tests {
    use std::sync::{Arc, Weak};

    use crate::state::ResourceCapacity;
    use bytes::Bytes;
    use pumpkin_core::net::java::JavaClient;
    use pumpkin_core::net::java::pending::PendingConnection;
    use pumpkin_core::net::{ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig};
    use pumpkin_protocol::ConnectionState;

    use super::{LeaseAdmissionError, commit_lease_with_capacity};

    fn test_platform() -> Arc<ClientPlatform> {
        let (read, write) = tokio::io::duplex(1024);
        let pending = PendingConnection::from_transport(
            Box::new(read),
            Box::new(write),
            "127.0.0.1:25565".parse().expect("address"),
            1,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        let profile: GameProfile = serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "name": "waypoint-store-test",
            "properties": [],
            "profileActions": null,
        }))
        .expect("profile");
        let java = JavaClient::from_pending(pending, profile, PlayerConfig::default());
        java.connection_state.store(ConnectionState::Play);
        Arc::new(ClientPlatform::Java(java))
    }

    fn commit(
        client: &Arc<ClientPlatform>,
        capacity: &Arc<ResourceCapacity>,
    ) -> Result<super::WaypointLeaseResource, LeaseAdmissionError> {
        commit_lease_with_capacity(
            client,
            capacity,
            Bytes::from_static(&[0]),
            uuid::Uuid::new_v4(),
        )
    }

    #[tokio::test]
    async fn denied_admission_has_no_queue_effect_and_release_reuses_the_slot() {
        let client = test_platform();
        let capacity = Arc::new(ResourceCapacity::new(1));

        let first = commit(&client, &capacity).expect("first admission");
        assert_eq!(capacity.used(), 1);

        let bytes_before_denial = client.pending_bytes();
        let denied = commit(&client, &capacity);
        assert!(matches!(denied, Err(LeaseAdmissionError::StoreFull)));
        assert_eq!(client.pending_bytes(), bytes_before_denial);

        drop(first);
        assert_eq!(capacity.used(), 0);
        let bytes_before_readmit = client.pending_bytes();
        let second = commit(&client, &capacity).expect("re-admission after release");
        assert_eq!(capacity.used(), 1);
        assert!(client.pending_bytes() > bytes_before_readmit);

        drop(second);
        assert_eq!(capacity.used(), 0);
    }

    #[tokio::test]
    async fn failed_queue_commit_releases_the_reservation() {
        let client = test_platform();
        let capacity = Arc::new(ResourceCapacity::new(1));
        let java = client.java().expect("java client");
        java.close();

        let bytes_before = client.pending_bytes();
        let failed = commit(&client, &capacity);
        assert!(matches!(failed, Err(LeaseAdmissionError::NotQueued)));
        assert_eq!(capacity.used(), 0);
        assert_eq!(client.pending_bytes(), bytes_before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_admission_never_exceeds_capacity() {
        let client = test_platform();
        let limit = 8;
        let attempts = 32;
        let capacity = Arc::new(ResourceCapacity::new(limit));

        let resources: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..attempts {
                let client = Arc::clone(&client);
                let capacity = Arc::clone(&capacity);
                handles.push(scope.spawn(move || commit(&client, &capacity)));
            }
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok().and_then(Result::ok))
                .collect()
        });

        assert_eq!(resources.len(), limit);
        assert_eq!(capacity.used(), limit);
        assert!(
            client.pending_bytes() >= limit,
            "each admitted lease must have queued its track"
        );
        drop(resources);
        assert_eq!(capacity.used(), 0);
    }
}
