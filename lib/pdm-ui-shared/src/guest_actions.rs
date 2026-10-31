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
    /// A shutdown followed by a start, which applies pending changes.
    Reboot,
    /// A hard reset of a QEMU guest.
    Reset,
    /// Pausing a QEMU guest, which keeps its state in memory until it is resumed.
    Pause,
    /// Suspending a QEMU guest to disk, which stops it until it is started again.
    Hibernate,
    Resume,
}

/// Why Proxmox VE does not accept a power action for a guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotPossible<'a> {
    /// Templates allow no power action.
    Template,
    /// Containers cannot be reset, paused, hibernated or resumed.
    Container,
    /// Proxmox VE refuses to hibernate guests managed by HA.
    HaManaged,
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
        let qemu_only = matches!(
            self,
            PowerAction::Reset | PowerAction::Pause | PowerAction::Hibernate | PowerAction::Resume
        );

        if template {
            Some(NotPossible::Template)
        } else if qemu_only && !matches!(guest, ResourceView::PveQemu(_)) {
            Some(NotPossible::Container)
        } else if self == PowerAction::Hibernate && is_ha_managed(guest) {
            Some(NotPossible::HaManaged)
        } else if !self.possible_in_status(guest, status) {
            Some(NotPossible::Status(status))
        } else {
            None
        }
    }

    /// Returns whether this action applies to the guest in its status, even if HA blocks it.
    pub fn applies_to(self, guest: &ResourceView) -> bool {
        match self.not_possible(guest) {
            None => true,
            Some(NotPossible::HaManaged) => guest_status(guest)
                .is_some_and(|(status, _)| self.possible_in_status(guest, status)),
            Some(NotPossible::Template | NotPossible::Container | NotPossible::Status(_)) => false,
        }
    }

    /// Returns whether the state of the guest allows this action. Templates allow none and HA
    /// refuses hibernation.
    pub fn is_possible(self, guest: &ResourceView) -> bool {
        self.not_possible(guest).is_none()
    }

    /// Returns whether a stop of the guest can first abort its active shutdown tasks. Proxmox VE
    /// rejects that for guests managed by HA.
    pub fn can_overrule_shutdown(guest: &ResourceView) -> bool {
        !is_ha_managed(guest)
    }

    fn possible_in_status(self, guest: &ResourceView, status: &str) -> bool {
        match self {
            // Proxmox VE refuses to shut down or reboot a paused, suspended or prelaunch QEMU guest
            PowerAction::Shutdown | PowerAction::Reboot => status == "running",
            // anything with a running process, also a guest that fails to shut down, and an
            // unknown state, for example of a guest on a node whose status daemon hangs
            PowerAction::Stop | PowerAction::Reset => status != "stopped",
            PowerAction::Pause | PowerAction::Hibernate => status == "running",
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
