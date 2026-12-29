# droidloom-contacts

Keeps Android's contacts and a folder of vCards on the host the same, both
ways, so host apps that read vCards (on Denial, the phone and messages apps
read `$XDG_DATA_HOME/contacts`) know the names Android knows, and a contact
added on the host shows up in Android and in the Google account.

It carries each contact's name, phone numbers and email addresses. Photos,
addresses, notes, groups and the rest stay in Android untouched: a host edit
replaces only the name, numbers and addresses of that contact.

## Use

The user service is off until enabled, because it writes to the contacts of
the Google account signed in to Android:

```sh
systemctl --user enable --now droidloom-contacts.service
```

It runs while Droidloom runs: one round at start, then one every 12 hours
(`--interval`, in seconds). Without the service:

```sh
droidloom-contacts --dry-run   # what a round would change
droidloom-contacts --once      # one round
```

The folder is `$XDG_DATA_HOME/contacts/droidloom` (one `.vcf` per contact);
`--folder` picks another. The state is in
`$XDG_STATE_HOME/droidloom-contacts/state.json`.

## How

Android is reached through the cell owner's ADB server on Droidloom's private
transport (`10.177.0.2:5555`, which the supervisor registers) and Android's
own `content` tool, running as ADB's shell user. Every change goes through
Android's contacts provider, as an app's would, so Google's sync adapter
carries host changes to the account. No APK is installed.

Contacts of Google accounts and contacts with no account are carried; others
(SIM, other apps' accounts) are left alone. A contact made on the host goes
to the Google account most contacts are in.

Each round compares both sides with the last round that agreed:

- a side that changed is copied to the other;
- when both changed, Android's copy wins and the card's is kept beside it as
  `NAME.vcf.conflict-TIME`;
- a deletion follows to the other side, unless that side changed meanwhile;
- more than three deletions in one round (or a tenth of the contacts, when
  that is more) are refused and logged, and so is a round where Android lists
  no contacts, so an emptied folder or a fresh Android storage cannot empty
  the other side.

A contact keeps its pair across new Android storage through Google's id for
it, and the cards carry it in their `UID`, so a lost state file is rebuilt
without duplicates.
