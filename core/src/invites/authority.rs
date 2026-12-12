//! Identity binding for a contact-token claim (keys.md K3; wireframes 3.3, 9.1).

use crate::store::requests::RequestRow;

pub(crate) enum Start<'a> {
    Invite,
    Request(&'a RequestRow),
    Card([u8; 32]),
}

impl<'a> Start<'a> {
    pub(super) fn expected(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Invite => None,
            Self::Request(request) => Some(&request.identity),
            Self::Card(identity) => Some(identity),
        }
    }

    pub(super) fn request(&self) -> Option<&'a RequestRow> {
        match self {
            Self::Request(request) => Some(request),
            _ => None,
        }
    }
}
