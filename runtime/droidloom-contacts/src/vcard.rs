//! The part of a vCard the bridge carries: a name, phone numbers and email
//! addresses. Read from 3.0 and 4.0 cards, written as 3.0, which every
//! contacts tool reads.

use std::fmt::Write as _;

/// One contact as both sides hold it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contact {
    /// The name shown (vCard FN, Android `display_name`).
    pub display: String,
    pub given: String,
    pub family: String,
    /// (kind, number), kind as in vCard TYPE: cell, home, work, other.
    pub phones: Vec<(String, String)>,
    /// (kind, address), kind: home, work, other.
    pub emails: Vec<(String, String)>,
}

impl Contact {
    /// The same contact with its lists in a fixed order and the name it
    /// shows filled in, so two copies that differ only in order, or in a
    /// name one side derived, compare equal.
    pub fn normalised(mut self) -> Self {
        self.display = self.shown_name();
        self.phones.sort();
        self.phones.dedup();
        self.emails.sort();
        self.emails.dedup();
        self
    }

    /// The name to show: FN, else given and family names, else the first
    /// number or address.
    pub fn shown_name(&self) -> String {
        if !self.display.trim().is_empty() {
            return self.display.trim().to_string();
        }
        let joined = format!("{} {}", self.given.trim(), self.family.trim());
        if !joined.trim().is_empty() {
            return joined.trim().to_string();
        }
        self.phones
            .first()
            .map(|p| p.1.clone())
            .or_else(|| self.emails.first().map(|e| e.1.clone()))
            .unwrap_or_default()
    }
}

/// Escapes a value for a vCard text field.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ',' => out.push_str("\\,"),
            ';' => out.push_str("\\;"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Splits on `separator` where it is not escaped.
fn split_unescaped(value: &str, separator: char) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut escaped = false;
    for c in value.chars() {
        if escaped {
            parts.last_mut().unwrap().push('\\');
            parts.last_mut().unwrap().push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == separator {
            parts.push(String::new());
        } else {
            parts.last_mut().unwrap().push(c);
        }
    }
    parts.into_iter().map(|p| unescape(&p)).collect()
}

/// `contact` as a vCard 3.0 with `uid`.
pub fn write(contact: &Contact, uid: &str) -> String {
    let mut card = String::from("BEGIN:VCARD\r\nVERSION:3.0\r\n");
    let _ = write!(card, "UID:{}\r\n", escape(uid));
    let _ = write!(card, "FN:{}\r\n", escape(&contact.shown_name()));
    let _ = write!(
        card,
        "N:{};{};;;\r\n",
        escape(&contact.family),
        escape(&contact.given)
    );
    for (kind, number) in &contact.phones {
        let _ = write!(
            card,
            "TEL;TYPE={}:{}\r\n",
            kind.to_uppercase(),
            escape(number)
        );
    }
    for (kind, address) in &contact.emails {
        let _ = write!(
            card,
            "EMAIL;TYPE={}:{}\r\n",
            kind.to_uppercase(),
            escape(address)
        );
    }
    card.push_str("END:VCARD\r\n");
    card
}

/// The kind a TEL or EMAIL line's parameters name, in lower case.
fn kind_of(params: &[&str], tel: bool) -> String {
    let mut kinds = Vec::new();
    for param in params {
        let (key, value) = param.split_once('=').unwrap_or(("TYPE", param));
        if key.eq_ignore_ascii_case("TYPE") {
            for kind in value.trim_matches('"').split(',') {
                kinds.push(kind.to_ascii_lowercase());
            }
        }
    }
    let wanted: &[&str] = if tel {
        &["cell", "home", "work"]
    } else {
        &["home", "work"]
    };
    wanted
        .iter()
        .find(|w| kinds.iter().any(|k| k == *w))
        .map_or("other".to_string(), std::string::ToString::to_string)
}

/// The first card in `text`: its UID, if it has one, and its contact.
pub fn parse(text: &str) -> Option<(Option<String>, Contact)> {
    // Unfold: a line starting with a space or tab continues the last.
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = raw.strip_prefix([' ', '\t'])
            && let Some(last) = lines.last_mut()
        {
            last.push_str(rest);
        } else {
            lines.push(raw.to_string());
        }
    }
    let mut inside = false;
    let mut uid = None;
    let mut contact = Contact::default();
    for line in &lines {
        let Some((head, value)) = line.split_once(':') else {
            continue;
        };
        let mut params = head.split(';');
        let name = params.next().unwrap_or("");
        // Drop a group prefix ("item1.TEL").
        let name = name.rsplit('.').next().unwrap_or(name).to_ascii_uppercase();
        let params: Vec<&str> = params.collect();
        match name.as_str() {
            "BEGIN" if value.eq_ignore_ascii_case("VCARD") => inside = true,
            "END" if value.eq_ignore_ascii_case("VCARD") => {
                if inside {
                    return Some((uid, contact));
                }
            }
            _ if !inside => {}
            "UID" => uid = Some(unescape(value)),
            "FN" => contact.display = unescape(value),
            "N" => {
                let parts = split_unescaped(value, ';');
                contact.family = parts.first().cloned().unwrap_or_default();
                contact.given = parts.get(1).cloned().unwrap_or_default();
            }
            "TEL" => {
                let number = unescape(value.trim_start_matches("tel:"));
                if !number.trim().is_empty() {
                    contact
                        .phones
                        .push((kind_of(&params, true), number.trim().to_string()));
                }
            }
            "EMAIL" => {
                let address = unescape(value);
                if !address.trim().is_empty() {
                    contact
                        .emails
                        .push((kind_of(&params, false), address.trim().to_string()));
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Contact {
        Contact {
            display: "Ann O'Neil, Jr".into(),
            given: "Ann".into(),
            family: "O'Neil; Jr".into(),
            phones: vec![
                ("cell".into(), "+61 400 000 000".into()),
                ("work".into(), "08 8000 0000".into()),
            ],
            emails: vec![("home".into(), "ann@example.com".into())],
        }
    }

    #[test]
    fn a_written_card_reads_back_the_same() {
        let card = write(&sample(), "droidloom-7");
        let (uid, contact) = parse(&card).unwrap();
        assert_eq!(uid.as_deref(), Some("droidloom-7"));
        assert_eq!(contact, sample());
    }

    #[test]
    fn reads_folded_lines_groups_and_v4_types() {
        let card = "BEGIN:VCARD\nVERSION:4.0\nUID:urn:uuid:1\nFN:Bo\n b Smith\nitem1.TEL;TYPE=\"voice,cell\":tel:+611\nEMAIL;type=WORK:b@x.org\nTEL:123\nEND:VCARD\n";
        let (uid, contact) = parse(card).unwrap();
        assert_eq!(uid.as_deref(), Some("urn:uuid:1"));
        assert_eq!(contact.display, "Bob Smith");
        assert_eq!(
            contact.phones,
            vec![
                ("cell".into(), "+611".into()),
                ("other".into(), "123".into())
            ]
        );
        assert_eq!(contact.emails, vec![("work".into(), "b@x.org".into())]);
    }

    #[test]
    fn a_contact_with_only_an_address_compares_equal_after_a_round_trip() {
        let only = Contact {
            emails: vec![("other".into(), "x@example.com".into())],
            ..Default::default()
        };
        let (_, read) = parse(&write(&only, "u")).unwrap();
        assert_eq!(read.normalised(), only.normalised());
    }

    #[test]
    fn the_shown_name_falls_back_to_the_parts_then_a_number() {
        let mut c = Contact {
            given: "A".into(),
            family: "B".into(),
            ..Default::default()
        };
        assert_eq!(c.shown_name(), "A B");
        c.given.clear();
        c.family.clear();
        c.phones.push(("cell".into(), "5".into()));
        assert_eq!(c.shown_name(), "5");
    }
}
