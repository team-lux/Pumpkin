use std::{
    future::Future,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use wasmtime::component::{Resource, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::{
    RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView,
};

use crate::plugin::WasmPlugin;
use pumpkin_core::{
    entity::player::Player,
    plugin::{
        Context, DenyRuleOwnerId, EntitySpawnDenyRuleOwnerId, RemoveOnInteractionRuleOwnerId,
    },
    server::Server,
    world::World,
};

pub struct WasmCommand {
    pub names: Vec<String>,
    pub builder: pumpkin_core::command::argument_builder::CommandArgumentBuilder,
}

impl WasmCommand {
    #[must_use]
    pub fn new(names: Vec<String>, description: String) -> Self {
        let primary = names.first().cloned().unwrap_or_default();
        let builder = pumpkin_core::command::argument_builder::command(primary, description);
        Self { names, builder }
    }

    #[must_use]
    pub fn then(mut self, child: WasmCommandNode) -> Self {
        use pumpkin_core::command::argument_builder::ArgumentBuilder;
        self.builder = self.builder.then(child.into_detached_node());
        self
    }

    #[must_use]
    pub fn executes(
        mut self,
        executor: impl pumpkin_core::command::node::CommandExecutor + 'static,
    ) -> Self {
        use pumpkin_core::command::argument_builder::ArgumentBuilder;
        self.builder = self.builder.executes(executor);
        self
    }
}

pub enum WasmCommandNode {
    Literal(pumpkin_core::command::argument_builder::LiteralArgumentBuilder),
    Argument(pumpkin_core::command::argument_builder::RequiredArgumentBuilder),
}

impl WasmCommandNode {
    #[must_use]
    pub fn then(self, child: Self) -> Self {
        use pumpkin_core::command::argument_builder::ArgumentBuilder;
        match self {
            Self::Literal(b) => Self::Literal(b.then(child.into_detached_node())),
            Self::Argument(b) => Self::Argument(b.then(child.into_detached_node())),
        }
    }

    #[must_use]
    pub fn executes(
        self,
        executor: impl pumpkin_core::command::node::CommandExecutor + 'static,
    ) -> Self {
        use pumpkin_core::command::argument_builder::ArgumentBuilder;
        match self {
            Self::Literal(b) => Self::Literal(b.executes(executor)),
            Self::Argument(b) => Self::Argument(b.executes(executor)),
        }
    }

    #[must_use]
    pub fn suggests(
        self,
        provider: impl pumpkin_core::command::suggestion::provider::SuggestionProvider + 'static,
    ) -> Self {
        match self {
            Self::Literal(b) => Self::Literal(b),
            Self::Argument(b) => Self::Argument(b.suggests(provider)),
        }
    }

    #[must_use]
    pub fn into_detached_node(self) -> pumpkin_core::command::node::detached::DetachedNode {
        use pumpkin_core::command::argument_builder::ArgumentBuilder;
        match self {
            Self::Literal(b) => {
                pumpkin_core::command::node::detached::DetachedNode::Literal(b.build())
            }
            Self::Argument(b) => {
                pumpkin_core::command::node::detached::DetachedNode::Argument(b.build())
            }
        }
    }
}

#[derive(Clone)]
pub enum ScoreboardProvider {
    World(Arc<World>),
    Player(Arc<Player>),
}

#[derive(Clone)]
pub enum InventoryProvider {
    Generic(Arc<dyn pumpkin_inventory::Inventory>),
    PlayerMain(Arc<Player>),
    PlayerEnderChest(Arc<Player>),
}

#[derive(Clone)]
pub struct ContainerBlockEntity {
    pub provider: Arc<dyn pumpkin_core::block::entities::BlockEntity>,
    pub inventory: Arc<dyn pumpkin_inventory::Inventory>,
}

#[derive(Clone)]
pub struct ChunkBuffer {
    pub x: i32,
    pub z: i32,
    pub min_y: i32,
    pub height: u32,
    pub proto_chunk: Arc<std::sync::Mutex<pumpkin_world::ProtoChunk>>,
}

/// A fixed-capacity admission counter for resources retained by one plugin store.
///
/// A successful [`Self::try_reserve`] returns a guard; the slot stays used until that guard is
/// dropped. Reservations are acquired before side effects such as queue commits, so a failed or
/// cancelled admission cannot enqueue work that has no slot.
pub struct ResourceCapacity {
    limit: usize,
    used: AtomicUsize,
}

/// One admitted slot in a [`ResourceCapacity`].
pub struct ResourceCapacityReservation {
    capacity: Arc<ResourceCapacity>,
}

impl ResourceCapacity {
    /// Creates a capacity with `limit` slots.
    #[must_use]
    pub const fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    /// Reserves one slot, or returns `None` when every slot is in use.
    #[must_use]
    pub fn try_reserve(self: &Arc<Self>) -> Option<ResourceCapacityReservation> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used < self.limit).then_some(used + 1)
            })
            .ok()?;
        Some(ResourceCapacityReservation {
            capacity: Arc::clone(self),
        })
    }

    /// Current number of reserved slots.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    /// Configured slot limit.
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }
}

impl Drop for ResourceCapacityReservation {
    fn drop(&mut self) {
        self.capacity.used.fetch_sub(1, Ordering::AcqRel);
    }
}

static NEXT_WAYPOINT_OWNER: AtomicU64 = AtomicU64::new(1);
static NEXT_DENY_RULE_OWNER: AtomicU64 = AtomicU64::new(1);
static NEXT_ENTITY_SPAWN_DENY_RULE_OWNER: AtomicU64 = AtomicU64::new(1);
static NEXT_REMOVE_ON_INTERACTION_RULE_OWNER: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub struct MeteredLimits {
    pub inner: wasmtime::StoreLimits,
    pub bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
impl wasmtime::ResourceLimiter for MeteredLimits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let approved = self.inner.memory_growing(current, desired, maximum)?;
        if approved && maximum.is_none_or(|max| desired <= max) {
            // A failed grow notification need not correspond to the last request.
            self.bytes.fetch_add(
                desired.saturating_sub(current),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        Ok(approved)
    }
    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.memory_grow_failed(error)
    }
    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.inner.table_growing(current, desired, maximum)
    }
    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.table_grow_failed(error)
    }
    fn instances(&self) -> usize {
        self.inner.instances()
    }
    fn tables(&self) -> usize {
        self.inner.tables()
    }
    fn memories(&self) -> usize {
        self.inner.memories()
    }
}

pub struct PluginHostState {
    pub(crate) sign_probes: std::collections::HashMap<u32, Vec<bytes::Bytes>>,
    pub storage_issuer: Arc<()>,
    pub wasi_ctx: WasiCtx,
    pub wasi_http_ctx: WasiHttpCtx,
    pub wasi_http_hooks: PluginHttpHooks,
    pub resource_table: ResourceTable,
    pub limits: MeteredLimits,
    pub plugin: Option<Weak<WasmPlugin>>,
    pub(crate) alert_recipients: Option<(u64, Vec<::uuid::Uuid>)>,
    pub mailbox_context: Option<Weak<Context>>,
    pub server: Option<Arc<Server>>,
    pub permissions: Vec<String>,
    pub name: Option<String>,
    /// Unique owner identity for this plugin store, scoping waypoint lease records.
    pub waypoint_owner: u64,
    /// Whether this plugin store may create tracked-waypoint leases under the configured
    /// `plugins.waypoint_owner` restriction. Set from plugin metadata during `on_load`.
    pub waypoint_leases_allowed: bool,
    /// Unique owner identity for this plugin store, scoping declarative deny rules.
    pub deny_rule_owner: DenyRuleOwnerId,
    /// Unique owner identity for this plugin store, scoping declarative entity
    /// spawn deny rules.
    pub entity_spawn_deny_rule_owner: EntitySpawnDenyRuleOwnerId,
    /// Unique owner identity for this plugin store, scoping declarative
    /// remove-on-interaction rules.
    pub remove_on_interaction_rule_owner: RemoveOnInteractionRuleOwnerId,
    /// Lazily initialized admission slots for v0.2 waypoint lease resources. The host sets the
    /// limit; this state only owns the per-store counter.
    pub waypoint_lease_capacity: OnceLock<Arc<ResourceCapacity>>,
    /// Lazily initialized admission slots for v0.2 transient glow lease resources. The host
    /// sets the limit; this state only owns the per-store counter.
    pub glow_lease_capacity: OnceLock<Arc<ResourceCapacity>>,
    pub marketplace_metadata: Option<crate::signature::PumpkinMetadata>,
    /// Host filesystem data folder path for native WIT plugins (which do not run inside a WASI preopen).
    pub native_data_folder: Option<String>,
    /// Where the runtime caches compiled Wasm, for modules the plugin hands to the server.
    pub cache_dir: Option<std::path::PathBuf>,
}

impl Default for PluginHostState {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginHostState {
    #[must_use]
    pub fn new() -> Self {
        let resource_table = ResourceTable::new();
        Self {
            sign_probes: std::collections::HashMap::new(),
            storage_issuer: Arc::new(()),
            wasi_ctx: WasiCtxBuilder::new()
                .inherit_stdout() // allow messages & errors to be printed
                .inherit_stderr() // before `on_load`, e.g. during metadata retrieval
                .build(),
            wasi_http_ctx: WasiHttpCtx::new(),
            wasi_http_hooks: PluginHttpHooks::new(),
            resource_table,
            limits: MeteredLimits::default(),
            plugin: None,
            alert_recipients: None,
            mailbox_context: None,
            server: None,
            permissions: Vec::new(),
            name: None,
            waypoint_owner: NEXT_WAYPOINT_OWNER.fetch_add(1, Ordering::Relaxed),
            waypoint_leases_allowed: true,
            deny_rule_owner: DenyRuleOwnerId::new(
                NEXT_DENY_RULE_OWNER.fetch_add(1, Ordering::Relaxed),
            ),
            entity_spawn_deny_rule_owner: EntitySpawnDenyRuleOwnerId::new(
                NEXT_ENTITY_SPAWN_DENY_RULE_OWNER.fetch_add(1, Ordering::Relaxed),
            ),
            remove_on_interaction_rule_owner: RemoveOnInteractionRuleOwnerId::new(
                NEXT_REMOVE_ON_INTERACTION_RULE_OWNER.fetch_add(1, Ordering::Relaxed),
            ),
            waypoint_lease_capacity: OnceLock::new(),
            glow_lease_capacity: OnceLock::new(),
            marketplace_metadata: None,
            native_data_folder: None,
            cache_dir: None,
        }
    }

    /// get a **borrowed** (or **owned**) [`Resource`]'s value from the resource table
    pub fn get<T: FromResource>(&self, res: &Resource<T>) -> wasmtime::Result<&T::Internal> {
        Ok(self.resource_table.get(&Resource::new_borrow(res.rep()))?)
    }

    pub fn get_mut<T: FromResource>(
        &mut self,
        res: &Resource<T>,
    ) -> wasmtime::Result<&mut T::Internal> {
        Ok(self
            .resource_table
            .get_mut(&Resource::new_borrow(res.rep()))?)
    }

    /// always returns an owned [`Resource`]
    pub fn add<T: FromResource>(&mut self, item: T::Internal) -> wasmtime::Result<Resource<T>> {
        Ok(Resource::new_own(self.resource_table.push(item)?.rep()))
    }

    /// take the value of an **owned** [`Resource`] from the resource table
    #[expect(
        clippy::needless_pass_by_value,
        reason = "Our 'cloning' then deletion of the handle wouldn't be sound if it still exists"
    )]
    pub fn take<T: FromResource>(&mut self, res: Resource<T>) -> wasmtime::Result<T::Internal> {
        debug_assert!(res.owned());
        Ok(self.resource_table.delete(Resource::new_own(res.rep()))?)
    }

    /// requires an **owned** [`Resource`]
    pub fn drop<T: FromResource>(&mut self, res: Resource<T>) -> wasmtime::Result<()> {
        self.take(res)?;
        Ok(())
    }

    pub fn discard<T: FromResource>(&mut self, res: Resource<T>) {
        let _ = self.drop(res);
    }

    pub fn discard_to_be_removed<T: FromResource>(&mut self, res: &Resource<T>) {
        assert!(res.owned());
        let _ = self
            .resource_table
            .delete::<T::Internal>(Resource::new_own(res.rep()));
    }
}

/// This trait could also be replaced with a bunch of `with: {}` definitions in the-
/// bindgen! macro. That would however enforce that said macro stays in this crate.
pub trait FromResource: Sized + 'static
where
    Resource<Self>: Send + Sync + 'static,
{
    type Internal: Send + Sync + 'static;
}

pub struct PluginHttpHooks {
    pub allow_outbound: bool,
}

impl PluginHttpHooks {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            allow_outbound: false,
        }
    }
}

impl Default for PluginHttpHooks {
    fn default() -> Self {
        Self::new()
    }
}

impl WasiHttpHooks for PluginHttpHooks {
    fn send_request(
        &mut self,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: Box<dyn Future<Output = wasmtime_wasi_http::Result<()>> + Send>,
    ) -> Box<
        dyn Future<
                Output = wasmtime_wasi_http::Result<(
                    hyper::Response<WasiBody>,
                    Box<dyn Future<Output = wasmtime_wasi_http::Result<()>> + Send>,
                )>,
            > + Send,
    > {
        if !self.allow_outbound {
            return Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) });
        }

        wasmtime_wasi_http::default_hooks().send_request(request, options, fut)
    }
}

impl WasiView for PluginHostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi_ctx,
            table: &mut self.resource_table,
        }
    }
}

impl WasiHttpView for PluginHostState {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.wasi_http_ctx,
            table: &mut self.resource_table,
            hooks: &mut self.wasi_http_hooks,
        }
    }
}
