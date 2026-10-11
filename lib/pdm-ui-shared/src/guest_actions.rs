//! Power action rules for Proxmox VE guests, shared across the web interface and the command-line
//! client.

use pdm_api_types::resource::ResourceView;

/// A power action on a guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Start,
    Shutdown,
    Resume,
}

impl PowerAction {
    /// Returns the action of the start button of a guest: resume for a paused, suspended or
    /// prelaunch QEMU guest, and start for any other.
    pub fn start_or_resume(guest: &ResourceView) -> Self {
        if resumes_on_start(guest) {
            PowerAction::Resume
        } else {
            PowerAction::Start
        }
    }

    /// Returns whether the state of the guest allows this action. Templates allow none.
    pub fn is_possible(self, guest: &ResourceView) -> bool {
        let Some((status, template)) = guest_status(guest) else {
            return false;
        };
        let is_live = matches!(status, "running" | "paused" | "prelaunch" | "suspended");
        !template
            && match self {
                // a paused guest is still live and can be shut down
                PowerAction::Shutdown => is_live,
                PowerAction::Start => !is_live,
                PowerAction::Resume => resumes_on_start(guest),
            }
    }
}

/// Returns whether starting the guest resumes it, as for a paused, suspended or prelaunch QEMU
/// guest.
pub fn resumes_on_start(guest: &ResourceView) -> bool {
    match guest {
        ResourceView::PveQemu(qemu) => {
            matches!(qemu.status.as_str(), "paused" | "prelaunch" | "suspended")
        }
        _ => false,
    }
}

/// Returns the status of a guest and whether it is a template, or `None` for other resources.
pub fn guest_status<'a>(guest: &ResourceView<'a>) -> Option<(&'a str, bool)> {
    match guest {
        ResourceView::PveQemu(qemu) => Some((qemu.status.as_str(), qemu.template)),
        ResourceView::PveLxc(lxc) => Some((lxc.status.as_str(), lxc.template)),
        _ => None,
    }
}
