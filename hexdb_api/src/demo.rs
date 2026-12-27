// What visitors of a public demo (`security.demo_mode`) don't see.
//
// Demo mode shows the configuration, its history, AI usage and (with the `logs`
// permission) the logs to every signed-in user. Those can name people: who gets the
// daily digest, who saved a version, where an email couldn't be sent. Everyone but
// an administrator gets them with email addresses and other contact details hidden.

use hexdb_core::{engine::HexDBEngine, lattice_config::CONTACT_SETTINGS, Principal};
use serde_json::{Map, Value};

const HIDDEN: &str = "[hidden]";

/// Whether this caller sees the lattice as a visitor of a public demo.
pub fn is_visitor(engine: &HexDBEngine, principal: &Principal) -> bool {
    engine.config.security.demo_mode && !principal.is_admin()
}

/// `text` with every email address replaced. Anything with an `@` inside counts, such as
/// the sign-in part of a URL: hiding too much is the safe mistake here.
pub fn mask_emails(text: &str) -> String {
    if !text.contains('@') {
        return text.to_string();
    }
    let ends = |c: char| c.is_whitespace() || c.is_control() || ",;:/<>()[]{}\"'`=|".contains(c);
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(ends) {
        let word = piece.trim_end_matches(ends);
        let address = word.find('@').is_some_and(|at| at > 0) && !word.ends_with('@');
        out.push_str(if address { HIDDEN } else { word });
        out.push_str(&piece[word.len()..]);
    }
    out
}

/// `value` for a visitor: contact settings hidden, and email addresses anywhere else
/// (comments, authors, logins in usage counts), in names as well as values.
pub fn hide_contacts(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(mask_emails(&s)),
        Value::Array(items) => items.into_iter().map(hide_contacts).collect(),
        Value::Object(fields) => {
            let mut out = Map::new();
            for (key, value) in fields {
                let value = match value {
                    Value::String(s) if !s.is_empty() && CONTACT_SETTINGS.contains(&key.as_str()) => Value::String(HIDDEN.into()),
                    other => hide_contacts(other),
                };
                // Two logins can look the same once hidden; keep both entries.
                let name = mask_emails(&key);
                let mut unique = name.clone();
                let mut n = 2;
                while out.contains_key(&unique) {
                    unique = format!("{} {}", name, n);
                    n += 1;
                }
                out.insert(unique, value);
            }
            Value::Object(out)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emails_are_hidden_wherever_they_stand() {
        for (text, shown) in [
            ("ann@example.com", "[hidden]"),
            ("ann@example.com, bob@example.org;cy+x@example.net", "[hidden], [hidden];[hidden]"),
            ("HexDB <hexdb@example.com>", "HexDB <[hidden]>"),
            ("⚠️ Approval email to ann@example.com not sent: no route", "⚠️ Approval email to [hidden] not sent: no route"),
            ("'zoë@exämple.com' saved version 4.", "'[hidden]' saved version 4."),
            ("api:ann@example.com", "api:[hidden]"),
            ("https://user:pw@example.com/v1", "https://user:[hidden]/v1"),
            ("ann@localhost", "[hidden]"),
            ("meet @ noon, cc @ann", "meet @ noon, cc @ann"),
            ("nothing here", "nothing here"),
            ("", ""),
        ] {
            assert_eq!(mask_emails(text), shown, "{}", text);
        }
    }

    #[test]
    fn contact_settings_and_names_are_hidden_everywhere() {
        let seen = hide_contacts(json!({
            "author": "ann@example.com",
            "lattice": { "alerts.twilio.to": "+15551234567", "alerts.webhook.url": "https://hooks.example.com/T0K3N", "email.from": "", "ai.model": "m", "security.digest.hour": 7 },
            "hexes": { "one": { "security.digest.recipients": "ann" } },
            "features": { "api:ann@example.com": 1, "api:bob@example.com": 2, "tagging": 3 },
        }));
        assert_eq!(
            seen,
            json!({
                "author": "[hidden]",
                "lattice": { "alerts.twilio.to": "[hidden]", "alerts.webhook.url": "[hidden]", "email.from": "", "ai.model": "m", "security.digest.hour": 7 },
                "hexes": { "one": { "security.digest.recipients": "[hidden]" } },
                "features": { "api:[hidden]": 1, "api:[hidden] 2": 2, "tagging": 3 },
            })
        );
    }
}
