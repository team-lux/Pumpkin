#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_util::text::color::RGBColor;
use pumpkin_util::translation::Locale;

// Lux War palette and feedback markers from docs/design/reference/DESIGN.md.
const PRIMARY: RGBColor = RGBColor::new(0xAE, 0x6A, 0xFF);
const SECONDARY: RGBColor = RGBColor::new(0xD1, 0x9A, 0xFF);
const WHITE: RGBColor = RGBColor::new(0xFF, 0xFF, 0xFF);

pub(super) fn prose(text: &'static str) -> TextComponent {
    TextComponent::text(text).color_rgb(WHITE)
}

pub(super) fn highlight(text: &'static str) -> TextComponent {
    TextComponent::text(text).color_rgb(SECONDARY).bold()
}

pub(super) fn value(text: &'static str) -> TextComponent {
    TextComponent::text(text).color_rgb(PRIMARY)
}

pub(super) fn compose(parts: impl IntoIterator<Item = TextComponent>) -> TextComponent {
    parts
        .into_iter()
        .fold(prose(""), |line, part| line.add_child(part))
}

fn feedback_line(marker: &'static str, body: TextComponent) -> TextComponent {
    prose("")
        .add_child(TextComponent::text(marker).color_rgb(SECONDARY).bold())
        .add_child(TextComponent::text(" "))
        .add_child(body)
}

pub(super) fn warning_line(body: TextComponent) -> TextComponent {
    feedback_line("[!]", body)
}

fn success_line(body: TextComponent) -> TextComponent {
    feedback_line("[✔]", body)
}

pub(super) fn nation_chat_message(
    locale: Locale,
    en: TextComponent,
    ko: TextComponent,
) -> TextComponent {
    if locale == Locale::KoKr { ko } else { en }
}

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
        let body = nation_chat_message(
            locale,
            compose([
                highlight("Nation chat"),
                prose(" toggle is "),
                value("unavailable"),
                prose(" while chat reports are "),
                value("enabled"),
                prose(". Use "),
                value("/nc <message>"),
                prose(" directly."),
            ]),
            compose([
                prose("채팅 신고가 "),
                value("켜져 있는 동안에는"),
                prose(" "),
                highlight("국가 채팅"),
                prose(" 전환을 "),
                value("사용할 수 없습니다"),
                prose(". "),
                value("/nc <메시지>"),
                prose("를 직접 사용하세요."),
            ]),
        );
        player.send_system_message(&warning_line(body));
        return true;
    }
    if !enabled && !JavaClient::nation_chat_routing_available(server) {
        let body = nation_chat_message(
            locale,
            compose([
                highlight("Nation chat"),
                prose(" is "),
                value("unavailable"),
                prose(" right now, so the toggle was "),
                value("not enabled"),
                prose("."),
            ]),
            compose([
                prose("현재 "),
                highlight("국가 채팅"),
                prose("을 "),
                value("사용할 수 없어"),
                prose(" 전환이 "),
                value("켜지지 않았습니다"),
                prose("."),
            ]),
        );
        player.send_system_message(&warning_line(body));
        return true;
    }

    player
        .nation_chat_enabled
        .store(!enabled, Ordering::Relaxed);
    let body = if enabled {
        nation_chat_message(
            locale,
            compose([
                highlight("Nation chat"),
                prose(" "),
                value("disabled"),
                prose(": chat is public again."),
            ]),
            compose([
                highlight("국가 채팅"),
                prose("이 "),
                value("꺼졌습니다"),
                prose(": 채팅이 다시 공개됩니다."),
            ]),
        )
    } else {
        nation_chat_message(
            locale,
            compose([
                highlight("Nation chat"),
                prose(" "),
                value("enabled"),
                prose(": your chat goes to your "),
                highlight("nation"),
                prose(". Use "),
                value("/nc"),
                prose(" again to turn it off."),
            ]),
            compose([
                highlight("국가 채팅"),
                prose("이 "),
                value("켜졌습니다"),
                prose(": 채팅이 "),
                highlight("국가"),
                prose("로 전송됩니다. "),
                value("/nc"),
                prose("를 다시 입력하면 꺼집니다."),
            ]),
        )
    };
    player.send_system_message(&success_line(body));
    true
}
