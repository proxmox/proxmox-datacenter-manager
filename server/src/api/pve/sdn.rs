use anyhow::{Error, anyhow};
use http::StatusCode;

use pdm_api_types::{
    NODE_SCHEMA, PRIV_RESOURCE_AUDIT, remotes::REMOTE_ID_SCHEMA, sdn::SDN_ID_SCHEMA,
};
use proxmox_router::{Permission, Router, SubdirMap, list_subdirs_api_method};
use proxmox_schema::api;
use pve_api_types::{SdnVnetMacVrf, SdnZoneIpVrf};

use crate::api::pve::{connect, get_remote};

mod zones {
    use super::*;

    const ZONE_SUBDIRS: SubdirMap = &[("ip-vrf", &Router::new().get(&API_METHOD_GET_IP_VRF))];

    const ZONE_ROUTER: Router = Router::new()
        .get(&list_subdirs_api_method!(ZONE_SUBDIRS))
        .subdirs(ZONE_SUBDIRS);

    pub const ROUTER: Router = Router::new().match_all("zone", &ZONE_ROUTER);

    #[api(
        input: {
            properties: {
                remote: { schema: REMOTE_ID_SCHEMA },
                node: { schema: NODE_SCHEMA },
                zone: { schema: SDN_ID_SCHEMA },
            },
        },
        returns: {
            type: Array,
            description: "The routes of the zone's IP-VRF on the node.",
            items: { type: SdnZoneIpVrf },
        },
        access: {
            permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
        },
    )]
    /// Get the IP-VRF for an EVPN zone for a node on a given remote
    async fn get_ip_vrf(
        remote: String,
        node: String,
        zone: String,
    ) -> Result<Vec<SdnZoneIpVrf>, Error> {
        let (remote_config, _) = pdm_config::remotes::config()?;
        let remote = get_remote(&remote_config, &remote)?;
        let client = connect(remote)?;

        client
            .get_zone_ip_vrf(&node, &zone)
            .await
            .map_err(|err| match err {
                proxmox_client::Error::Api(StatusCode::NOT_IMPLEMENTED, _msg) => {
                    anyhow!("remote {} does not support the zone ip-vrf API call, please upgrade to the newest version!", remote.id)
                }
                _ => err.into()
            })
    }
}

mod vnets {
    use super::*;

    const VNET_SUBDIRS: SubdirMap = &[("mac-vrf", &Router::new().get(&API_METHOD_GET_MAC_VRF))];

    const VNET_ROUTER: Router = Router::new()
        .get(&list_subdirs_api_method!(VNET_SUBDIRS))
        .subdirs(VNET_SUBDIRS);

    pub const ROUTER: Router = Router::new().match_all("vnet", &VNET_ROUTER);

    #[api(
        input: {
            properties: {
                remote: { schema: REMOTE_ID_SCHEMA },
                node: { schema: NODE_SCHEMA },
                vnet: { schema: SDN_ID_SCHEMA },
            },
        },
        returns: {
            type: Array,
            description: "The entries of the VNet's MAC-VRF on the node.",
            items: { type: SdnVnetMacVrf },
        },
        access: {
            permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
        },
    )]
    /// Get the MAC-VRF for an EVPN vnet for a node on a given remote
    async fn get_mac_vrf(
        remote: String,
        node: String,
        vnet: String,
    ) -> Result<Vec<SdnVnetMacVrf>, Error> {
        let (remote_config, _) = pdm_config::remotes::config()?;
        let remote = get_remote(&remote_config, &remote)?;
        let client = connect(remote)?;

        client
            .get_vnet_mac_vrf(&node, &vnet)
            .await
            .map_err(|err| match err {
                proxmox_client::Error::Api(StatusCode::NOT_IMPLEMENTED, _msg) => {
                    anyhow!("remote {} does not support the vnet mac-vrf API call, please upgrade to the newest version!", remote.id)
                }
                _ => err.into()
            })
    }
}

const SUBDIRS: SubdirMap = &[("vnets", &vnets::ROUTER), ("zones", &zones::ROUTER)];

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);
