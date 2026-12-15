use pumpkin_plugin_api_v0_2::{
    Context, Plugin, PluginMetadata, Result,
    ipc::{self, MailboxError},
    register_plugin,
};

struct Fixture;

impl Plugin for Fixture {
    fn new() -> Self {
        Self
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "é".repeat(128),
            version: "1".into(),
            authors: vec![],
            description: String::new(),
            dependencies: vec![],
            permissions: vec![],
        }
    }

    async fn on_load(&self, _context: Context) -> Result<()> {
        ipc::register_mailbox().map_err(|error| format!("{error:?}"))
    }

    async fn handle_ipc_message(&self, _sender: String, _message: Vec<u8>) -> Result<Vec<u8>> {
        use pumpkin_plugin_api_v0_2::host::ipc::post_message;

        static OVER_LIMIT_MESSAGE: [u8; 16_385] = [0; 16_385];
        static LARGE_ID: [u8; 99_991] = [b'x'; 99_991];
        static LARGE_MESSAGE: [u8; 99_989] = [0; 99_989];
        let recipient = "é".repeat(128);

        for id in [&[][..], &[0xff], &[b'x'; 257], &LARGE_ID] {
            if !matches!(post_message(id, &[]), Err(MailboxError::InvalidPluginId)) {
                return Err(format!("expected invalid recipient (length {})", id.len()));
            }
        }
        for message in [&OVER_LIMIT_MESSAGE[..], &LARGE_MESSAGE] {
            if !matches!(
                post_message(&[b'x'; 251], message),
                Err(MailboxError::MessageTooLarge)
            ) {
                return Err(format!(
                    "expected oversized message (length {})",
                    message.len()
                ));
            }
        }
        if !matches!(
            post_message(&LARGE_ID, &LARGE_MESSAGE),
            Err(MailboxError::InvalidPluginId)
        ) || !matches!(
            post_message(&LARGE_ID, &[0; 7_913]),
            Err(MailboxError::InvalidPluginId)
        ) {
            return Err("expected invalid recipient regardless of payload length".into());
        }
        for message in [&[][..], &[42; 16_384]] {
            ipc::post_message(&recipient, message).map_err(|error| format!("{error:?}"))?;
            let actual = ipc::poll_message()
                .map_err(|error| format!("{error:?}"))?
                .ok_or("accepted message was not queued")?;
            if actual.sender != recipient || actual.message != message {
                return Err("unexpected queued message".into());
            }
        }
        Ok(b"passed".to_vec())
    }

    #[cfg(feature = "damage-admission")]
    async fn admit_damage(
        &self,
        _request: pumpkin_plugin_api_v0_2::damage_admission::DamageRequest,
    ) -> bool {
        true
    }
}

register_plugin!(Fixture);
