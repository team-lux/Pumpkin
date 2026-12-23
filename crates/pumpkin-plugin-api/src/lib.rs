//! Rust SDK for plugins targeting `pumpkin:plugin@0.2.1`.
//!
//! Implement [`Plugin`] and export it with [`register_plugin!`]. Register handlers in
//! [`Plugin::on_load`]; [`Plugin::new`] and [`Plugin::metadata`] stay synchronous.
//!
//! Generated imports are available through [`host`]. Their signatures follow the WIT:
//! await async calls. Constructors and event/task registration remain synchronous.
//! For fire-and-forget IPC, opt in with [`ipc::register_mailbox`] during `on_load`,
//! then use [`ipc::post_message`] and [`ipc::poll_message`] once the plugin is active.
//! These calls are synchronous and can return [`MailboxError::Busy`] without changing
//! the queue. Polling removes one message, and posting does not run a guest callback.
//! Recipe and enchantment registration helpers are async, as are the typed methods on
//! [`PersistentDataHolder`]. Initialization installs the SDK's `tracing` subscriber.
//! The synchronous `Server::publish_nation_chat` and `Server::publish_nation_action`
//! resource methods publish local-only events and require the
//! `management.nation-chat.publish` plugin permission through the WIT host.
//! Success means acceptance into the bounded local stream, not delivery.
//! This permission does not restrict legacy native Rust ABI plugins, which are fully trusted
//! and have full server access.
//!
//! A suspended callback may overlap another invocation in the same component. Do not
//! hold locks or mutable borrows across `.await`. Callback futures need not be `Send`.
//! Dropping a future does not undo host operations that have already completed.
//!
//! ## Early Development Warning
//! This SDK is in preview. Events are borrowed host resources that handlers read and edit
//! through [`events::EventRef`].
//!

use std::sync::{Arc, OnceLock};

pub use registry::LocalBoxFuture;

pub mod block;
#[cfg(all(
    feature = "armor-trim-policy",
    not(feature = "damage-admission"),
    not(feature = "rule-dimension-scope"),
    not(feature = "player-tab-state"),
    not(feature = "player-scoreboard-state"),
    not(feature = "console-command-admission"),
    not(feature = "chat-decoration"),
    not(feature = "server-stopping"),
))]
pub mod armor_trim_policy {
    //! Opt-in installation of a connected player's four-slot armor trim policy.
    //!
    //! Enable the `armor-trim-policy` feature and target the standalone
    //! `plugin-with-armor-trim-policy` world. The canonical `plugin` world and
    //! its published interfaces are unchanged, and native WIT guests stay on
    //! the canonical world. Combined-world generation with other opt-in
    //! features is not provided yet; with another feature enabled this module
    //! is not generated.
    //!
    //! Only `lux-gui` may call [`set_player_trim_policy`]. Each slot choice
    //! is either both fields absent for No Trim or both fields set to canonical
    //! `minecraft:<name>` trim pattern and trim material registry ids. The host
    //! rejects a disconnected player or invalid choice without changing state,
    //! normalizes equipped humanoid armor under the equipment lock, and syncs
    //! the resulting equipment and owner inventory. Unload cleanup is not
    //! provided in this increment.
    pub use crate::wit::pumpkin::plugin::armor_trim_policy::{TrimChoice, set_player_trim_policy};
}
pub mod core_slime;
#[cfg(feature = "damage-admission")]
pub mod damage_admission;
pub mod damage_target;
pub mod datapack;
pub mod deny_rules;
#[cfg(feature = "rule-dimension-scope")]
pub mod deny_rules_with_dimension_scope;
pub mod enchantment;
pub mod entity_glow;
pub mod entity_spawn_deny_rules;
mod ext;
pub mod forms;
pub mod inventory;
pub mod ipc;
pub mod item;
mod keys;
pub mod logging;
pub mod mobs;
pub mod permissions;
pub mod persistent_data;
pub mod player_waypoint;
#[cfg(feature = "player-tab-state")]
pub mod player_tab_state {
    //! Opt-in accessors for the Tab list values stored on the host.
    //!
    //! Enable the `player-tab-state` feature and target one of the opt-in
    //! `plugin-with-player-tab-state` worlds to use these functions. The
    //! canonical `plugin` world and its `player` interface are unchanged, and
    //! native WIT guests stay on the canonical world.
    //!
    //! Each getter returns the value currently stored on the host for the
    //! player, not a guarantee that every client has received or applied it:
    //! setters store before broadcasting, concurrent broadcasts are not
    //! serialized, and the host uses relaxed atomics.
    pub use crate::wit::pumpkin::plugin::player_tab_state::{
        get_tab_list_latency, get_tab_list_listed, get_tab_list_order,
    };
}
#[cfg(feature = "player-scoreboard-state")]
pub mod player_scoreboard_state {
    //! Opt-in presence check for the host's per-player custom scoreboard.
    //!
    //! Enable the `player-scoreboard-state` feature (which also enables
    //! `player-tab-state`) and target one of the opt-in worlds that imports both
    //! `player-tab-state` and `player-scoreboard-state`. The canonical `plugin`
    //! world and the published `player-tab-state` interface are unchanged, and
    //! native WIT guests stay on the canonical world.
    //!
    //! `has_custom_scoreboard` reads the host's existing per-player custom
    //! scoreboard option, including an empty active custom board, rather than
    //! counting objectives or teams. It is a point-in-time read that can change
    //! under concurrent scoreboard updates.
    pub use crate::wit::pumpkin::plugin::player_scoreboard_state::has_custom_scoreboard;
}
#[cfg(feature = "console-command-admission")]
pub mod console_command_admission {
    //! Opt-in submission of server console commands through host admission.
    //!
    //! Enable the `console-command-admission` feature and target one of the
    //! opt-in worlds that imports `console-command-admission`. The canonical
    //! `plugin` world is unchanged, and native WIT guests stay on the canonical
    //! world. The host requires the optional
    //! `management.console-command.submit` permission to be requested and
    //! explicitly allowed in configuration.
    //!
    //! [`submit_command`] is synchronous and nonblocking: it reserves a bounded
    //! queue entry and result slot for the calling plugin load and returns
    //! whether the command was accepted, duplicate, busy, denied, or
    //! unavailable. The host dispatches accepted commands asynchronously through
    //! its console lock and `ServerCommandEvent`, without calling back into the
    //! guest during submission. Unload is synchronized with the dispatch
    //! boundary; server stop is checked when observed. After the event, the host
    //! cancels the command if unload closed the load or stop was observed before
    //! dispatch is committed. Once committed, unload or stop does not recall the
    //! dispatch, which may still run after unload or stop begins. [`take_result`]
    //! returns a completed [`DispatchResult`] once and removes it;
    //! [`DispatchResult::Dispatched`] means only that dispatch was committed,
    //! not that the command succeeded.
    //!
    //! Both functions encode their string inputs as UTF-8 bytes for the WIT
    //! `list<u8>` parameters; invalid or oversized bytes are rejected by the host.
    pub use crate::host::console_command_admission::{DispatchResult, SubmitResult};

    /// Submits one console command under `key`; both are encoded as UTF-8.
    #[must_use]
    pub fn submit_command(key: &str, command: &str) -> SubmitResult {
        crate::host::console_command_admission::submit_command(key.as_bytes(), command.as_bytes())
    }

    /// Takes one completed dispatch result for `key`, encoded as UTF-8.
    #[must_use]
    pub fn take_result(key: &str) -> Option<DispatchResult> {
        crate::host::console_command_admission::take_result(key.as_bytes())
    }
}
#[cfg(feature = "chat-decoration")]
pub mod chat_decoration {
    //! Opt-in attachment of plain prefix and suffix text to a live chat event.
    //!
    //! Enable the `chat-decoration` feature and target one of the opt-in
    //! worlds that imports `chat-decoration`. The canonical `plugin` world,
    //! its published interfaces, and the native WIT ABI are unchanged. The
    //! host requires the optional `management.global-chat.decorate` permission
    //! to be requested and explicitly allowed in configuration.
    //!
    //! [`set_async_player_chat_decoration`] writes to exactly the supplied live
    //! `AsyncPlayerChatEvent` during a blocking handler. Passing `None` for
    //! both sides clears the decoration. Each supplied side is encoded as
    //! UTF-8 bytes for the WIT `list<u8>` parameters and must be nonempty, at
    //! most 128 UTF-8 bytes, and contain no control characters or `§`. The
    //! decoration is invalidated if a later handler changes the event format.
    pub use crate::host::chat_decoration::ChatDecorationError;

    /// Attaches optional plain prefix and suffix text to `event`.
    ///
    /// This targets exactly the live event resource; it is not a callback or
    /// per-player hint. Call it after writing the event format, or expect a
    /// later format change to invalidate the decoration.
    ///
    /// # Errors
    ///
    /// Returns [`ChatDecorationError::Denied`] without the optional permission,
    /// [`ChatDecorationError::Invalid`] for empty, non-UTF-8, oversized, or
    /// control-bearing text, and [`ChatDecorationError::Unavailable`] when the
    /// event is not a mutable `AsyncPlayerChatEvent`.
    pub fn set_async_player_chat_decoration(
        event: &crate::Event,
        prefix: Option<&str>,
        suffix: Option<&str>,
    ) -> Result<(), ChatDecorationError> {
        crate::host::chat_decoration::set_async_player_chat_decoration(
            event,
            prefix.map(str::as_bytes),
            suffix.map(str::as_bytes),
        )
    }
}
pub mod recipe;
pub mod remove_on_interaction_rules;
#[cfg(feature = "rule-dimension-scope")]
pub mod remove_on_interaction_rules_with_dimension_scope;
pub mod team;

pub mod ai;
pub mod commands;
pub mod display;
pub mod events;
pub mod gametest;
mod registry;
pub mod scheduler;
pub mod worldgen;

/// The generated `pumpkin:plugin@0.2.1` guest bindings
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    clippy::too_many_arguments,
    missing_docs
)]
pub mod wit {
    macro_rules! generate_world {
        ($world:literal) => {
            wit_bindgen::generate!({
                path: "../pumpkin-plugin-wit/v0.2",
                world: $world,
                pub_export_macro: true,
                additional_type_attributes: {
                    "pumpkin:plugin/uuid@0.2.1/uuid": [#[derive(PartialEq, Eq, Hash)]],
                },
                chainable_methods: [
                    "pumpkin:plugin/command@0.2.1#command",
                    "pumpkin:plugin/command@0.2.1#command-node",
                    "pumpkin:plugin/text@0.2.1#text-component"
                ]
            });
        };
    }

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
        not(feature = "armor-trim-policy"),
    ))]
    generate_world!("plugin");

    #[cfg(all(
        feature = "armor-trim-policy",
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-armor-trim-policy");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-rule-dimension-scope");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission-and-rule-dimension-scope");

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-player-tab-state");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission-and-player-tab-state");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-rule-dimension-scope-and-player-tab-state");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state");

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-player-tab-state-and-player-scoreboard-state");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-console-command-admission");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission-and-console-command-admission");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-rule-dimension-scope-and-console-command-admission");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-console-command-admission"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-player-tab-state-and-console-command-admission");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-console-command-admission"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-console-command-admission"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-console-command-admission"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-player-scoreboard-state-and-console-command-admission"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-chat-decoration");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission-and-chat-decoration");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-rule-dimension-scope-and-chat-decoration");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission-and-rule-dimension-scope-and-chat-decoration");

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-player-tab-state-and-chat-decoration");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-damage-admission-and-player-tab-state-and-chat-decoration");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-rule-dimension-scope-and-player-tab-state-and-chat-decoration");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-player-tab-state-and-player-scoreboard-state-and-chat-decoration");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-chat-decoration"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!("plugin-with-console-command-admission-and-chat-decoration");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        not(feature = "server-stopping"),
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-damage-admission-and-server-stopping");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-rule-dimension-scope-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-damage-admission-and-rule-dimension-scope-and-server-stopping");

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-player-tab-state-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-damage-admission-and-player-tab-state-and-server-stopping");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-rule-dimension-scope-and-player-tab-state-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-player-tab-state-and-player-scoreboard-state-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-console-command-admission-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        not(feature = "chat-decoration"),
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-chat-decoration-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-damage-admission-and-chat-decoration-and-server-stopping");

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-rule-dimension-scope-and-chat-decoration-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!("plugin-with-player-tab-state-and-chat-decoration-and-server-stopping");

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-player-scoreboard-state-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        not(feature = "console-command-admission"),
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        not(feature = "player-tab-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        not(feature = "player-scoreboard-state"),
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        not(feature = "rule-dimension-scope"),
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        not(feature = "damage-admission"),
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );

    #[cfg(all(
        feature = "damage-admission",
        feature = "rule-dimension-scope",
        feature = "player-tab-state",
        feature = "player-scoreboard-state",
        feature = "console-command-admission",
        feature = "chat-decoration",
        feature = "server-stopping",
    ))]
    generate_world!(
        "plugin-with-damage-admission-and-rule-dimension-scope-and-player-tab-state-and-player-scoreboard-state-and-console-command-admission-and-chat-decoration-and-server-stopping"
    );
}

/// Host interfaces, with the async and synchronous functions the WIT declares
pub use wit::pumpkin::plugin as host;

/// Command WIT API re-exports.
pub mod command {
    pub use crate::wit::pumpkin::plugin::command::{
        Arg, ArgumentType, Command, CommandError, CommandNode, CommandSender, CommandSuggestion,
        CommandSuggestions, ConsumedArgs, StringType, SuggestionRequest,
    };
}

pub use wit::pumpkin::plugin::{
    advancement as advancement_wit, bedrock_packets, block_entity, boss_bar,
    command as command_wit, common,
    context::{self, MarketplaceMetadata},
    damage_types as damage_types_wit, data_components, datapack as datapack_wit,
    display as display_wit, enchantments as enchantments_wit, entity,
    entity_statuses as entity_statuses_wit,
    entity_types::EntityType,
    event as events_wit, game_events as game_events_wit, gui, i18n, inventory as inventory_wit,
    item_stack, java_dialogs, java_packets, particles, permission, player, potions as potions_wit,
    recipe as recipe_wit, scoreboard, screens as screens_wit, server, statistics as statistics_wit,
    uuid, world,
};

// Convenience re-exports of commonly-used plugin types so plugin authors can
// name them directly (e.g. build an `ItemStack` for a GUI or `/give`).
pub use block::{BlockStateTypeExt, BlockTypeExt, IntoBlockKey};
pub use damage_types_wit::DamageType;
pub use datapack::{DatapackInfo, DatapackManager, EnablePosition};
pub use display::{
    BillboardMode, BlockDisplayEntity, DisplayEntity, DisplayEntityExt, DisplayKind,
    DisplayTransformation, EntityDisplayExt, InteractionEntity, ItemDisplayEntity, ItemDisplayMode,
    Quaternionf, RuntimeDisplay, TextAlignment, TextDisplayEntity, TextDisplayEntityExt,
    TransformationBuilder, Vector3f,
};
pub use enchantment::{
    AttributeModifierSlot, CustomEnchantment, CustomEnchantmentValue, Enchantment,
    EnchantmentBuilder, EnchantmentError, EnchantmentManager, RegistrableEnchantment,
};
pub use entity_statuses_wit::EntityStatus;
pub use events::{EventAccessError, EventHandler, EventKind, EventRef};
pub use ext::player::{PlayerCooldownExt, PlayerEnderChestExt};
pub use game_events_wit::GameEvent;
pub use host::game_rules::{GameRule, GameRuleValue};
pub use host::world::{ChunkBuffer, GenerationPhase};
pub use inventory::{Inventory, PlayerInventory};
pub use item::{IntoItemKey, ItemStackExt};
pub use mobs::{
    Ageable, AgeableData, Cat, CatData, Creeper, CreeperData, DyeColor, Enderman, EndermanData,
    EntityCastExt, Fox, FoxData, IronGolem, IronGolemData, MobCast, MobData, Sheep, SheepData,
    Shulker, ShulkerData, Slime, SlimeData, Villager, VillagerData, VillagerProfession, Wolf,
    WolfData, Zombie, ZombieData,
};
pub use persistent_data::PersistentDataHolder;
pub use potions_wit::PotionType;
pub use recipe::{
    CookingRecipeBuilder, Ingredient, RecipeCategory, RecipeError, RecipeManager,
    RegistrableRecipe, ShapedRecipeBuilder, ShapelessRecipeBuilder,
};
pub use screens_wit::Screen;
pub use statistics_wit::{CustomStatistic, StatisticCategory};
pub use team::{PlayerTeamExt, ScoreboardTeamExt, Team, TeamSettingsBuilder};
pub use wit::pumpkin::plugin::attributes::{Attribute, AttributeModifier, ModifierOperation};
pub use wit::pumpkin::plugin::item_stack::{ItemAttributeModifier, ItemStack};
pub use wit::pumpkin::plugin::player::{
    BedrockMinecraftVersion, BedrockPlayer, JavaMinecraftVersion, JavaPlayer, Player,
};
pub use wit::pumpkin::plugin::scoreboard::{CollisionRule, NametagVisibility, TeamSettings};
pub use wit::pumpkin::plugin::server::Dimension;
pub use wit::pumpkin::plugin::world::{
    Block, BlockDirection, BlockState, BlockStateInfo, Flammable, LivingEntity, Mob, PathNodeType,
    RayTraceBlockResult, RayTraceEntityResult, RaycastResult, World, WorldBorder,
};
pub use worldgen::{ChunkGenerator, GeneratorManager, register_chunk_generator};

/// Advancement WIT API re-exports.
pub mod advancement {
    pub use crate::wit::pumpkin::plugin::advancement::{
        AdvancementDisplay, AdvancementInfo, AdvancementProgress, FrameType,
    };
}

/// Java dialog WIT API re-exports.
pub mod java_dialog {
    pub use crate::wit::pumpkin::plugin::java_dialogs::{
        Action, ActionButton, AfterAction, CustomClickAction, Dialog, DialogBody, DialogInput,
        DialogInputBool, DialogInputNumberRange, DialogInputSingleOption, DialogInputText,
        DialogType, Link, LinkLabel, LinkType,
    };
}

// The types most plugins name directly
pub use host::{
    context::Context,
    event::{Event, EventPriority, EventType},
    ipc::{IpcMessage, MailboxError, MailboxMessage, PluginId},
    server::Server,
    text::{self, TextComponent},
    world::Entity,
};

/// The result type used by plugin callbacks
pub type Result<T, E = String> = core::result::Result<T, E>;

pub use wit::exports::pumpkin::plugin::metadata::PluginMetadata;

/// The entry point of a plugin
///
/// Implement it on one type and hand that type to [`register_plugin!`]; the host creates it once
/// and then drives it through [`on_load`](Self::on_load), the callbacks and [`on_unload`](Self::on_unload)
///
/// Only [`new`](Self::new) and [`metadata`](Self::metadata) are required
#[allow(
    async_fn_in_trait,
    unused_variables,
    reason = "guest futures are intentionally not Send and defaults ignore their arguments"
)]
pub trait Plugin: Send + Sync + 'static {
    /// Creates the plugin
    ///
    /// The host calls this once from the synchronous `init-plugin` export for bootstrap wiring
    /// The [`Context`] and awaitable setup belong in [`on_load`](Self::on_load)
    fn new() -> Self
    where
        Self: Sized;

    /// Returns a pure snapshot of the plugin metadata
    ///
    /// The host reads this once, right after `init-plugin`; it is a synchronous export that
    /// returns by value, so it must not call host imports
    fn metadata(&self) -> PluginMetadata;

    /// Called when the plugin is loaded
    ///
    /// This is where handlers are registered, through the [`Context`] for events, commands and
    /// permissions and through the [`scheduler`], [`ai`] and [`worldgen`] modules for the rest
    ///
    /// # Errors
    ///
    /// An error fails the load: the host reports it as an initialization failure, calls
    /// [`on_unload`](Self::on_unload) and discards the plugin
    async fn on_load(&self, context: Context) -> Result<()> {
        Ok(())
    }

    /// Called before the plugin goes away
    ///
    /// The host also calls this after a failed [`on_load`](Self::on_load), so it has to cope with
    /// registrations that are only partly done
    ///
    /// # Errors
    ///
    /// The host ignores the result at every call site, so an error here is dropped
    async fn on_unload(&self, context: Context) -> Result<()> {
        Ok(())
    }

    /// Called when another plugin sends this one a message with [`host::ipc::send_ipc_message`]
    ///
    /// `sender` is the name of the sending plugin, and the sender awaits the reply; the default
    /// rejects every message
    ///
    /// # Errors
    ///
    /// The error string reaches the sender as the inner `Err` of its `send_ipc_message` call
    async fn handle_ipc_message(
        &self,
        sender: PluginId,
        message: IpcMessage,
    ) -> Result<IpcMessage, String> {
        Err("this plugin cannot receive messages".to_string())
    }

    /// Decides a hit aimed at a registered living non-player target. Only the
    /// `damage-admission` feature exports this callback.
    ///
    /// This runs after the host's damage events and before its native target
    /// armor, cooldown, and effects. The request amount is the value after the
    /// damage events edited it. Return `false` to refuse the hit, like a cancelled
    /// damage event. Return `true` to report success while skipping the native
    /// target effects; caller-side success effects still run.
    #[cfg(feature = "damage-admission")]
    async fn admit_damage(&self, request: damage_admission::DamageRequest) -> bool;

    /// Handles one dedicated poll of the server-stopping notification. Only the
    /// `server-stopping` feature exports this callback.
    ///
    /// The host calls this once per server on ordinary shutdown (`/stop` or a
    /// termination signal) and on management shutdown, before the plugin
    /// scheduler is torn down. It is never called for plugin reload. The
    /// callback must return promptly; return `true` when the plugin needs
    /// another dedicated poll of the same stopping notification, and the host
    /// calls again about every 25 ms until it returns `false` or the bounded
    /// window (about 2 s) expires. Scheduled plugin tasks do not tick during
    /// the window. Final player saves follow this window.
    #[cfg(feature = "server-stopping")]
    async fn on_server_stopping(&self, _server: &Server) -> bool {
        false
    }
}

trait ErasedPlugin: Send + Sync {
    fn metadata(&self) -> PluginMetadata;
    fn on_load(&self, context: Context) -> LocalBoxFuture<'_, Result<()>>;
    fn on_unload(&self, context: Context) -> LocalBoxFuture<'_, Result<()>>;
    fn handle_ipc_message(
        &self,
        sender: PluginId,
        message: IpcMessage,
    ) -> LocalBoxFuture<'_, Result<IpcMessage, String>>;
    #[cfg(feature = "damage-admission")]
    fn admit_damage(&self, request: damage_admission::DamageRequest) -> LocalBoxFuture<'_, bool>;
    #[cfg(feature = "server-stopping")]
    fn on_server_stopping<'a>(&'a self, server: &'a Server) -> LocalBoxFuture<'a, bool>;
}

impl<P: Plugin> ErasedPlugin for P {
    fn metadata(&self) -> PluginMetadata {
        Plugin::metadata(self)
    }

    fn on_load(&self, context: Context) -> LocalBoxFuture<'_, Result<()>> {
        Box::pin(Plugin::on_load(self, context))
    }

    fn on_unload(&self, context: Context) -> LocalBoxFuture<'_, Result<()>> {
        Box::pin(Plugin::on_unload(self, context))
    }

    fn handle_ipc_message(
        &self,
        sender: PluginId,
        message: IpcMessage,
    ) -> LocalBoxFuture<'_, Result<IpcMessage, String>> {
        Box::pin(Plugin::handle_ipc_message(self, sender, message))
    }

    #[cfg(feature = "damage-admission")]
    fn admit_damage(&self, request: damage_admission::DamageRequest) -> LocalBoxFuture<'_, bool> {
        Box::pin(Plugin::admit_damage(self, request))
    }

    #[cfg(feature = "server-stopping")]
    fn on_server_stopping<'a>(&'a self, server: &'a Server) -> LocalBoxFuture<'a, bool> {
        Box::pin(Plugin::on_server_stopping(self, server))
    }
}

static PLUGIN: OnceLock<Arc<dyn ErasedPlugin>> = OnceLock::new();

// The plugin is cloned out of the cell, so no borrow of the cell outlives the lookup
fn plugin() -> Arc<dyn ErasedPlugin> {
    #[allow(
        clippy::expect_used,
        reason = "the host calls init-plugin before any callback"
    )]
    PLUGIN
        .get()
        .cloned()
        .expect("init-plugin must run before other plugin callbacks")
}

/// The functions [`register_plugin!`] forwards every export to, not part of the public API
///
/// Each one is a thin hop into a table in this crate; keeping them here instead of in the macro
/// means the logic is compiled once and the expansion stays easy to read
#[doc(hidden)]
pub mod runtime {
    use super::{
        Arc, Context, IpcMessage, PLUGIN, Plugin, PluginId, PluginMetadata, Result, plugin,
    };
    use crate::{
        Event, Server, ai, commands, events,
        host::{
            command::{
                CommandError, CommandSender, CommandSuggestions, ConsumedArgs, SuggestionRequest,
            },
            world::{ChunkBuffer, Entity, GenerationPhase},
        },
        scheduler, worldgen,
    };

    pub use crate::gametest::{
        invoke_async_test, invoke_block_predicate, invoke_entity_predicate, invoke_test,
        invoke_void,
    };

    pub fn init_plugin<P: Plugin>() {
        let _ = tracing::subscriber::set_global_default(crate::logging::WitSubscriber::new());
        PLUGIN.get_or_init(|| Arc::new(P::new()));
    }

    #[must_use]
    pub fn metadata() -> PluginMetadata {
        plugin().metadata()
    }

    pub async fn on_load(context: Context) -> Result<()> {
        plugin().on_load(context).await
    }

    pub async fn on_unload(context: Context) -> Result<()> {
        plugin().on_unload(context).await
    }

    pub async fn handle_event(event_id: u32, server: Server, event: &Event) {
        events::dispatch(event_id, server, event).await;
    }

    pub async fn handle_command(
        command_id: u32,
        sender: CommandSender,
        server: Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        commands::dispatch_command(command_id, sender, server, args).await
    }

    pub async fn handle_command_suggestion(
        handler_id: u32,
        sender: CommandSender,
        server: Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        commands::dispatch_suggestion(handler_id, sender, server, request).await
    }

    pub async fn handle_task(handler_id: u32, server: Server) {
        scheduler::dispatch(handler_id, server).await;
    }

    pub async fn handle_ipc_message(
        sender: PluginId,
        message: IpcMessage,
    ) -> Result<IpcMessage, String> {
        plugin().handle_ipc_message(sender, message).await
    }

    #[cfg(feature = "damage-admission")]
    pub async fn admit_damage(
        world_name: String,
        dimension: String,
        target_id: i32,
        attacker: Option<crate::damage_admission::Uuid>,
        damage: f32,
        damage_type: crate::damage_admission::DamageType,
    ) -> bool {
        plugin()
            .admit_damage(crate::damage_admission::DamageRequest {
                world_name,
                dimension,
                target_id,
                attacker,
                damage,
                damage_type,
            })
            .await
    }

    #[cfg(feature = "server-stopping")]
    pub async fn on_server_stopping(server: &Server) -> bool {
        plugin().on_server_stopping(server).await
    }

    pub async fn handle_ai_goal_can_start(goal_id: u32, server: Server, entity: Entity) -> bool {
        ai::can_start(goal_id, server, entity).await
    }

    pub async fn handle_ai_goal_should_continue(
        goal_id: u32,
        server: Server,
        entity: Entity,
    ) -> bool {
        ai::should_continue(goal_id, server, entity).await
    }

    pub async fn handle_ai_goal_start(goal_id: u32, server: Server, entity: Entity) {
        ai::start(goal_id, server, entity).await;
    }

    pub async fn handle_ai_goal_tick(goal_id: u32, server: Server, entity: Entity) {
        ai::tick(goal_id, server, entity).await;
    }

    pub async fn handle_ai_goal_stop(goal_id: u32, server: Server, entity: Entity) {
        ai::stop(goal_id, server, entity).await;
    }

    pub async fn handle_generate_phase(
        generator_id: u32,
        phase: GenerationPhase,
        chunk: ChunkBuffer,
    ) {
        worldgen::dispatch(generator_id, phase, chunk).await;
    }
}

/// Runtime glue used by [`register_plugin!`] on native (`cdylib`) targets to bridge
/// `wit-bindgen`'s Rust-level `register_import_resolver` and `cabi_realloc` to the host loader
#[cfg(not(target_family = "wasm"))]
#[doc(hidden)]
pub mod native_wit_rt {
    use core::ptr::NonNull;

    struct SendPtr(*mut ());

    // SAFETY: The host passes a thread-safe context pointer (or null) alongside a `'static`
    // resolver function pointer whose lifetime spans the loaded dynamic library.
    unsafe impl Send for SendPtr {}
    // SAFETY: Same as `Send`; the host resolver is required to be safe to invoke concurrently.
    unsafe impl Sync for SendPtr {}

    pub unsafe fn cabi_realloc(
        old_ptr: *mut u8,
        old_len: usize,
        align: usize,
        new_len: usize,
    ) -> *mut u8 {
        // SAFETY: forwards the host's allocation request unchanged to wit-bindgen's allocator.
        unsafe { wit_bindgen::rt::cabi_realloc(old_ptr, old_len, align, new_len) }
    }

    pub unsafe fn set_import_resolver(
        resolver: unsafe extern "C" fn(*mut (), *const u8, usize, *const u8, usize) -> *mut (),
        ctx: *mut (),
    ) {
        let ctx = SendPtr(ctx);
        // SAFETY: the resolver and context stay valid for the lifetime of the loaded library.
        unsafe {
            wit_bindgen::rt::register_import_resolver(move |module, name| {
                let ctx = &ctx;
                let ptr = resolver(
                    ctx.0,
                    module.as_ptr(),
                    module.len(),
                    name.as_ptr(),
                    name.len(),
                );
                NonNull::new(ptr)
            });
        }
    }
}

#[cfg(feature = "damage-admission")]
#[doc(hidden)]
#[macro_export]
macro_rules! __pumpkin_damage_admission_guest {
    ($component:ty) => {
        impl $crate::wit::exports::pumpkin::plugin::damage_admission::Guest for $component {
            async fn admit_damage(
                world_name: ::std::string::String,
                dimension: ::std::string::String,
                target_id: i32,
                attacker: ::core::option::Option<$crate::wit::pumpkin::plugin::uuid::Uuid>,
                damage: f32,
                damage_type: $crate::wit::pumpkin::plugin::damage_types::DamageType,
            ) -> bool {
                $crate::runtime::admit_damage(
                    world_name,
                    dimension,
                    target_id,
                    attacker,
                    damage,
                    damage_type,
                )
                .await
            }
        }
    };
}

#[cfg(not(feature = "damage-admission"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __pumpkin_damage_admission_guest {
    ($component:ty) => {};
}

#[cfg(feature = "server-stopping")]
#[doc(hidden)]
#[macro_export]
macro_rules! __pumpkin_server_stopping_guest {
    ($component:ty) => {
        impl $crate::wit::exports::pumpkin::plugin::server_stopping::Guest for $component {
            async fn on_server_stopping(server: &$crate::host::server::Server) -> bool {
                $crate::runtime::on_server_stopping(server).await
            }
        }
    };
}

#[cfg(not(feature = "server-stopping"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __pumpkin_server_stopping_guest {
    ($component:ty) => {};
}

/// Registers a type as the plugin and exports the plugin world from the final component
///
/// Call it once, at the top level of the plugin crate, with a type that implements [`Plugin`]
///
/// # Why this is a macro
///
/// `init-plugin` has to construct your plugin type, and the generated `Guest` traits are
/// implemented in the crate that exports them
///
/// The macro implements the three `Guest` traits of the world (the callbacks, `metadata` and the
/// `GameTest` callbacks) on a private type and exports it, so no symbol has to be resolved at
/// link time; each method forwards to this crate's tables and holds no logic of its own
///
/// ```rust,ignore
/// register_plugin!(MyPlugin);
/// ```
#[macro_export]
macro_rules! register_plugin {
    ($plugin_type:ty) => {
        const _: () = {
            struct PumpkinPluginComponent;

            impl $crate::wit::Guest for PumpkinPluginComponent {
                fn init_plugin() {
                    $crate::runtime::init_plugin::<$plugin_type>();
                }

                async fn on_load(
                    context: $crate::host::context::Context,
                ) -> ::core::result::Result<(), ::std::string::String> {
                    $crate::runtime::on_load(context).await
                }

                async fn on_unload(
                    context: $crate::host::context::Context,
                ) -> ::core::result::Result<(), ::std::string::String> {
                    $crate::runtime::on_unload(context).await
                }

                async fn handle_event(
                    event_id: u32,
                    server: $crate::host::server::Server,
                    event: &$crate::host::event::Event,
                ) {
                    $crate::runtime::handle_event(event_id, server, event).await;
                }

                async fn handle_command(
                    command_id: u32,
                    sender: $crate::host::command::CommandSender,
                    server: $crate::host::server::Server,
                    args: $crate::host::command::ConsumedArgs,
                ) -> ::core::result::Result<i32, $crate::host::command::CommandError> {
                    $crate::runtime::handle_command(command_id, sender, server, args).await
                }

                async fn handle_command_suggestion(
                    handler_id: u32,
                    sender: $crate::host::command::CommandSender,
                    server: $crate::host::server::Server,
                    request: $crate::host::command::SuggestionRequest,
                ) -> $crate::host::command::CommandSuggestions {
                    $crate::runtime::handle_command_suggestion(handler_id, sender, server, request)
                        .await
                }

                async fn handle_task(handler_id: u32, server: $crate::host::server::Server) {
                    $crate::runtime::handle_task(handler_id, server).await;
                }

                async fn handle_ipc_message(
                    sender: $crate::host::ipc::PluginId,
                    message: $crate::host::ipc::IpcMessage,
                ) -> ::core::result::Result<$crate::host::ipc::IpcMessage, ::std::string::String>
                {
                    $crate::runtime::handle_ipc_message(sender, message).await
                }

                async fn handle_ai_goal_can_start(
                    goal_id: u32,
                    server: $crate::host::server::Server,
                    entity: $crate::host::world::Entity,
                ) -> bool {
                    $crate::runtime::handle_ai_goal_can_start(goal_id, server, entity).await
                }

                async fn handle_ai_goal_should_continue(
                    goal_id: u32,
                    server: $crate::host::server::Server,
                    entity: $crate::host::world::Entity,
                ) -> bool {
                    $crate::runtime::handle_ai_goal_should_continue(goal_id, server, entity).await
                }

                async fn handle_ai_goal_start(
                    goal_id: u32,
                    server: $crate::host::server::Server,
                    entity: $crate::host::world::Entity,
                ) {
                    $crate::runtime::handle_ai_goal_start(goal_id, server, entity).await;
                }

                async fn handle_ai_goal_tick(
                    goal_id: u32,
                    server: $crate::host::server::Server,
                    entity: $crate::host::world::Entity,
                ) {
                    $crate::runtime::handle_ai_goal_tick(goal_id, server, entity).await;
                }

                async fn handle_ai_goal_stop(
                    goal_id: u32,
                    server: $crate::host::server::Server,
                    entity: $crate::host::world::Entity,
                ) {
                    $crate::runtime::handle_ai_goal_stop(goal_id, server, entity).await;
                }

                async fn handle_generate_phase(
                    generator_id: u32,
                    phase: $crate::host::world::GenerationPhase,
                    chunk: $crate::host::world::ChunkBuffer,
                ) {
                    $crate::runtime::handle_generate_phase(generator_id, phase, chunk).await;
                }
            }

            $crate::__pumpkin_damage_admission_guest!(PumpkinPluginComponent);
            $crate::__pumpkin_server_stopping_guest!(PumpkinPluginComponent);

            impl $crate::wit::exports::pumpkin::plugin::metadata::Guest for PumpkinPluginComponent {
                fn get_metadata() -> $crate::wit::exports::pumpkin::plugin::metadata::PluginMetadata
                {
                    $crate::runtime::metadata()
                }
            }

            impl $crate::wit::exports::pumpkin::plugin::gametest_callbacks::Guest
                for PumpkinPluginComponent
            {
                fn invoke_void(callback: $crate::gametest::VoidCallbackId) {
                    $crate::runtime::invoke_void(&callback);
                }

                fn invoke_test(
                    callback: $crate::gametest::TestCallbackId,
                    test: $crate::gametest::Test,
                ) {
                    $crate::runtime::invoke_test(&callback, test);
                }

                async fn invoke_async_test(
                    callback: $crate::gametest::AsyncTestCallbackId,
                    test: $crate::gametest::Test,
                ) {
                    $crate::runtime::invoke_async_test(&callback, test).await;
                }

                fn invoke_block_predicate(
                    callback: $crate::gametest::BlockPredicateCallbackId,
                    permutation: $crate::gametest::BlockPermutation,
                ) -> bool {
                    $crate::runtime::invoke_block_predicate(&callback, permutation)
                }

                fn invoke_entity_predicate(
                    callback: $crate::gametest::EntityPredicateCallbackId,
                    entity: &$crate::host::world::Entity,
                ) -> bool {
                    $crate::runtime::invoke_entity_predicate(&callback, entity)
                }
            }

    $crate::wit::export!(PumpkinPluginComponent with_types_in $crate::wit);

            #[cfg(not(target_family = "wasm"))]
            #[unsafe(export_name = "__pumpkin_native_wit_cabi_realloc")]
            pub unsafe extern "C" fn __pumpkin_native_wit_cabi_realloc(
                old_ptr: *mut u8,
                old_len: usize,
                align: usize,
                new_len: usize,
            ) -> *mut u8 {
                unsafe { $crate::native_wit_rt::cabi_realloc(old_ptr, old_len, align, new_len) }
            }

            #[cfg(not(target_family = "wasm"))]
            #[unsafe(export_name = "__pumpkin_native_wit_set_import_resolver")]
            pub unsafe extern "C" fn __pumpkin_native_wit_set_import_resolver(
                resolver: unsafe extern "C" fn(
                    *mut (),
                    *const u8,
                    usize,
                    *const u8,
                    usize,
                ) -> *mut (),
                ctx: *mut (),
            ) {
                unsafe { $crate::native_wit_rt::set_import_resolver(resolver, ctx) };
            }
        };
    };
}
