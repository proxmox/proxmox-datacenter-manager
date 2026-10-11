//! Power action rules for Proxmox VE guests, shared across the web interface and the command-line
//! client.

use pdm_api_types::resource::ResourceView;

/// A power action on a guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Start,
    Shutdown,
    /// A hard stop.
    Stop,
    Resume,
}

/// Why Proxmox VE does not accept a power action for a guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotPossible<'a> {
    /// Templates allow no power action.
    Template,
    /// Containers cannot be resumed.
    Container,
    /// The status of the guest does not allow the action.
    Status(&'a str),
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

    /// Returns why Proxmox VE does not accept this action for the guest, or `None` if it does.
    pub fn not_possible<'a>(self, guest: &ResourceView<'a>) -> Option<NotPossible<'a>> {
        let Some((status, template)) = guest_status(guest) else {
            return Some(NotPossible::Status(guest.status()));
        };
        let qemu_only = self == PowerAction::Resume;

        if template {
            Some(NotPossible::Template)
        } else if qemu_only && !matches!(guest, ResourceView::PveQemu(_)) {
            Some(NotPossible::Container)
        } else if !self.possible_in_status(guest, status) {
            Some(NotPossible::Status(status))
        } else {
            None
        }
    }

    /// Returns whether this action applies to the guest in its status.
    pub fn applies_to(self, guest: &ResourceView) -> bool {
        self.not_possible(guest).is_none()
    }

    /// Returns whether the state of the guest allows this action. Templates allow none.
    pub fn is_possible(self, guest: &ResourceView) -> bool {
        self.not_possible(guest).is_none()
    }

    fn possible_in_status(self, guest: &ResourceView, status: &str) -> bool {
        match self {
            // Proxmox VE refuses to shut down a paused, suspended or prelaunch QEMU guest
            PowerAction::Shutdown => status == "running",
            // anything with a running process, also a guest that fails to shut down, and an
            // unknown state, for example of a guest on a node whose status daemon hangs
            PowerAction::Stop => status != "stopped",
            // A QEMU guest that powers off during a backup keeps its process until the backup ends,
            // and starting it resumes the process. In all other states with a process, the guest
            // cannot be started again.
            PowerAction::Start => matches!(status, "stopped" | "unknown" | "shutdown"),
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

/// Returns whether HA manages the guest. Proxmox VE treats a guest in the HA state `ignored` like
/// an unmanaged one.
pub fn is_ha_managed(guest: &ResourceView) -> bool {
    let ha_state = match guest {
        ResourceView::PveQemu(qemu) => qemu.ha_state.as_deref(),
        ResourceView::PveLxc(lxc) => lxc.ha_state.as_deref(),
        _ => None,
    };
    ha_state.is_some_and(|state| state != "ignored")
}
