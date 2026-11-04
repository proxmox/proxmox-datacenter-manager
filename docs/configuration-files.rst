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
