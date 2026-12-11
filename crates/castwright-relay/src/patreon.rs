// SPDX-License-Identifier: AGPL-3.0-or-later
//! Patreon's webhook (#434).
//!
//! Patreon posts a JSON:API document, `{"data": {"type": "member", "id", "attributes",
//! "relationships"}, "included": [...]}`, names the trigger in `X-Patreon-Event`, and signs the
//! raw body: `X-Patreon-Signature` is the hex HMAC-MD5 of it, keyed with the webhook's secret.
//! A missing or wrong signature is refused before the body is read, and nothing about the
//! request is logged.
//!
//! Three triggers are taken: `members:pledge:create`, `members:create` when the member is an
//! active patron (a free follower isn't a pledge), and `members:pledge:delete`. Every other
//! trigger, tier changes (`members:pledge:update`, `members:update`) included, is answered `200`
//! and dropped, so Patreon doesn't count it as a failed delivery.
//!
//! One new patron can fire both `members:create` and `members:pledge:create`, and Patreon
//! retries. Both create triggers share one id, `create:<member id>`, so the queue takes one of
//! them; a delete is `delete:<member id>`.
//!
//! What's kept is only what the engine shows: the patron's name, the tier's title, the pledge
//! in cents and the campaign's currency. The e-mail address, the creator's note, the address,
//! the user and campaign ids and the charge history never leave the relay.

use hmac::{Hmac, Mac};
use md5::Md5;
use serde_json::{Map, Value};

use crate::same_secret;

/// The header Patreon signs with.
pub const SIGNATURE: &str = "x-patreon-signature";

/// The header naming the trigger.
pub const EVENT: &str = "x-patreon-event";

/// The triggers taken.
pub const TAKEN: &[&str] = &[
    "members:create",
    "members:pledge:create",
    "members:pledge:delete",
];

/// The longest member id kept; Patreon's are UUIDs.
const MAX_ID: usize = 80;

/// What became of one Patreon post.
#[derive(Debug, PartialEq)]
pub enum Checked {
    /// A good post: the id to de-dup by, and the fields kept.
    Kept { id: String, data: Value },
    /// Signed, but a trigger (or a member) the engine doesn't show: why, clipped.
    Ignored(String),
    /// The signature is missing or wrong.
    Refused,
    /// Signed, but not a Patreon webhook we can read: why, without any of its content.
    Bad(&'static str),
}

/// The hex HMAC-MD5 of `body` under `secret`, as Patreon sends it.
pub fn sign(body: &[u8], secret: &str) -> String {
    let mut mac = Hmac::<Md5>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(body);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A short string attribute, trimmed, or nothing.
fn short(v: Option<&Value>, max: usize) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty()).then(|| s.chars().take(max).collect())
}

/// The `included` resource of `ty` and `id`.
fn included<'a>(doc: &'a Value, ty: &str, id: &str) -> Option<&'a Value> {
    doc.get("included")?
        .as_array()?
        .iter()
        .find(|r| r["type"] == ty && r["id"].as_str() == Some(id))
}

/// The title of the member's tier: the dearest of `currently_entitled_tiers` that `included`
/// describes.
fn tier(doc: &Value) -> Option<String> {
    let refs = doc["data"]["relationships"]["currently_entitled_tiers"]["data"].as_array()?;
    refs.iter()
        .filter_map(|r| included(doc, "tier", r["id"].as_str()?))
        .filter_map(|t| {
            let title = short(t["attributes"].get("title"), 60)?;
            Some((t["attributes"]["amount_cents"].as_u64().unwrap_or(0), title))
        })
        .max_by_key(|(cents, _)| *cents)
        .map(|(_, title)| title)
}

/// The campaign's currency, if `included` carries the campaign.
fn currency(doc: &Value) -> Option<String> {
    let id = doc["data"]["relationships"]["campaign"]["data"]["id"].as_str();
    let campaign = match id {
        Some(id) => included(doc, "campaign", id),
        None => doc["included"]
            .as_array()?
            .iter()
            .find(|r| r["type"] == "campaign"),
    }?;
    short(campaign["attributes"].get("currency"), 3)
        .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(|c| c.to_ascii_uppercase())
}

/// Checks one post's raw `body` against its trigger and signature headers and `secret`.
pub fn check(body: &[u8], event: Option<&str>, signature: Option<&str>, secret: &str) -> Checked {
    let given = signature.map(str::trim).unwrap_or_default();
    if given.is_empty() || !same_secret(&given.to_ascii_lowercase(), &sign(body, secret)) {
        return Checked::Refused;
    }
    let Some(trigger) = event.map(str::trim).filter(|e| !e.is_empty()) else {
        return Checked::Bad("no `X-Patreon-Event`");
    };
    if !TAKEN.contains(&trigger) {
        return Checked::Ignored(trigger.chars().take(40).collect());
    }
    let Ok(doc @ Value::Object(_)) = serde_json::from_slice::<Value>(body) else {
        return Checked::Bad("the body isn't a JSON object");
    };
    let data = &doc["data"];
    if data["type"] != "member" {
        return Checked::Bad("`data` isn't a member");
    }
    let Some(member) = data["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ID)
    else {
        return Checked::Bad("no `data.id`");
    };
    let a = &data["attributes"];
    let status = a["patron_status"].as_str().unwrap_or_default();
    if trigger == "members:create" && status != "active_patron" {
        // A free follower, or a member whose first charge didn't go through.
        return Checked::Ignored("members:create without an active pledge".into());
    }
    let id = match trigger {
        "members:pledge:delete" => format!("delete:{member}"),
        _ => format!("create:{member}"),
    };

    let mut kept = Map::new();
    kept.insert("type".into(), trigger.into());
    if let Some(name) = short(a.get("full_name"), 100) {
        kept.insert("full_name".into(), name.into());
    }
    if let Some(t) = tier(&doc) {
        kept.insert("tier_title".into(), t.into());
    }
    let cents = a["currently_entitled_amount_cents"]
        .as_u64()
        .filter(|c| *c > 0)
        .or_else(|| a["will_pay_amount_cents"].as_u64().filter(|c| *c > 0));
    if let Some(c) = cents {
        kept.insert("amount_cents".into(), c.into());
    }
    if let Some(c) = currency(&doc) {
        kept.insert("currency".into(), c.into());
    }
    for k in [
        "patron_status",
        "pledge_relationship_start",
        "pledge_cadence",
    ] {
        if let Some(x) = a.get(k).filter(|x| x.is_string() || x.is_number()) {
            kept.insert(k.into(), x.clone());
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

    const SECRET: &str = "made-up-patreon-webhook-secret";

    fn body(name: &str) -> Vec<u8> {
        let all: Value =
            serde_json::from_str(include_str!("../tests/fixtures/patreon.json")).unwrap();
        let v = &all[name];
        assert!(v.is_object(), "no fixture {name}");
        serde_json::to_vec(v).unwrap()
    }

    fn checked(name: &str, event: &str) -> Checked {
        let b = body(name);
        check(&b, Some(event), Some(&sign(&b, SECRET)), SECRET)
    }

    fn kept(name: &str, event: &str) -> (String, Value) {
        match checked(name, event) {
            Checked::Kept { id, data } => (id, data),
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn the_signature_is_patreons_hmac_md5() {
        // HMAC-MD5("key", "The quick brown fox jumps over the lazy dog"), the usual example.
        assert_eq!(
            sign(b"The quick brown fox jumps over the lazy dog", "key"),
            "80070713463e7749b90c2dc24911e275"
        );
    }

    #[test]
    fn a_signed_create_keeps_only_what_the_engine_shows() {
        let (id, d) = kept("pledge_create", "members:pledge:create");
        assert_eq!(id, "create:0b1a2c3d-1111-4a4a-9b9b-000000000001");
        assert_eq!(d["type"], "members:pledge:create");
        assert_eq!(d["full_name"], "Pat Ron");
        assert_eq!(d["tier_title"], "Signed builds");
        assert_eq!(d["amount_cents"], 500);
        assert_eq!(d["currency"], "USD");
        assert_eq!(d["patron_status"], "active_patron");
        let s = d.to_string();
        for gone in [
            "pat@example.com",
            "Met at the show",
            "Main St",
            "lifetime",
            "12345",
        ] {
            assert!(!s.contains(gone), "{gone} was passed on: {s}");
        }
        for gone in ["email", "note", "address", "user", "campaign"] {
            assert!(d.get(gone).is_none(), "{gone} was passed on");
        }
    }

    #[test]
    fn both_create_triggers_share_one_id() {
        let (a, _) = kept("pledge_create", "members:pledge:create");
        let (b, _) = kept("pledge_create", "members:create");
        assert_eq!(a, b, "one new patron is one event");
    }

    #[test]
    fn a_follower_or_a_tier_change_is_ignored() {
        assert!(matches!(
            checked("follower", "members:create"),
            Checked::Ignored(_)
        ));
        assert_eq!(
            checked("pledge_create", "members:pledge:update"),
            Checked::Ignored("members:pledge:update".into())
        );
        assert_eq!(
            checked("pledge_create", "posts:publish"),
            Checked::Ignored("posts:publish".into())
        );
    }

    #[test]
    fn a_delete_is_taken_with_its_own_id() {
        let (id, d) = kept("pledge_delete", "members:pledge:delete");
        assert_eq!(id, "delete:0b1a2c3d-1111-4a4a-9b9b-000000000001");
        assert_eq!(d["type"], "members:pledge:delete");
        assert_eq!(d["full_name"], "Pat Ron");
        assert_eq!(d["patron_status"], "former_patron");
        assert!(
            d.get("amount_cents").is_none(),
            "nothing is pledged any more"
        );
    }

    #[test]
    fn a_wrong_or_missing_signature_is_refused() {
        let b = body("pledge_create");
        let ev = Some("members:pledge:create");
        assert_eq!(check(&b, ev, None, SECRET), Checked::Refused);
        assert_eq!(check(&b, ev, Some(""), SECRET), Checked::Refused);
        assert_eq!(
            check(&b, ev, Some(&sign(&b, "another-secret")), SECRET),
            Checked::Refused
        );
        // Signed, then changed on the way.
        let sig = sign(&b, SECRET);
        let mut tampered = b.clone();
        let at = tampered.iter().position(|&c| c == b'5').unwrap();
        tampered[at] = b'9';
        assert_eq!(check(&tampered, ev, Some(&sig), SECRET), Checked::Refused);
        // Refused even without a trigger: the signature comes first.
        assert_eq!(check(&b, None, None, SECRET), Checked::Refused);
        // Upper-case hex is the same signature.
        assert!(matches!(
            check(&b, ev, Some(&sig.to_uppercase()), SECRET),
            Checked::Kept { .. }
        ));
    }

    #[test]
    fn signed_junk_is_bad_and_says_nothing_of_its_content() {
        let signed = |b: &[u8], ev: Option<&str>| check(b, ev, Some(&sign(b, SECRET)), SECRET);
        let ev = Some("members:pledge:create");
        assert!(matches!(signed(b"not json", ev), Checked::Bad(_)));
        assert!(matches!(signed(b"{}", ev), Checked::Bad(_)));
        assert!(matches!(
            signed(br#"{"data":{"type":"post","id":"1"}}"#, ev),
            Checked::Bad(_)
        ));
        assert!(matches!(
            signed(br#"{"data":{"type":"member"}}"#, ev),
            Checked::Bad(_)
        ));
        assert!(matches!(
            signed(&body("pledge_create"), None),
            Checked::Bad(_)
        ));
    }
}
