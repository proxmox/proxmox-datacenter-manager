.. _ceph:

Ceph
====

Proxmox Datacenter Manager can monitor the Ceph clusters of connected
hyper-converged Proxmox VE remotes. The "Ceph" entry in the sidebar collects
the Ceph clusters across all configured remotes, so the health, capacity, and
service state of several clusters can be reviewed from a single place.

Besides monitoring and triage, Proxmox Datacenter Manager provides common Ceph
maintenance actions: setting and clearing global OSD flags, and marking OSDs in
or out (see :ref:`ceph_maintenance`). It does not create or destroy Ceph
resources. Use the "Open Web UI" button (see below) to open a Proxmox VE
remote's Ceph panel for any other management operation.

.. image:: images/screenshots/ceph-cluster-dashboard.png
  :target: _images/ceph-cluster-dashboard.png
  :align: center
  :width: 800px
  :alt: The Ceph view: the cluster list alongside one cluster's dashboard

Cluster Overview
----------------

The overview lists each detected Ceph cluster as one row with the following
columns:

* **Health**: the overall Ceph health status, with the number of active health
  checks in parentheses. The cell is colored so that a warning or error stands
  out. Health checks that are muted in Ceph, which leaves them out of the
  overall health status, are counted separately, for example
  ``Warning (1, 2 muted)``.
* **Name** and **Remote**: the cluster name and the Proxmox VE remote that backs
  it.
* **Capacity** and **Available**: the raw total and free capacity of the
  cluster. **Available** is hidden by default and can be shown through the
  "Columns" entry in a column header menu.
* **Usage**: a threshold-colored meter with the used percentage.
* **OSDs**: the object storage daemon counts, phrased as ``{up} up,
  {in}/{total} in`` so the running count, which is the availability concern, and
  the in-cluster fraction, which is the data-placement concern, stay readable in
  one cell.
* **Monitors**: the monitor quorum, phrased as ``{in quorum} / {total}``.
* **Activity**: a short status such as "Near full", "Degraded", or "Recovering"
  when the cluster is not in a clean state.

Select a cluster to open its detail panel. The URL updates with the selected
cluster and active tab so you can bookmark or reload it.

Cluster Detail
--------------

The detail panel presents one cluster across several tabs.

Dashboard
^^^^^^^^^

The Dashboard tab is the at-a-glance summary of the cluster:

* **Health**: the health status together with a plain-language assessment of
  whether data is at risk, the recovery progress when a recovery is in flight,
  and the list of active Ceph health checks. A muted check is shown with a
  faded, crossed-out bell instead of its severity.
* **Capacity**: the cluster-wide usage meter.
* **Services**: the count of monitors in quorum, managers, OSDs, pools, and
  placement groups, plus the running Ceph version. A mixed-version cluster is
  marked as such.
* **Members**: the Proxmox VE remotes, and their nodes, that back this cluster.
* **Performance**: client read and write throughput and IOPS (always shown, as
  zero when idle), recovery throughput when Ceph reports it, and the misplaced
  object share while any objects are misplaced.

Monitors, Managers, OSDs, Pools, CephFS, and Flags
^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

.. image:: images/screenshots/ceph-osd-panel.png
  :target: _images/ceph-osd-panel.png
  :align: right
  :width: 500px
  :alt: The OSDs tab, showing the CRUSH tree of hosts and their OSDs

The remaining tabs each list one class of Ceph component:

* **Monitors**: the monitors with their host, quorum status, address, and
  version.
* **Managers**: the Ceph managers (with host, state, address, and version) and
  the metadata servers (with host, rank, state, file system, and version).
* **OSDs**: the OSDs, either as a CRUSH tree of hosts and OSDs or as a flat
  list, with their up and in status, device class, usage, placement-group count,
  and latency.
* **Pools**: the pools with their type, size and minimum size, placement-group
  count, usage, autoscale mode, CRUSH rule, and assigned application.
* **CephFS**: the Ceph file systems with their data and metadata pools.
* **Flags**: the cluster-wide OSD flags and whether they are set.

.. _ceph_maintenance:

Maintenance Actions
-------------------

Global OSD flags keep Ceph from reacting to OSDs that go down during
maintenance. For example, set ``noout`` before you reboot a node, so that Ceph
does not mark its OSDs out and start to move their data while the node is down,
and clear it afterwards.

To set or clear flags, open the "Flags" tab and click "Manage Global Flags".
The dialog lists the flags with their current state and description. Check the
flags to set, uncheck the flags to clear, and click "Apply". Only the flags
whose state you changed are sent, so a flag that someone else set or cleared in
the meantime keeps its state. The change runs as a task on the remote used to
reach the Ceph cluster. While a flag such as ``noout`` is set, the
Dashboard tab lists it among the active health checks.

To mark an OSD out, for example before replacing its disk, select it on the
"OSDs" tab and click "Out". Ceph then starts moving its data to the other OSDs.
Click "In" to mark an ``out`` OSD back in so that Ceph places data on it again.
Both actions ask for confirmation and take effect right away. Requests go
through an online member node of the Ceph cluster, so they still work while the
OSD's own node is down.

Before any of these changes, Proxmox Datacenter Manager checks that the remote
still serves the same Ceph cluster, as Ceph may have been set up anew there since the
cluster was detected.

Open Web UI
-----------

The "Open Web UI" button in the cluster detail header opens the backing Proxmox
VE node's native Ceph panel in a new tab, on the subview that matches the
currently selected tab. Use it to perform any management operation that
Proxmox Datacenter Manager does not offer.

Permissions
-----------

Viewing a Ceph cluster requires ``Resource.Audit`` on at least one remote
that uses it. Other Ceph clusters are omitted from the overview.

Setting or clearing flags and marking OSDs in or out requires the
``System.Modify`` privilege on every remote that uses the Ceph cluster, as
these changes affect all of them.
