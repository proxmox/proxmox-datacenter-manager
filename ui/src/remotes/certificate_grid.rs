use std::rc::Rc;

use serde_json::Value;

use proxmox_acme_api::CertificateInfo;
use proxmox_yew_comp::{KVGrid, KVGridRow};
use pwt::prelude::*;

/// The rows of a [`certificate_grid`], to create once per component and pass on each render.
pub(super) fn certificate_rows() -> Rc<Vec<KVGridRow>> {
    let render_date = |_name: &str, value: &Value, _record: &Value| -> Html {
        match value.as_i64() {
            Some(value) => html! { proxmox_yew_comp::utils::render_epoch(value) },
            None => html! { value.to_string() },
        }
    };
    Rc::new(vec![
        KVGridRow::new("fingerprint", tr!("Fingerprint")),
        KVGridRow::new("issuer", tr!("Issuer")),
        KVGridRow::new("subject", tr!("Subject")),
        KVGridRow::new("public-key-type", tr!("Public Key Algorithm")),
        KVGridRow::new("public-key-bits", tr!("Public Key Size")),
        KVGridRow::new("notbefore", tr!("Valid Since")).renderer(render_date),
        KVGridRow::new("notafter", tr!("Expires")).renderer(render_date),
        KVGridRow::new("san", tr!("Subject Alternative Names")).renderer(
            |_name, value, _record| {
                let list: Result<Vec<String>, _> = serde_json::from_value(value.clone());
                match list {
                    Ok(value) => html! { <pre>{ &value.join("\n") }</pre> },
                    _ => html! { value.to_string() },
                }
            },
        ),
    ])
}

/// Shows the details of a certificate. Long values wrap instead of being cut off, as the user
/// compares them to decide whether to trust the certificate.
pub(super) fn certificate_grid(rows: Rc<Vec<KVGridRow>>, info: &CertificateInfo) -> KVGrid {
    KVGrid::new()
        .class("pdm-kvgrid-wrap")
        .borderless(true)
        .striped(false)
        .rows(rows)
        .data(Rc::new(serde_json::to_value(info).unwrap_or_default()))
}
