//! Keeps `$XDG_DATA_HOME/contacts/droidloom` and Android's contacts the same:
//! names, phone numbers and email addresses of Google's accounts and of the
//! device's own, both ways, while the cell runs.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Parser;

mod android;
mod sync;
mod vcard;

use android::{Android, ENDPOINT, GOOGLE, RawContact};
use sync::{Action, Card, Pair, State};

#[derive(Parser)]
#[command(about = "Sync Android's contacts with a folder of vCards")]
struct Args {
    /// The vCard folder [default: `$XDG_DATA_HOME/contacts/droidloom`].
    #[arg(long)]
    folder: Option<PathBuf>,
    /// Seconds between rounds; the first runs at start.
    #[arg(long, default_value_t = 43_200)]
    interval: u64,
    /// One round, then exit.
    #[arg(long)]
    once: bool,
    /// Print what a round would do, and change nothing.
    #[arg(long)]
    dry_run: bool,
    /// Droidloom's ADB endpoint.
    #[arg(long, default_value = ENDPOINT)]
    endpoint: String,
}

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map_or_else(|| home().join(".local/share"), PathBuf::from)
}

fn state_home() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME").map_or_else(|| home().join(".local/state"), PathBuf::from)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// Writes `bytes` to `path` through a temporary file, so a reader never
/// sees half a card.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(temporary, path)
}

fn read_cards(folder: &Path) -> BTreeMap<String, Card> {
    let mut cards = BTreeMap::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".vcf") {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        match vcard::parse(&String::from_utf8_lossy(&bytes)) {
            Some((uid, contact)) => {
                cards.insert(
                    name,
                    Card {
                        hash: sync::hash(&bytes),
                        uid,
                        contact,
                    },
                );
            }
            None => eprintln!("droidloom-contacts: {name}: no vCard in it, left alone"),
        }
    }
    cards
}

fn load_state(path: &Path) -> State {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The Google account most contacts are in, for contacts made on the host.
fn account_for_new(android: &[RawContact]) -> Option<(String, String)> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for raw in android {
        if raw.account_type.as_deref() == Some(GOOGLE)
            && let Some(name) = raw.account_name.as_deref()
        {
            *counts.entry(name).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(name, _)| (GOOGLE.to_string(), name.to_string()))
}

/// What one round works from.
struct Round<'a> {
    android: &'a Android,
    folder: &'a Path,
    contacts: BTreeMap<u64, RawContact>,
    cards: BTreeMap<String, Card>,
    account: Option<(String, String)>,
}

impl Round<'_> {
    fn pair(&self, file: &str, id: u64, version: u64, hash: u64) -> Pair {
        let source = self.contacts.get(&id).and_then(|r| r.source.clone());
        Pair {
            file: file.to_string(),
            android: id,
            source,
            version,
            hash,
        }
    }

    /// Carries out `action`, and returns the pair as both sides now hold it,
    /// or none once it is deleted.
    fn apply(&self, action: &Action) -> Result<Option<Pair>, String> {
        let android = |e: android::AdbError| e.to_string();
        match action {
            Action::Keep { file, android: id } => Ok(Some(self.pair(
                file,
                *id,
                self.contacts[id].version,
                self.cards[file].hash,
            ))),
            Action::WriteFile {
                file,
                android: id,
                backup,
            } => {
                let raw = &self.contacts[id];
                let path = self.folder.join(file);
                if *backup && path.exists() {
                    let stamp = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let kept = self.folder.join(format!("{file}.conflict-{stamp}"));
                    fs::copy(&path, &kept).map_err(|e| format!("{}: {e}", kept.display()))?;
                    eprintln!(
                        "droidloom-contacts: {file} changed on both sides: Android's copy kept, the card's saved as {}",
                        kept.display()
                    );
                }
                let uid = self
                    .cards
                    .get(file)
                    .and_then(|c| c.uid.clone())
                    .unwrap_or_else(|| sync::uid_for(raw));
                let text = vcard::write(&raw.contact, &uid);
                write_atomic(&path, text.as_bytes())
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                Ok(Some(self.pair(
                    file,
                    *id,
                    raw.version,
                    sync::hash(text.as_bytes()),
                )))
            }
            Action::UpdateAndroid { file, android: id } => {
                let card = &self.cards[file];
                self.android.update(*id, &card.contact).map_err(android)?;
                let version = self.android.version(*id).map_err(android)?;
                Ok(Some(self.pair(file, *id, version, card.hash)))
            }
            Action::CreateAndroid { file } => {
                let card = &self.cards[file];
                let account = self
                    .account
                    .as_ref()
                    .map(|(kind, name)| (kind.as_str(), name.as_str()));
                let id = self
                    .android
                    .create(&card.contact, account)
                    .map_err(android)?;
                let version = self.android.version(id).map_err(android)?;
                Ok(Some(self.pair(file, id, version, card.hash)))
            }
            Action::DeleteAndroid { android: id } => {
                self.android.delete(*id).map(|()| None).map_err(android)
            }
            Action::DeleteFile { file } => fs::remove_file(self.folder.join(file))
                .map(|()| None)
                .map_err(|e| format!("{file}: {e}")),
        }
    }
}

/// The pair `action` was about, as the state remembers it.
fn old_pair(state: &State, action: &Action) -> Option<Pair> {
    let (file, id) = match action {
        Action::Keep { file, android }
        | Action::WriteFile { file, android, .. }
        | Action::UpdateAndroid { file, android } => (Some(file.as_str()), Some(*android)),
        Action::CreateAndroid { file } | Action::DeleteFile { file } => (Some(file.as_str()), None),
        Action::DeleteAndroid { android } => (None, Some(*android)),
    };
    state
        .pairs
        .iter()
        .find(|p| Some(p.file.as_str()) == file || Some(p.android) == id)
        .cloned()
}

fn round(args: &Args, android: &Android, folder: &Path, state_path: &Path) -> Result<(), String> {
    if !android.ready() {
        return Ok(());
    }
    fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let contacts = android.contacts().map_err(|e| e.to_string())?;
    let cards = read_cards(folder);
    let state = load_state(state_path);
    let (actions, mut pairs, notes) = sync::plan(&state, &contacts, &cards);
    for note in &notes {
        eprintln!("droidloom-contacts: {note}");
    }
    let changes = actions
        .iter()
        .filter(|a| !matches!(a, Action::Keep { .. }))
        .count();
    if args.dry_run {
        for action in actions.iter().filter(|a| !matches!(a, Action::Keep { .. })) {
            println!("{action:?}");
        }
        println!(
            "{} changes, {} pairs agree",
            changes,
            actions.len() - changes
        );
        return Ok(());
    }
    let round = Round {
        android,
        folder,
        account: account_for_new(&contacts),
        contacts: contacts.into_iter().map(|r| (r.id, r)).collect(),
        cards,
    };
    let mut failed = 0;
    for action in &actions {
        match round.apply(action) {
            Ok(pair) => pairs.extend(pair),
            Err(e) => {
                // Tried again next round, from the pair as it was.
                eprintln!("droidloom-contacts: {action:?}: {e}");
                failed += 1;
                pairs.extend(old_pair(&state, action));
            }
        }
    }
    if changes > 0 {
        eprintln!(
            "droidloom-contacts: {} changes made, {failed} failed",
            changes - failed
        );
    }
    let text = serde_json::to_vec_pretty(&State { pairs }).map_err(|e| e.to_string())?;
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    write_atomic(state_path, &text).map_err(|e| format!("{}: {e}", state_path.display()))
}

fn main() {
    let args = Args::parse();
    let folder = args
        .folder
        .clone()
        .unwrap_or_else(|| data_home().join("contacts/droidloom"));
    let state_path = state_home().join("droidloom-contacts/state.json");
    let android = Android::new(&args.endpoint);
    loop {
        if let Err(e) = round(&args, &android, &folder, &state_path) {
            eprintln!("droidloom-contacts: {e}");
            if args.once {
                std::process::exit(1);
            }
        }
        if args.once || args.dry_run {
            return;
        }
        thread::sleep(Duration::from_secs(args.interval));
    }
}
