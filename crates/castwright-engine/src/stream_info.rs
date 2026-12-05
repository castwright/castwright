// SPDX-License-Identifier: AGPL-3.0-or-later
//! The stream's title, category and tags on the platforms (§2.21, castwright/castwright#88), for
//! the API's `/stream-info`: Twitch's channel info through [`crate::twitch`], and on YouTube the
//! broadcast the next go-live uses, through [`crate::youtube`].

use std::sync::Mutex;

use serde_json::{Value, json};

use crate::{twitch, youtube};

/// The platforms, each signed in once and kept: signing in refreshes a token (Twitch's
/// rotates), so it's done again only when a platform stops taking the session.
#[derive(Default)]
pub struct Platforms {
    twitch: Mutex<Option<twitch::Api>>,
    youtube: Mutex<Option<youtube::Api>>,
    /// The `[output.youtube]` destination whose broadcast is shown: its id and key reference.
    youtube_output: Option<(String, String)>,
}

/// A session the platform no longer takes: sign in again and retry once.
fn expired(e: &str) -> bool {
    e.contains("401")
        || e.contains("nvalid OAuth token")
        || e.contains("Invalid Credentials")
        || e.contains("authError")
}

/// Run `f` on the session in `slot`, signing in with `connect` first if there's none and once
/// more if the session was refused.
fn with<A, T>(
    slot: &Mutex<Option<A>>,
    connect: impl Fn() -> Result<A, String>,
    f: impl Fn(&A) -> Result<T, String>,
) -> Result<T, String> {
    let mut slot = slot.lock().unwrap();
    if let Some(api) = slot.as_ref() {
        match f(api) {
            Ok(v) => return Ok(v),
            Err(e) if !expired(&e) => return Err(e),
            Err(_) => *slot = None,
        }
    }
    let api = connect()?;
    let r = f(&api);
    *slot = Some(api);
    r
}

impl Platforms {
    /// `youtube_output`: the `[output.youtube]` destination (id, stream key reference) whose
    /// broadcast to show and change, if the config has one.
    pub fn new(youtube_output: Option<(String, String)>) -> Self {
        Self {
            youtube_output,
            ..Default::default()
        }
    }

    fn twitch<T>(&self, f: impl Fn(&twitch::Api) -> Result<T, String>) -> Result<T, String> {
        with(&self.twitch, twitch::Api::connect, f)
    }

    /// The broadcast the next go-live uses on the YouTube destination, and `f` run on it.
    fn youtube<T>(
        &self,
        f: impl Fn(&youtube::Api, &str) -> Result<T, String>,
    ) -> Result<T, String> {
        let (_, key_ref) = self
            .youtube_output
            .as_ref()
            .ok_or("no destination has [output.youtube]")?;
        let key = crate::secrets::resolve(key_ref)?;
        with(&self.youtube, youtube::Api::connect, |api| {
            let b = api.inspect(&key)?.ok_or(
                "no broadcast is waiting on this key yet: going live creates one, titled from \
                 [output.youtube] (or the last broadcast)",
            )?;
            f(api, &b.id)
        })
    }
}

impl castwright_api::StreamInfo for Platforms {
    fn get(&self) -> Value {
        let mut out = serde_json::Map::new();
        out.insert(
            "twitch".into(),
            match self.twitch(twitch::Api::channel) {
                Ok(c) => json!(c),
                Err(e) => json!({ "error": e }),
            },
        );
        if let Some((output, _)) = &self.youtube_output {
            let mut yt = match self.youtube(|api, id| api.info(id)) {
                Ok(i) => json!(i),
                Err(e) => json!({ "error": e }),
            };
            yt["output"] = json!(output);
            out.insert("youtube".into(), yt);
        }
        Value::Object(out)
    }

    fn set(&self, change: Value) -> Result<Value, String> {
        let Value::Object(by_platform) = change else {
            return Err("expected {\"twitch\": {…}, \"youtube\": {…}}".into());
        };
        // Check everything before changing anything.
        let mut tw = None;
        let mut yt = None;
        for (platform, fields) in by_platform {
            match platform.as_str() {
                "twitch" => {
                    let u: twitch::Update =
                        serde_json::from_value(fields).map_err(|e| format!("twitch: {e}"))?;
                    u.check().map_err(|e| format!("twitch: {e}"))?;
                    tw = Some(u);
                }
                "youtube" => {
                    let u: youtube::InfoUpdate =
                        serde_json::from_value(fields).map_err(|e| format!("youtube: {e}"))?;
                    u.check().map_err(|e| format!("youtube: {e}"))?;
                    yt = Some(u);
                }
                other => {
                    return Err(format!(
                        "no platform `{other}` (`twitch` and `youtube` are)"
                    ));
                }
            }
        }
        if let Some(u) = &tw {
            self.twitch(|api| api.update(u))
                .map_err(|e| format!("twitch: {e}"))?;
        }
        if let Some(u) = &yt {
            self.youtube(|api, id| api.update_info(id, u))
                .map_err(|e| format!("youtube: {e}"))?;
        }
        Ok(castwright_api::StreamInfo::get(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_api::StreamInfo as _;

    #[test]
    fn bad_changes_are_refused_before_asking_anyone() {
        let p = Platforms::new(Some(("yt".into(), "env:CW_NO_SUCH_KEY".into())));
        assert!(p.set(json!("x")).unwrap_err().contains("expected"));
        assert!(
            p.set(json!({"mixer": {}}))
                .unwrap_err()
                .contains("no platform `mixer`")
        );
        let e = p
            .set(json!({"twitch": {"tags": ["Board Repair"]}}))
            .unwrap_err();
        assert!(e.starts_with("twitch: ") && e.contains("no spaces"), "{e}");
        let e = p.set(json!({"twitch": {"titel": "x"}})).unwrap_err();
        assert!(e.contains("titel"), "{e}");
        // A bad YouTube field stops the Twitch change too: nothing is half-applied.
        let e = p
            .set(json!({"twitch": {"title": "ok"}, "youtube": {"privacy": "friends"}}))
            .unwrap_err();
        assert!(e.starts_with("youtube: ") && e.contains("friends"), "{e}");
    }

    #[test]
    fn youtube_shows_only_with_a_youtube_destination() {
        assert!(Platforms::default().youtube(|_, _| Ok(())).is_err());
        let e = Platforms::new(Some(("yt".into(), "env:CW_NO_SUCH_KEY".into())))
            .youtube(|_, _| Ok(()))
            .unwrap_err();
        assert!(
            e.contains("CW_NO_SUCH_KEY"),
            "the key is resolved first: {e}"
        );
    }

    #[test]
    fn only_a_refused_session_signs_in_again() {
        assert!(expired("YouTube liveBroadcasts: Invalid Credentials"));
        assert!(expired("Twitch channels: Invalid OAuth token"));
        assert!(!expired("Twitch has no category called `x`"));
        let slot = Mutex::new(Some(1));
        let tries = std::cell::Cell::new(0);
        let r = with(
            &slot,
            || Ok(2),
            |n: &i32| {
                tries.set(tries.get() + 1);
                if *n == 1 {
                    Err("HTTP 401".into())
                } else {
                    Ok(*n)
                }
            },
        );
        assert_eq!(r, Ok(2));
        assert_eq!(tries.get(), 2);
        assert_eq!(*slot.lock().unwrap(), Some(2));
    }
}
