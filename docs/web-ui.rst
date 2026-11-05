Graphical User Interface
========================

Proxmox Datacenter Management offers an integrated, web-based interface to manage the server.
This means that you can carry out all administration tasks through your web browser, and that you
don't have to worry about installing extra management tools. The web interface also provides a
built-in console, so if you prefer the command line or need some extra control, you have this
option.

The web interface can be accessed via https://youripaddress:8443.
The default login is `root`, and the password is either the one specified during the installation
process or the password of the root user, in case of installation on top of Debian.

.. note:: Most of the descriptions below will focus on the user interface set to "English", which
   uses the left-to-right text direction. If you use a language with a text direction from
   right-to-left, then some elements will appear on the right when the description says "left" and
   vice versa.


Features
--------

* Modern management interface for Proxmox Datacenter Manager
* Customizable Views.
* Management of remotes, resources, users, permissions, etc.
* Secure HTML5 console
* Support for multiple authentication sources
* Support for multiple languages
* Based on Yew, a modern Rust framework for creating multi-threaded, front-end web apps with
  WebAssembly.

Login
-----

.. image:: images/screenshots/login-window.png
  :target: _images/login-window.png
  :align: right
  :alt: Proxmox Datacenter Manager login window

When you connect to the web interface, you will first see the login window.  Proxmox Datacenter
Manager supports various languages and authentication back ends (*Realms*), both of which can be
selected here.

.. note:: For convenience, you can save the username on the client side, by selecting the "Save User
   name" checkbox at the bottom of the window.

User Interface Overview
-----------------------

The Proxmox Datacenter Manager graphical interface can be roughly split into three different section:

* **Header**: On the left the header shows the current version information. In the middle a search
  bar is found that helps you find different remotes and resources. While on the right you can
  toggle the dark mode of the theme, go to the user documentation, open a list of tasks and open a
  menu to configure the theme and language that is used as well as log out.
* **Sidebar**: Below the header on the left the sidebar contains the main menu with the different
  menu options listed.
* **Main Panel**: The biggest part of the interface is taken up by the main panel. Its content will
  change depending on the menu selected in the sidebar. To start, the dashboard will be shown.

.. _resource_search:

Search
------

The search bar in the header finds remotes and resources across all remotes. The search field of
the "Resources" widget on dashboards and views uses the same syntax.

A search consists of terms separated by spaces. A plain term matches the name or ID of a resource
or remote. A term of the form ``category:value`` matches one property instead:

* ``type``: the resource type, ``remote``, ``node``, ``qemu``, ``lxc``, ``storage``, ``network``
  or ``datastore``
* ``name`` and ``id``: the name or ID
* ``status``: the status, for example ``running``, ``stopped`` or ``online``. A datastore is
  ``online``, ``under-maintenance``, ``not-mounted`` or in ``error``.
* ``remote``: the name of the remote
* ``remote-type``: ``pve`` or ``pbs``
* ``node``: the Proxmox VE node a resource is on, or the name of a node itself. Resources of a
  Proxmox Backup Server have no node.
* ``tag``: a tag of a guest
* ``pool``: the pool of a guest
* ``template``: whether a guest is a template, ``1`` or ``0``
* ``lock``: the config lock of a guest, for example ``backup`` or ``migrate``
* ``ha``: the HA state of a guest, for example ``started`` or ``error``, or of a Proxmox VE node,
  for example ``maintenance``
* ``network-type``: the type of an SDN entity, ``zone`` or ``fabric``
* ``property``: a property of a datastore, ``removable``, ``high-usage`` or ``s3``
* ``view``: only show the resources of the view with exactly this ID, see below

Categories match values in three ways:

* **Prefix**: ``type``, ``network-type``, ``status``, ``lock``, and ``ha``
* **Exact**: ``template``, ``remote-type``, and ``property``
* **Substring**: ``name``, ``id``, ``remote``, ``node``, ``tag``, ``pool``, and plain terms

Matching is case-insensitive for both category names and values, except for the ID of a view.

Terms prefixed with ``+`` must all match. Of the other terms, at least one must match. For example,
``+tag:prod +status:running`` finds the running guests with the ``prod`` tag, while
``tag:prod status:running`` finds the guests that have the tag or are running. A ``view`` term is an
exception: it always limits the results to that view, with or without the ``+`` prefix, and a
search can only select one view.

Sidebar
-------

In the sidebar, on the left side of the page, you can see various items relating
to specific management activities.

Dashboard
^^^^^^^^^

.. image:: images/screenshots/global-overview-dashboard.png
  :target: _images/global-overview-dashboard.png
  :align: right
  :alt: Proxmox Datacenter Manager Dashboard

The dashboard gives an overview of all configured remotes and resources. Including whether remotes
and their resources are up and running. Allowing you to tell at a glimpse how many VMs and CTs are
running or stopped across your data center and the state of all configured datastores. Information
on running tasks, CPU and memory usage, software defined networking (SDN) zones, pending updates of
the remotes and the subscription status is shown as well.

Views
^^^^^

.. image:: images/screenshots/custom-view.png
  :target: _images/custom-view.png
  :align: right
  :alt: A view with a custom selection of widgets and layout

:ref:`views` essentially allow you to create a custom dashboard. You can create a new view by copying an
existing view or creating it as an empty view. Then a set of filters can be applied to a view, so it
will only include information on specific resources or remotes. After creating a new view, select it
from the sidebar to see what it looks like. From there you can also adjust its layout and widgets.

Notes
^^^^^

In the notes section you can keep track of information that might be useful to other administrators
or yourself in the future. To format the notes, :ref:`Markdown <markdown-primer>` can be used. Notes
are shared across all data center users that have been granted access to them.

Configuration
^^^^^^^^^^^^^

To configure your Proxmox Datacenter Manager, navigate to the "Configuration" menu. It allows you to
change the time and timezone, the DNS server and the its network interfaces. A second tab makes the
WebAuthn Two Factor Authentication (TFA) settings available. The "Options" tab contains settings
like the HTTP proxy, the metric collection interval and how long task history is kept, see
:ref:`node_options`. There are also several sub-menus:

* **Access Control**: Manage users, API tokens, TFA settings, token and user permissions as well as
  authentication realms.
* **Certificates**: Set up custom TLS or automated ACME certificates.
* **Subscription**: To get proper support and access to the enterprise repository for your Proxmox
  Datacenter Manager, you can use this menu to check the subscription status.

Administration
^^^^^^^^^^^^^^

The administration menu can be used to get an overview of the Proxmox Datacenter Manager node
itself. Through the sub-menu "Shell" you can access the host's shell. Several tabs allow you to
manage different aspects of the node, such as:

* **Node Status**: See the CPU utilization, memory usage and other metrics of the Proxmox Datacenter
  Manager. Here you can also access package versions and the system report of your host, as well as
  reboot or turn of the host.
* **Updates**: Manage and install updates.
* **Repositories**: Add, enable and inspect update repositories.
* **Syslog**: Access the hosts system log.
* **Access Log**: View the requests to the API and statistics about them.
* **Tasks**: An overview of all tasks of the host.

SDN
^^^

This menu provides an overview of all SDN zones across all configured Proxmox VE remotes. The EVPN
menu can be used to set up EVPN zones across multiple remotes via a single interface. More detailed
information on how to use Proxmox Datacenter Manager's SDN integration can be found in the
:ref:`sdn-integration` section.

.. image:: images/screenshots/all-remotes-updates.png
  :target: _images/all-remotes-updates.png
  :align: right
  :alt: The Update tab shows all updates on all remotes

Ceph
^^^^

This menu collects the Ceph clusters of all connected hyper-converged Proxmox VE
remotes for monitoring and the common maintenance actions. See the :ref:`ceph`
section for details.

Guests
^^^^^^

This menu provides a single cross-remote list of all QEMU and LXC guests, with
text filtering, sorting, the common per-guest actions, and snapshot management.
See the :ref:`guests` section for details.

Remotes
^^^^^^^

Remotes allows you to configure new remotes as well as manage existing one. The "Remotes" menu
itself provides different tabs to provide a unified view of your entire data center:

.. image:: images/screenshots/all-remotes-firewall.png
  :target: _images/all-remotes-firewall.png
  :align: right
  :alt: The Firewall tab shows all firewall rules and options across a data center

* **Configuration**: Shows a list of configured remotes with their connection status and version,
  see :ref:`remote_status`. It also allows configuring new remotes.
* **Tasks**: An overview of all tasks across the entire data center that can be filtered.
* **Updates**: Allows managing updates and package versions for all remotes.
* **Firewall**: Shows a list of configured firewall rules and settings for each Proxmox VE remote
  cluster, its nodes, and guests.

All configured remotes are also listed here in the sidebar. Each menu entry provides a split panel
that contains the most important information for each remote in an easy to navigate interface.

.. image:: images/screenshots/remote-node-overview.png
  :target: _images/remote-node-overview.png
  :align: right
  :alt: An overview of a Proxmox VE remote

For Proxmox VE remotes this includes an overview of all nodes and guests in a cluster. By selecting
a guest or a node in the tree on the right, you can access its more detailed tabs on the left. For
nodes you can get an overview of their metrics, their editable notes, their tasks and updates as
well as access to a "Shell" tab. This last tabs gives you access to the nodes shell, making
management easy. Editing the notes of a node needs the ``Resource.Modify`` privilege on the node,
that is on ``/resource/{remote}/node/{node}``. The "Tasks" tab of a node lists the tasks that ran
on it, the one of a guest the tasks of the guest, see :ref:`guest_tasks`. The header of a node
panel offers buttons to reboot and shut down the node, see :ref:`remote_node_power`.

.. image:: images/screenshots/remote-node-shell.png
  :target: _images/remote-node-shell.png
  :align: right
  :alt: A Proxmox VE remote with its shell tab open

Proxmox Backup Server remotes show an overview of all their datastores on the left. The icon of a
datastore shows whether it is available, in a maintenance mode, not mounted, or has an error. The
``map`` widget of a dashboard shows a remote with a datastore that has an error as a warning. If you
select the node itself, you can see an overview of its most important metrics, and separate tabs
show the tasks of the remote and the available updates. When selecting a datastore, its overview
shows the current usage, the estimated time until it is full, any error, and the status of the last
completed garbage collection, followed by graphs of its usage and disk I/O. A second tab provides a
detailed view of its content by namespace.
