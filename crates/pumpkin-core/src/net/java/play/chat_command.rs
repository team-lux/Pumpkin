#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_util::translation::Locale;

impl JavaClient {
    /// Command root the nation plugin lane registers to receive host-routed nation chat.
    ///
    /// Delivery is name-based: any installed plugin that registers this root is trusted and
    /// receives the routed lines, so two plugins using the name would collide.
    pub(super) const NATION_CHAT_ENDPOINT: &'static str = "lux-nations-internal-chat";

    /// Player-facing command whose disabled state also gates routed chat.
    pub(super) const NATION_CHAT_COMMAND: &'static str = "nc";

    /// Whether routed chat can be delivered: the endpoint is registered and neither it nor the
    /// player-facing `nc` command is disabled or inactive.
    pub(super) fn nation_chat_routing_available(server: &Server) -> bool {
        let dispatcher = server.command_dispatcher.load();
        dispatcher.has_command(Self::NATION_CHAT_ENDPOINT)
            && !dispatcher.is_disabled(Self::NATION_CHAT_ENDPOINT)
            && !dispatcher.is_disabled(Self::NATION_CHAT_COMMAND)
    }

    pub(super) fn nation_chat_line(
        locale: Locale,
        en: &'static str,
        ko: &'static str,
    ) -> &'static str {
        if locale == Locale::KoKr { ko } else { en }
    }

    pub async fn handle_chat_command(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        command: &SChatCommand<'_>,
    ) {
        player.update_last_action_time();
        if player.check_chat_spam(server, crate::entity::player::SpamType::Command) {
            return;
        }
        // Keep a leading slash: a client typing `//wand` (WorldEdit style) sends `/wand`, and the
        // dispatcher decides itself whether that slash belongs to the command name or is a prefix.
        let command_str = command.command;
        send_cancellable! {{
            server;
            PlayerCommandPreprocessEvent {
                player: player.clone(),
                command: command_str.to_string(),
                cancelled: false
            };

            'after: {
                let command = event.command;

                // Bare `/nc` toggles routed chat only when the host enables it; arguments keep
                // going to the registered `nc` command.
                if command.trim() == Self::NATION_CHAT_COMMAND
                    && toggle_nation_chat(player, server)
                {
                    return;
                }

                let dispatcher = server.command_dispatcher.load();
                dispatcher.handle_command(
                    &player.get_command_source(server),
                    &command,
                );

                #[cfg(target_os = "linux")]
                server.management_hub.publish_local_player_command(
                    player.gameprofile.id,
                    &player.gameprofile.name,
                    &command,
                );
                server.publish_plugin_player_command(
                    player.gameprofile.id,
                    &player.gameprofile.name,
                    &command,
                );

                if server.advanced_config.commands.log_console {
                    info!(
                        "Player ({}): executed command /{}",
                        player.gameprofile.name,
                        command
                    );
                }
            }
        }}
    }
}

/// Toggles routed nation chat for a Java player when the toggle setting is enabled.
///
/// Returns `false` when the setting is disabled so bare `/nc` still falls through to the
/// command dispatcher. Refusals due to chat reports or unavailable routing are handled with
/// localized feedback and return `true`.
pub fn toggle_nation_chat(player: &Player, server: &Server) -> bool {
    if !server
        .advanced_config
        .restrictions
        .enable_nation_chat_toggle
    {
        return false;
    }
    let locale: Locale = player.config.load().locale.parse().unwrap_or(Locale::EnUs);
    let enabled = player.nation_chat_enabled.load(Ordering::Relaxed);

    if server.basic_config.allow_chat_reports {
        player.send_system_message(&TextComponent::text(JavaClient::nation_chat_line(
            locale,
            "Nation chat toggle is unavailable while chat reports are enabled. Use /nc <message> directly.",
            "채팅 신고가 켜져 있는 동안에는 국가 채팅 전환을 사용할 수 없습니다. /nc <메시지>를 직접 사용하세요.",
        )));
        return true;
    }
    if !enabled && !JavaClient::nation_chat_routing_available(server) {
        player.send_system_message(&TextComponent::text(JavaClient::nation_chat_line(
            locale,
            "Nation chat is unavailable right now, so the toggle was not enabled.",
            "현재 국가 채팅을 사용할 수 없어 전환이 켜지지 않았습니다.",
        )));
        return true;
    }

    player
        .nation_chat_enabled
        .store(!enabled, Ordering::Relaxed);
    player.send_system_message(&TextComponent::text(if enabled {
        JavaClient::nation_chat_line(
            locale,
            "Nation chat disabled: chat is public again.",
            "국가 채팅이 꺼졌습니다: 채팅이 다시 공개됩니다.",
        )
    } else {
        JavaClient::nation_chat_line(
            locale,
            "Nation chat enabled: your chat goes to your nation. Use /nc again to turn it off.",
            "국가 채팅이 켜졌습니다: 채팅이 국가로 전송됩니다. /nc를 다시 입력하면 꺼집니다.",
        )
    }));
    true
}
