use pumpkin_data::world::{MSG_COMMAND_INCOMING, MSG_COMMAND_OUTGOING};
use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::{TextComponent, color::NamedColor};

use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::client_parsed::MessageArgumentType;
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::node::Redirection;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::EntityBase;
use crate::plugin::PluginManager;
use tracing::info;

const NAMES: [&str; 3] = ["msg", "tell", "w"];
const DESCRIPTION: &str = "Sends a private message to one or more players.";
const PERMISSION: &str = "minecraft:command.msg";

struct MsgExecutor;

fn whisper_prefix(context: &CommandContext, from: &str, to: &str) -> Option<TextComponent> {
    let server = context.server();
    let request = serde_json::to_vec(&["whisper", from, to]).ok()?;
    let mut prefix = None;
    PluginManager::block_on_dispatch(
        server,
        std::pin::pin!(async {
            if let Ok(Ok(reply)) = server
                .plugin_manager
                .send_message("pumpkin", "lux-style", &request)
                .await
            {
                prefix = serde_json::from_slice(&reply).ok();
            }
        }),
    );
    prefix
}

impl CommandExecutor for MsgExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let targets = EntityArgumentType::get_players(context, "targets")?;
        let msg = StringArgumentType::get(context, "message")?;

        let sender_name = &context.source.display_name;
        let msg_text = TextComponent::text(msg.to_string());

        let sender = context.source.player_or_none();
        let from = sender.as_ref().map_or_else(
            || sender_name.clone().get_text_java(),
            |player| player.gameprofile.name.clone(),
        );
        for target in &targets {
            // Only the names go to the formatter. Delivery and the literal body stay here.
            if let Some(prefix) = whisper_prefix(context, &from, &target.gameprofile.name) {
                let line = prefix.add_child(msg_text.clone().color_named(NamedColor::White));
                target.send_system_message(&line);
                if let Some(player) = &sender {
                    player.send_system_message(&line);
                } else if context.source.output.is_console() && !context.source.silent {
                    info!("{}", line.to_pretty_console());
                } else {
                    context.source.send_feedback(line, false);
                }
            } else if let Some(player) = &sender {
                player.send_message(
                    &msg_text,
                    MSG_COMMAND_OUTGOING,
                    &player.get_display_name(),
                    Some(&target.get_display_name()),
                );
                target.send_message(
                    &msg_text,
                    MSG_COMMAND_INCOMING,
                    &player.get_display_name(),
                    Some(&target.get_display_name()),
                );
            } else {
                let target_name = target.get_display_name();
                target.send_message(
                    &msg_text,
                    MSG_COMMAND_INCOMING,
                    sender_name,
                    Some(&target_name),
                );
                let outgoing = TextComponent::translate_cross(
                    "commands.message.display.outgoing",
                    "commands.message.display.outgoing",
                    [target_name, msg_text.clone()],
                );
                // Vanilla sends the outgoing line to the command source. The console keeps its
                // feedback in the server log, so it goes through the logger like `/say` does.
                if context.source.output.is_console() && !context.source.silent {
                    info!("{}", outgoing.to_pretty_console());
                } else {
                    context.source.send_feedback(outgoing, false);
                }
            }
        }

        Ok(targets.len() as i32)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Zero),
    ));

    let [main, aliases @ ..] = NAMES;
    let msg = dispatcher.register(
        command(main, DESCRIPTION).requires(PERMISSION).then(
            argument("targets", EntityArgumentType::Players)
                .then(argument("message", MessageArgumentType).executes(MsgExecutor)),
        ),
    );
    // `tell` and `w` redirect to `msg`, as in vanilla's `MsgCommand`.
    for alias in aliases {
        dispatcher.register(
            command(alias, DESCRIPTION)
                .requires(PERMISSION)
                .redirect(Redirection::Local(msg.into())),
        );
    }
}
