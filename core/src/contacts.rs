//! One revocable reach token per person chat, sent only inside MLS
//! (roadmap decision 25; ARCHITECTURE.md §7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/keys.md K3).

mod reach;

pub(crate) use reach::ReachRetry;

use reqwest::Method;
use serde::Serialize;

use crate::codec::{b64url, sha256};
use crate::engine::Core;
use crate::net::{Body, NetError};
use crate::outcome::{ContactChange, ContactDetails, ContactResult, Contacts, Event};
use crate::session::{Failure, Net};
use crate::store::contacts;
use crate::tokens::ContactToken;

/// The id a person has as a contact and as a group member, everywhere.
pub fn member_id(identity: &[u8; 32]) -> String {
    const DOMAIN: &[u8] = b"flare member id v1\0";
    let mut input = [0; DOMAIN.len() + 32];
    input[..DOMAIN.len()].copy_from_slice(DOMAIN);
    input[DOMAIN.len()..].copy_from_slice(identity);
    b64url(&sha256(&input)[..16])
}

#[derive(Serialize)]
struct NewToken<'a> {
    selector: &'a str,
    secret_hash: String,
    uses: &'static str,
    expires_at: Option<String>,
}

pub(crate) async fn post_many(net: &Net, token: &ContactToken) -> Result<(), Failure> {
    post_token(net, token, "many", None).await
}

pub(crate) async fn post_once(
    net: &Net,
    token: &ContactToken,
    expires_at: String,
) -> Result<(), Failure> {
    post_token(net, token, "once", Some(expires_at)).await
}

async fn post_token(
    net: &Net,
    token: &ContactToken,
    uses: &'static str,
    expires_at: Option<String>,
) -> Result<(), Failure> {
    let body = NewToken {
        selector: &token.selector,
        secret_hash: token.secret_hash(),
        uses,
        expires_at,
    };
    let reply = net
        .signed(
            Method::POST,
            "/v1/contact-tokens",
            Some(Body::json(&body)?),
            &[],
        )
        .await?;
    if reply.status != 201 {
        return Err(NetError::Unexpected.into());
    }
    Ok(())
}

pub(crate) async fn delete_token(net: &Net, selector: &str) -> Result<(), Failure> {
    let path = format!("/v1/contact-tokens/{selector}");
    let reply = net.signed(Method::DELETE, &path, None, &[]).await?;
    if reply.status != 204 {
        return Err(NetError::Unexpected.into());
    }
    Ok(())
}

impl Core {
    pub async fn contacts(&self) -> Contacts {
        match self
            .with_session(|session| Ok(contacts::listed(session.store.conn())?))
            .await
        {
            Ok(contacts) => Contacts::Ok { contacts },
            Err(_) => Contacts::Failed,
        }
    }

    pub async fn contact(&self, id: &str) -> ContactResult {
        match self
            .with_session(|session| Ok(contacts::by_id(session.store.conn(), id)?))
            .await
        {
            Ok(Some(contact)) => ContactResult::Ok { contact },
            Ok(None) => ContactResult::NotFound,
            Err(_) => ContactResult::Failed,
        }
    }

    /// Local history and the key verification that applies to this contact.
    pub async fn contact_details(&self, id: &str) -> ContactDetails {
        match self
            .with_session(|session| Ok(contacts::details_by_id(session.store.conn(), id)?))
            .await
        {
            Ok(Some(details)) => details,
            Ok(None) => ContactDetails::NotFound,
            Err(_) => ContactDetails::Failed,
        }
    }

    /// Dismiss the direct chat's warning on this device without trusting the
    /// new key or unblocking sensitive sends.
    pub async fn dismiss_key_change(&self, id: &str) -> ContactChange {
        match self
            .with_session(|session| Ok(contacts::set_changed_seen(session.store.conn(), id)?))
            .await
        {
            Ok(true) => {
                self.emit(Event::ChatsChanged);
                ContactChange::Done
            }
            Ok(false) => ContactChange::NotFound,
            Err(_) => ContactChange::Failed,
        }
    }

    pub async fn remove_contact(&self, id: &str) -> ContactChange {
        self.change_contact(id, reach::Action::Remove).await
    }

    pub async fn block_contact(&self, id: &str) -> ContactChange {
        self.change_contact(id, reach::Action::Block).await
    }

    pub async fn unblock_contact(&self, id: &str) -> ContactChange {
        self.change_contact(id, reach::Action::Unblock).await
    }
}

#[cfg(test)]
mod tests {
    use super::member_id;

    #[test]
    fn member_id_is_fixed() {
        assert_eq!(member_id(&[1; 32]), "l27swVl0w-CZXTKlzRuJww");
    }

    #[test]
    fn member_id_differs_per_identity() {
        assert_ne!(member_id(&[1; 32]), member_id(&[2; 32]));
    }
}
