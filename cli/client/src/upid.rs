use anyhow::{Error, bail};

use pdm_api_types::RemoteUpid;

pub fn parse_for_remote(remote: Option<&str>, upid: &str) -> Result<RemoteUpid, Error> {
    // A native UPID can contain a '!' as well, in the user part of tasks started by API tokens.
    if !upid.starts_with("UPID:") {
        let upid: RemoteUpid = upid.parse()?;

        if let Some(remote) = remote {
            if upid.remote() != remote {
                bail!(
                    "remote in UPID ({:?}) does not match expected remote {remote:?}",
                    upid.remote()
                );
            }
        }

        Ok(upid)
    } else {
        match remote {
            Some(remote) => format!("{remote}!{upid}").parse(),
            None => bail!("upid without a remote"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_for_remote;

    #[test]
    fn native_upid_of_token() {
        let native = "UPID:node1:0004C3C0:0123ABCD:67B4A9D1:qmstart:100:root@pam!pdm-admin:";
        let upid = parse_for_remote(Some("remote1"), native).unwrap();
        assert_eq!(upid.remote(), "remote1");
        assert_eq!(upid.upid(), native);

        let upid = parse_for_remote(Some("remote1"), &format!("remote1!{native}")).unwrap();
        assert_eq!(upid.upid(), native);

        let upid = parse_for_remote(Some("remote1"), &format!("pve:remote1!{native}")).unwrap();
        assert_eq!(upid.upid(), native);

        assert!(parse_for_remote(Some("remote2"), &format!("remote1!{native}")).is_err());
        assert!(parse_for_remote(None, native).is_err());
    }
}
