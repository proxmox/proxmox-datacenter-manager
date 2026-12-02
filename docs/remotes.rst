Remotes
=======

Proxmox Datacenter Manager allows you to add arbitrary Proxmox VE nodes or clusters and Proxmox
Backup Server instances as remotes. This allows for a structured, unified overview of every host,
VM, container, and datastore across different locations.

To take a remote out of service without removing it, edit it under "Remotes > Configuration" and
clear **Enable**. Proxmox Datacenter Manager stops collecting data from the remote and leaves it
out of operational views. Its configuration, access permissions, and cached data are not deleted,
and you can still edit the remote and check its certificates. The remote remains listed in the
sidebar with a disabled icon; opening it shows a notice with an **Edit** button, enabled with the
``Resource.Modify`` privilege on the remote. When removing a disabled remote, **Keep the API token
on the remote** stays checked and locked so Proxmox Datacenter Manager does not contact it. Select
**Enable** again to resume normal operation.

On the command line, disable or re-enable a remote with ``remote update <id> --disable true`` or
``--disable false`` using either ``proxmox-datacenter-manager-client`` or
``proxmox-datacenter-manager-admin``. Both commands also accept ``--delete <property>`` to remove
optional settings (``web-url``, ``disable``, or ``folder``).

.. _remote_folders:

Remote Folders
--------------

Folders group remotes, for example by region, site, or team. A remote is either unfiled or filed in
exactly one folder. Its nodes, guests, storage, and datastores belong to the same folder and cannot
be filed separately. Folders exist only in Proxmox Datacenter Manager and change nothing on the
remotes.

A folder is identified by its path, the names of its parent folders and its own, joined by ``/``.
Folders can be nested up to three levels deep, for example ``europe/austria/vienna``, and a path
can be up to 120 characters long. A name has up to 64 characters, consists of letters, digits,
``.``, ``-``, and ``_``, and starts with a letter, a digit, or ``_``. Folders with different
parents can have the same name. For example, these folders separate the test and production
clusters of two sites::

    vienna
    vienna/prod
    vienna/test
    berlin
    berlin/prod
    berlin/test

The permission path of a folder is its path below ``/folder``, for example ``/folder/vienna/test``.
Permissions on a folder apply to the remotes filed in it and in its subfolders, see
:ref:`acl_delegate_site`. In the example, an entry on ``/folder/vienna`` covers all clusters in
Vienna, one on ``/folder/vienna/test`` only the test clusters there, and ``/folder/berlin/test`` is
unrelated to both. Each folder also has an optional one-line comment. Filing a remote keeps its ID
and the permission paths of its resources.

Managing Folders
^^^^^^^^^^^^^^^^

Create, edit, and remove folders under "Remotes > Folders". The list shows the path of each
folder, linking to its page, the number of remotes in it and its subfolders, and its comment. When
adding a folder, enter its **Name** and select the **Parent Folder**, either **Top level** or an
existing folder. You can also create a subfolder directly from its parent folder's page with
**Add Subfolder** (when below the nesting and path length limits). Editing a folder changes its
comment. Because the path of a folder is also its permission path, folders cannot be moved or
renamed, see :ref:`remote_folders_restructure`. Managing folders requires ``Access.Modify`` on
``/access/acl``.

To file existing remotes into a folder, open the folder's **Remotes** tab and select **Add >
Existing Remotes** (or **Add Existing Remotes** when the folder is empty). Select one or more
remotes outside the folder to move them all at once, all or none. To add a new remote directly
into a folder, select **Add > New Proxmox VE Remote** or **Add > New Proxmox Backup Server
Remote** on the folder's **Remotes** tab, which presets **Folder** to that folder, or select a
folder on the **Settings** page of the "Add Remote" wizard under "Remotes > Configuration".

To move a single remote to another folder or unfile it (by selecting **No folder**), select the
remote and click **Move** under "Remotes > Configuration" or on a folder's **Remotes** tab, or
use the **Move** button on the remote's page (next to the folder name or **No folder** in the
title, or next to **Edit** on a disabled remote). On a folder's **Remotes** tab, **Remove** opens
a menu with **Remove from Folder**, which unfiles the remote without deleting it, and **Remove from
Datacenter Manager**, which removes the remote from Proxmox Datacenter Manager. Because changing a
remote's folder changes which folder permissions apply to it, filing, moving, or unfiling a remote
requires ``Access.Modify`` on ``/access/acl`` in addition to ``Resource.Modify`` on the remote.
Adding a new remote with a folder, and removing a filed remote from Proxmox Datacenter Manager, even
a disabled one, also require ``Access.Modify`` on ``/access/acl`` in addition to ``Resource.Modify``
on ``/resource``.

A remote moved to another folder loses the permissions inherited from its old folder and the
folder's parents and gains those of the new ones. Entries on the remote's own paths, such as
``/resource/{id}``, stay in place. When you move or unfile one or more remotes, the dialog shows
the destination and current folders (grouped by current folder when adding multiple existing
remotes), under **Folder Permissions** the permission entries on the folders that the remotes
leave or enter, and the views that use these folders as their source. Entries on other paths,
such as a ``NoAccess`` entry on the remote, still override them. If the dialog lists such entries
or cannot read them, select **Confirm the permission changes** before saving. If a concurrent
change to permissions or remote placements invalidates the review, the dialog reloads the updated
folder permissions; confirm again if entries are listed or cannot be read.

To remove a folder, first remove its subfolders, move all its remotes, including disabled ones, to
another folder or unfile them, and change any :ref:`view <views>` that uses the folder as its
source. Removing the folder also removes its permission entries, which the confirmation lists,
and its notes. Creating a folder with the same path later does not restore them.

.. _remote_folders_restructure:

Restructuring Folders
^^^^^^^^^^^^^^^^^^^^^

To give a folder another name or parent, replace it with a new folder:

#. Create the new folder and any of its parents that do not exist yet, for example
   ``europe/austria/vienna`` to replace ``vienna``.
#. Add the permission entries of the old folder on the new folder, see :ref:`acl_delegate_site`.
#. Move the remotes of the old folder into the new one, for example with **Add > Existing
   Remotes** on the new folder's **Remotes** tab or ``folder update <new> --remotes ...``.
#. Change the source of every :ref:`view <views>` that uses the old folder.
#. Copy the notes of the old folder, then remove it.

A remote inherits the permissions of the folder it is filed in at any moment, so add the entries
before moving the remotes. To restructure a subtree, do the first four steps and copy the notes
from the top folder down, then remove the old folders from the deepest subfolders up, as a folder
can only be removed without subfolders.

Filing Existing Remotes
^^^^^^^^^^^^^^^^^^^^^^^

Filing a remote affects permissions only through the entries on its folder and the folder's
parents. While these folders have no permission entries, you can file existing remotes without
changing anyone's access, and delegate access afterwards.

Create the folders first, parents before their subfolders, under "Remotes > Folders" or on the
command line::

    proxmox-datacenter-manager-client folder add vienna
    proxmox-datacenter-manager-client folder add vienna/test
    proxmox-datacenter-manager-client folder add vienna/prod

To file several remotes into a folder in one all-or-nothing call, pass ``--remotes`` to
``folder update``::

    proxmox-datacenter-manager-client folder update vienna/prod \
        --remotes cluster-a --remotes cluster-b --remotes pbs-vienna

The command moves all listed remotes or none, and leaves remotes that are already in the folder
unchanged. To file or unfile a single remote, use ``remote update <id> --folder <path>`` or
``remote update <id> --delete folder``.

Alternatively, add a ``folder <path>`` line to the section of each remote in
``/etc/proxmox-datacenter-manager/remotes.cfg``. The change takes effect without a restart, but
bypasses the checks of the API. A remote that refers to a folder that does not exist is
inaccessible to all users except ``root@pam`` until the entry is corrected, and the system journal
logs an error naming the remote and the missing folder. Do not edit the file while remotes are
being changed through the web interface or API, as one change can overwrite the other.

Folder Pages
^^^^^^^^^^^^

.. image:: images/screenshots/folder-page.png
  :target: _images/folder-page.png
  :align: center
  :width: 800px
  :alt: A folder page showing summary usage, scoped tabs, and guests

In the sidebar, filed remotes are listed below their folders and unfiled remotes at the top level.
Selecting a folder opens its page, which requires ``Resource.Audit`` on the folder or
``Access.Modify`` on ``/access/acl``. Parent folders that you cannot access are not listed: the
folders below them take their place, labeled with their path from there, for example
``europe/austria/vienna``. To list such a parent folder, grant ``Resource.Audit`` on it without
propagation. If you can open the folder of a remote, the title of the remote's page
shows the name of the folder as a link to it, with the path of the folder as its tooltip. With
``Access.Modify`` on ``/access/acl`` and ``Resource.Modify`` on the remote, a **Move** button
next to the folder name (or next to **No folder** for an unfiled remote, when folders exist)
moves the remote from its page; disabled remotes show **Move** next to **Edit**.

The header of the page shows the path of the folder and its comment and, with ``Access.Modify`` on
``/access/acl``, an **Add Subfolder** button (when below the nesting and path length limits) and an
**Edit** button for the comment. Below the header, sections summarize the remotes in the folder and
its subfolders, updated every 30 seconds:

* **Remotes**: **Reachable** counts the remotes that returned their resources and links to the
  **Remotes** tab. **Virtual Environment Nodes** and **Backup Server Nodes** count the online
  nodes.
* **Guests**: the **running** and **stopped** guests, and **Template** and **Unknown** if there are
  any.
* **Virtual Environment Usage** and **Backup Server Usage**: **CPU**, **Memory**, and **Storage**
  usage of the nodes.
* **Datastores**: the Proxmox Backup Server datastores that are **Online**, have an **Error**, are
  **Under Maintenance**, or have **High usage**, and **Not Mounted** and **Unknown** if there are
  any.

Sections and rows for a product appear only if the folder contains remotes of that product. The
search icon of a guest or datastore row searches for these resources in the folder. If loading the
status fails, the sections keep the last loaded status, and the header shows its time, the error,
and a reload button.

The tabs cover the same remotes:

* **Guests**, **Remotes**, **Tasks**, **Updates**, and **Firewall**: the global guest list, the
  list of remotes under "Remotes > Configuration", and the corresponding tabs under "Remotes",
  limited to the remotes of the folder. On the **Remotes** tab of a folder, **Add** leads with
  **Existing Remotes** (and presets the folder for new remotes, with the same actions shown when
  the folder is empty), and **Remove** splits into **Remove from Folder** and **Remove from
  Datacenter Manager**. **Guests** and **Firewall** appear only if the folder contains Proxmox VE
  remotes. Each tab is shown only if you hold the privilege its global counterpart requires, and
  your permissions on each resource still apply.
* **Notes**: Markdown notes for the folder, for example contacts or maintenance windows of a site.
  Editing them requires ``Access.Modify`` on ``/access/acl``.
* **Permissions**: the permission entries on the folder, its parent folders, ``/resource``, and
  ``/``. Propagating entries on the other paths apply to this folder as well. This tab requires
  ``Access.Audit`` on ``/access/acl``. With ``Access.Modify`` on ``/access/acl``, you can add a
  permission on the folder here.

Coming from VMware vCenter
^^^^^^^^^^^^^^^^^^^^^^^^^^

The folder types of vCenter correspond to the following concepts:

* **Hosts and Clusters folders**: remote folders. Each Proxmox VE cluster or single node is a
  remote, and folders group remotes, for example by site.
* **VMs and Templates folders**: Proxmox VE resource pools. A pool groups guests and storage within
  one cluster, and Proxmox VE enforces the permissions on it.
* **Tags and categories**: Proxmox VE guest tags, and :ref:`views` that select resources by tag,
  pool, remote, or type across remotes.

Remote folders and pools coexist at different levels. Proxmox Datacenter Manager creates neither
from the other. It reads the pool of each guest, so a view or a search can select guests by pool,
but permissions on pools configured in Proxmox VE do not apply in Proxmox Datacenter Manager. Pools
are the Proxmox VE way to delegate a subset of guests within a cluster.

As in vCenter, a permission on a folder propagates to everything below it, unless a more specific
entry replaces it. A guest inherits permissions only through its remote and the remote's folders.

Resource Operation
------------------

Through the Proxmox Datacenter Manager, administrators can manage the lifecycle of virtual workloads
at scale. Supported operations include starting, stopping, and rebooting guests across the inventory
without the need to log in to individual nodes.

Additionally, the platform supports live migration of guests. This capability extends to migrations
between independent clusters, facilitating load balancing and planned maintenance while maintaining
high availability.

Cross-remote migration hands the API token of Proxmox Datacenter Manager on the target remote to
the source cluster. Use it only between remotes whose administrators can be trusted with that
credential. Proxmox Datacenter Manager checks migration privileges on the source and target guests,
but these checks do not restrict what the token can do on the target.

Data Collection
---------------

Collecting data like RRD metrics, worker task status, logs, and other operational information is a
primary function of Proxmox Datacenter Manager. The system aggregates metrics to provide insight
into usage, performance, and infrastructure growth.

This allows for introspection into the server fleet, providing a central overview but also allowing
you to explore specific remotes or resources. Dashboards and RRD graphs visualize this data to
assist in detecting trends, optimizing resource allocation, and planning future capacity.

By default, metrics are collected from the remotes every ten minutes, and the history of remote
tasks is kept for seven days. Both can be changed, see :ref:`node_options`.

.. _remote_status:

Remote Status
-------------

The list of remotes under "Remotes > Configuration" shows each remote with a link to its page, its
type, version, number of nodes, and status, and the folder of filed remotes if folders exist. The
list refreshes every 30 seconds. With ``Resource.Modify`` on ``/resource`` or on a listed remote,
it also shows the **Auth ID** of each remote and the **Add**, **Edit**, **Move** (when folders
exist), and **Remove** buttons.

* **Status**: Whether Proxmox Datacenter Manager can collect metrics from the remote and reach
  its configured endpoints. This differs from the status on the dashboard, which reflects problems
  within the remote, like offline cluster nodes.

  * ``OK``: The last metric collection succeeded and all endpoints are reachable.
  * ``Degraded``: The last metric collection succeeded, but the last connection attempt to some of
    the endpoints failed, for example because a cluster node is down. Requests use the other
    endpoints.
  * ``Failed``: The last metric collection failed, or none of the endpoints is reachable. The
    endpoints of Proxmox VE remotes are checked about once a minute, so an unreachable remote shows
    up before the next collection fails. If the collection failed, the column shows its error
    instead.
  * ``Unknown``: No metrics have been collected from the remote yet.
  * ``Disabled``: The remote is disabled, so no background checks or metric collections run.

  The "Details" button opens the details of the selected remote: the check the status is based on,
  the error of the last metric collection, the time of the last successful one, the other remotes
  that manage the same cluster, the unreachable endpoints with their errors, and the version of
  each node. Their text can be selected and copied. An information icon next to ``Degraded``,
  ``Failed``, or ``Unknown``, or next to the status of an enabled remote with a detected duplicate,
  also opens the details.

  Proxmox VE 9.3 and newer can report an ID of their cluster, which Proxmox Datacenter Manager
  collects to detect remotes that manage the same cluster. If it has collected the same cluster ID
  from another remote, the "Add Remote" wizard refuses the duplicate.
* **Version**: The installed version of Proxmox VE or Proxmox Backup Server. Opening the panel or
  pressing Reload checks the versions of nodes in the update summary, unless they were checked in
  the last minute. This updates the versions under "Remotes > Updates" too, without checking for
  available updates or changing the time of the last update check. The automatic 30-second reload
  reads the cached values. If a node does not answer in time, its cached version stays in the list.
  If the nodes of a cluster run different versions, the highest one is shown with an information
  icon that opens the details dialog with each node's version.

The column **Last Collection**, the time since metrics were last collected successfully, can be
shown through the "Columns" entry in the menu of any column header.

On the command line, ``proxmox-datacenter-manager-client remote status`` shows the cached
information for enabled remotes. It omits disabled remotes, while ``remote list`` marks them with
``disabled: true``.

Proxmox VE Remote
-----------------

Proxmox VE remotes integrate virtualization clusters and independent nodes into the central
management view. Once added, the interface displays the hierarchy of hosts, virtual machines,
containers, and storage resources, searchable via the central interface.

Specific management capabilities available for Proxmox VE remotes include:

* **Update Management**: A centralized panel provides an overview of available updates across the
  infrastructure and allows for the rollout of patches directly from the Datacenter Manager
  interface.
* **SDN Capabilities**: Administrators can configure EVPN zones and VNets across multiple remotes to
  manage network overlays and administrative tasks.

Proxmox Backup Server Remote
----------------------------

Proxmox Backup Server instances can be managed as remotes to oversee backup infrastructure alongside
virtualization hosts. The interface provides a consolidated overview of different datastores,
displaying content and storage utilization.

Metrics from Proxmox Backup Server remotes are integrated directly into the central dashboard
widgets, including RRD graphs for performance and usage monitoring.

.. _remote_node_power:

Rebooting and Shutting Down Nodes
---------------------------------

A node of a Proxmox VE remote can be rebooted or shut down with the "Reboot" and "Shutdown" buttons
in the header of its panel, for example to activate a new kernel after an update. The panel of a
Proxmox Backup Server remote offers the same for its server. This needs the
``Sys.PowerManagement`` privilege on the node, ``/resource/{remote}/node/{node}``, or for a Proxmox
Backup Server on ``/resource/{remote}``. The buttons are disabled for a node that its remote reports
offline.

Before a Proxmox VE node goes down, it shuts down its guests, and stops those that do not shut down
in time. Guests managed by HA are handled according to the HA shutdown policy of the cluster, which
can also migrate them to other nodes.

The confirmation names the node and its remote, and for a shutdown warns that
Proxmox Datacenter Manager cannot start the node again.

The remote answers before the node goes down, so there is no task to follow. The node is then
unreachable until it is back up, and shows as offline once the other nodes of its cluster notice
that it is down. If the node is the only endpoint of the remote, the whole remote is unreachable
meanwhile, and Proxmox Datacenter Manager keeps showing the last known state of its resources,
including the node as online, until the remote is reachable again.

On the command line, ``proxmox-datacenter-manager-client pve node reboot <remote> <node>`` and
``proxmox-datacenter-manager-client pbs node reboot <remote>`` reboot a node, and the ``shutdown``
commands shut it down. When run on a terminal, they ask for confirmation first.

Connection and Certificate Troubleshooting
-------------------------------------------

Proxmox Datacenter Manager validates a remote's TLS certificate against the system certificate
store. If the remote presents a publicly trusted certificate, for example one issued by Let's
Encrypt through ACME, no further trust configuration is needed and certificate renewals are handled
transparently.

When a remote's certificate is not in the system trust store, as with the default self-signed
Proxmox certificates, Proxmox Datacenter Manager instead pins the fingerprint you accepted when
adding the remote. If such a remote later renews or rotates its certificate, the pinned fingerprint
no longer matches the presented one and every connection to that remote fails. The web interface
and the command-line tools surface this as an error such as:

.. code-block:: text

    the certificate of 'pve1.example.com:8006' does not match the stored fingerprint - check
    whether the certificate changed

The most common cause is a legitimate certificate renewal on the remote. It can also indicate an
expired or otherwise invalid certificate or, if the change is unexpected, a man-in-the-middle
attack, so confirm the new certificate through a trusted channel before accepting it.

To recover, re-probe the certificate that the remote currently presents and update the stored
fingerprint:

* In the web interface, use **Check Certificate** below the error in the panel of the affected
  remote or, with the remote selected, in the toolbar under "Remotes > Configuration". It contacts
  the node, shows the certificate presented now, and lets you update the pinned
  fingerprint once you have confirmed the change. If the remote now uses a certificate that the
  system trust store accepts, you can instead clear the stored fingerprint to rely on that trust.
* On the command line, inspect the presented certificate with
  ``proxmox-datacenter-manager-client remote probe-certificate <remote> <node>``, then store the
  verified value with ``proxmox-datacenter-manager-client remote set-fingerprint <remote> <node>
  <fingerprint>`` (omit the fingerprint to clear the pin).

Probing a certificate with **Check Certificate** or ``remote probe-certificate`` requires the
``Resource.Audit`` privilege on ``/resource/{id}``. Updating or clearing the stored fingerprint
requires ``Resource.Modify`` on ``/resource/{id}``.

The system journal on the Proxmox Datacenter Manager host records additional detail, including the
fingerprint that the remote presented and the one that was expected.
