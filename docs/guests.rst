.. _guests:

Guests
======

The "Guests" entry in the sidebar provides a single, cross-remote view of every
QEMU virtual machine and LXC container that Proxmox Datacenter Manager knows
about. It collects the guests of all configured Proxmox VE remotes into one
list, so the whole fleet can be searched, sorted, and acted on without first
navigating to the owning remote.

It covers the most common day-to-day tasks, including the per-guest power
actions and snapshot management.

.. image:: images/screenshots/guests-list.png
  :target: _images/guests-list.png
  :align: center
  :width: 800px
  :alt: The cross-remote guest list in flat (list) view

List and Tree View
------------------

A toggle in the toolbar switches between two presentations of the same data:

* **List**: a flat, sortable table of all guests. This is the default. It shows
  the guest name, ID, status, remote, node, tags, CPU usage, memory usage,
  uptime, and a column of per-guest actions. Click a column header to sort by
  it, including by CPU or memory usage.
* **Tree**: the guests grouped by remote, each remote a collapsible parent with
  its guest count. The columns are the same except that the remote is implied by
  the group, so it is not repeated per row.

Further columns for the HA state, the pool, and the disk usage can be shown
through the "Columns" entry in the menu of any column header. Proxmox VE reports
the disk usage only for running containers.

Filtering
---------

The "Filter" box narrows the list as you type. A bare word matches as a
substring of the name, ID, status, type, node, remote, or tags of a guest.

A term of the form ``category:value`` matches a single property instead, with
the categories of the :ref:`search in the header <resource_search>`. The most
useful ones for guests are:

* ``tag:`` -- a guest tag
* ``remote:`` -- the remote name
* ``node:`` -- the node name
* ``pool:`` -- the pool of the guest
* ``status:`` -- the run status, such as ``running`` or ``stopped``
* ``type:`` -- the guest type, ``qemu`` or ``lxc``
* ``lock:`` -- the config lock, such as ``backup`` or ``migrate``
* ``ha:`` -- the HA state, such as ``started`` or ``error``

Multiple terms are separated by spaces and must all match, so
``tag:prod status:running`` matches only running guests that carry the ``prod``
tag. Unlike in the search in the header, the terms need no ``+`` prefix for
this. Matching is case-insensitive.

Guest Actions
-------------

The actions column offers the common life-cycle operations for each guest,
enabled according to its current state:

* **Start**: power on a stopped guest.
* **Resume**: continue a paused QEMU virtual machine. Offered instead of Start
  for QEMU guests in a paused, suspended, or prelaunch state.
* **Shutdown**: gracefully shut down a running guest.
* The arrow next to Shutdown opens a menu with the other power actions, like the
  "Shutdown" button of a guest in Proxmox VE. For containers, it offers only
  Reboot and Stop.

  * **Reboot**: shut down a running guest and start it again, which applies
    pending configuration changes.
  * **Pause**: pause a running QEMU virtual machine, which keeps it in memory.
    Resume continues it.
  * **Hibernate**: save the memory of a running QEMU virtual machine to disk and
    stop it. Start resumes it where it was stopped. Not offered for guests
    managed by HA, and Proxmox VE refuses it for virtual machines with PCI
    passthrough.
  * **Stop**: stop a guest immediately, also one in a paused or failed state.
    This is like pulling the power plug and may cause data loss, so use it only
    if the guest does not react to a shutdown. With "Overrule active shutdown
    tasks" selected in the confirmation (unchecked by default), the remote first
    aborts the shutdown tasks of the guest, as far as its API token may stop
    them. Otherwise, while a shutdown task for the guest is still running, the
    stop fails after waiting a few seconds for it. That option is not offered
    for guests managed by HA.
  * **Reset**: reset a QEMU virtual machine immediately, also one in a paused
    or failed state. This is like pressing the reset button of a computer and
    may cause data loss.

* **Snapshots**: open the snapshot management dialog for the guest (see below).
* **Migrate**: migrate the guest to another node, within the same remote
  (cluster) or across remotes.
* **Open in PVE UI**: open the guest in the backing Proxmox VE web interface in
  a new tab.

While a task such as a backup, migration, or snapshot holds the configuration
lock of a guest, a badge with the lock shows next to its name. The tooltip of a
disabled action tells why, for example HA, a missing privilege, or the status of
the guest.

The resource tree of a Proxmox VE remote offers the same power actions and
Migrate. A selected guest's panel header offers Start or Resume, Shutdown with a menu of
the other power actions, and Migrate (templates show only Migrate). If the
guest's status does not allow a shutdown, such as a paused virtual machine, the
Shutdown button offers the first available action from its menu instead, such as
Stop.

Tags, Notes, and Settings
-------------------------

The detail panel of a guest, which opens when you select the guest in the tree
of its remote, shows up to five tags of the guest on a line below its name,
followed by the number of the other tags. The tooltip lists all tags. Click the
pencil icon to edit them in a dialog as a semicolon-, comma-, or space-separated
list, with a read-only chip preview of the valid tags above the field; click
"Update" to save or "Reset" to undo changes. A tag starts with a letter, a
digit, or ``_``, followed by letters, digits, and the characters ``_``, ``-``,
``+``, and ``.``. Tags also select guests for views, so changing them can
change which views show a guest.

Changing tags needs the ``Resource.Modify`` privilege on the guest and on the
remote itself, that is on ``/resource/{remote}``, while notes and most settings
only need it on the guest. Proxmox VE has its own rules for which tags a user may
set, such as registered tags, but checks them against the API token of the
remote, which usually may set any tag. So Proxmox Datacenter Manager leaves tag
changes to users who may change the whole remote. For other users, the tags are
shown read-only, and the tooltip of the pencil icon tells why.

The "Notes" tab shows the notes of the guest, rendered as Markdown. Click
"Edit" to change them.

In the "Config" tab, allowed rows can be edited and pending changes reverted
directly in place:

* For virtual machines, CPU (sockets, cores, CPU type and flags, vCPUs, CPU
  limit and units, NUMA), memory (memory, ballooning, shares), name, start at
  boot, the start and shutdown order with the startup delay and shutdown
  timeout, OS type, local time for RTC, RTC start date, QEMU guest agent, and
  protection. Changing the start and shutdown order of a virtual machine
  additionally needs ``System.Modify`` on the remote (``/resource/{remote}``),
  as Proxmox VE requires ``Sys.Modify`` on ``/`` for it.
* For containers, CPU cores (and CPU limit and units; leave cores empty to let
  the container use all cores of its node), memory and swap, host name, start at
  boot, the start and shutdown order with the startup delay and shutdown
  timeout, ``/dev/console``, TTY count, console mode, and protection.

A running guest applies some changes, like a new name, right away. Changes that
a guest cannot apply right away, like more memory without memory hotplug, show
as pending in the "Config" tab and can be reverted or take effect on the next
cold start. To change other options or the hardware of a guest, open it in the
web interface of its remote with the external link icon in the header of its
panel.

Tags, notes, and settings are only saved if the configuration of the guest did
not change since it was loaded for editing; otherwise, open the editor again.
While a task holds the configuration lock of the guest, Proxmox VE refuses
changes to its tags, notes, and settings.

Snapshots
---------

Snapshot management is available for both QEMU and LXC guests, either from the
"Snapshots" action in the guest list or from the "Snapshots" tab in a guest's
detail panel.

.. image:: images/screenshots/guest-snapshots.png
  :target: _images/guest-snapshots.png
  :align: right
  :alt: The snapshot tree of a guest with its actions

The dialog lists a guest's snapshots as a parent/child tree that reflects how
each snapshot was taken from the one before it. The current running state is
shown as a ``NOW`` entry at the appropriate place in the tree. For each snapshot
the dialog shows the name, the time it was taken, whether it includes the guest
RAM (for QEMU guests), and its description.

The following operations are available:

* **Take Snapshot**: create a new snapshot of the current state. For QEMU guests
  the memory can optionally be included.
* **Edit Description**: change the description of an existing snapshot.
* **Rollback**: revert the guest to the selected snapshot.
* **Delete**: remove the selected snapshot.

.. _guest_tasks:

Tasks
-----

The "Tasks" tab in a guest's detail panel lists that guest's tasks from the
remote's task history across all nodes, including tasks from before a
migration. As in Proxmox VE, only tasks associated with that single guest ID
appear here; multi-guest backup tasks are excluded. To view a task's log, click
the arrow at the end of its row or double-click the row.

Permissions
-----------

The guest list shows the resources the user may audit, and every action is
carried out against the backing remote, where the remote's own privileges
apply. An operator therefore needs the appropriate permission on the target
guest's remote for an action to succeed.

Actions on a guest require the following privileges on ``/resource/{remote}/guest/{vmid}``
unless noted otherwise:

* **Notes and settings**: ``Resource.Modify`` on the guest. Changing tags also
  requires ``Resource.Modify`` on the remote (``/resource/{remote}``), and
  changing the start and shutdown order of a virtual machine additionally
  requires ``System.Modify`` on the remote (see above). Because a remote's API
  token usually has broad permissions, Proxmox Datacenter Manager exposes only
  settings that affect the guest itself.
* **Power actions**: ``Resource.Manage`` on the guest.
* **Migration**: ``Resource.Migrate`` on the guest (and on the target remote for
  cross-remote migrations).

The guest list disable actions for which you lack the required
privilege on the guest.

The "Tasks" tab of a guest needs the ``Resource.Audit`` privilege on its
remote, that is on ``/resource/{remote}``, like the task list of the remote.
