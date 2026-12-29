// SPDX-License-Identifier: AGPL-3.0-or-later
//! Overlay pages (#222): small pages built into the engine, for browser sources.
//!
//! - `GET /overlays`: the index, each page's name, title, path and options, so the desk's
//!   Overlay picker (castwright/desk#42) can list them and build the URL.
//! - `GET /overlays/<name>?token=<overlay token>&<options>`: the page. It needs a token (the
//!   API token or the overlay token, [`crate::auth`]), and its options are checked against
//!   the index: a bad value is a 400 that says which and why, not a page that quietly ignores
//!   it. Options the page doesn't know are ignored, so an old URL keeps working.
//! - `GET /overlays/assets/<file>`: the pages' scripts and stylesheets. They're the same for
//!   everyone and hold no secrets, so they're open, like the control page.
//! - `GET /overlays/logos/<n>?token=…`: logo `n` of `[credits] logos`, for the credits page
//!   ([`crate::credits`]). It needs a token like the pages do.
//! - `GET /overlays/sounds/<kind>?token=…`: the alert sound `[alerts.kinds.<kind>]` names, a
//!   local file read when asked ([`crate::alerts`]). It needs a token like the pages do.
//!
//! Every page is static: it reads its options and the token from its own URL, wears the
//! active theme (`/themes/active.css`, fetched again on `themes.active`), and talks to the
//! engine's `/ws` and nothing else. The CSP says so: scripts and styles from the engine only,
//! connections to the engine only, no inline script, no fonts or images from anywhere. The
//! token is in the URL, so the page sends no referrer.
//!
//! To add a page: its HTML in `ui/overlays/<name>.html`, its script and style in
//! `ui/overlays/assets/`, and an entry in [`PAGES`] with its options.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;

use crate::{ApiError, AppState};

/// The CSP every overlay page is served with.
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                       connect-src 'self'; img-src 'self' data:; media-src 'self'; \
                       font-src 'none'; \
                       base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// What an option's value may be.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum OptionKind {
    /// A whole number in `min..=max`.
    Int { min: i64, max: i64 },
    /// One of `choices`.
    Choice { choices: &'static [&'static str] },
    /// `on` or `off` (`1`/`0` and `true`/`false` too).
    Flag,
    /// Free text, at most `max` characters. Pages show it as text, never as markup.
    Text { max: usize },
    /// Some of `choices`, comma-separated, at least one, in the order the page should use.
    Many { choices: &'static [&'static str] },
}

/// One query-string option of a page.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PageOption {
    pub name: &'static str,
    #[serde(flatten)]
    pub kind: OptionKind,
    /// What the page does with no value, as it would be written in the URL.
    pub default: &'static str,
    pub label: &'static str,
    pub help: &'static str,
}

/// One overlay page.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Page {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub options: &'static [PageOption],
    #[serde(skip)]
    html: &'static str,
}

/// Every overlay page, in the order the picker lists them.
pub const PAGES: &[Page] = &[
    Page {
        name: "leaderboard",
        title: "Gifter leaderboard",
        description: "Top gifters across Twitch gifted subs and YouTube gifted memberships, \
                  this stream or all time.",
        options: &[
            PageOption {
                name: "limit",
                kind: OptionKind::Int { min: 1, max: 20 },
                default: "5",
                label: "Rows",
                help: "How many gifters to show.",
            },
            PageOption {
                name: "period",
                kind: OptionKind::Choice {
                    choices: &["session", "all"],
                },
                default: "session",
                label: "Period",
                help: "This stream, or all time. All time starts from Twitch's own count for \
                   Twitch gifters, and from when Castwright started counting for YouTube.",
            },
            PageOption {
                name: "title",
                kind: OptionKind::Text { max: 60 },
                default: "Top gifters",
                label: "Heading",
                help: "The heading over the rows. Empty hides it.",
            },
            PageOption {
                name: "badges",
                kind: OptionKind::Flag,
                default: "on",
                label: "Platform badges",
                help: "A Twitch or YouTube badge on each row.",
            },
            PageOption {
                name: "footnote",
                kind: OptionKind::Flag,
                default: "on",
                label: "YouTube footnote",
                help: "All time only: a note that YouTube counts start when Castwright did.",
            },
        ],
        html: include_str!("../ui/overlays/leaderboard.html"),
    },
    Page {
        name: "points",
        title: "Points leaderboard",
        description: "The viewers with the most points (#684), Twitch and YouTube on one \
                      board; someone who linked both accounts is one row. Needs [points] in \
                      the config.",
        options: &[
            PageOption {
                name: "limit",
                kind: OptionKind::Int { min: 1, max: 20 },
                default: "5",
                label: "Rows",
                help: "How many viewers to show.",
            },
            PageOption {
                name: "platform",
                kind: OptionKind::Choice {
                    choices: &["both", "twitch", "youtube"],
                },
                default: "both",
                label: "Platform",
                help: "Both platforms, or one. A linked viewer counts on both.",
            },
            PageOption {
                name: "title",
                kind: OptionKind::Text { max: 60 },
                default: "",
                label: "Heading",
                help: "The heading over the rows. Empty says \"Top\" and what [points] name \
                       calls them.",
            },
            PageOption {
                name: "badges",
                kind: OptionKind::Flag,
                default: "on",
                label: "Platform badges",
                help: "A Twitch or YouTube badge on each row, both for a linked viewer.",
            },
            PageOption {
                name: "every",
                kind: OptionKind::Int { min: 2, max: 60 },
                default: "5",
                label: "Refresh",
                help: "Seconds between looks at the balances.",
            },
        ],
        html: include_str!("../ui/overlays/points.html"),
    },
    Page {
        name: "alerts",
        title: "Alert box",
        description: "Follows, subs, gifts, cheers, Super Chats, members and raids, one at a \
                  time from the engine's alert queue. Which kinds play, their wording, \
                  minimums and sounds are set under [alerts] in the config.",
        options: &[
            PageOption {
                name: "text",
                kind: OptionKind::Flag,
                default: "off",
                label: "Viewer messages",
                help: "Show the viewer's own message under the alert. Off by default.",
            },
            PageOption {
                name: "sound",
                kind: OptionKind::Flag,
                default: "on",
                label: "Sounds",
                help: "Play each kind's sound, when the config names one.",
            },
            PageOption {
                name: "position",
                kind: OptionKind::Choice {
                    choices: &[
                        "center",
                        "top",
                        "bottom",
                        "left",
                        "right",
                        "top-left",
                        "top-right",
                        "bottom-left",
                        "bottom-right",
                    ],
                },
                default: "center",
                label: "Position",
                help: "Where the alert sits in the browser source: a side or a corner. Text \
                       lines up with the side it sits on.",
            },
            PageOption {
                name: "margin",
                kind: OptionKind::Int { min: 0, max: 400 },
                default: "13",
                label: "Margin",
                help: "Space between the alert and the browser source's edges, in px.",
            },
            PageOption {
                name: "look",
                kind: OptionKind::Choice {
                    choices: &["card", "plain"],
                },
                default: "card",
                label: "Look",
                help: "card: a themed panel with a coloured label and a time bar. plain: \
                       white outlined text with nothing behind it, for over a camera.",
            },
            PageOption {
                name: "size",
                kind: OptionKind::Int { min: 0, max: 200 },
                default: "0",
                label: "Text size",
                help: "The alert's main line, in px (8 at the least). 0 uses the look's own \
                       size (30 card, 36 plain).",
            },
        ],
        html: include_str!("../ui/overlays/alerts.html"),
    },
    Page {
        name: "goal",
        title: "Goal bar",
        description: "One goal's progress bar: subs and members, support in dollars, \
                      followers, gifts or a custom mix, across both platforms (#224), or one \
                      of Twitch's own goals (#279).",
        options: &[
            PageOption {
                name: "id",
                kind: OptionKind::Text { max: 64 },
                default: "",
                label: "Goal",
                help: "Which goal to show, by id (goals.get lists them; Twitch's own goals \
                       are `twitch-…`). Empty shows the first goal.",
            },
            PageOption {
                name: "title",
                kind: OptionKind::Text { max: 60 },
                default: "",
                label: "Heading",
                help: "Text over the bar. Empty uses the goal's label.",
            },
            PageOption {
                name: "numbers",
                kind: OptionKind::Choice {
                    choices: &["count", "percent", "both", "none"],
                },
                default: "count",
                label: "Numbers",
                help: "Progress and target (\"$40 / $100\"), a percentage, both, or none.",
            },
        ],
        html: include_str!("../ui/overlays/goal.html"),
    },
    Page {
        name: "credits",
        title: "End-of-stream credits",
        description: "A roll for the outro: every Patreon patron by tier, then this stream's \
                      gifters, subs and members, cheerers, Super Chatters, tippers and raiders, \
                      grouped by kind, both platforms, names only, then the open-source \
                      tools behind the stream, with where to find them. After the stream ends \
                      it shows that stream's, until the next one starts (#226, #689).",
        options: &[
            PageOption {
                name: "speed",
                kind: OptionKind::Int { min: 10, max: 600 },
                default: "60",
                label: "Speed",
                help: "How fast the roll moves, in pixels a second.",
            },
            PageOption {
                name: "kinds",
                kind: OptionKind::Many {
                    choices: CREDIT_GROUPS,
                },
                default: "patrons,gifts,subs,cheers,super_chats,tips,raids",
                label: "Groups",
                help: "Which groups to roll, in this order: patrons (Patreon, one heading per \
                       tier), gifts, subs (subs and members), cheers, super_chats (Super Chats \
                       and Stickers), tips, raids.",
            },
            PageOption {
                name: "end",
                kind: OptionKind::Choice {
                    choices: &["stop", "loop", "clear"],
                },
                default: "stop",
                label: "At the end",
                help: "Stop with the last names on screen, loop from the top, or roll off and \
                       leave the screen clear.",
            },
            PageOption {
                name: "start",
                kind: OptionKind::Choice {
                    choices: &["auto", "command"],
                },
                default: "auto",
                label: "Start",
                help: "Roll as soon as the page loads, or wait for the desk's Roll credits \
                       (credits.roll).",
            },
            PageOption {
                name: "title",
                kind: OptionKind::Text { max: 60 },
                default: "Thanks for watching",
                label: "Heading",
                help: "The heading at the top of the roll. Empty hides it.",
            },
            PageOption {
                name: "badges",
                kind: OptionKind::Flag,
                default: "on",
                label: "Platform badges",
                help: "A Twitch or YouTube badge beside each name.",
            },
            PageOption {
                name: "made_with",
                kind: OptionKind::Flag,
                default: "on",
                label: "Made with",
                help: "End the roll with the open-source tools behind the stream, each with its \
                       GitHub address, then the config's [credits] logos.",
            },
            PageOption {
                name: "tools",
                kind: OptionKind::Many {
                    choices: CREDIT_TOOLS,
                },
                default: "auto",
                label: "Tools",
                help: "Which tools \"Made with\" lists, in this order. auto: Castwright, Booth \
                       and the tools among the enabled plugins. Or name them: castwright, booth, \
                       chatwright, spritewright, questwright, announcewright, burnwright, \
                       benchhud, benchhud-intake (auto can go in the list too).",
            },
        ],
        html: include_str!("../ui/overlays/credits.html"),
    },
    Page {
        name: "ticker",
        title: "Ticker",
        description: "One line of the latest follower, sub, gifter, cheer, Super Chat and raid \
                      across both platforms, rotating one at a time or scrolling (#225).",
        options: &[
            PageOption {
                name: "kinds",
                kind: OptionKind::Many {
                    choices: TICKER_SLOTS,
                },
                default: "follow,sub,gift,cheer,super_chat,raid",
                label: "Slots",
                help: "Which latests to show, in this order: follow, sub (subs and members), \
                       gift (gifted subs and memberships), cheer, super_chat (Super Chats and \
                       Stickers), raid, tip (donations and charity).",
            },
            PageOption {
                name: "mode",
                kind: OptionKind::Choice {
                    choices: &["rotate", "scroll"],
                },
                default: "rotate",
                label: "Motion",
                help: "Show one at a time and rotate, or scroll the whole line.",
            },
            PageOption {
                name: "every",
                kind: OptionKind::Int { min: 2, max: 60 },
                default: "6",
                label: "Rotate every",
                help: "Rotate only: seconds each one shows.",
            },
            PageOption {
                name: "speed",
                kind: OptionKind::Int { min: 10, max: 600 },
                default: "80",
                label: "Scroll speed",
                help: "Scroll only: pixels a second.",
            },
            PageOption {
                name: "labels",
                kind: OptionKind::Flag,
                default: "on",
                label: "Labels",
                help: "\"Latest follower\" and the like before each name.",
            },
            PageOption {
                name: "badges",
                kind: OptionKind::Flag,
                default: "on",
                label: "Platform badges",
                help: "A Twitch or YouTube badge beside each name.",
            },
        ],
        html: include_str!("../ui/overlays/ticker.html"),
    },
    Page {
        name: "counters",
        title: "Counter strip",
        description: "Viewers on Twitch and YouTube and the total, with platform badges, on \
                      one strip. It reads viewers.*, which stays off air until it's named in \
                      [data] on_air; a platform that isn't live drops off (#225).",
        options: &[
            PageOption {
                name: "platforms",
                kind: OptionKind::Many {
                    choices: &["twitch", "youtube"],
                },
                default: "twitch,youtube",
                label: "Platforms",
                help: "Which platforms' viewers to show, in this order.",
            },
            PageOption {
                name: "total",
                kind: OptionKind::Flag,
                default: "on",
                label: "Total",
                help: "The total after the platforms.",
            },
            PageOption {
                name: "badges",
                kind: OptionKind::Flag,
                default: "on",
                label: "Platform badges",
                help: "A Twitch or YouTube badge on each count.",
            },
            PageOption {
                name: "labels",
                kind: OptionKind::Flag,
                default: "off",
                label: "Platform names",
                help: "The platform's name beside its badge.",
            },
            PageOption {
                name: "title",
                kind: OptionKind::Text { max: 40 },
                default: "",
                label: "Heading",
                help: "Text before the counts, such as \"Watching\". Empty hides it.",
            },
        ],
        html: include_str!("../ui/overlays/counters.html"),
    },
    Page {
        name: "poll",
        title: "Poll",
        description: "One poll on Twitch and YouTube at once (#443): the question, the combined \
                      bars and the time left while it's open, then the result for a few \
                      seconds. Start it from the booth (polls.start).",
        options: &[
            PageOption {
                name: "split",
                kind: OptionKind::Flag,
                default: "off",
                label: "Per-platform split",
                help: "Each platform's count under each bar.",
            },
            PageOption {
                name: "hold",
                kind: OptionKind::Int { min: 0, max: 60 },
                default: "10",
                label: "Hold result",
                help: "Seconds the result stays up after the poll ends.",
            },
            PageOption {
                name: "numbers",
                kind: OptionKind::Choice {
                    choices: &["count", "percent", "both"],
                },
                default: "count",
                label: "Numbers",
                help: "Votes, a percentage of all votes, or both.",
            },
        ],
        html: include_str!("../ui/overlays/poll.html"),
    },
    Page {
        name: "job",
        title: "On the bench",
        description: "The repair job on the bench (#686): the device, the bench's one-line \
                      fault and where it's at (diagnosing, waiting on parts, fixed, dead), \
                      from benchhud's job card and the on-air `job.*` keys. Hidden when no \
                      job is selected.",
        options: &[
            PageOption {
                name: "title",
                kind: OptionKind::Text { max: 60 },
                default: "On the bench",
                label: "Heading",
                help: "The heading over the card. Empty hides it.",
            },
            PageOption {
                name: "fault",
                kind: OptionKind::Flag,
                default: "on",
                label: "Fault",
                help: "The bench's one-line fault (`job.fault`), when there is one.",
            },
            PageOption {
                name: "board",
                kind: OptionKind::Flag,
                default: "off",
                label: "Board number",
                help: "The board's part number (`job.board_id`), when benchhud has one.",
            },
        ],
        html: include_str!("../ui/overlays/job.html"),
    },
    Page {
        name: "predictions",
        title: "Prediction",
        description: "\"Will it live?\" on the job on the bench (#686): the question, the points \
                      on yes and no and how many bet each way while bets are open, then \
                      locked, then the result for a few seconds. Hidden when there's none. \
                      Run it from the deck or the API (predictions.*).",
        options: &[
            PageOption {
                name: "hold",
                kind: OptionKind::Int { min: 0, max: 120 },
                default: "15",
                label: "Hold result",
                help: "Seconds the result stays up after it's settled.",
            },
            PageOption {
                name: "numbers",
                kind: OptionKind::Choice {
                    choices: &["points", "percent", "both"],
                },
                default: "both",
                label: "Numbers",
                help: "Points on each side, a share of the pot, or both.",
            },
            PageOption {
                name: "bettors",
                kind: OptionKind::Flag,
                default: "on",
                label: "Bettors",
                help: "How many viewers bet each way.",
            },
            PageOption {
                name: "device",
                kind: OptionKind::Flag,
                default: "on",
                label: "Device",
                help: "The job's device under the question, when it was opened on one.",
            },
        ],
        html: include_str!("../ui/overlays/predictions.html"),
    },
    Page {
        name: "recap",
        title: "Stream recap",
        description: "A read-only page, not an on-air overlay: one stream's new followers, \
                      subs, gifters, raiders, tips, goals and VOD chapters, newest stream by \
                      default (#688). Editing the drafts and posting the chapters are the \
                      booth's.",
        options: &[
            PageOption {
                name: "session",
                kind: OptionKind::Int {
                    min: 0,
                    max: i64::MAX,
                },
                default: "0",
                label: "Stream",
                help: "The stream's id (its session in /recaps); 0 is the newest.",
            },
            PageOption {
                name: "drafts",
                kind: OptionKind::Flag,
                default: "off",
                label: "Drafts",
                help: "Show the copy-ready Twitch and Discord text too.",
            },
        ],
        html: include_str!("../ui/overlays/recap.html"),
    },
    Page {
        name: "clips",
        title: "Clip review",
        description: "A working page, not an on-air overlay: one stream's clips around its \
                      markers, as recorded and vertical, to keep, trim or drop (#687); a \
                      trim renders into its own files after the stream. Nothing uploads. Deciding and cutting need a token with admin; the \
                      overlay token only watches.",
        options: &[PageOption {
            name: "stream",
            kind: OptionKind::Int {
                min: 0,
                max: i64::MAX,
            },
            default: "0",
            label: "Stream",
            help: "The stream's id (its go-live time, as in /clips); 0 is the newest.",
        }],
        html: include_str!("../ui/overlays/clips.html"),
    },
];

/// The credits page's groups, as `?kinds=` names them ([`castwright_core::credits::Group`]).
const CREDIT_GROUPS: &[&str] = &[
    "patrons",
    "gifts",
    "subs",
    "cheers",
    "super_chats",
    "tips",
    "raids",
];

/// The tools the credits page's "Made with" can list, as `?tools=` names them (the page's
/// `TOOLS`), and `auto`: Castwright, Booth and the enabled plugins among them.
const CREDIT_TOOLS: &[&str] = &[
    "auto",
    "castwright",
    "booth",
    "chatwright",
    "spritewright",
    "questwright",
    "announcewright",
    "burnwright",
    "benchhud",
    "benchhud-intake",
];

/// The ticker's slots, as `?kinds=` names them (the page's `SLOTS`).
const TICKER_SLOTS: &[&str] = &[
    "follow",
    "sub",
    "gift",
    "cheer",
    "super_chat",
    "raid",
    "tip",
];

/// The pages' shared and per-page files.
const ASSETS: &[(&str, &str, &str)] = &[
    (
        "job.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/job.js"),
    ),
    (
        "job.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/job.css"),
    ),
    (
        "overlay.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/overlay.js"),
    ),
    (
        "overlay.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/overlay.css"),
    ),
    (
        "leaderboard.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/leaderboard.js"),
    ),
    (
        "leaderboard.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/leaderboard.css"),
    ),
    (
        "points.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/points.js"),
    ),
    (
        "alerts.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/alerts.js"),
    ),
    (
        "alerts.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/alerts.css"),
    ),
    (
        "goal.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/goal.js"),
    ),
    (
        "goal.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/goal.css"),
    ),
    (
        "credits.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/credits.js"),
    ),
    (
        "credits.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/credits.css"),
    ),
    // The tools' own logos, for the credits page's "Made with".
    (
        "logo-castwright.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-castwright.svg"),
    ),
    (
        "logo-chatwright.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-chatwright.svg"),
    ),
    (
        "logo-spritewright.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-spritewright.svg"),
    ),
    (
        "logo-questwright.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-questwright.svg"),
    ),
    (
        "logo-announcewright.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-announcewright.svg"),
    ),
    (
        "logo-benchhud.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-benchhud.svg"),
    ),
    (
        "logo-booth.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-booth.svg"),
    ),
    (
        "logo-benchhud-intake.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-benchhud-intake.svg"),
    ),
    (
        "logo-burnwright.svg",
        "image/svg+xml",
        include_str!("../ui/overlays/assets/logo-burnwright.svg"),
    ),
    (
        "ticker.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/ticker.js"),
    ),
    (
        "ticker.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/ticker.css"),
    ),
    (
        "counters.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/counters.js"),
    ),
    (
        "counters.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/counters.css"),
    ),
    (
        "poll.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/poll.js"),
    ),
    (
        "poll.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/poll.css"),
    ),
    (
        "predictions.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/predictions.js"),
    ),
    (
        "predictions.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/predictions.css"),
    ),
    (
        "recap.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/recap.js"),
    ),
    (
        "recap.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/recap.css"),
    ),
    (
        "clips.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/overlays/assets/clips.js"),
    ),
    (
        "clips.css",
        "text/css; charset=utf-8",
        include_str!("../ui/overlays/assets/clips.css"),
    ),
];

/// Query keys every page takes that aren't options.
const RESERVED: &[&str] = &["token", "messages"];

fn page(name: &str) -> Option<&'static Page> {
    PAGES.iter().find(|p| p.name == name)
}

impl PageOption {
    /// Why `value` won't do, in plain words.
    fn check(&self, value: &str) -> Result<(), String> {
        let name = self.name;
        match self.kind {
            OptionKind::Int { min, max } => match value.parse::<i64>() {
                Ok(n) if (min..=max).contains(&n) => Ok(()),
                _ => Err(format!("`{name}` is a whole number from {min} to {max}")),
            },
            OptionKind::Choice { choices } => {
                if choices.contains(&value) {
                    Ok(())
                } else {
                    Err(format!("`{name}` is one of: {}", choices.join(", ")))
                }
            }
            OptionKind::Flag => {
                if matches!(value, "on" | "off" | "1" | "0" | "true" | "false") {
                    Ok(())
                } else {
                    Err(format!("`{name}` is on or off"))
                }
            }
            OptionKind::Many { choices } => {
                let picked: Vec<&str> = value.split(',').map(str::trim).collect();
                if picked.iter().all(|v| choices.contains(v)) {
                    Ok(())
                } else {
                    Err(format!(
                        "`{name}` is one or more of {}, separated by commas",
                        choices.join(", ")
                    ))
                }
            }
            OptionKind::Text { max } => {
                if value.chars().count() > max {
                    Err(format!("`{name}` is at most {max} characters"))
                } else {
                    Ok(())
                }
            }
        }
    }
}

impl Page {
    /// Checks the options in a query string. Unknown keys are left alone.
    pub fn check(&self, query: &HashMap<String, String>) -> Result<(), String> {
        for (k, v) in query {
            if RESERVED.contains(&k.as_str()) {
                continue;
            }
            if let Some(o) = self.options.iter().find(|o| o.name == k) {
                o.check(v)?;
            }
        }
        Ok(())
    }
}

/// `GET /overlays`.
fn index() -> serde_json::Value {
    let pages: Vec<_> = PAGES
        .iter()
        .map(|p| {
            let mut v = serde_json::to_value(p).unwrap_or_default();
            v["path"] = format!("/overlays/{}", p.name).into();
            v
        })
        .collect();
    serde_json::json!({ "overlays": pages })
}

fn serve_page(name: &str, query: &HashMap<String, String>) -> Result<Response, ApiError> {
    let p = page(name).ok_or_else(|| {
        ApiError::not_found(format!(
            "no overlay `{name}`; there's {}",
            PAGES.iter().map(|p| p.name).collect::<Vec<_>>().join(", ")
        ))
    })?;
    p.check(query)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, CSP),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        p.html,
    )
        .into_response())
}

fn serve_asset(file: &str) -> Result<Response, ApiError> {
    let (_, kind, body) = ASSETS
        .iter()
        .find(|(name, _, _)| *name == file)
        .ok_or_else(|| ApiError::not_found(format!("no overlay file `{file}`")))?;
    Ok((
        [
            (header::CONTENT_TYPE, *kind),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        *body,
    )
        .into_response())
}

/// The overlay routes, merged into the native router (inside its token check).
pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/overlays", get(|| async { axum::Json(index()) }))
        .route(
            "/overlays/{name}",
            get(
                |Path(name): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                    serve_page(&name, &q)
                },
            ),
        )
        .route(
            "/overlays/assets/{file}",
            get(|Path(file): Path<String>| async move { serve_asset(&file) }),
        )
        .route(
            "/overlays/logos/{n}",
            get(
                |State(s): State<AppState>, Path(n): Path<usize>| async move {
                    let (mime, bytes) = s.credit_logo(n)?;
                    Ok::<_, ApiError>(
                        (
                            [
                                (header::CONTENT_TYPE, mime),
                                (header::CACHE_CONTROL, "no-cache"),
                                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                                // An SVG opened on its own runs nothing and loads nothing.
                                (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox"),
                            ],
                            bytes,
                        )
                            .into_response(),
                    )
                },
            ),
        )
        .route(
            "/overlays/sounds/{kind}",
            get(
                |State(s): State<AppState>, Path(kind): Path<String>| async move {
                    let (mime, bytes) = s.alert_sound(&kind)?;
                    Ok::<_, ApiError>(
                        (
                            [
                                (header::CONTENT_TYPE, mime),
                                (header::CACHE_CONTROL, "no-cache"),
                                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                            ],
                            bytes,
                        )
                            .into_response(),
                    )
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn every_page_and_asset_it_names_is_built_in() {
        for p in PAGES {
            for line in p.html.lines() {
                for (attr, close) in [("src=\"assets/", '"'), ("href=\"assets/", '"')] {
                    if let Some(rest) = line.split(attr).nth(1) {
                        let file = rest.split(close).next().unwrap();
                        assert!(
                            ASSETS.iter().any(|(n, _, _)| *n == file),
                            "{} names {file}",
                            p.name
                        );
                    }
                }
            }
            assert!(!p.html.contains("<script>"), "{}: no inline script", p.name);
            assert!(!p.html.contains("<style"), "{}: no inline style", p.name);
            assert!(
                !p.html.contains("style=\""),
                "{}: no style attributes",
                p.name
            );
        }
    }

    #[test]
    fn defaults_pass_their_own_checks() {
        for p in PAGES {
            for o in p.options {
                o.check(o.default)
                    .unwrap_or_else(|e| panic!("{}.{}: {e}", p.name, o.name));
            }
        }
    }

    #[test]
    fn options_are_checked_and_unknown_ones_ignored() {
        let p = page("leaderboard").unwrap();
        assert!(p.check(&q(&[("limit", "10"), ("period", "all")])).is_ok());
        assert!(p.check(&q(&[("future", "x"), ("token", "t")])).is_ok());
        assert!(
            p.check(&q(&[("limit", "0")]))
                .unwrap_err()
                .contains("1 to 20")
        );
        assert!(p.check(&q(&[("period", "week")])).is_err());
        assert!(p.check(&q(&[("badges", "maybe")])).is_err());
        assert!(p.check(&q(&[("title", &"x".repeat(61))])).is_err());
    }

    #[test]
    fn points_leaderboard_options_are_checked() {
        let p = page("points").unwrap();
        assert!(
            p.check(&q(&[
                ("platform", "youtube"),
                ("limit", "20"),
                ("every", "2")
            ]))
            .is_ok()
        );
        assert!(p.check(&q(&[("platform", "kick")])).is_err());
        assert!(p.check(&q(&[("every", "1")])).is_err());
        assert!(p.check(&q(&[("limit", "21")])).is_err());
        let js = ASSETS.iter().find(|(n, _, _)| *n == "points.js").unwrap().2;
        for o in p.options {
            assert!(js.contains(&format!("option(\"{}\"", o.name)), "{}", o.name);
        }
        assert!(js.contains("\"points.leaderboard\""));
    }

    #[test]
    fn credits_kinds_take_any_of_the_groups_and_only_those() {
        let p = page("credits").unwrap();
        assert!(p.check(&q(&[("kinds", "raids,gifts")])).is_ok());
        assert!(p.check(&q(&[("kinds", "super_chats")])).is_ok());
        assert!(
            p.check(&q(&[("kinds", "gifts,follows")]))
                .unwrap_err()
                .contains("commas")
        );
        assert!(p.check(&q(&[("kinds", "")])).is_err());
        assert!(p.check(&q(&[("speed", "5")])).is_err());
        assert!(
            p.check(&q(&[("end", "loop"), ("start", "command")]))
                .is_ok()
        );
        assert!(p.check(&q(&[("end", "bounce")])).is_err());
    }

    /// #546: the alert page's own options pass the server's check, so a corner or the plain
    /// look loads the page instead of an error.
    #[test]
    fn alert_corners_and_looks_are_allowed() {
        let p = page("alerts").unwrap();
        let q = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>()
        };
        p.check(&q(&[
            ("position", "bottom-right"),
            ("margin", "0"),
            ("look", "plain"),
            ("size", "36"),
            ("text", "on"),
        ]))
        .unwrap();
        for bad in [
            ("position", "middle"),
            ("look", "fancy"),
            ("margin", "-1"),
            ("size", "500"),
        ] {
            assert!(p.check(&q(&[bad])).is_err(), "{bad:?}");
        }
        let js = include_str!("../ui/overlays/assets/alerts.js");
        for name in ["position", "margin", "look", "size"] {
            assert!(js.contains(&format!("C.option(\"{name}\"")), "{name}");
        }
    }

    #[test]
    fn ticker_and_counter_options_are_checked() {
        let t = page("ticker").unwrap();
        assert!(t.check(&q(&[("kinds", "raid,tip,follow")])).is_ok());
        assert!(t.check(&q(&[("kinds", "follow,hype_train")])).is_err());
        assert!(t.check(&q(&[("mode", "scroll"), ("speed", "120")])).is_ok());
        assert!(t.check(&q(&[("mode", "bounce")])).is_err());
        assert!(t.check(&q(&[("every", "1")])).is_err());
        assert!(t.check(&q(&[("speed", "601")])).is_err());

        let c = page("counters").unwrap();
        assert!(c.check(&q(&[("platforms", "youtube")])).is_ok());
        assert!(c.check(&q(&[("platforms", "kick")])).is_err());
        assert!(c.check(&q(&[("total", "off"), ("labels", "on")])).is_ok());
        assert!(c.check(&q(&[("title", &"x".repeat(41))])).is_err());
    }

    /// The ticker's slots, and the event kinds each one reads, as `ticker.js` writes them:
    /// `name: { kinds: ["a", "b"], … }`.
    fn ticker_slots() -> Vec<(String, Vec<String>)> {
        let js = ASSETS.iter().find(|(n, _, _)| *n == "ticker.js").unwrap().2;
        js.lines()
            .filter_map(|l| {
                let (name, rest) = l.trim().split_once(": { kinds: [")?;
                let kinds = rest.split(']').next()?;
                Some((
                    name.to_string(),
                    kinds
                        .split(',')
                        .map(|k| k.trim().trim_matches('"').to_string())
                        .collect(),
                ))
            })
            .collect()
    }

    #[test]
    fn the_ticker_slots_match_the_page_and_read_real_kinds() {
        let slots = ticker_slots();
        let names: Vec<&str> = slots.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, TICKER_SLOTS, "the option and the page agree");
        let mut seen = std::collections::HashSet::new();
        for (slot, kinds) in &slots {
            for k in kinds {
                let kind: castwright_core::stream_events::Kind =
                    serde_json::from_value(serde_json::json!(k))
                        .unwrap_or_else(|e| panic!("{slot}: `{k}` isn't a kind: {e}"));
                assert!(seen.insert(kind), "{slot}: `{k}` is in two slots");
            }
        }
    }

    #[test]
    fn the_counter_strip_reads_the_viewer_keys() {
        use castwright_core::stream_events::keys;
        let js = ASSETS
            .iter()
            .find(|(n, _, _)| *n == "counters.js")
            .unwrap()
            .2;
        assert!(js.contains("keys: [\"viewers.*\"]"));
        assert!(js.contains("count(\"viewers.total\")"));
        for p in ["twitch", "youtube"] {
            let key = format!("viewers.{p}");
            assert!([keys::VIEWERS_TWITCH, keys::VIEWERS_YOUTUBE].contains(&key.as_str()));
            assert!(js.contains(&format!("{p}: ")), "counters.js names {p}");
        }
        assert_eq!(keys::VIEWERS_TOTAL, "viewers.total");
    }

    #[test]
    fn poll_options_are_checked_and_the_page_reads_what_the_engine_sends() {
        let p = page("poll").unwrap();
        assert!(p.check(&q(&[("split", "on"), ("hold", "0")])).is_ok());
        assert!(p.check(&q(&[("hold", "61")])).is_err());
        assert!(p.check(&q(&[("numbers", "both")])).is_ok());
        assert!(p.check(&q(&[("numbers", "none")])).is_err());
        let js = ASSETS.iter().find(|(n, _, _)| *n == "poll.js").unwrap().2;
        // The `hello` key and the event name the API uses (see crate::polls).
        assert!(js.contains("take(d.polls)") && js.contains("poll(d) {"));
        for field in [
            "ends_ms",
            "ended_ms",
            "counts",
            "total",
            "winners",
            "platforms",
        ] {
            assert!(js.contains(field), "poll.js reads {field}");
        }
        assert!(!js.contains("innerHTML"), "text only, never markup");
    }

    #[test]
    fn the_job_card_reads_what_the_engine_sends() {
        let p = page("job").unwrap();
        assert!(p.check(&q(&[("fault", "off"), ("board", "on")])).is_ok());
        assert!(p.check(&q(&[("fault", "maybe")])).is_err());
        let js = ASSETS.iter().find(|(n, _, _)| *n == "job.js").unwrap().2;
        // The method and event the API uses (see crate::bench), and the card's fields.
        assert!(js.contains("call(\"bench.job\")") && js.contains("\"bench.job\"(d)"));
        for field in ["device", "fault", "board_id", "status_label", "job.status"] {
            assert!(js.contains(field), "job.js reads {field}");
        }
        for s in castwright_core::bench::JobStatus::ALL {
            assert!(js.contains(s.as_str()), "job.js knows {}", s.as_str());
        }
        assert!(!js.contains("innerHTML"), "text only, never markup");
    }

    #[test]
    fn the_prediction_card_reads_what_the_engine_sends() {
        let p = page("predictions").unwrap();
        assert!(
            p.check(&q(&[
                ("hold", "0"),
                ("numbers", "percent"),
                ("bettors", "off"),
                ("device", "on")
            ]))
            .is_ok()
        );
        assert!(p.check(&q(&[("hold", "121")])).is_err());
        assert!(p.check(&q(&[("numbers", "count")])).is_err());
        assert!(p.check(&q(&[("bettors", "maybe")])).is_err());
        let js = ASSETS
            .iter()
            .find(|(n, _, _)| *n == "predictions.js")
            .unwrap()
            .2;
        // The `hello` key and the event the API uses (see crate::predictions).
        assert!(js.contains("d.predictions") && js.contains("prediction(d) {"));
        assert!(js.contains("d.prediction") && js.contains("r.recent"));
        for field in [
            "question",
            "device",
            "state",
            "settled_ms",
            "outcome",
            "totals",
            "bettors",
            "pot",
        ] {
            assert!(js.contains(field), "predictions.js reads {field}");
        }
        // Every state the core has, and both sides.
        for s in [
            "open",
            "closed",
            "resolved",
            "cancelled",
            "\"yes\"",
            "\"no\"",
        ] {
            assert!(js.contains(s), "predictions.js knows {s}");
        }
        assert!(!js.contains("innerHTML"), "text only, never markup");
    }

    #[test]
    fn the_credit_groups_match_the_core() {
        let core: Vec<&str> = castwright_core::credits::Group::ALL
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(CREDIT_GROUPS, core.as_slice());
    }
}
