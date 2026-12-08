// SPDX-License-Identifier: AGPL-3.0-or-later
//! Buy Me a Coffee's webhook (#244).
//!
//! BMAC posts JSON, `{"event_id", "type", "live_mode", "created", "attempt", "data": {…}}`,
//! and signs it: `x-signature-sha256` is the hex HMAC-SHA256 of the raw body, keyed with the
//! webhook's signing secret. A missing or wrong signature is refused before the body is read,
//! and nothing about the request is logged.
//!
//! Four of BMAC's events are taken: `donation.created`, `membership.started`, and the two that
//! undo them, `donation.refunded` and `membership.cancelled` (a note on the hit list, never
//! counted). Every other event type is answered `200` and dropped, so BMAC doesn't count it as
//! a failed delivery and turn the webhook off.
//!
//! What's kept is only what the engine shows: the e-mail address, the supporter id, the Stripe
//! ids and the fees never leave the relay. A private one (`note_hidden`, or a name BMAC didn't
//! give as the supporter's own) loses its name and note here, before it is written to disk.

use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::same_secret;

/// The header BMAC signs with.
pub const SIGNATURE: &str = "x-signature-sha256";

/// The event types taken.
pub const TAKEN: &[&str] = &[
    "donation.created",
    "donation.refunded",
    "membership.started",
    "membership.cancelled",
];

/// The `data` fields passed on to the engine, besides the name and note.
const KEPT: &[&str] = &[
    "amount",
    "currency",
    "coffee_count",
    "membership_level_name",
    "duration_type",
    "created_at",
    "started_at",
    "refunded_at",
    "canceled_at",
];

/// The longest id kept.
const MAX_ID: usize = 100;

/// What became of one BMAC post.
#[derive(Debug, PartialEq)]
pub enum Checked {
    /// A good post: the id to de-dup by, and the fields kept.
    Kept { id: String, data: Value },
    /// Signed, but an event type the engine doesn't show: its type, clipped.
    Ignored(String),
    /// The signature is missing or wrong.
    Refused,
    /// Signed, but not a BMAC webhook we can read: why, without any of its content.
    Bad(&'static str),
}

/// The hex HMAC-SHA256 of `body` under `secret`, as BMAC sends it.
pub fn sign(body: &[u8], secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(body);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// BMAC sends its booleans as `"true"` / `"false"` in some events and as JSON in others.
fn yes(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// Checks one post's raw `body` against its `signature` header and `secret`.
pub fn check(body: &[u8], signature: Option<&str>, secret: &str) -> Checked {
    let given = signature.map(str::trim).unwrap_or_default();
    if given.is_empty() || !same_secret(&given.to_ascii_lowercase(), &sign(body, secret)) {
        return Checked::Refused;
    }
    let Ok(Value::Object(v)) = serde_json::from_slice::<Value>(body) else {
        return Checked::Bad("the body isn't a JSON object");
    };
    let Some(ty) = v.get("type").and_then(Value::as_str) else {
        return Checked::Bad("no `type`");
    };
    if !TAKEN.contains(&ty) {
        return Checked::Ignored(ty.chars().take(40).collect());
    }
    let Some(Value::Object(d)) = v.get("data") else {
        return Checked::Bad("no `data`");
    };
    // The payment's or the membership's own id: the same on every retry, unlike `event_id`.
    let Some(object_id) = d
        .get("id")
        .and_then(|x| match x {
            Value::Number(n) => Some(n.to_string()),
            Value::String(s) => Some(s.trim().to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty() && s.len() <= 40)
    else {
        return Checked::Bad("no `data.id`");
    };
    let live = v.get("live_mode").map(yes).unwrap_or(true);
    let created = v.get("created").and_then(Value::as_u64).unwrap_or(0);
    // A dashboard test always has `event_id` 1 and may reuse its ids: each press is its own.
    let id = if live {
        format!("{ty}:{object_id}")
    } else {
        format!("test:{created}:{ty}:{object_id}")
    };
    if id.len() > MAX_ID {
        return Checked::Bad("the id is too long");
    }

    let name_type = d
        .get("supporter_name_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("default");
    let public = !d.get("note_hidden").is_some_and(yes)
        && (name_type.is_empty() || name_type.eq_ignore_ascii_case("default"));
    let mut kept = Map::new();
    kept.insert("type".into(), ty.into());
    kept.insert("live_mode".into(), Value::Bool(live));
    if created > 0 {
        kept.insert("created".into(), created.into());
    }
    kept.insert("is_public".into(), Value::Bool(public));
    for k in KEPT {
        if let Some(x) = d.get(*k).filter(|x| !x.is_null()) {
            kept.insert((*k).into(), x.clone());
        }
    }
    if public {
        for k in ["supporter_name", "support_note"] {
            if let Some(x) = d.get(k).filter(|x| !x.is_null()) {
                kept.insert(k.into(), x.clone());
            }
        }
    }
    Checked::Kept {
        id,
        data: Value::Object(kept),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "made-up-bmac-signing-secret";

    fn body(name: &str) -> Vec<u8> {
        let all: Value = serde_json::from_str(include_str!("../tests/fixtures/bmac.json")).unwrap();
        let v = &all[name];
        assert!(v.is_object(), "no fixture {name}");
        serde_json::to_vec(v).unwrap()
    }

    fn kept(name: &str) -> (String, Value) {
        let b = body(name);
        match check(&b, Some(&sign(&b, SECRET)), SECRET) {
            Checked::Kept { id, data } => (id, data),
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn the_signature_is_bmacs_hmac() {
        // HMAC-SHA256("key", "The quick brown fox jumps over the lazy dog"), the RFC 4231-style
        // example everyone uses.
        assert_eq!(
            sign(b"The quick brown fox jumps over the lazy dog", "key"),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn a_donation_keeps_only_what_the_engine_shows() {
        let (id, d) = kept("donation");
        assert_eq!(id, "donation.created:98765");
        assert_eq!(d["type"], "donation.created");
        assert_eq!(d["supporter_name"], "Alex");
        assert_eq!(d["support_note"], "Keep up the great work!");
        assert_eq!(d["amount"], 15.0);
        assert_eq!(d["currency"], "USD");
        assert_eq!(d["is_public"], true);
        for gone in [
            "supporter_email",
            "supporter_id",
            "transaction_id",
            "application_fee",
            "message",
        ] {
            assert!(d.get(gone).is_none(), "{gone} was passed on");
        }
    }

    #[test]
    fn a_private_one_loses_its_name_and_note() {
        let (_, d) = kept("private");
        assert_eq!(d["is_public"], false);
        assert!(d.get("supporter_name").is_none());
        assert!(d.get("support_note").is_none());
        assert_eq!(d["amount"], 5.0);
        // A name BMAC didn't take as the supporter's own is private too.
        let mut v: Value = serde_json::from_slice(&body("donation")).unwrap();
        v["data"]["supporter_name_type"] = "anonymous".into();
        let b = serde_json::to_vec(&v).unwrap();
        let Checked::Kept { data, .. } = check(&b, Some(&sign(&b, SECRET)), SECRET) else {
            panic!()
        };
        assert_eq!(data["is_public"], false);
        assert!(data.get("supporter_name").is_none());
    }

    #[test]
    fn memberships_refunds_and_cancellations_are_taken() {
        assert_eq!(kept("membership").0, "membership.started:4321");
        assert_eq!(
            kept("membership").1["membership_level_name"],
            "Gold supporter"
        );
        assert_eq!(kept("refund").0, "donation.refunded:98765");
        assert_eq!(kept("cancelled").0, "membership.cancelled:4321");
    }

    #[test]
    fn a_dashboard_test_gets_an_id_of_its_own() {
        let (id, d) = kept("test_donation");
        assert_eq!(id, "test:1796673600:donation.created:1");
        assert_eq!(d["live_mode"], false);
    }

    #[test]
    fn other_event_types_are_ignored() {
        let mut v: Value = serde_json::from_slice(&body("donation")).unwrap();
        v["type"] = "extra_purchase.created".into();
        let b = serde_json::to_vec(&v).unwrap();
        assert_eq!(
            check(&b, Some(&sign(&b, SECRET)), SECRET),
            Checked::Ignored("extra_purchase.created".into())
        );
    }

    #[test]
    fn a_wrong_or_missing_signature_is_refused() {
        let b = body("donation");
        assert_eq!(check(&b, None, SECRET), Checked::Refused);
        assert_eq!(check(&b, Some(""), SECRET), Checked::Refused);
        assert_eq!(
            check(&b, Some(&sign(&b, "another-secret")), SECRET),
            Checked::Refused
        );
        // Signed, then changed on the way.
        let sig = sign(&b, SECRET);
        let mut tampered = b.clone();
        let at = tampered.iter().position(|&c| c == b'5').unwrap();
        tampered[at] = b'9';
        assert_eq!(check(&tampered, Some(&sig), SECRET), Checked::Refused);
        // Upper-case hex is the same signature.
        assert!(matches!(
            check(&b, Some(&sig.to_uppercase()), SECRET),
            Checked::Kept { .. }
        ));
    }

    #[test]
    fn signed_junk_is_bad_and_says_nothing_of_its_content() {
        let signed = |b: &[u8]| check(b, Some(&sign(b, SECRET)), SECRET);
        assert!(matches!(signed(b"not json"), Checked::Bad(_)));
        assert!(matches!(signed(b"{}"), Checked::Bad(_)));
        assert!(matches!(
            signed(br#"{"type":"donation.created"}"#),
            Checked::Bad(_)
        ));
        assert!(matches!(
            signed(br#"{"type":"donation.created","data":{"amount":5}}"#),
            Checked::Bad(_)
        ));
    }
}
