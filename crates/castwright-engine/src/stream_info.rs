// SPDX-License-Identifier: AGPL-3.0-or-later
//! The stream's title, category and tags on the platforms (§2.21, castwright/castwright#88), for
//! the API's `/stream-info`. Twitch for now, through [`crate::twitch`].

use std::sync::Mutex;

use serde_json::{Value, json};

use crate::twitch::{Api, Update};

/// One Twitch session, kept between calls: signing in refreshes (and rotates) the stored
/// token, so it's done once, and again only when Twitch stops taking the session.
#[derive(Default)]
pub struct Platforms {
    twitch: Mutex<Option<Api>>,
}

impl Platforms {
    /// Run `f` on the Twitch session, signing in first if there's none and once more if the
    /// session was refused (an expired token).
    fn with_twitch<T>(&self, f: impl Fn(&Api) -> Result<T, String>) -> Result<T, String> {
        let mut slot = self.twitch.lock().unwrap();
        if let Some(api) = slot.as_ref() {
            match f(api) {
                Ok(v) => return Ok(v),
                Err(e) if !e.contains("401") && !e.contains("nvalid OAuth token") => {
                    return Err(e);
                }
                Err(_) => *slot = None,
            }
        }
        let api = Api::connect()?;
        let r = f(&api);
        *slot = Some(api);
        r
    }
}

impl castwright_api::StreamInfo for Platforms {
    fn get(&self) -> Value {
        let twitch = match self.with_twitch(Api::channel) {
            Ok(c) => json!(c),
            Err(e) => json!({ "error": e }),
        };
        json!({ "twitch": twitch })
    }

    fn set(&self, change: Value) -> Result<Value, String> {
        let Value::Object(by_platform) = change else {
            return Err("expected {\"twitch\": {…}}".into());
        };
        for (platform, fields) in by_platform {
            match platform.as_str() {
                "twitch" => {
                    let u: Update =
                        serde_json::from_value(fields).map_err(|e| format!("twitch: {e}"))?;
                    u.check().map_err(|e| format!("twitch: {e}"))?;
                    self.with_twitch(|api| api.update(&u))
                        .map_err(|e| format!("twitch: {e}"))?;
                }
                other => return Err(format!("no platform `{other}` (only `twitch` so far)")),
            }
        }
        Ok(castwright_api::StreamInfo::get(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_api::StreamInfo as _;

    #[test]
    fn bad_changes_are_refused_before_asking_twitch() {
        let p = Platforms::default();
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
    }
}
