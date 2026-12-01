Configuration Files
===================

The Proxmox Datacenter Manager configuration files are stored at
``/etc/proxmox-datacenter-manager/`` directory.


``remotes.cfg``
~~~~~~~~~~~~~~~

The optional ``folder`` property files a remote in a folder by path. Changing
or clearing it affects the permissions inherited by the remote and its guests.
It requires ``Access.Modify`` on ``/access/acl`` in addition to the remote
configuration privilege. The same applies when adding or removing a filed
remote, even if it is disabled.


Options
^^^^^^^

.. include:: config/remotes/config.rst

``folders.cfg``
~~~~~~~~~~~~~~~

Each ``folder: <path>`` section defines a folder with an optional one-line
``comment``. The path consists of up to three names of up to 64 characters
each, joined by ``/``, for example ``vienna/test``, and is up to 120 characters
long. Its parent, the path without the last name, must have a section too. The
ACL path of the folder is ``/folder/<path>``.

Use the ``/config/folders`` API, with the path in the ``folder`` parameter, to
add, update or delete folders. It requires ``Access.Modify`` on
``/access/acl``. An update either changes folder properties or passes
``remotes`` (optionally with ``acl-digest`` and ``remotes-digest``) to move
existing remotes into the folder in one all-or-nothing call, which additionally
requires ``Resource.Modify`` on each listed remote. Changing folder properties
and moving remotes in the same request is rejected. Before deleting a folder,
remove its subfolders, move its remotes, including disabled ones, out of it and
change the source of any view that uses it.
Deletion removes the folder's permission entries. Markdown notes,
managed through ``/config/folders/notes`` with the same ``folder`` parameter,
live in a separate file, named ``folder-<path>.md`` with each ``/`` of the path
replaced by ``+``, for example ``folder-vienna+test.md``, and are removed with
the folder. Reading notes requires ``Resource.Audit`` on the folder or
``Access.Modify`` on ``/access/acl``. Editing them requires ``Access.Modify`` on
``/access/acl`` and the digest of the current notes. See :ref:`remote_folders`
for filing remotes and delegating access.

Options
^^^^^^^

.. include:: config/folders/config.rst

``views.cfg``
~~~~~~~~~~~~~

Options
^^^^^^^

.. include:: config/views/config.rst

``node.cfg``
~~~~~~~~~~~~

Host-level options for Proxmox Datacenter Manager (such as the HTTP proxy, metric collection
interval, and task retention periods) are stored in ``/etc/proxmox-datacenter-manager/node.cfg``.
See :ref:`node_options` for the supported options and defaults.

Access Configuration
~~~~~~~~~~~~~~~~~~~~

Authentication and access control files (such as ``acl.cfg`` and ``shadow.json``) are stored under
``/etc/proxmox-datacenter-manager/access/``, see :ref:`auth_and_access`.
