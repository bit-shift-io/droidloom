//! Android's contacts through the owner's ADB server and Android's own
//! `content` tool: the contacts provider does every write, so Android's sync
//! adapters (Google's) carry changes on as they do an app's.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::Command;

use thiserror::Error;

use crate::vcard::Contact;

/// Droidloom's private ADB transport (droidloom-supervisor, `adb::ENDPOINT`).
pub const ENDPOINT: &str = "10.177.0.2:5555";
const ADB: &str = "/usr/bin/adb";

const NAME: &str = "vnd.android.cursor.item/name";
const PHONE: &str = "vnd.android.cursor.item/phone_v2";
const EMAIL: &str = "vnd.android.cursor.item/email_v2";
/// Accounts whose contacts are carried: Google's, and contacts kept on the
/// device with no account.
pub const GOOGLE: &str = "com.google";

#[derive(Debug, Error)]
pub enum AdbError {
    #[error("adb: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("adb {command}: {output}")]
    Failed { command: String, output: String },
    #[error("unexpected output from {0}")]
    Output(String),
}

/// One raw contact as Android keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawContact {
    pub id: u64,
    pub version: u64,
    /// Google's id for it, once synced: survives a new Android storage.
    pub source: Option<String>,
    pub account_type: Option<String>,
    pub account_name: Option<String>,
    pub contact: Contact,
}

pub struct Android {
    endpoint: String,
}

/// `value` quoted for the shell ADB runs Android's commands in.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Splits `content query` output into rows of `keys`, in order. Each row
/// reads "Row: N k1=v1, k2=v2": a value runs to the next ", key=" of the
/// projection, so commas inside values survive. NULL reads as None.
pub fn parse_rows(output: &str, keys: &[&str]) -> Result<Vec<Vec<Option<String>>>, AdbError> {
    let mut rows = Vec::new();
    for line in output.lines() {
        let line = line.trim_end();
        if line.is_empty() || line == "No result found." {
            continue;
        }
        let Some(rest) = line.strip_prefix("Row: ") else {
            // A value with a line break continues the last row's last value.
            if let Some(last) = rows
                .last_mut()
                .and_then(|r: &mut Vec<Option<String>>| r.last_mut())
                && let Some(value) = last
            {
                value.push('\n');
                value.push_str(line);
                continue;
            }
            return Err(AdbError::Output(line.to_string()));
        };
        let rest = rest
            .split_once(' ')
            .map(|(_, r)| r)
            .ok_or_else(|| AdbError::Output(line.to_string()))?;
        let mut row = Vec::with_capacity(keys.len());
        let mut at = 0;
        for (i, key) in keys.iter().enumerate() {
            let head = format!("{key}=");
            if !rest[at..].starts_with(&head) {
                return Err(AdbError::Output(line.to_string()));
            }
            let start = at + head.len();
            let end = match keys.get(i + 1) {
                Some(next) => rest[start..]
                    .find(&format!(", {next}="))
                    .map(|p| start + p)
                    .ok_or_else(|| AdbError::Output(line.to_string()))?,
                None => rest.len(),
            };
            let value = &rest[start..end];
            row.push((value != "NULL").then(|| value.to_string()));
            at = end + 2;
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Android's phone types, and the vCard kinds the bridge writes for them.
fn phone_kind(code: Option<&str>) -> &'static str {
    match code {
        Some("1") => "home",
        Some("2") => "cell",
        Some("3") => "work",
        _ => "other",
    }
}

fn phone_code(kind: &str) -> u8 {
    match kind {
        "home" => 1,
        "cell" => 2,
        "work" => 3,
        _ => 7,
    }
}

fn email_kind(code: Option<&str>) -> &'static str {
    match code {
        Some("1") => "home",
        Some("2") => "work",
        _ => "other",
    }
}

fn email_code(kind: &str) -> u8 {
    match kind {
        "home" => 1,
        "work" => 2,
        _ => 3,
    }
}

impl Android {
    pub fn new(endpoint: &str) -> Self {
        Self {
            endpoint: endpoint.to_string(),
        }
    }

    fn adb(&self, args: &[&str]) -> Result<String, AdbError> {
        let output = Command::new(ADB)
            .arg("-s")
            .arg(&self.endpoint)
            .args(args)
            .output()?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(AdbError::Failed {
                command: args.join(" "),
                output: text.trim().to_string(),
            });
        }
        Ok(text)
    }

    /// Runs `command` in Android's shell. `content` reports a failed write
    /// on its output with a zero status, so an "Error" line is a failure.
    fn shell(&self, command: &str) -> Result<String, AdbError> {
        let output = self.adb(&["shell", command])?;
        if output
            .lines()
            .any(|l| l.starts_with("Error") || l.contains("Exception"))
        {
            return Err(AdbError::Failed {
                command: command.to_string(),
                output: output.trim().to_string(),
            });
        }
        Ok(output)
    }

    /// Whether Android answers on the transport.
    pub fn ready(&self) -> bool {
        self.adb(&["get-state"]).is_ok_and(|s| s.trim() == "device")
    }

    /// Every live raw contact of Google's accounts and of no account.
    pub fn contacts(&self) -> Result<Vec<RawContact>, AdbError> {
        let keys = ["_id", "version", "sourceid", "account_type", "account_name"];
        let raw = self.shell(&format!(
            "content query --uri content://com.android.contacts/raw_contacts --projection {} --where {}",
            keys.join(":"),
            quote(&format!("deleted=0 AND (account_type IS NULL OR account_type='{GOOGLE}')"))
        ))?;
        let mut contacts = BTreeMap::new();
        for row in parse_rows(&raw, &keys)? {
            let number = |v: &Option<String>| v.as_deref().and_then(|s| s.parse().ok());
            let (Some(id), Some(version)) = (number(&row[0]), number(&row[1])) else {
                continue;
            };
            contacts.insert(
                id,
                RawContact {
                    id,
                    version,
                    source: row[2].clone(),
                    account_type: row[3].clone(),
                    account_name: row[4].clone(),
                    contact: Contact::default(),
                },
            );
        }
        let keys = ["raw_contact_id", "mimetype", "data1", "data2", "data3"];
        let data = self.shell(&format!(
            "content query --uri content://com.android.contacts/data --projection {} --where {}",
            keys.join(":"),
            quote(&format!("mimetype IN ('{NAME}','{PHONE}','{EMAIL}')"))
        ))?;
        for row in parse_rows(&data, &keys)? {
            let Some(raw) = row[0]
                .as_deref()
                .and_then(|s| s.parse::<u64>().ok())
                .and_then(|id| contacts.get_mut(&id))
            else {
                continue;
            };
            let value = row[2].clone().unwrap_or_default();
            let c = &mut raw.contact;
            match row[1].as_deref() {
                Some(NAME) => {
                    c.display = value;
                    c.given = row[3].clone().unwrap_or_default();
                    c.family = row[4].clone().unwrap_or_default();
                }
                Some(PHONE) if !value.is_empty() => {
                    c.phones.push((phone_kind(row[3].as_deref()).into(), value));
                }
                Some(EMAIL) if !value.is_empty() => {
                    c.emails.push((email_kind(row[3].as_deref()).into(), value));
                }
                _ => {}
            }
        }
        Ok(contacts
            .into_values()
            .map(|mut r| {
                r.contact = r.contact.normalised();
                r
            })
            .collect())
    }

    /// The raw contact's version now.
    pub fn version(&self, id: u64) -> Result<u64, AdbError> {
        let raw = self.shell(&format!(
            "content query --uri content://com.android.contacts/raw_contacts/{id} --projection version"
        ))?;
        parse_rows(&raw, &["version"])?
            .first()
            .and_then(|r| r[0].as_deref())
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| AdbError::Output(format!("no raw contact {id}")))
    }

    fn insert_data(&self, id: u64, contact: &Contact) -> Result<(), AdbError> {
        let insert = |mimetype: &str, binds: &[(&str, char, String)]| {
            let mut command = format!(
                "content insert --uri content://com.android.contacts/data --bind raw_contact_id:i:{id} --bind mimetype:s:{mimetype}"
            );
            for (column, kind, value) in binds {
                let _ = write!(
                    command,
                    " --bind {}",
                    quote(&format!("{column}:{kind}:{value}"))
                );
            }
            self.shell(&command).map(drop)
        };
        insert(
            NAME,
            &[
                ("data1", 's', contact.shown_name()),
                ("data2", 's', contact.given.clone()),
                ("data3", 's', contact.family.clone()),
            ],
        )?;
        for (kind, number) in &contact.phones {
            insert(
                PHONE,
                &[
                    ("data1", 's', number.clone()),
                    ("data2", 'i', phone_code(kind).to_string()),
                ],
            )?;
        }
        for (kind, address) in &contact.emails {
            insert(
                EMAIL,
                &[
                    ("data1", 's', address.clone()),
                    ("data2", 'i', email_code(kind).to_string()),
                ],
            )?;
        }
        Ok(())
    }

    /// The highest raw contact id there is, deleted ones included.
    fn last_id(&self) -> Result<u64, AdbError> {
        let found = self.shell(
            "content query --uri content://com.android.contacts/raw_contacts --projection _id --sort '_id DESC'",
        )?;
        Ok(parse_rows(&found, &["_id"])?
            .first()
            .and_then(|r| r[0].as_deref())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// A new raw contact in `account` (type, name), or with no account.
    /// Returns its id.
    pub fn create(
        &self,
        contact: &Contact,
        account: Option<(&str, &str)>,
    ) -> Result<u64, AdbError> {
        // `content insert` does not print the new row's URI: the new row is
        // the one past the highest id before it.
        let before = self.last_id()?;
        let mut command =
            String::from("content insert --uri content://com.android.contacts/raw_contacts");
        match account {
            Some((kind, name)) => {
                let _ = write!(
                    command,
                    " --bind {} --bind {}",
                    quote(&format!("account_type:s:{kind}")),
                    quote(&format!("account_name:s:{name}"))
                );
            }
            None => command.push_str(" --bind account_type:n: --bind account_name:n:"),
        }
        self.shell(&command)?;
        let id = self.last_id()?;
        if id <= before {
            return Err(AdbError::Output("the new raw contact was not found".into()));
        }
        self.insert_data(id, contact)?;
        Ok(id)
    }

    /// Replaces the raw contact's name, numbers and addresses.
    pub fn update(&self, id: u64, contact: &Contact) -> Result<(), AdbError> {
        self.shell(&format!(
            "content delete --uri content://com.android.contacts/data --where {}",
            quote(&format!(
                "raw_contact_id={id} AND mimetype IN ('{NAME}','{PHONE}','{EMAIL}')"
            ))
        ))?;
        self.insert_data(id, contact)
    }

    /// Deletes the raw contact as an app would: Android marks it, and the
    /// account's sync adapter deletes it on the server too.
    pub fn delete(&self, id: u64) -> Result<(), AdbError> {
        self.shell(&format!(
            "content delete --uri content://com.android.contacts/raw_contacts/{id}"
        ))
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_keep_commas_and_equals_in_values() {
        let out = "Row: 0 raw_contact_id=4, mimetype=vnd.android.cursor.item/name, data1=Smith, John = boss, data2=John, data3=NULL\nRow: 1 raw_contact_id=5, mimetype=x, data1=a, data2=, data3=c\n";
        let rows = parse_rows(
            out,
            &["raw_contact_id", "mimetype", "data1", "data2", "data3"],
        )
        .unwrap();
        assert_eq!(rows[0][2].as_deref(), Some("Smith, John = boss"));
        assert_eq!(rows[0][4], None);
        assert_eq!(rows[1][3].as_deref(), Some(""));
    }

    #[test]
    fn no_result_is_no_rows_and_a_broken_line_is_an_error() {
        assert!(
            parse_rows("No result found.\n", &["_id"])
                .unwrap()
                .is_empty()
        );
        assert!(parse_rows("Error: oops\n", &["_id"]).is_err());
    }

    #[test]
    fn quoting_survives_single_quotes() {
        assert_eq!(quote("O'Neil"), "'O'\\''Neil'");
    }

    #[test]
    fn kinds_map_both_ways() {
        for kind in ["home", "cell", "work", "other"] {
            assert_eq!(phone_kind(Some(&phone_code(kind).to_string())), kind);
        }
        for kind in ["home", "work", "other"] {
            assert_eq!(email_kind(Some(&email_code(kind).to_string())), kind);
        }
    }
}
