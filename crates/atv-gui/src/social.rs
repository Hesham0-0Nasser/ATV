//! Settings › People (social v1): contacts, groups, My Invite, and the
//! signer of a restored video compared with your contacts. Everything stays
//! on this computer; nothing is sent anywhere.
//!
//! Every command that changes the contacts saves them and returns the whole
//! [`PeopleView`], so the page never shows a stale list.

use atv_core::{
    AddCheck, AddedVia, Contact, ContactBook, ContactId, Group, Invite, PublicIdentity,
    SignerStatus, Verification,
};
use qrcode::{Color, EcLevel, QrCode};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;

use crate::commands::{Shared, blocking, lock, own_identity_path, plain_error};
use crate::messages::{self, ErrorView};

/// Where invite links point until a web page for them is set up: opens ATV
/// directly. The page at `https://<domain>/i` is an open question in the spec.
const INVITE_BASE: &str = atv_core::APP_LINK_BASE;

#[derive(Serialize)]
pub struct ContactView {
    id: String,
    /// The name to show: yours if you set one, else theirs.
    name: String,
    name_sent: String,
    local_name: Option<String>,
    fingerprint: String,
    /// `not_verified`, `compared` or `in_person`.
    verification: &'static str,
    verified_at: Option<i64>,
    added_at: i64,
    /// `link`, `file`, `code` or `signature`.
    added_via: &'static str,
}

#[derive(Serialize)]
pub struct GroupView {
    id: String,
    name: String,
    members: Vec<String>,
    created_at: i64,
}

#[derive(Serialize)]
pub struct PeopleView {
    contacts: Vec<ContactView>,
    groups: Vec<GroupView>,
    /// Why the contacts file could not be read; nothing is saved over it.
    problem: Option<String>,
}

fn verification_word(verification: Verification) -> &'static str {
    match verification {
        Verification::NotVerified => "not_verified",
        Verification::Compared => "compared",
        Verification::InPerson => "in_person",
    }
}

fn contact_view(contact: &Contact) -> ContactView {
    ContactView {
        id: contact.id.to_string(),
        name: contact.name().to_string(),
        name_sent: contact.name_sent.clone(),
        local_name: contact.local_name.clone(),
        fingerprint: contact.fingerprint(),
        verification: verification_word(contact.verification),
        verified_at: contact.verified_at,
        added_at: contact.added_at,
        added_via: match contact.added_via {
            AddedVia::Link => "link",
            AddedVia::File => "file",
            AddedVia::Code => "code",
            AddedVia::Signature => "signature",
        },
    }
}

fn group_view(group: &Group) -> GroupView {
    GroupView {
        id: group.id.clone(),
        name: group.name.clone(),
        members: group.members.iter().map(ContactId::to_string).collect(),
        created_at: group.created_at,
    }
}

fn people_view(state: &Shared) -> PeopleView {
    let book = lock(&state.contacts);
    let mut contacts: Vec<ContactView> = book.contacts().iter().map(contact_view).collect();
    contacts.sort_by_key(|contact| contact.name.to_lowercase());
    let mut groups: Vec<GroupView> = book.groups().iter().map(group_view).collect();
    groups.sort_by_key(|group| group.name.to_lowercase());
    PeopleView {
        contacts,
        groups,
        problem: lock(&state.contacts_problem).clone(),
    }
}

fn explain(error: &atv_core::AtvError) -> ErrorView {
    messages::explain(error)
}

/// Change the contacts and save them. Refused while the file on disk could
/// not be read, so a damaged or newer file is never overwritten.
fn change<T>(
    state: &Shared,
    work: impl FnOnce(&mut ContactBook) -> Result<T, atv_core::AtvError>,
) -> Result<PeopleView, ErrorView> {
    if let Some(problem) = lock(&state.contacts_problem).clone() {
        return Err(plain_error(format!(
            "{problem}. Your contacts were not changed."
        )));
    }
    {
        let mut book = lock(&state.contacts);
        let mut changed = book.clone();
        work(&mut changed).map_err(|error| explain(&error))?;
        if let Some(places) = &state.locations {
            changed
                .save(&places.contacts)
                .map_err(|error| explain(&error))?;
        }
        *book = changed;
    }
    Ok(people_view(state))
}

fn contact_id(text: &str) -> Result<ContactId, ErrorView> {
    ContactId::parse(text).ok_or_else(|| plain_error("That contact is no longer in your contacts."))
}

fn contact_ids(texts: &[String]) -> Result<Vec<ContactId>, ErrorView> {
    texts.iter().map(|text| contact_id(text)).collect()
}

#[tauri::command]
pub fn people(state: State<'_, Shared>) -> PeopleView {
    people_view(&state)
}

// --------------------------------------------------------------- My Invite

/// One frame of the animated code: `size` x `size` modules, row by row,
/// `1` for dark.
#[derive(Serialize)]
pub struct QrFrame {
    size: usize,
    modules: String,
}

#[derive(Serialize)]
pub struct InviteView {
    name: String,
    fingerprint: String,
    link: String,
    /// The text of the `.atvpub` file, for "Save Public File" and pasting.
    public_text: String,
    /// The animated code: shown in a loop, about 4 frames a second.
    frames: Vec<QrFrame>,
}

fn qr_frame(content: &[u8]) -> Result<QrFrame, ErrorView> {
    let code = QrCode::with_error_correction_level(content, EcLevel::L)
        .map_err(|error| plain_error(format!("The invite code could not be drawn: {error}.")))?;
    let modules = code
        .to_colors()
        .iter()
        .map(|color| if *color == Color::Dark { '1' } else { '0' })
        .collect();
    Ok(QrFrame {
        size: code.width(),
        modules,
    })
}

fn invite_view(public: &PublicIdentity) -> Result<InviteView, ErrorView> {
    let invite = Invite::new(public);
    let frames = invite
        .qr_parts()
        .iter()
        .map(|part| qr_frame(part))
        .collect::<Result<_, _>>()?;
    Ok(InviteView {
        name: invite.name().to_string(),
        fingerprint: invite.fingerprint(),
        link: invite.link(INVITE_BASE),
        public_text: public.to_text(),
        frames,
    })
}

/// Your invite: a link and an animated code with your name and public keys.
/// A locked identity must be unlocked first (the page asks for the passphrase).
#[tauri::command]
pub async fn my_invite(app: AppHandle) -> Result<InviteView, ErrorView> {
    blocking(move || {
        let state = app.state::<Shared>();
        let path = own_identity_path(&state)?;
        let public = state
            .identity_at(&path)
            .and_then(|identity| identity.public())
            .map_err(|error| explain(&error))?;
        invite_view(&public)
    })
    .await
    .map_err(plain_error)?
}

// --------------------------------------------------------------- adding

/// What the "Add Bob to Contacts?" sheet shows.
#[derive(Serialize)]
pub struct InviteCheck {
    /// What was read, passed back to `add_contact` unchanged.
    text: String,
    name: String,
    fingerprint: String,
    id: String,
    /// `new`, `known` (the same keys are already a contact), `key_changed`
    /// (a contact with this name has other keys) or `self` (your own invite).
    status: &'static str,
    existing: Option<ContactView>,
    /// Where it came from: `link` or `file`.
    via: &'static str,
}

fn own_id(state: &Shared) -> Option<ContactId> {
    let path = lock(&state.settings).identity_path.clone()?;
    let public = state.identity_at(&path).ok()?.public().ok()?;
    Some(ContactId::of(&public))
}

fn check(state: &Shared, text: String, via: &'static str) -> Result<InviteCheck, ErrorView> {
    let invite = Invite::parse(&text).map_err(|error| explain(&error))?;
    let book = lock(&state.contacts);
    let (status, existing) = match book.check_add(&invite) {
        AddCheck::New => ("new", None),
        AddCheck::AlreadyKnown { id } => ("known", book.contact(&id).map(contact_view)),
        AddCheck::KeyChanged { existing } => {
            ("key_changed", book.contact(&existing).map(contact_view))
        }
    };
    drop(book);
    let status = if own_id(state).as_ref() == Some(&invite.contact_id()) {
        "self"
    } else {
        status
    };
    Ok(InviteCheck {
        text,
        name: invite.name().to_string(),
        fingerprint: invite.fingerprint(),
        id: invite.contact_id().to_string(),
        status,
        existing,
        via,
    })
}

/// Read a pasted invite link (or `.atvpub` text) for the add sheet. Nothing
/// is added until `add_contact`.
#[tauri::command]
pub fn check_invite(state: State<'_, Shared>, text: String) -> Result<InviteCheck, ErrorView> {
    check(&state, text, "link")
}

/// Choose someone's `.atvpub` file and read it for the add sheet.
#[tauri::command]
pub async fn check_invite_file(app: AppHandle) -> Result<Option<InviteCheck>, ErrorView> {
    blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .set_title("Choose the person's public file (.atvpub)")
            .add_filter("ATV public identity", &["atvpub"])
            .add_filter("All files", &["*"])
            .blocking_pick_file()
            .and_then(|path| path.into_path().ok())
        else {
            return Ok(None);
        };
        let public = atv_core::read_public_identity(&path).map_err(|error| explain(&error))?;
        check(&app.state::<Shared>(), public.to_text(), "file").map(Some)
    })
    .await
    .map_err(plain_error)?
}

/// Add the person in `text` (from `check_invite`). `how` is `new` (the
/// default; also "Add as New" after a key change) or `replace` (put this key
/// in place of `existing`, which sets them back to Not verified).
#[tauri::command]
pub fn add_contact(
    state: State<'_, Shared>,
    text: String,
    via: String,
    how: String,
    existing: Option<String>,
) -> Result<PeopleView, ErrorView> {
    let invite = Invite::parse(&text).map_err(|error| explain(&error))?;
    let via = match via.as_str() {
        "file" => AddedVia::File,
        "signature" => AddedVia::Signature,
        _ => AddedVia::Link,
    };
    let existing = existing.as_deref().map(contact_id).transpose()?;
    change(&state, |book| match (how.as_str(), existing) {
        ("replace", Some(existing)) => book.replace_key(&existing, &invite, via).map(drop),
        _ => {
            book.add(&invite, via);
            Ok(())
        }
    })
}

#[tauri::command]
pub fn rename_contact(
    state: State<'_, Shared>,
    id: String,
    name: String,
) -> Result<PeopleView, ErrorView> {
    let id = contact_id(&id)?;
    change(&state, |book| book.rename(&id, &name))
}

#[tauri::command]
pub fn remove_contact(state: State<'_, Shared>, id: String) -> Result<PeopleView, ErrorView> {
    let id = contact_id(&id)?;
    change(&state, |book| book.remove(&id))
}

/// "They Match" after reading the fingerprint aloud.
#[tauri::command]
pub fn mark_compared(state: State<'_, Shared>, id: String) -> Result<PeopleView, ErrorView> {
    let id = contact_id(&id)?;
    change(&state, |book| book.mark_compared(&id))
}

#[tauri::command]
pub fn mark_not_verified(state: State<'_, Shared>, id: String) -> Result<PeopleView, ErrorView> {
    let id = contact_id(&id)?;
    change(&state, |book| book.mark_not_verified(&id))
}

// --------------------------------------------------------------- groups

#[tauri::command]
pub fn create_group(
    state: State<'_, Shared>,
    name: String,
    members: Vec<String>,
) -> Result<PeopleView, ErrorView> {
    let members = contact_ids(&members)?;
    change(&state, |book| book.create_group(&name, &members).map(drop))
}

#[tauri::command]
pub fn update_group(
    state: State<'_, Shared>,
    id: String,
    name: String,
    members: Vec<String>,
) -> Result<PeopleView, ErrorView> {
    let members = contact_ids(&members)?;
    change(&state, |book| {
        book.rename_group(&id, &name)?;
        book.set_members(&id, &members)
    })
}

#[tauri::command]
pub fn delete_group(state: State<'_, Shared>, id: String) -> Result<PeopleView, ErrorView> {
    change(&state, |book| book.delete_group(&id))
}

// --------------------------------------------------------------- signers

/// A restored video's signer compared with your contacts.
#[derive(Serialize)]
pub struct SignerCheck {
    /// `verified`, `contact` or `unknown`.
    status: &'static str,
    /// The contact's name, when the signer is one.
    contact_name: Option<String>,
    /// You chose "Not Now" for this signer before.
    dismissed: bool,
    /// It is your own signature.
    own: bool,
}

/// Signer details come from the page as the `.atvpub` text of their key,
/// which the decode result carries.
fn signer_from(text: &str) -> Result<atv_core::Signer, ErrorView> {
    let public = PublicIdentity::from_text(text).map_err(|error| explain(&error))?;
    Ok(atv_core::Signer {
        name: public.name().to_string(),
        fingerprint: public.fingerprint(),
        public,
    })
}

#[tauri::command]
pub fn signer_status(state: State<'_, Shared>, public: String) -> Result<SignerCheck, ErrorView> {
    let signer = signer_from(&public)?;
    let own = own_id(&state).as_ref() == Some(&ContactId::of(&signer.public));
    let book = lock(&state.contacts);
    let (status, id, dismissed) = match book.signer_status(&signer) {
        SignerStatus::Verified { id } => ("verified", Some(id), false),
        SignerStatus::Contact { id } => ("contact", Some(id), false),
        SignerStatus::Unknown { dismissed } => ("unknown", None, dismissed),
    };
    Ok(SignerCheck {
        status,
        contact_name: id.and_then(|id| book.contact(&id).map(|contact| contact.name().to_string())),
        dismissed,
        own,
    })
}

/// "Add to Contacts" on a restored video's signer.
#[tauri::command]
pub fn add_signer(state: State<'_, Shared>, public: String) -> Result<PeopleView, ErrorView> {
    let signer = signer_from(&public)?;
    change(&state, |book| {
        book.add_signer(&signer);
        Ok(())
    })
}

/// "Not Now": stop offering to add this signer.
#[tauri::command]
pub fn dismiss_signer(state: State<'_, Shared>, public: String) -> Result<PeopleView, ErrorView> {
    let signer = signer_from(&public)?;
    change(&state, |book| {
        book.dismiss_signer(&signer);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_part_of_an_invite_fits_one_code() {
        let path = tempfile::tempdir().unwrap();
        let file = path.path().join("me.atvid");
        let public = atv_core::generate_identity(&file, "Hesham").unwrap();
        let view = invite_view(&public).unwrap();
        assert_eq!(view.frames.len(), 4);
        for frame in &view.frames {
            assert_eq!(frame.modules.len(), frame.size * frame.size);
            // Version 25 or lower.
            assert!(frame.size <= 17 + 4 * 25, "{}", frame.size);
        }
        assert!(view.link.starts_with("atv://i#1."));
        assert_eq!(
            Invite::parse(&view.link).unwrap().public(),
            &public,
            "the link carries the same key"
        );
    }
}
