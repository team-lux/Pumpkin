#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    pub fn handle_command_suggestion(
        &self,
        player: &Arc<Player>,
        packet: &SCommandSuggestion<'_>,
        server: &Arc<Server>,
    ) {
        let Some(cmd) = &packet.command.get(1..) else {
            return;
        };

        let Some((_, word)) = cmd.rsplit_once(char::is_whitespace) else {
            return;
        };

        let suggestions = server
            .command_dispatcher
            .load()
            .suggest(cmd, &player.get_command_source(server));

        // Java indexes the full chat input, including the slash, in UTF-16 units.
        let start = packet.command.len() - word.len();
        let response = CCommandSuggestions::new(
            packet.id,
            (packet.command[..start].encode_utf16().count() as i32).into(),
            (word.encode_utf16().count() as i32).into(),
            suggestions.into(),
        );

        player.try_send_client_packet(&response);
    }
}
