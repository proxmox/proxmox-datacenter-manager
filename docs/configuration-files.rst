Configuration Files
===================

The Proxmox Datacenter Manager configuration files are stored at
``/etc/proxmox-datacenter-manager/`` directory.


``remotes.cfg``
~~~~~~~~~~~~~~~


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
