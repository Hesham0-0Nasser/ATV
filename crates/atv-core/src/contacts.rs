//! Contacts and groups (social v1): the people you can lock videos for,
//! whether you have checked their keys, and named lists of them.
//!
//! Everything stays on the device in one file in the app's private storage.
//! Contacts are kept by [`ContactId`] (their keys), never by name. Nothing
//! here goes into a video: a video locked for a group says nothing about the
//! group, and "Verified" is a local note that is never sent.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::crypto::random_bytes;
use crate::error::AtvError;
use crate::identity::{MAX_RECIPIENTS, PublicIdentity, Signer, check_name};
use crate::identity_file::replace_private;
use crate::invite::{ContactId, Invite};

/// The contacts file format. A newer file is refused rather than overwritten.
const BOOK_VERSION: u32 = 1;
/// A contacts file larger than this is not one (about 2,000 contacts).
const MAX_BOOK_LEN: u64 = 32 * 1024 * 1024;

/// How sure you are that a contact's key is really theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    /// Added from a link or a file: the key could have been swapped on the way.
    #[default]
    NotVerified,
    /// Both people read the fingerprint aloud and it matched.
    Compared,
    /// Their code was scanned in person.
    InPerson,
}

impl Verification {
    pub fn is_verified(self) -> bool {
        self != Verification::NotVerified
    }
}

/// How a contact was added. The inbox will add a value later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddedVia {
    Link,
    File,
    Code,
    /// From the signature of a video.
    Signature,
}

/// One person you can lock videos for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    #[serde(with = "id_text")]
    pub id: ContactId,
    /// The name in their invite. Anyone can choose any name.
    pub name_sent: String,
    /// The name you gave them, shown instead of `name_sent` when set.
    pub local_name: Option<String>,
    /// Their public bundle (base64url), so a contact always has the full key.
    bundle: String,
    pub verification: Verification,
    /// When they were verified (Unix seconds).
    pub verified_at: Option<i64>,
    pub added_at: i64,
    pub added_via: AddedVia,
}

impl Contact {
    /// The name to show: yours if you set one, else theirs.
    pub fn name(&self) -> &str {
        self.local_name.as_deref().unwrap_or(&self.name_sent)
    }

    pub fn invite(&self) -> Result<Invite, AtvError> {
        let bundle = URL_SAFE_NO_PAD
            .decode(&self.bundle)
            .map_err(|_| AtvError::invalid("a contact in the contacts file is damaged"))?;
        Invite::from_bundle(&bundle)
    }

    pub fn public(&self) -> Result<PublicIdentity, AtvError> {
        Ok(self.invite()?.public().clone())
    }

    pub fn fingerprint(&self) -> String {
        self.invite()
            .map(|invite| invite.fingerprint())
            .unwrap_or_default()
    }
}

/// A named list of contacts, kept on the device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// Random, so two groups with one name stay apart.
    pub id: String,
    pub name: String,
    #[serde(with = "id_list")]
    pub members: Vec<ContactId>,
    pub created_at: i64,
}

/// What adding an invite would do, for the "Add Bob to Contacts?" sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddCheck {
    /// Someone new.
    New,
    /// The same keys are already a contact.
    AlreadyKnown { id: ContactId },
    /// A contact with this name has a different key: "This isn't the key
    /// you have for Bob". Keep the old key (default), Replace, or Add as New.
    KeyChanged { existing: ContactId },
}

/// Who signed a video, compared with your contacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignerStatus {
    /// A contact you have verified.
    Verified { id: ContactId },
    /// A contact you have not verified.
    Contact { id: ContactId },
    /// Not in your contacts. `dismissed` when you said not to add them, so
    /// the app does not offer again.
    Unknown { dismissed: bool },
}

/// Your contacts, groups, and the signers you chose not to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactBook {
    version: u32,
    contacts: Vec<Contact>,
    groups: Vec<Group>,
    #[serde(with = "id_list")]
    signers_seen: Vec<ContactId>,
}

impl Default for ContactBook {
    fn default() -> Self {
        ContactBook {
            version: BOOK_VERSION,
            contacts: Vec::new(),
            groups: Vec::new(),
            signers_seen: Vec::new(),
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

fn no_contact() -> AtvError {
    AtvError::invalid("that contact is no longer in your contacts")
}

fn no_group() -> AtvError {
    AtvError::invalid("that group is no longer in your groups")
}

impl ContactBook {
    /// Read the contacts file. A missing file is an empty book.
    pub fn load(path: &Path) -> Result<ContactBook, AtvError> {
        let cannot =
            |error: io::Error| AtvError::invalid(format!("cannot read your contacts: {error}"));
        match fs::metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ContactBook::default());
            }
            Err(error) => return Err(cannot(error)),
            Ok(meta) if meta.len() > MAX_BOOK_LEN => {
                return Err(AtvError::invalid(
                    "the contacts file is too large to be one",
                ));
            }
            Ok(_) => {}
        }
        let text = fs::read_to_string(path).map_err(cannot)?;
        ContactBook::from_json(&text)
    }

    pub fn from_json(text: &str) -> Result<ContactBook, AtvError> {
        let book: ContactBook = serde_json::from_str(text)
            .map_err(|_| AtvError::invalid("the contacts file is damaged"))?;
        if book.version > BOOK_VERSION {
            return Err(AtvError::invalid(
                "your contacts were saved by a newer version of ATV: update ATV to use them",
            ));
        }
        Ok(book)
    }

    pub fn to_json(&self) -> Result<String, AtvError> {
        serde_json::to_string_pretty(self)
            .map_err(|error| AtvError::Io(io::Error::other(error.to_string())))
    }

    /// Save in one step, readable by the owner only. The folder is made if needed.
    pub fn save(&self, path: &Path) -> Result<(), AtvError> {
        if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(folder)?;
        }
        replace_private(path, &self.to_json()?)
    }

    pub fn contacts(&self) -> &[Contact] {
        &self.contacts
    }

    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn contact(&self, id: &ContactId) -> Option<&Contact> {
        self.contacts.iter().find(|contact| &contact.id == id)
    }

    fn contact_mut(&mut self, id: &ContactId) -> Result<&mut Contact, AtvError> {
        self.contacts
            .iter_mut()
            .find(|contact| &contact.id == id)
            .ok_or_else(no_contact)
    }

    pub fn group(&self, id: &str) -> Option<&Group> {
        self.groups.iter().find(|group| group.id == id)
    }

    fn group_mut(&mut self, id: &str) -> Result<&mut Group, AtvError> {
        self.groups
            .iter_mut()
            .find(|group| group.id == id)
            .ok_or_else(no_group)
    }

    // ------------------------------------------------------------ adding

    /// What adding `invite` would do. Same keys: already known. Same name
    /// (theirs or yours, ignoring case) with other keys: a changed key.
    pub fn check_add(&self, invite: &Invite) -> AddCheck {
        let id = invite.contact_id();
        if self.contact(&id).is_some() {
            return AddCheck::AlreadyKnown { id };
        }
        let name = invite.name().to_lowercase();
        match self.contacts.iter().find(|contact| {
            contact.name_sent.to_lowercase() == name
                || contact
                    .local_name
                    .as_ref()
                    .is_some_and(|local| local.to_lowercase() == name)
        }) {
            Some(existing) => AddCheck::KeyChanged {
                existing: existing.id.clone(),
            },
            None => AddCheck::New,
        }
    }

    /// Add the person in `invite` as a new contact, not verified. Already a
    /// contact: their sent name is brought up to date, nothing else changes.
    pub fn add(&mut self, invite: &Invite, via: AddedVia) -> ContactId {
        let id = invite.contact_id();
        if let Ok(known) = self.contact_mut(&id) {
            known.name_sent = invite.name().to_string();
            return id;
        }
        self.contacts.push(Contact {
            id: id.clone(),
            name_sent: invite.name().to_string(),
            local_name: None,
            bundle: URL_SAFE_NO_PAD.encode(invite.bundle()),
            verification: Verification::NotVerified,
            verified_at: None,
            added_at: now(),
            added_via: via,
        });
        self.signers_seen.retain(|seen| seen != &id);
        id
    }

    /// Add someone whose code was scanned in person: added and verified in one step.
    pub fn add_scanned(&mut self, invite: &Invite) -> ContactId {
        let id = self.add(invite, AddedVia::Code);
        if let Ok(contact) = self.contact_mut(&id) {
            contact.verification = Verification::InPerson;
            contact.verified_at = Some(now());
        }
        id
    }

    /// Replace the key of `existing` with the one in `invite` (after "This
    /// isn't the key you have for Bob" › Replace). The contact keeps its
    /// local name and its groups, and is set back to Not verified.
    pub fn replace_key(
        &mut self,
        existing: &ContactId,
        invite: &Invite,
        via: AddedVia,
    ) -> Result<ContactId, AtvError> {
        let new_id = invite.contact_id();
        if &new_id == existing {
            return Ok(new_id);
        }
        if self.contact(&new_id).is_some() {
            return Err(AtvError::invalid(
                "that key is already one of your contacts under another name",
            ));
        }
        let contact = self.contact_mut(existing)?;
        contact.id = new_id.clone();
        contact.name_sent = invite.name().to_string();
        contact.bundle = URL_SAFE_NO_PAD.encode(invite.bundle());
        contact.verification = Verification::NotVerified;
        contact.verified_at = None;
        contact.added_at = now();
        contact.added_via = via;
        for group in &mut self.groups {
            for member in &mut group.members {
                if member == existing {
                    *member = new_id.clone();
                }
            }
        }
        Ok(new_id)
    }

    /// Give a contact your own name for them; an empty name goes back to theirs.
    pub fn rename(&mut self, id: &ContactId, local_name: &str) -> Result<(), AtvError> {
        let local_name = if local_name.trim().is_empty() {
            None
        } else {
            Some(check_name(local_name)?)
        };
        self.contact_mut(id)?.local_name = local_name;
        Ok(())
    }

    /// Remove a contact, and from every group.
    pub fn remove(&mut self, id: &ContactId) -> Result<(), AtvError> {
        let before = self.contacts.len();
        self.contacts.retain(|contact| &contact.id != id);
        if self.contacts.len() == before {
            return Err(no_contact());
        }
        for group in &mut self.groups {
            group.members.retain(|member| member != id);
        }
        Ok(())
    }

    // ------------------------------------------------------- verification

    /// Their code was scanned in person: verified if it holds the key you
    /// have for them. A different key changes nothing.
    pub fn verify_scanned(&mut self, id: &ContactId, scanned: &Invite) -> Result<(), AtvError> {
        let contact = self.contact_mut(id)?;
        if scanned.contact_id() != *id {
            return Err(AtvError::invalid(format!(
                "this code doesn't match the key you have for {}",
                contact.name()
            )));
        }
        contact.verification = Verification::InPerson;
        contact.verified_at = Some(now());
        Ok(())
    }

    /// Both people read the fingerprint aloud and tapped They Match. An
    /// in-person scan stays the stronger note.
    pub fn mark_compared(&mut self, id: &ContactId) -> Result<(), AtvError> {
        let contact = self.contact_mut(id)?;
        if contact.verification != Verification::InPerson {
            contact.verification = Verification::Compared;
            contact.verified_at = Some(now());
        }
        Ok(())
    }

    /// Take back a verification (for example, after a mistake).
    pub fn mark_not_verified(&mut self, id: &ContactId) -> Result<(), AtvError> {
        let contact = self.contact_mut(id)?;
        contact.verification = Verification::NotVerified;
        contact.verified_at = None;
        Ok(())
    }

    // ------------------------------------------------------------- groups

    /// Make a group. Returns its new random ID.
    pub fn create_group(&mut self, name: &str, members: &[ContactId]) -> Result<String, AtvError> {
        let name = check_name(name)?;
        let members = self.known_members(members)?;
        let id = random_bytes::<12>()?
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        self.groups.push(Group {
            id: id.clone(),
            name,
            members,
            created_at: now(),
        });
        Ok(id)
    }

    pub fn rename_group(&mut self, id: &str, name: &str) -> Result<(), AtvError> {
        let name = check_name(name)?;
        self.group_mut(id)?.name = name;
        Ok(())
    }

    pub fn set_members(&mut self, id: &str, members: &[ContactId]) -> Result<(), AtvError> {
        let members = self.known_members(members)?;
        self.group_mut(id)?.members = members;
        Ok(())
    }

    pub fn delete_group(&mut self, id: &str) -> Result<(), AtvError> {
        let before = self.groups.len();
        self.groups.retain(|group| group.id != id);
        if self.groups.len() == before {
            return Err(no_group());
        }
        Ok(())
    }

    fn known_members(&self, members: &[ContactId]) -> Result<Vec<ContactId>, AtvError> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for id in members {
            if self.contact(id).is_none() {
                return Err(no_contact());
            }
            if seen.insert(id.clone()) {
                out.push(id.clone());
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------ locking

    /// The contacts picked one by one and through groups, each once, in the
    /// order picked. More than [`MAX_RECIPIENTS`] is refused.
    pub fn pick(
        &self,
        contacts: &[ContactId],
        groups: &[String],
    ) -> Result<Vec<&Contact>, AtvError> {
        let mut seen = BTreeSet::new();
        let mut picked = Vec::new();
        let from_groups = groups.iter().map(|id| self.group(id).ok_or_else(no_group));
        let mut ids: Vec<&ContactId> = contacts.iter().collect();
        for group in from_groups {
            ids.extend(group?.members.iter());
        }
        for id in ids {
            let contact = self.contact(id).ok_or_else(no_contact)?;
            if seen.insert(id.clone()) {
                picked.push(contact);
            }
        }
        if picked.len() > MAX_RECIPIENTS {
            return Err(AtvError::invalid(format!(
                "a video can be locked for at most {MAX_RECIPIENTS} people"
            )));
        }
        Ok(picked)
    }

    /// The public identities to lock a video for (see [`ContactBook::pick`]).
    pub fn recipients(
        &self,
        contacts: &[ContactId],
        groups: &[String],
    ) -> Result<Vec<PublicIdentity>, AtvError> {
        self.pick(contacts, groups)?
            .into_iter()
            .map(Contact::public)
            .collect()
    }

    // ------------------------------------------------------------ signers

    /// Who signed a video, compared with your contacts.
    pub fn signer_status(&self, signer: &Signer) -> SignerStatus {
        let id = ContactId::of(&signer.public);
        match self.contact(&id) {
            Some(contact) if contact.verification.is_verified() => SignerStatus::Verified { id },
            Some(_) => SignerStatus::Contact { id },
            None => SignerStatus::Unknown {
                dismissed: self.signers_seen.contains(&id),
            },
        }
    }

    /// Add a video's signer as a contact (not verified: a signature proves
    /// who holds the key, not who the person is).
    pub fn add_signer(&mut self, signer: &Signer) -> ContactId {
        self.add(&Invite::new(&signer.public), AddedVia::Signature)
    }

    /// "Not now" on Add to Contacts: stop offering for this signer.
    pub fn dismiss_signer(&mut self, signer: &Signer) {
        let id = ContactId::of(&signer.public);
        if !self.signers_seen.contains(&id) {
            self.signers_seen.push(id);
        }
    }
}

/// Contact IDs stored as their hex text.
mod id_text {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::invite::ContactId;

    pub fn serialize<S: Serializer>(id: &ContactId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(id.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ContactId, D::Error> {
        let text = String::deserialize(deserializer)?;
        ContactId::parse(&text).ok_or_else(|| serde::de::Error::custom("not a contact ID"))
    }
}

mod id_list {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::invite::ContactId;

    pub fn serialize<S: Serializer>(ids: &[ContactId], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(ids.iter().map(ContactId::as_str))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<ContactId>, D::Error> {
        Vec::<String>::deserialize(deserializer)?
            .iter()
            .map(|text| {
                ContactId::parse(text).ok_or_else(|| serde::de::Error::custom("not a contact ID"))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use zeroize::Zeroizing;

    fn person(name: &str, byte: u8) -> Invite {
        Invite::new(
            &Identity::from_secret(name.to_string(), Zeroizing::new([byte; 32]))
                .public()
                .unwrap(),
        )
    }

    #[test]
    fn a_link_adds_someone_not_verified_and_a_scan_adds_them_verified() {
        let mut book = ContactBook::default();
        let bob = person("Bob", 1);
        assert_eq!(book.check_add(&bob), AddCheck::New);
        let id = book.add(&bob, AddedVia::Link);
        let contact = book.contact(&id).unwrap();
        assert_eq!(contact.name(), "Bob");
        assert_eq!(contact.verification, Verification::NotVerified);
        assert_eq!(contact.fingerprint(), bob.fingerprint());
        assert_eq!(
            book.check_add(&bob),
            AddCheck::AlreadyKnown { id: id.clone() }
        );

        let carol = person("Carol", 2);
        let carol_id = book.add_scanned(&carol);
        assert_eq!(
            book.contact(&carol_id).unwrap().verification,
            Verification::InPerson
        );
        assert_eq!(book.contact(&carol_id).unwrap().added_via, AddedVia::Code);
    }

    #[test]
    fn a_new_key_under_a_known_name_is_flagged_and_can_be_replaced() {
        let mut book = ContactBook::default();
        let old = book.add_scanned(&person("Bob", 1));
        book.create_group("Family", std::slice::from_ref(&old))
            .unwrap();
        let other = person("bob", 9);
        assert_eq!(
            book.check_add(&other),
            AddCheck::KeyChanged {
                existing: old.clone()
            }
        );
        let new = book.replace_key(&old, &other, AddedVia::Link).unwrap();
        let contact = book.contact(&new).unwrap();
        assert_eq!(contact.verification, Verification::NotVerified);
        assert!(book.contact(&old).is_none());
        assert_eq!(book.groups()[0].members, vec![new]);
    }

    #[test]
    fn add_as_new_keeps_both() {
        let mut book = ContactBook::default();
        book.add(&person("Bob", 1), AddedVia::Link);
        book.add(&person("Bob", 9), AddedVia::Link);
        assert_eq!(book.contacts().len(), 2);
        assert_ne!(
            book.contacts()[0].fingerprint(),
            book.contacts()[1].fingerprint()
        );
    }

    #[test]
    fn a_scan_verifies_only_the_key_you_have() {
        let mut book = ContactBook::default();
        let bob = person("Bob", 1);
        let id = book.add(&bob, AddedVia::Link);
        let error = book.verify_scanned(&id, &person("Bob", 9)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("doesn't match the key you have for Bob")
        );
        assert_eq!(
            book.contact(&id).unwrap().verification,
            Verification::NotVerified
        );
        book.mark_compared(&id).unwrap();
        assert_eq!(
            book.contact(&id).unwrap().verification,
            Verification::Compared
        );
        book.verify_scanned(&id, &bob).unwrap();
        assert_eq!(
            book.contact(&id).unwrap().verification,
            Verification::InPerson
        );
        // Comparing later does not weaken an in-person scan.
        book.mark_compared(&id).unwrap();
        assert_eq!(
            book.contact(&id).unwrap().verification,
            Verification::InPerson
        );
    }

    #[test]
    fn groups_lock_for_each_member_once() {
        let mut book = ContactBook::default();
        let a = book.add(&person("Ann", 1), AddedVia::Link);
        let b = book.add(&person("Ben", 2), AddedVia::Link);
        let c = book.add(&person("Cat", 3), AddedVia::Link);
        let family = book
            .create_group("Family", &[a.clone(), b.clone(), a.clone()])
            .unwrap();
        assert_eq!(book.group(&family).unwrap().members.len(), 2);
        let picked = book
            .recipients(&[b.clone(), c.clone()], std::slice::from_ref(&family))
            .unwrap();
        let names: Vec<&str> = picked.iter().map(PublicIdentity::name).collect();
        assert_eq!(names, ["Ben", "Cat", "Ann"]);
        book.remove(&a).unwrap();
        assert_eq!(book.group(&family).unwrap().members, vec![b]);
        book.delete_group(&family).unwrap();
        assert!(book.recipients(&[], &[family]).is_err());
    }

    #[test]
    fn group_locking_opens_for_every_member() {
        use crate::format::header::HEADER_LEN;
        use crate::identity::{open_with, seal_for};
        let people: Vec<Identity> = (1..=3)
            .map(|byte| Identity::from_secret(format!("P{byte}"), Zeroizing::new([byte; 32])))
            .collect();
        let mut book = ContactBook::default();
        let ids: Vec<ContactId> = people
            .iter()
            .map(|p| book.add(&Invite::new(&p.public().unwrap()), AddedVia::Link))
            .collect();
        let group = book.create_group("Team", &ids).unwrap();
        let recipients = book.recipients(&[], &[group]).unwrap();
        let file_key = Zeroizing::new([42u8; 32]);
        let raw = [7u8; HEADER_LEN];
        let block = seal_for(&recipients, &file_key, &raw).unwrap();
        for person in &people {
            assert_eq!(*open_with(person, &block, &raw).unwrap(), *file_key);
        }
        let outsider = Identity::from_secret("X".into(), Zeroizing::new([99; 32]));
        assert!(open_with(&outsider, &block, &raw).is_err());
    }

    #[test]
    fn signers_are_matched_with_contacts() {
        let mut book = ContactBook::default();
        let bob = person("Bob", 1);
        let signer = Signer {
            name: "Bob".into(),
            fingerprint: bob.fingerprint(),
            public: bob.public().clone(),
        };
        assert_eq!(
            book.signer_status(&signer),
            SignerStatus::Unknown { dismissed: false }
        );
        book.dismiss_signer(&signer);
        assert_eq!(
            book.signer_status(&signer),
            SignerStatus::Unknown { dismissed: true }
        );
        let id = book.add_signer(&signer);
        assert_eq!(
            book.signer_status(&signer),
            SignerStatus::Contact { id: id.clone() }
        );
        assert_eq!(book.contact(&id).unwrap().added_via, AddedVia::Signature);
        book.mark_compared(&id).unwrap();
        assert_eq!(book.signer_status(&signer), SignerStatus::Verified { id });
    }

    #[test]
    fn the_book_saves_and_loads() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("data").join("contacts.json");
        assert_eq!(ContactBook::load(&path).unwrap(), ContactBook::default());
        let mut book = ContactBook::default();
        let id = book.add(&person("Bob", 1), AddedVia::File);
        book.rename(&id, "Bobby").unwrap();
        book.create_group("Friends", std::slice::from_ref(&id))
            .unwrap();
        book.save(&path).unwrap();
        let back = ContactBook::load(&path).unwrap();
        assert_eq!(back, book);
        assert_eq!(back.contact(&id).unwrap().name(), "Bobby");
        assert_eq!(back.contact(&id).unwrap().public().unwrap().name(), "Bob");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "only the owner can read the contacts");
        }
        // Empty local name goes back to theirs.
        let mut back = back;
        back.rename(&id, " ").unwrap();
        assert_eq!(back.contact(&id).unwrap().name(), "Bob");
    }

    #[test]
    fn a_newer_or_damaged_file_is_refused() {
        let newer = ContactBook {
            version: BOOK_VERSION + 1,
            ..ContactBook::default()
        };
        let error = ContactBook::from_json(&newer.to_json().unwrap()).unwrap_err();
        assert!(error.to_string().contains("newer version"));
        assert!(ContactBook::from_json("{").is_err());
    }

    #[test]
    fn too_many_people_are_refused() {
        let mut book = ContactBook::default();
        let ids: Vec<ContactId> = (0..=MAX_RECIPIENTS as u8)
            .map(|byte| book.add(&person("P", byte), AddedVia::Link))
            .collect();
        assert!(book.recipients(&ids, &[]).is_err());
        assert_eq!(
            book.recipients(&ids[..MAX_RECIPIENTS], &[]).unwrap().len(),
            MAX_RECIPIENTS
        );
    }
}
