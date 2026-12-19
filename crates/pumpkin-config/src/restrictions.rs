use serde::{Deserialize, Serialize};

/// Item and entity restriction configuration.
///
/// These settings are opt-in. Every setting is disabled by default so a server
/// without explicit restriction configuration behaves like vanilla.
#[derive(Default, Deserialize, Serialize, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct RestrictionsConfig {
    /// Whether prohibited potion variants are removed from a real player's
    /// carried inventory when the player logs in.
    ///
    /// The check covers the main inventory, armor, off-hand, and the contents of
    /// carried containers nested inside those stacks. Ender chest contents are
    /// not covered. It runs once per login after saved inventory data is loaded
    /// and before the player is admitted; it does not scan continuously.
    #[toml(default = Self::default().remove_banned_potions_on_login)]
    pub remove_banned_potions_on_login: bool,

    /// Whether to deny a real Java player's use of a prohibited potion variant
    /// held in the active hand, and a dispenser launching one as a splash or
    /// lingering projectile.
    ///
    /// This blocks the use action itself and is separate from
    /// [`Self::remove_banned_potions_on_login`]; neither setting implies the
    /// other. A denied dispenser launch is skipped before the dispense event and
    /// before the stack is split, so the potion stays in the dispenser unspent:
    /// no dispense event fires and no projectile, sound, or particles follow. It
    /// covers only a Java player using the item in hand and a dispenser launching
    /// a splash or lingering potion: Bedrock players, potions a dispenser ejects
    /// without launching, brewing, witch and other mob use, and how a potion was
    /// obtained are not covered.
    #[toml(default = Self::default().deny_banned_potion_use)]
    pub deny_banned_potion_use: bool,

    /// Whether to deny a brewing stand producing a prohibited potion variant.
    ///
    /// The check uses the result the stand would actually produce for the current
    /// ingredient, so only banned named forms are blocked. A brew with a mix of
    /// permitted and prohibited potion slots still applies the permitted slots. A
    /// stand whose potion slots would all produce a prohibited result does not start
    /// a brew, so no fuel or ingredient is spent on it.
    ///
    /// This covers brewing only: existing potions are not removed, and potions that
    /// enter the stand by other means are not affected. It is separate from
    /// [`Self::deny_banned_potion_use`] and [`Self::remove_banned_potions_on_login`].
    #[toml(default = Self::default().deny_banned_potion_brewing)]
    pub deny_banned_potion_brewing: bool,

    /// Whether to deny a player's direct pickup of a ground item whose top-level
    /// stack is a prohibited named potion variant.
    ///
    /// The item is left on the ground: no pickup event fires and the inventory is
    /// not changed, so nothing is granted, consumed, or voided. Only the top-level
    /// stack of an item entity is checked. Potions nested inside a carried
    /// container (such as a shulker box or bundle), potions already in an
    /// inventory, and potions obtained by other means are not covered. This is
    /// separate from [`Self::deny_banned_potion_use`],
    /// [`Self::deny_banned_potion_brewing`] and
    /// [`Self::remove_banned_potions_on_login`]; none of them implies another.
    #[toml(default = Self::default().deny_banned_potion_pickup)]
    pub deny_banned_potion_pickup: bool,

    /// Whether to deny a creative Java player setting a prohibited potion variant
    /// into an inventory slot through the creative inventory.
    ///
    /// The top-level stack of the request is checked before the slot is written, so
    /// the server stack is left unchanged: a denied request fires no creative event
    /// and the client is sent the existing inventory resync. Potions nested inside a
    /// carried container are not scanned, and potions obtained by other means are
    /// not affected. This is separate from
    /// [`Self::deny_banned_potion_use`], [`Self::deny_banned_potion_brewing`],
    /// [`Self::deny_banned_potion_pickup`] and
    /// [`Self::remove_banned_potions_on_login`]; none of them implies another.
    #[toml(default = Self::default().deny_banned_potion_creative_slot)]
    pub deny_banned_potion_creative_slot: bool,

    /// Whether to deny a real Java player taking a prohibited potion variant out of
    /// a non-player container slot into their own inventory with a shift-click
    /// (quick-move) or a hotbar/off-hand number-key swap.
    ///
    /// This covers looting a container and acquiring a villager trade result the same
    /// way. The source slot is re-read under the handler lock just before the move, so
    /// the top-level stack that is actually about to move is the one checked. A denied
    /// move leaves the stack where it is and resyncs the screen, so nothing is granted,
    /// consumed, or deleted. The player's own inventory screen is exempt: its
    /// non-player slots are only the personal crafting grid, and moving within the
    /// player's own inventory is not affected. Cursor clicks, click-and-drag, drop and
    /// close actions, the creative inventory, potions nested inside a carried
    /// container, and Bedrock players are not covered. This is separate from
    /// [`Self::deny_banned_potion_use`], [`Self::deny_banned_potion_brewing`],
    /// [`Self::deny_banned_potion_pickup`],
    /// [`Self::deny_banned_potion_creative_slot`] and
    /// [`Self::remove_banned_potions_on_login`]; none of them implies another.
    #[toml(default = Self::default().deny_banned_potion_container_take)]
    pub deny_banned_potion_container_take: bool,

    /// Whether bare `/nc` toggles a player's plain chat to the nation chat endpoint.
    ///
    /// Disabled by default, and Java edition only. When enabled, bare `/nc` flips a
    /// per-player session flag with on/off feedback, and while it is on the player's
    /// validated chat lines are sent to the registered `lux-nations-internal-chat`
    /// command instead of public chat. The toggle refuses to turn on while the
    /// endpoint is missing, or the endpoint or the `nc` command is disabled or
    /// inactive; an already-on player whose routing becomes unavailable gets a
    /// notice and the line is dropped, never broadcast publicly. Turning the toggle
    /// off always works. `/nc <message>` and chat reports are unaffected.
    #[toml(default = Self::default().enable_nation_chat_toggle)]
    pub enable_nation_chat_toggle: bool,
}
