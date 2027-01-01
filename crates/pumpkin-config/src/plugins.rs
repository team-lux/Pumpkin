use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Plugin system configuration.
#[derive(Deserialize, Serialize, Clone, Debug, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct PluginsConfig {
    /// Whether the plugin system is enabled. If false, no plugins will be loaded.
    #[toml(default = Self::default().enabled)]
    pub enabled: bool,
    /// Whether to watch the plugins directory and automatically hot-reload modified plugins.
    #[toml(default = Self::default().hot_reload)]
    pub hot_reload: bool,
    /// Whether the server asks for confirmation in the console when a plugin requests new permissions.
    #[toml(default = Self::default().ask_permission_confirmation)]
    pub ask_permission_confirmation: bool,
    /// Whether to allow loading unsigned WASM plugins.
    #[toml(default = Self::default().allow_unsigned)]
    pub allow_unsigned: bool,
    /// List of permissions that are globally pre-approved for all plugins (bypassing confirmation).
    #[toml(default = Self::default().allowed_permissions)]
    pub allowed_permissions: Vec<String>,
    /// List of permissions that are globally blocked for all plugins.
    #[toml(default = Self::default().blocked_permissions)]
    pub blocked_permissions: Vec<String>,
    /// Whether host environment variables are inherited into WASI environments by default without explicit permissions.
    #[toml(default = Self::default().inherit_env)]
    pub inherit_env: bool,
    /// Whether network sockets in plugins are restricted to localhost/loopback by default.
    #[toml(default = Self::default().loopback_only)]
    pub loopback_only: bool,
    /// Optional global maximum memory limit in megabytes (MB) per plugin instance.
    /// If not set, memory is only constrained by the host system's available memory.
    #[toml(default = Self::default().max_memory_mb)]
    pub max_memory_mb: Option<u64>,
    /// Per-plugin configuration and overrides, keyed by plugin name.
    ///
    /// Each entry is named after the plugin it applies to (for example `my_plugin`).
    /// You only need to list the plugins you actually want to configure or override.
    ///
    /// Example:
    ///
    /// ```toml
    /// [plugins.overrides.my_plugin]
    /// enabled = true
    /// allow_unsigned = true
    /// max_memory_mb = 128
    /// allowed_permissions = ["fs.read.data", "fs.write.data"]
    /// blocked_permissions = ["network.outbound"]
    /// loopback_only = true
    ///
    /// [plugins.overrides.my_plugin.environment]
    /// MY_API_KEY = "secret_key"
    /// ```
    #[toml(default = Self::default().overrides)]
    pub overrides: HashMap<String, PluginOverride>,
    /// Whether Pumpkin should verify WASM plugin signatures before loading.
    #[toml(default = Self::default().verify_signatures)]
    pub verify_signatures: bool,
    /// Maximum active-or-pending Java waypoint leases one connection may hold, shared by every
    /// plugin store on that connection.
    ///
    /// Omitted or 0 uses the built-in default (64). Positive values are clamped to the supported
    /// maximum of 1024, matching the per-connection stateless waypoint and pending-transition
    /// bounds. Set this at least as high as the number of tracked cores one viewer may need. This
    /// setting is server-wide; per-plugin overrides cannot change a shared connection bound.
    #[toml(default = Self::default().waypoint_leases_per_connection)]
    pub waypoint_leases_per_connection: Option<u32>,
    /// Name of the single plugin allowed to own Java locator-bar waypoints.
    ///
    /// When set to a non-empty plugin name, generic and unleased Java waypoint packets are
    /// suppressed on every connection, including vanilla command waypoints, raw or generic plugin
    /// sends, and `PacketSentEvent` replacements or extras. Only tracked-waypoint leases admitted
    /// for the named plugin can then reach clients; its existing track, update, untrack, and
    /// cleanup operations are unaffected. Omitted or empty disables the restriction.
    #[toml(default = Self::default().waypoint_owner)]
    pub waypoint_owner: Option<String>,
    /// Maximum waypoint-lease resources one plugin store may retain.
    ///
    /// This also covers resources retained by cancelled calls until store teardown. Omitted or 0
    /// uses the capped default of 256 retained resources. An explicit positive value is trusted
    /// operator configuration that bounds host resource use for that store; choose it to cover the
    /// configured maximum players and cores per viewer with headroom for retained cleanup handles.
    /// A per-plugin override takes precedence over this global value.
    #[toml(default = Self::default().waypoint_leases_per_store)]
    pub waypoint_leases_per_store: Option<u32>,
    /// Maximum transient glow-lease resources one plugin store may retain.
    ///
    /// This covers active and retained glow-lease handles until store teardown. Omitted or 0
    /// uses the default of 256 retained resources. An explicit positive value is trusted
    /// operator configuration that bounds host resource use for that store; choose it to cover
    /// the configured maximum players and entities with headroom for retained handles. A
    /// per-plugin override takes precedence over this global value.
    #[toml(default = Self::default().glow_leases_per_store)]
    pub glow_leases_per_store: Option<u32>,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hot_reload: false,
            ask_permission_confirmation: true,
            allow_unsigned: true,
            allowed_permissions: Vec::new(),
            blocked_permissions: Vec::new(),
            inherit_env: false,
            loopback_only: false,
            max_memory_mb: None,
            overrides: HashMap::new(),
            verify_signatures: true,
            waypoint_leases_per_connection: None,
            waypoint_owner: None,
            waypoint_leases_per_store: None,
            glow_leases_per_store: None,
        }
    }
}

impl PluginsConfig {
    /// Returns the configured locator-waypoint owner plugin name, if any.
    ///
    /// Omitted, empty, and whitespace-only values disable ownership restriction.
    #[must_use]
    pub fn waypoint_owner_name(&self) -> Option<&str> {
        self.waypoint_owner
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }
}

/// Settings for a single plugin, letting a server owner turn it off or change
/// its permissions, unsigned execution policy, memory limit, or environment variables.
#[derive(Deserialize, Serialize, Clone, Debug, toml_spanner::Toml)]
#[serde(default)]
#[toml(ignore_unknown_fields, recoverable)]
pub struct PluginOverride {
    /// Audited event handlers that tolerate island order when combat targets are grouped.
    #[toml(default = Self::default().grouped_island_events)]
    pub grouped_island_events: Vec<String>,
    /// Play packet handlers only translate Java clients with a different wire layout.
    #[toml(default = Self::default().translation_only)]
    pub translation_only: bool,
    /// Whether this specific plugin is enabled. If set to `false`, the plugin will be ignored during loading.
    #[toml(default = Self::default().enabled)]
    pub enabled: bool,
    /// Override whether this plugin is allowed to run if unsigned.
    #[toml(default = Self::default().allow_unsigned)]
    pub allow_unsigned: Option<bool>,
    /// Optional maximum memory limit in megabytes (MB) for this specific plugin.
    /// Overrides the global `max_memory_mb` setting if specified.
    #[toml(default = Self::default().max_memory_mb)]
    pub max_memory_mb: Option<u64>,
    /// Permissions pre-approved specifically for this plugin (skips interactive confirmation).
    #[toml(default = Self::default().allowed_permissions)]
    pub allowed_permissions: Vec<String>,
    /// Additional permissions blocked specifically for this plugin.
    #[toml(default = Self::default().blocked_permissions)]
    pub blocked_permissions: Vec<String>,
    /// Override whether network access is restricted to loopback for this plugin.
    #[toml(default = Self::default().loopback_only)]
    pub loopback_only: Option<bool>,
    /// Custom environment variables passed directly to this plugin's WASI environment.
    #[toml(default = Self::default().environment)]
    pub environment: HashMap<String, String>,
    /// Maximum waypoint-lease resources this plugin's store may retain.
    ///
    /// Overrides the global `waypoint_leases_per_store` value. Omitted or 0 falls back to the
    /// global value, then to the capped default of 256 retained resources. This does not change
    /// the shared per-connection bound; `waypoint_leases_per_connection` is server-wide.
    #[toml(default = Self::default().waypoint_leases_per_store)]
    pub waypoint_leases_per_store: Option<u32>,
    /// Maximum transient glow-lease resources this plugin's store may retain.
    ///
    /// Overrides the global `glow_leases_per_store` value. Omitted or 0 falls back to the
    /// global value, then to the default of 256 retained resources. Positive values are trusted
    /// operator configuration that bounds host resource use for this store; choose them to
    /// cover the configured maximum players and entities with headroom for retained handles.
    #[toml(default = Self::default().glow_leases_per_store)]
    pub glow_leases_per_store: Option<u32>,
}

impl Default for PluginOverride {
    fn default() -> Self {
        Self {
            grouped_island_events: Vec::new(),
            translation_only: false,
            enabled: true,
            allow_unsigned: None,
            max_memory_mb: None,
            allowed_permissions: Vec::new(),
            blocked_permissions: Vec::new(),
            loopback_only: None,
            environment: HashMap::new(),
            waypoint_leases_per_store: None,
            glow_leases_per_store: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config() {
        let config = PluginsConfig::default();
        assert!(config.enabled);
        assert!(!config.hot_reload);
        assert!(config.ask_permission_confirmation);
        assert!(config.allow_unsigned);
        assert!(config.allowed_permissions.is_empty());
        assert!(config.blocked_permissions.is_empty());
        assert!(!config.inherit_env);
        assert!(!config.loopback_only);
        assert_eq!(config.max_memory_mb, None);
        assert!(config.overrides.is_empty());
        assert!(config.verify_signatures);
        assert_eq!(config.waypoint_leases_per_connection, None);
        assert_eq!(config.waypoint_leases_per_store, None);
    }

    #[test]
    fn parse_toml_overrides() {
        let toml_str = r#"
            enabled = true
            hot_reload = true
            ask_permission_confirmation = false
            allow_unsigned = false
            allowed_permissions = ["fs:read:data"]
            blocked_permissions = ["network:outbound"]
            inherit_env = true
            loopback_only = true
            max_memory_mb = 256
            verify_signatures = false

            [overrides.my_plugin]
            enabled = false
            allow_unsigned = true
            max_memory_mb = 128
            allowed_permissions = ["network:tcp"]
            blocked_permissions = ["fs:write:data"]
            loopback_only = false

            [overrides.my_plugin.environment]
            API_KEY = "12345"
        "#;

        let config: PluginsConfig = toml::from_str(toml_str).unwrap();
        assert!(config.enabled);
        assert!(config.hot_reload);
        assert!(!config.ask_permission_confirmation);
        assert!(!config.allow_unsigned);
        assert_eq!(config.allowed_permissions, vec!["fs:read:data"]);
        assert_eq!(config.blocked_permissions, vec!["network:outbound"]);
        assert!(config.inherit_env);
        assert!(config.loopback_only);
        assert_eq!(config.max_memory_mb, Some(256));
        assert!(!config.verify_signatures);

        let override_cfg = config.overrides.get("my_plugin").unwrap();
        assert!(!override_cfg.enabled);
        assert_eq!(override_cfg.allow_unsigned, Some(true));
        assert_eq!(override_cfg.max_memory_mb, Some(128));
        assert_eq!(override_cfg.allowed_permissions, vec!["network:tcp"]);
        assert_eq!(override_cfg.blocked_permissions, vec!["fs:write:data"]);
        assert_eq!(override_cfg.loopback_only, Some(false));
        assert_eq!(override_cfg.environment.get("API_KEY").unwrap(), "12345");
    }
}
