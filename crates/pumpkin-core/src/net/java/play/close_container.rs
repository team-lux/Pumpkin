#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    pub fn handle_close_container(&self, player: &Arc<Player>, window_id: i32) {
        player.close_matching_screen(Some(window_id));
    }
}
