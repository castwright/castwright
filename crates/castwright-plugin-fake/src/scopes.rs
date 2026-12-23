// SPDX-License-Identifier: MIT OR Apache-2.0
//! The method → scope table from spec §3, the plugin's side of it.

/// A method's scope. `events:publish:<platform>` is resolved from the call's params.
pub const METHODS: &[(&str, &str)] = &[
    ("status.get", "state:read"),
    ("stats.get", "state:read"),
    ("catalog.get", "state:read"),
    ("filters.list", "state:read"),
    ("program.get", "state:read"),
    ("live.get", "state:read"),
    ("stream-info.get", "state:read"),
    ("audio.get", "state:read"),
    ("audio.devices", "state:read"),
    ("audio.filters", "state:read"),
    ("profiles.get", "state:read"),
    ("profiles.layout.get", "state:read"),
    ("stream-type.get", "state:read"),
    ("themes.list", "state:read"),
    ("themes.get", "state:read"),
    ("themes.active", "state:read"),
    ("scene.still", "state:read"),
    ("data.get", "data:read"),
    ("data.watch", "data:read"),
    ("bench.job", "data:read"),
    ("dj.get", "data:read"),
    ("predictions.get", "events:read"),
    ("data.set", "data:write:own"),
    ("chat.publish", "chat:publish"),
    ("chat.get", "chat:read"),
    ("stream-events.publish", "events:publish:<platform>"),
    ("stream-events.remove", "events:publish:<platform>"),
    ("stream-events.get", "events:read"),
    ("goals.get", "events:read"),
    ("credits.get", "events:read"),
    ("plugin.action.result", "actions:provide"),
    ("plugins.invoke", "actions:invoke"),
    ("plugins.actions", "actions:invoke"),
    ("points.get", "points:read"),
    ("points.balances", "points:read"),
    ("points.leaderboard", "events:read"),
    ("points.spend", "points:spend"),
    ("points.award", "points:award"),
    ("program.switch", "scenes:switch"),
    ("stream-type.set", "scenes:switch"),
    ("edit.get", "scenes:edit"),
    ("edit.config", "scenes:edit"),
    ("edit.apply", "scenes:edit"),
    ("edit.undo", "scenes:edit"),
    ("edit.redo", "scenes:edit"),
    ("live.set", "live:control"),
    ("live.preflight", "live:control"),
    ("live.youtube-retry", "live:control"),
    ("stream-info.set", "stream-info:write"),
    ("audio.set", "audio:write"),
    ("audio.program.set", "audio:write"),
    ("audio.guest.set", "audio:write"),
    ("audio.duck", "audio:duck"),
    ("audio.monitor.set", "audio:monitor"),
    ("audio.monitor.mode", "audio:monitor"),
    ("themes.check", "themes:write"),
    ("themes.install", "themes:write"),
    ("themes.use", "themes:write"),
];

/// `admin`-only methods named in the spec. A plugin token never reaches them.
pub const ADMIN: &[&str] = &[
    "stats.reset",
    "profiles.switch",
    "profiles.layout.set",
    "accounts.sign-in",
    "accounts.cancel",
    "stream-events.ack",
    "stream-events.test",
    "stream-events.alerts",
    "stream-events.replay",
    "stream-events.actions",
    "stream-events.actions.test",
    "goals.set",
    "goals.reset",
    "goals.delete",
    "credits.roll",
    "import.obs.collections",
    "import.obs.preview",
    "import.obs.apply",
    "program.shm",
    "program.shm.release",
    "tokens.list",
    "tokens.revoke",
    "plugins.list",
    "plugins.enable",
    "plugins.disable",
    "plugins.restart",
    "plugins.grant",
    "plugins.rescan",
    "plugins.log",
    "providers.get",
    "providers.set",
    "points.ledger",
    "points.rollback",
    "points.export",
    "points.import",
    "predictions.open",
    "predictions.close",
    "predictions.resolve",
    "predictions.cancel",
    "points.links",
    "points.link",
    "points.unlink",
];

pub fn method(name: &str) -> Option<&'static str> {
    METHODS.iter().find(|(m, _)| *m == name).map(|(_, s)| *s)
}

/// The provider slots a grant implies when the suite isn't told which to use: every chat and
/// events slot the plugin could publish to.
pub fn default_providing(grant: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for g in grant {
        match g.as_str() {
            "chat:publish" => {
                out.push("chat.twitch".to_owned());
                out.push("chat.youtube".to_owned());
            }
            "events:publish:twitch" => out.push("events.twitch".to_owned()),
            "events:publish:youtube" => out.push("events.youtube".to_owned()),
            _ => {}
        }
    }
    out
}
