//! Linked-device enrollment is signed with the joining key and always
//! sent to the persisted account home. A replayed 200 confirms the id,
//! not the submitted packages (ARCHITECTURE.md D5/D12; keys.md K1/K2/K12).

use reqwest::Method;

use crate::account::Device;
use crate::net::{Body, NetError, Reply};
use crate::session::{Failure, Net};

pub(crate) async fn register(
    net: &Net,
    body: Body<'_>,
    credential: &str,
) -> Result<(Device, Reply), Failure> {
    let reply = net
        .client
        .signed(
            &net.registration_signer(),
            Method::POST,
            "/v1/devices",
            Some(body),
            &[],
        )
        .await?;
    if !matches!(reply.status, 200 | 201) {
        return Err(NetError::Unexpected.into());
    }
    let device: Device = reply.json()?;
    if device.credential != credential
        || super::address_host(&device.device_id) != Some(&net.client.cell().host)
    {
        return Err(NetError::Unexpected.into());
    }
    Ok((device, reply))
}
