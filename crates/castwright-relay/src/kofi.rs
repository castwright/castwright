// SPDX-License-Identifier: AGPL-3.0-or-later
//! Ko-fi's webhook (#243).
//!
//! Ko-fi posts `application/x-www-form-urlencoded` with one field, `data`, whose value is JSON.
//! That JSON carries `verification_token`, which must match the token from Ko-fi's webhook
//! settings. Anything else is refused, and nothing about the request is logged.
//!
//! What's kept is only what the engine shows: the token, the e-mail address, the shipping
//! address and the shop items never leave the relay. A private tip (`is_public: false`) loses
//! its name and message here, before it is written to disk.

use serde_json::{Map, Value};

use crate::same_secret;

/// The fields passed on to the engine. Everything else stays behind.
const KEPT: &[&str] = &[
    "message_id",
    "timestamp",
    "type",
    "is_public",
    "from_name",
    "message",
    "amount",
    "currency",
    "is_subscription_payment",
    "is_first_subscription_payment",
    "kofi_transaction_id",
    "tier_name",
];

/// The longest transaction id kept; Ko-fi's are UUIDs.
const MAX_ID: usize = 100;

/// What became of one Ko-fi post.
#[derive(Debug, PartialEq)]
pub enum Checked {
    /// A good post: its transaction id and the fields kept.
    Kept { id: String, data: Value },
    /// The verification token is missing or wrong.
    Refused,
    /// Not a Ko-fi webhook we can read: why, without any of its content.
    Bad(&'static str),
}

/// Checks one post's `data` field against `token`.
pub fn check(data: Option<&str>, token: &str) -> Checked {
    let Some(data) = data else {
        return Checked::Bad("no `data` field");
    };
    let Ok(Value::Object(v)) = serde_json::from_str::<Value>(data) else {
        return Checked::Bad("`data` isn't a JSON object");
    };
    let given = v
        .get("verification_token")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if given.is_empty() || !same_secret(given, token) {
        return Checked::Refused;
    }
    let Some(id) = v
        .get("kofi_transaction_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ID)
    else {
        return Checked::Bad("no `kofi_transaction_id`");
    };
    let public = v.get("is_public").and_then(Value::as_bool).unwrap_or(false);
    let mut kept = Map::new();
    for k in KEPT {
        if let Some(x) = v.get(*k) {
            kept.insert((*k).into(), x.clone());
        }
    }
    kept.insert("is_public".into(), Value::Bool(public));
    if !public {
        kept.remove("from_name");
        kept.remove("message");
    }
    Checked::Kept {
        id: id.to_string(),
        data: Value::Object(kept),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "made-up-verification-token";

    fn post(name: &str) -> String {
        let all: Value = serde_json::from_str(include_str!("../tests/fixtures/kofi.json")).unwrap();
        let v = &all[name];
        assert!(v.is_object(), "no fixture {name}");
        v.to_string()
    }

    #[test]
    fn a_donation_keeps_only_what_the_engine_shows() {
        let Checked::Kept { id, data } = check(Some(&post("donation")), TOKEN) else {
            panic!("refused")
        };
        assert_eq!(id, "00000000-1111-2222-3333-444444444444");
        assert_eq!(data["from_name"], "Ko-fi Team");
        assert_eq!(data["amount"], "3.00");
        assert_eq!(data["message"], "Good luck with the integration!");
        for gone in [
            "verification_token",
            "email",
            "url",
            "shipping",
            "shop_items",
        ] {
            assert!(data.get(gone).is_none(), "{gone} was passed on");
        }
    }

    #[test]
    fn a_private_donation_loses_its_name_and_message() {
        let Checked::Kept { data, .. } = check(Some(&post("private")), TOKEN) else {
            panic!("refused")
        };
        assert_eq!(data["is_public"], false);
        assert!(data.get("from_name").is_none());
        assert!(data.get("message").is_none());
        assert_eq!(data["amount"], "10.00");
    }

    #[test]
    fn a_wrong_or_missing_token_is_refused() {
        assert_eq!(
            check(Some(&post("donation")), "another-token"),
            Checked::Refused
        );
        let mut v: Value = serde_json::from_str(&post("donation")).unwrap();
        v.as_object_mut().unwrap().remove("verification_token");
        assert_eq!(check(Some(&v.to_string()), TOKEN), Checked::Refused);
        v["verification_token"] = "".into();
        assert_eq!(check(Some(&v.to_string()), ""), Checked::Refused);
    }

    #[test]
    fn junk_is_bad_and_says_nothing_of_its_content() {
        assert!(matches!(check(None, TOKEN), Checked::Bad(_)));
        assert!(matches!(check(Some("not json"), TOKEN), Checked::Bad(_)));
        let mut v: Value = serde_json::from_str(&post("donation")).unwrap();
        v.as_object_mut().unwrap().remove("kofi_transaction_id");
        assert!(matches!(
            check(Some(&v.to_string()), TOKEN),
            Checked::Bad(_)
        ));
    }
}
