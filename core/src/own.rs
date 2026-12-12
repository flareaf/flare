//! Register the device's internal MLS group without exposing a chat
//! (docs/guidelines/envelopes.md E2; docs/guidelines/delivery.md D15).

mod receive;
mod seed;
mod setting_effect;
mod signed_setting;
mod state;

pub(crate) use receive::receive;
pub(crate) use seed::seed_state;
pub(crate) use setting_effect::{SettingImpact, merge_setting};
pub(crate) use signed_setting::verify as verify_setting;
pub(crate) use state::{
    activate, admission_ready, contact_changed, contact_restriction, queue, queue_plaintext,
};

use std::sync::Arc;

use crate::codec::random;
use crate::engine::Core;
use crate::groups::create;
use crate::session::{Failure, Session};
use crate::store::own::{self, Bootstrap, Creation};
use crate::tokens::{delivery_token_hash, key_package_ref};

impl Core {
    pub(crate) async fn ensure_own_group(&self) -> Result<(), Failure> {
        let _own = self.inner.own_lock.lock().await;
        let planned = self
            .with_session(|session| {
                let creation = match own::bootstrap(session.store.conn())? {
                    Bootstrap::Provisioned => {
                        session
                            .store
                            .tx(|tx| own::project(tx, crate::clock::unix_millis()))?;
                        return Ok(None);
                    }
                    Bootstrap::Pending(creation) => creation,
                    Bootstrap::Missing => {
                        if session.net.device_id().is_none() {
                            return Err(Failure::State);
                        }
                        let result = prepare(session);
                        if result.is_err() {
                            session.discard();
                        }
                        result?
                    }
                };
                Ok(Some((Arc::clone(&session.net), creation)))
            })
            .await?;
        let Some((net, creation)) = planned else {
            return Ok(());
        };
        let id = create::register(
            &net,
            &creation.key,
            &creation.member_ref,
            &creation.delivery_token_hash,
        )
        .await?;
        self.with_session(|session| {
            if !Arc::ptr_eq(&session.net, &net) {
                return Err(Failure::State);
            }
            Ok(session.store.tx(|tx| {
                own::provision(tx, &creation.key, &id)?;
                own::project(tx, crate::clock::unix_millis())
            })?)
        })
        .await?;
        Ok(())
    }
}

fn prepare(session: &mut Session) -> Result<Creation, Failure> {
    let member_ref = key_package_ref(&random::<32>(), &session.account()?.cell_host);
    let group = session.mls.create_group(None, &member_ref)?;
    let token = session.mls.token(&group)?;
    let creation = Creation {
        key: create::creation_key(),
        member_ref,
        delivery_token_hash: delivery_token_hash(&token),
    };
    session.save(|tx| own::insert(tx, &creation, group.group_id().as_slice()))?;
    Ok(creation)
}
