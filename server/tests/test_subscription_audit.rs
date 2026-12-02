use proxmox_router::{RpcEnvironment, cli::CliEnvironment};
use server::api;

use crate::common::{TestApplication, TestRemoteState};

pub mod common;

common::test_pve_client!(SubscriptionAuditClient {});

#[tokio::test]
async fn test_subscription_status_requires_audit_on_the_remote() {
    let test = common::exclusive_app(|| {
        TestApplication::new()
            .with_pve_remote(
                "remote-a",
                TestRemoteState::default(),
                SubscriptionAuditClient,
            )
            .with_pve_remote(
                "remote-b",
                TestRemoteState::default(),
                SubscriptionAuditClient,
            )
    });
    common::set_acl(
        "acl:0:/resource:user@pdm:Auditor\n\
         acl:1:/resource/remote-a:user@pdm:Auditor",
    )
    .unwrap();

    let mut env = CliEnvironment::new();
    env.set_auth_id(Some("user@pdm".into()));
    let status = api::resources::get_subscription_status(0, false, None, &mut env, test.app)
        .await
        .unwrap();

    assert_eq!(status.len(), 1);
    assert_eq!(status[0].remote, "remote-a");
}
