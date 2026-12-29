//! Which side changed since the last round, and what to do about it.
//!
//! Each pair of an Android raw contact and a vCard file is remembered with
//! the raw contact's version and the file's hash as they were when the two
//! last agreed. A side whose version or hash moved changed. When both did,
//! Android's copy wins and the file's is kept beside it.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::android::RawContact;
use crate::vcard::Contact;

/// Deletions in one round beyond this many, and beyond a tenth of the
/// pairs, are refused: an emptied folder or a fresh Android storage must not
/// empty the other side.
const MOST_DELETES: usize = 3;

/// One pair as it was when both sides last agreed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    pub file: String,
    pub android: u64,
    /// Google's id for the raw contact, to find it again under a new id.
    pub source: Option<String>,
    pub version: u64,
    pub hash: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub pairs: Vec<Pair>,
}

/// A vCard file in the folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub hash: u64,
    pub uid: Option<String>,
    pub contact: Contact,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Both sides agree: remember them as they are.
    Keep {
        file: String,
        android: u64,
    },
    /// Write Android's copy to the file; `backup` keeps the file's first.
    WriteFile {
        file: String,
        android: u64,
        backup: bool,
    },
    /// Write the file's copy to Android.
    UpdateAndroid {
        file: String,
        android: u64,
    },
    /// A raw contact for a file Android does not have.
    CreateAndroid {
        file: String,
    },
    DeleteAndroid {
        android: u64,
    },
    DeleteFile {
        file: String,
    },
}

/// The file name a new raw contact's card gets.
pub fn file_for(raw: &RawContact) -> String {
    let uid = uid_for(raw);
    let safe: String = uid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.vcf")
}

/// The UID a raw contact's card carries.
pub fn uid_for(raw: &RawContact) -> String {
    match &raw.source {
        Some(source) => format!("droidloom-{source}"),
        None => format!("droidloom-local-{}", raw.id),
    }
}

/// What to do this round, and the pairs to keep unchanged because their
/// action was refused.
pub fn plan(
    state: &State,
    android: &[RawContact],
    cards: &BTreeMap<String, Card>,
) -> (Vec<Action>, Vec<Pair>, Vec<String>) {
    let mut notes = Vec::new();
    if android.is_empty() && !state.pairs.is_empty() {
        notes.push("Android lists no contacts: skipping the round".to_string());
        return (Vec::new(), state.pairs.clone(), notes);
    }
    let by_id: BTreeMap<u64, &RawContact> = android.iter().map(|r| (r.id, r)).collect();
    let by_source: BTreeMap<&str, &RawContact> = android
        .iter()
        .filter_map(|r| r.source.as_deref().map(|s| (s, r)))
        .collect();
    let mut actions = Vec::new();
    let mut seen_android = BTreeSet::new();
    let mut seen_files = BTreeSet::new();

    for pair in &state.pairs {
        // A raw contact under a new id (new Android storage) is found by
        // Google's id.
        let raw = by_id.get(&pair.android).copied().or_else(|| {
            pair.source
                .as_deref()
                .and_then(|s| by_source.get(s).copied())
        });
        let card = cards.get(&pair.file);
        if let Some(raw) = raw {
            seen_android.insert(raw.id);
        }
        if card.is_some() {
            seen_files.insert(pair.file.clone());
        }
        let file = pair.file.clone();
        match (raw, card) {
            (Some(raw), Some(card)) => {
                let android_moved = raw.id != pair.android || raw.version != pair.version;
                let file_moved = card.hash != pair.hash;
                let same = raw.contact == card.contact.clone().normalised();
                let action = if same {
                    Action::Keep {
                        file,
                        android: raw.id,
                    }
                } else if file_moved && !android_moved {
                    Action::UpdateAndroid {
                        file,
                        android: raw.id,
                    }
                } else {
                    Action::WriteFile {
                        file,
                        android: raw.id,
                        backup: file_moved,
                    }
                };
                actions.push(action);
            }
            (Some(raw), None) => {
                let android_moved = raw.id != pair.android || raw.version != pair.version;
                actions.push(if android_moved {
                    Action::WriteFile {
                        file,
                        android: raw.id,
                        backup: false,
                    }
                } else {
                    Action::DeleteAndroid { android: raw.id }
                });
            }
            (None, Some(card)) => {
                actions.push(if card.hash == pair.hash {
                    Action::DeleteFile { file }
                } else {
                    Action::CreateAndroid { file }
                });
            }
            (None, None) => {}
        }
    }

    add_new(android, cards, &seen_android, &mut seen_files, &mut actions);

    let (kept, refused) = refuse_mass_deletion(state, &mut actions);
    notes.extend(refused);
    (actions, kept, notes)
}

/// Actions for raw contacts and cards no pair holds: a card adopted by its
/// UID, a new card, or a new raw contact.
fn add_new(
    android: &[RawContact],
    cards: &BTreeMap<String, Card>,
    seen_android: &BTreeSet<u64>,
    seen_files: &mut BTreeSet<String>,
    actions: &mut Vec<Action>,
) {
    // New on Android: a card, unless a card with its UID is already there.
    let uid_files: BTreeMap<&str, &String> = cards
        .iter()
        .filter(|(file, _)| !seen_files.contains(*file))
        .filter_map(|(file, card)| card.uid.as_deref().map(|u| (u, file)))
        .collect();
    for raw in android.iter().filter(|r| !seen_android.contains(&r.id)) {
        let file = uid_files.get(uid_for(raw).as_str()).map(|f| (*f).clone());
        match file {
            Some(file) => {
                seen_files.insert(file.clone());
                let same = cards[&file].contact.clone().normalised() == raw.contact;
                actions.push(if same {
                    Action::Keep {
                        file,
                        android: raw.id,
                    }
                } else {
                    Action::WriteFile {
                        file,
                        android: raw.id,
                        backup: true,
                    }
                });
            }
            None => actions.push(Action::WriteFile {
                file: file_for(raw),
                android: raw.id,
                backup: false,
            }),
        }
    }
    // New in the folder.
    for file in cards.keys().filter(|f| !seen_files.contains(*f)) {
        actions.push(Action::CreateAndroid { file: file.clone() });
    }
}

fn deletes_android(action: &Action) -> bool {
    matches!(action, Action::DeleteAndroid { .. })
}

fn deletes_file(action: &Action) -> bool {
    matches!(action, Action::DeleteFile { .. })
}

/// Drops deletions beyond the limit, either way, and returns the pairs to
/// keep as they were and a note for each refusal.
fn refuse_mass_deletion(state: &State, actions: &mut Vec<Action>) -> (Vec<Pair>, Vec<String>) {
    let mut notes = Vec::new();
    let mut kept = Vec::new();
    let limit = MOST_DELETES.max(state.pairs.len() / 10);
    for (is_delete, what) in [
        (deletes_android as fn(&Action) -> bool, "Android contacts"),
        (deletes_file, "cards"),
    ] {
        let count = actions.iter().filter(|a| is_delete(a)).count();
        if count > limit {
            notes.push(format!(
                "refusing to delete {count} {what} in one round (at most {limit})"
            ));
            for action in actions.iter().filter(|a| is_delete(a)) {
                let pair = match action {
                    Action::DeleteAndroid { android } => {
                        state.pairs.iter().find(|p| p.android == *android)
                    }
                    Action::DeleteFile { file } => state.pairs.iter().find(|p| &p.file == file),
                    _ => None,
                };
                kept.extend(pair.cloned());
            }
            actions.retain(|a| !is_delete(a));
        }
    }
    (kept, notes)
}

/// FNV-1a: enough to tell a changed file.
pub fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(id: u64, version: u64, name: &str) -> RawContact {
        RawContact {
            id,
            version,
            source: Some(format!("s{id}")),
            account_type: Some("com.google".into()),
            account_name: Some("a@example.com".into()),
            contact: Contact {
                display: name.into(),
                ..Default::default()
            },
        }
    }

    fn card(hash: u64, name: &str) -> Card {
        Card {
            hash,
            uid: None,
            contact: Contact {
                display: name.into(),
                ..Default::default()
            },
        }
    }

    fn pair(file: &str, android: u64, version: u64, hash: u64) -> Pair {
        Pair {
            file: file.into(),
            android,
            source: Some(format!("s{android}")),
            version,
            hash,
        }
    }

    fn cards(list: &[(&str, Card)]) -> BTreeMap<String, Card> {
        list.iter()
            .map(|(f, c)| (f.to_string(), c.clone()))
            .collect()
    }

    #[test]
    fn a_new_android_contact_gets_a_card_and_a_new_card_a_contact() {
        let (actions, _, _) = plan(
            &State::default(),
            &[raw(1, 1, "A")],
            &cards(&[("x.vcf", card(9, "X"))]),
        );
        assert_eq!(
            actions,
            vec![
                Action::WriteFile {
                    file: "droidloom-s1.vcf".into(),
                    android: 1,
                    backup: false
                },
                Action::CreateAndroid {
                    file: "x.vcf".into()
                },
            ]
        );
    }

    #[test]
    fn the_side_that_moved_wins_and_android_wins_both() {
        let state = State {
            pairs: vec![
                pair("a.vcf", 1, 5, 7),
                pair("b.vcf", 2, 5, 7),
                pair("c.vcf", 3, 5, 7),
            ],
        };
        let android = [raw(1, 6, "A2"), raw(2, 5, "B"), raw(3, 6, "C2")];
        let files = cards(&[
            ("a.vcf", card(7, "A")),
            ("b.vcf", card(8, "B2")),
            ("c.vcf", card(8, "C3")),
        ]);
        let (actions, _, _) = plan(&state, &android, &files);
        assert_eq!(
            actions,
            vec![
                Action::WriteFile {
                    file: "a.vcf".into(),
                    android: 1,
                    backup: false
                },
                Action::UpdateAndroid {
                    file: "b.vcf".into(),
                    android: 2
                },
                Action::WriteFile {
                    file: "c.vcf".into(),
                    android: 3,
                    backup: true
                },
            ]
        );
    }

    #[test]
    fn a_deletion_follows_unless_the_other_side_changed() {
        let state = State {
            pairs: vec![
                pair("a.vcf", 1, 5, 7),
                pair("b.vcf", 2, 5, 7),
                pair("c.vcf", 3, 5, 7),
            ],
        };
        let android = [raw(1, 5, "A"), raw(3, 6, "C2")];
        let files = cards(&[("b.vcf", card(7, "B"))]);
        let (actions, _, _) = plan(&state, &android, &files);
        assert_eq!(
            actions,
            vec![
                Action::DeleteAndroid { android: 1 },
                Action::DeleteFile {
                    file: "b.vcf".into()
                },
                Action::WriteFile {
                    file: "c.vcf".into(),
                    android: 3,
                    backup: false
                },
            ]
        );
    }

    #[test]
    fn an_emptied_folder_deletes_nothing_on_android() {
        let pairs: Vec<Pair> = (1..=20)
            .map(|i| pair(&format!("{i}.vcf"), i, 1, 1))
            .collect();
        let android: Vec<RawContact> = (1..=20).map(|i| raw(i, 1, "N")).collect();
        let (actions, kept, notes) = plan(
            &State {
                pairs: pairs.clone(),
            },
            &android,
            &BTreeMap::new(),
        );
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(kept, pairs);
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn an_empty_android_skips_the_round() {
        let state = State {
            pairs: vec![pair("a.vcf", 1, 1, 1)],
        };
        let (actions, kept, _) = plan(&state, &[], &cards(&[("a.vcf", card(1, "A"))]));
        assert!(actions.is_empty());
        assert_eq!(kept, state.pairs);
    }

    #[test]
    fn a_contact_under_a_new_id_is_found_by_its_source() {
        let state = State {
            pairs: vec![pair("a.vcf", 1, 5, 7)],
        };
        let mut moved = raw(40, 2, "A");
        moved.source = Some("s1".into());
        let (actions, _, _) = plan(&state, &[moved], &cards(&[("a.vcf", card(7, "A"))]));
        assert_eq!(
            actions,
            vec![Action::Keep {
                file: "a.vcf".into(),
                android: 40
            }]
        );
    }

    #[test]
    fn a_lost_state_adopts_cards_by_uid() {
        let mut c = card(3, "A");
        c.uid = Some("droidloom-s1".into());
        let (actions, _, _) = plan(
            &State::default(),
            &[raw(1, 1, "A")],
            &cards(&[("old.vcf", c)]),
        );
        assert_eq!(
            actions,
            vec![Action::Keep {
                file: "old.vcf".into(),
                android: 1
            }]
        );
    }
}
