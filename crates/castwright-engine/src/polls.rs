// SPDX-License-Identifier: AGPL-3.0-or-later
//! The engine's side of polls (#443): opening and closing them on Twitch and YouTube, for the
//! API's `/polls` ([`castwright_api::polls`]). The counts come back by other ways: Twitch's
//! through EventSub ([`crate::eventsub::to_poll`]), YouTube's through the live chat reader
//! ([`crate::youtube_chat::to_poll`]), and chat votes from the chat the engine relays.
//!
//! - **Twitch:** `POST /helix/polls` and `PATCH /helix/polls`, with the broadcaster's sign-in.
//!   It needs `channel:manage:polls`; a sign-in from before polls is `sign_in_again`. A
//!   channel without Affiliate or Partner counts chat votes instead.
//! - **YouTube:** a `pollEvent` inserted into the broadcast's live chat, closed with
//!   `liveChatMessages.transition`. Only while the live chat reader has a chat: otherwise
//!   `not_live`.
//!
//! Everything here blocks; the API calls it off the async workers.

use std::sync::Arc;

use castwright_api::polls::PollPlatforms;
use castwright_core::polls::{Missing, Opened, PollSpec, Side};

use crate::stream_info::Platforms;

/// The live chat a YouTube poll goes in: the running reader's, if there is one.
pub type LiveChat = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// [`PollPlatforms`] over the engine's platform sign-ins.
pub struct Backend {
    platforms: Arc<Platforms>,
    live_chat: LiveChat,
}

impl Backend {
    pub fn new(platforms: Arc<Platforms>, live_chat: LiveChat) -> Self {
        Self {
            platforms,
            live_chat,
        }
    }
}

impl PollPlatforms for Backend {
    fn open(&self, side: Side, spec: &PollSpec) -> Result<Opened, Missing> {
        match side {
            Side::Twitch => self.platforms.twitch_poll_open(spec),
            Side::Youtube => match (self.live_chat)() {
                Some(chat) => self.platforms.youtube_poll_open(&chat, spec),
                None if self.platforms.off() => {
                    Err(Missing::new("off", crate::secrets::PLATFORMS_OFF))
                }
                None => Err(Missing::new(
                    "not_live",
                    "YouTube isn't live: polls go in a live broadcast's chat",
                )),
            },
        }
    }

    fn close(&self, side: Side, platform_id: &str) -> Result<Option<Vec<u64>>, String> {
        match side {
            Side::Twitch => self.platforms.twitch_poll_close(platform_id),
            Side::Youtube => self.platforms.youtube_poll_close(platform_id),
        }
    }
}
